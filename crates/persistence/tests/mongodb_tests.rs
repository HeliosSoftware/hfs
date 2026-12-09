//! MongoDB backend tests.
//!
//! Run with:
//! `cargo test -p helios-persistence --features mongodb --test mongodb_tests`
//!
//! The integration tests provision MongoDB automatically: when Docker is
//! available they start an ephemeral **single-node replica set** Mongo
//! testcontainer (so the suite runs in CI), and they otherwise use
//! `HFS_TEST_MONGODB_URL` if set (e.g.
//! `HFS_TEST_MONGODB_URL=mongodb://localhost:27017` to target a specific
//! instance). When neither is available the integration tests skip.
//!
//! Multi-document transactions need the oplog, which only a replica set has —
//! a plain standalone `mongod` cannot run them. The harness's own container is
//! therefore always initiated as a one-member replica set (`rs0`), so
//! transaction Bundle code paths actually execute in CI instead of vacuously
//! skipping. Because that member advertises `localhost:27017` (its own
//! in-container address, not the host-mapped port), the connection string sets
//! `directConnection=true` to stop the driver from attempting replica-set
//! discovery through an address it can't reach. Skips on
//! `TransactionError::UnsupportedIsolationLevel` only remain possible when
//! `HFS_TEST_MONGODB_URL` points at someone's own standalone server; against
//! the harness's own container that error is a test *failure* (see
//! [`transactions_required`]), because it can only mean the harness itself
//! failed to bring the replica set up.
//!
//! Each test's database is dropped after the test ends, by a sweeper thread, so
//! the shared mongod holds only the databases of tests still running (#2311, see
//! `db_cleanup`). A dropped database's WiredTiger tables are released at the first
//! checkpoint (every 60 s) after the server's snapshot history window, which the
//! harness's own container shortens from 300 s to 5 s (#2326), so WiredTiger
//! data handles trail the database count by up to about a minute.
//! `HFS_TEST_MONGODB_KEEP_FAILED=1` keeps up to 8 failed tests' databases;
//! `db_cleanup::end_of_run_report` (ignored) reports what is left on the mongod
//! at `HFS_TEST_MONGODB_URL`.

#![cfg(feature = "mongodb")]

#[path = "reindex/scoped_clear.rs"]
mod scoped_clear;

#[path = "reindex/resource_scoped_clear.rs"]
mod resource_scoped_clear;

#[path = "reindex/updated_since.rs"]
mod updated_since;

#[path = "reindex/clear_interrupted.rs"]
mod clear_interrupted;

#[cfg(feature = "R4")]
#[path = "common/sof_pr410_views.rs"]
mod sof_pr410_views;

#[cfg(feature = "R4")]
#[path = "common/sof_peek.rs"]
mod sof_peek;

use std::path::PathBuf;
use std::sync::Arc;

use helios_fhir::FhirVersion;
use helios_persistence::backends::mongodb::{
    BuildOutcome, IndexBuildMode, MongoBackend, MongoBackendConfig,
};
use helios_persistence::core::{
    Backend, BackendCapability, BackendKind, BundleEntry, BundleEntryEffect, BundleMethod,
    BundleProvider, BundleResult, ConditionalCreateResult, ConditionalDeleteResult,
    ConditionalStorage, ConditionalUpdateResult, HistoryParams, IncludeProvider,
    InstanceHistoryProvider, PatchFormat, PurgableStorage, ResourceStorage, RevincludeProvider,
    SearchProvider, SettingsStore, SystemHistoryProvider, TypeHistoryProvider, VersionedStorage,
};
use helios_persistence::error::{
    BackendError, ConcurrencyError, ResourceError, SearchError, StorageError,
    TooLargeForCacheCause, TransactionError,
};
use helios_persistence::search::SearchParameterStatus;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_persistence::types::{
    CompositeSearchComponent, IncludeDirective, IncludeType, SearchModifier, SearchParamType,
    SearchParameter, SearchPrefix, SearchQuery, SearchValue, SortDirective, TotalMode,
};
use mongodb::Client;
use mongodb::bson::{Bson, Document, doc};
use serde_json::json;

/// The T2 cluster harness (two independently constructed backends over one
/// shared store); path-included rather than placed in a `mod common`, which no
/// test target declares.
#[path = "common/cluster_harness.rs"]
mod cluster_harness;

const MONGODB_MAX_DATABASE_NAME_LEN: usize = 63;
const MONGODB_TEST_DB_PREFIX: &str = "hfs_phase2_mongo_";

/// Connection-pool caps for the integration suite.
///
/// mongod is thread-per-connection, so its resident memory scales with the
/// number of open connections. The whole suite shares one standalone container,
/// and ~40 integration tests run in parallel, each holding a backend pool plus
/// occasional raw admin/assertion clients. Left at their defaults (backend
/// pool = 10, driver default raw-client pool = 100) the peak connection count
/// balloons and — on the shared, memory-pressured CI docker host — the host
/// OOM-kills mongod mid-run (seen as "unexpected end of file" then "connection
/// refused" on the last wave of tests). Capping both pools keeps the suite's
/// footprint small; the datasets are tiny so a handful of connections suffice.
const TEST_BACKEND_MAX_POOL: u32 = 4;
const TEST_RAW_CLIENT_MAX_POOL: u32 = 2;

/// The settling-read bound (`settle_read_max_time_ms`) of the `failCommand`
/// backends built by [`create_backend_with_app_name`] (#2419). The tests that
/// expect an applied commit whose outcome stayed unknown to be confirmed by the
/// read need the majority to reach that commit within it, and the shared CI
/// Docker host has taken longer than the production 1 s. A never-applied
/// commit's read returns long before it (`write_abort_retry`'s
/// `NEVER_APPLIED_MAX_ELAPSED`).
const TEST_SETTLE_READ_MAX_TIME_MS: u64 = 30_000;

/// Builds a raw `mongodb::Client` with a small pool for test-only assertions and
/// fixture writes, instead of the driver's default `max_pool_size` of 100.
async fn raw_test_client(uri: &str) -> mongodb::error::Result<Client> {
    let mut options = mongodb::options::ClientOptions::parse(uri).await?;
    options.max_pool_size = Some(TEST_RAW_CLIENT_MAX_POOL);
    Client::with_options(options)
}

/// A unique database name for one test.
///
/// The database is dropped once the calling thread (the test) has ended (#2311,
/// see [`db_cleanup`]), so call this from the test body, not from a spawned
/// thread or task.
fn build_test_database_name(test_name: &str) -> String {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let reserved_len = MONGODB_TEST_DB_PREFIX.len() + 1 + suffix.len();
    let max_test_name_len = MONGODB_MAX_DATABASE_NAME_LEN.saturating_sub(reserved_len);
    let truncated_test_name: String = test_name.chars().take(max_test_name_len).collect();

    let name = format!("{MONGODB_TEST_DB_PREFIX}{truncated_test_name}_{suffix}");
    db_cleanup::register(&name);
    name
}

fn extract_resource_id_from_location(location: &str) -> String {
    let resource_path = location.split("/_history").next().unwrap_or(location);
    resource_path
        .rsplit('/')
        .next()
        .unwrap_or(resource_path)
        .to_string()
}

#[test]
fn test_mongodb_config_defaults() {
    let config = MongoBackendConfig::default();
    assert_eq!(config.connection_string, "mongodb://localhost:27017");
    assert_eq!(config.database_name, "helios");
    assert_eq!(config.max_connections, None);
    assert_eq!(config.connect_timeout_ms, None);
    // Unchanged from when this was a hardcoded constant — making it configurable
    // must not change the default behaviour of an existing deployment.
    assert_eq!(config.server_selection_timeout_ms, None);
    assert!(!config.search_offloaded);
    assert_eq!(config.fhir_version, FhirVersion::default());
    // #1403: the `$reindex` walk's clock-skew and commit-lag allowance.
    assert_eq!(config.reindex_catch_up_margin_ms, 120_000);
    // #1776: at most this many transaction Bundles run at once.
    assert_eq!(config.max_concurrent_transaction_bundles, 4);
    // #1806: one standard Bundle is this many entries; the gate's room is
    // counted in entries.
    assert_eq!(config.transaction_bundle_weight_entries, 1000);
    // #1806: no separate deadline unless the embedder sets one.
    assert_eq!(config.bundle_transaction_deadline, None);
    // #1975: the deferred-index threshold follows the gate's entry room unless
    // the embedder sets it.
    assert_eq!(config.transaction_bundle_deferred_index_entries, None);
}

#[test]
fn test_mongodb_config_serialization() {
    let config = MongoBackendConfig {
        connection_string: "mongodb://mongo.test:27018".to_string(),
        database_name: "phase2".to_string(),
        max_connections: Some(24),
        connect_timeout_ms: Some(7000),
        server_selection_timeout_ms: Some(9000),
        ..Default::default()
    };

    let serialized = serde_json::to_string(&config).unwrap();
    let decoded: MongoBackendConfig = serde_json::from_str(&serialized).unwrap();

    assert_eq!(decoded.connection_string, "mongodb://mongo.test:27018");
    assert_eq!(decoded.database_name, "phase2");
    assert_eq!(decoded.max_connections, Some(24));
    assert_eq!(decoded.connect_timeout_ms, Some(7000));
    assert_eq!(decoded.server_selection_timeout_ms, Some(9000));
}

#[test]
fn test_mongodb_backend_kind_display() {
    assert_eq!(BackendKind::MongoDB.to_string(), "mongodb");
}

#[test]
fn test_mongodb_integration_database_name_within_limit() {
    let db_name = build_test_database_name("create_or_update");

    assert!(db_name.len() <= MONGODB_MAX_DATABASE_NAME_LEN);

    let (name_without_uuid, uuid_suffix) = db_name.rsplit_once('_').unwrap();
    assert!(name_without_uuid.starts_with(MONGODB_TEST_DB_PREFIX));
    assert_eq!(uuid_suffix.len(), 32);
}

#[test]
fn test_mongodb_phase4_capabilities() {
    let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();

    assert_eq!(backend.kind(), BackendKind::MongoDB);
    assert_eq!(backend.name(), "mongodb");

    assert!(backend.supports(BackendCapability::Crud));
    assert!(backend.supports(BackendCapability::Versioning));
    assert!(backend.supports(BackendCapability::InstanceHistory));
    assert!(backend.supports(BackendCapability::TypeHistory));
    assert!(backend.supports(BackendCapability::SystemHistory));
    assert!(backend.supports(BackendCapability::BasicSearch));
    assert!(backend.supports(BackendCapability::DateSearch));
    assert!(backend.supports(BackendCapability::ReferenceSearch));
    assert!(backend.supports(BackendCapability::Sorting));
    assert!(backend.supports(BackendCapability::OffsetPagination));
    assert!(backend.supports(BackendCapability::CursorPagination));
    assert!(backend.supports(BackendCapability::OptimisticLocking));
    assert!(backend.supports(BackendCapability::SharedSchema));

    assert!(backend.supports(BackendCapability::Transactions));
}

#[tokio::test]
async fn mongodb_integration_transaction_bundle_topology_behavior() {
    let Some(backend) = create_backend("bundle_topology_behavior").await else {
        eprintln!(
            "Skipping mongodb_integration_transaction_bundle_topology_behavior (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-bundle-topology");

    match backend
        .process_transaction(&tenant, vec![], FhirVersion::default())
        .await
    {
        Ok(bundle_result) => assert!(bundle_result.entries.is_empty()),
        Err(TransactionError::UnsupportedIsolationLevel { .. }) if transactions_required() => {
            panic!(
                "mongodb_integration_transaction_bundle_topology_behavior: the harness's own \
                 Mongo container is a replica set and must support transactions; \
                 UnsupportedIsolationLevel here means the harness itself is broken"
            );
        }
        Err(TransactionError::UnsupportedIsolationLevel { .. }) => {
            eprintln!(
                "Skipping mongodb_integration_transaction_bundle_topology_behavior (MongoDB topology does not support transactions)"
            );
        }
        Err(other) => panic!("Unexpected transaction result: {}", other),
    }
}

/// Whether the transaction-specific portion of a test must succeed rather
/// than skip: true whenever the suite is using its own harness-started Mongo
/// container, which is always initiated as a replica set (see
/// [`shared_mongo`]) and therefore always supports multi-document
/// transactions. Only an externally supplied `HFS_TEST_MONGODB_URL` (which
/// may point at a standalone server) still gets the old skip behaviour.
fn transactions_required() -> bool {
    test_mongo_url().is_none()
}

async fn process_transaction_or_skip(
    backend: &MongoBackend,
    tenant: &TenantContext,
    entries: Vec<BundleEntry>,
    test_name: &str,
) -> Option<BundleResult> {
    match backend
        .process_transaction(tenant, entries, FhirVersion::default())
        .await
    {
        Ok(result) => Some(result),
        Err(TransactionError::UnsupportedIsolationLevel { .. }) if transactions_required() => {
            panic!(
                "{test_name}: the harness's own Mongo container is a replica set and must \
                 support transactions; UnsupportedIsolationLevel here means the harness \
                 itself is broken"
            );
        }
        Err(TransactionError::UnsupportedIsolationLevel { .. }) => {
            eprintln!(
                "Skipping {} (MongoDB topology does not support transactions)",
                test_name
            );
            None
        }
        Err(e) => panic!("{} failed: {}", test_name, e),
    }
}

fn test_mongo_url() -> Option<String> {
    std::env::var("HFS_TEST_MONGODB_URL").ok()
}

/// Shared MongoDB endpoint for the integration suite.
///
/// Prefers an externally supplied server (`HFS_TEST_MONGODB_URL`, e.g. for local
/// runs against a specific instance) and otherwise starts a single ephemeral
/// **single-node replica set** Mongo testcontainer shared across the whole test
/// binary, so the suite runs in CI (where Docker is available) instead of
/// silently skipping. Each test still uses a unique database name, so they
/// don't collide on the shared server.
///
/// Multi-document transactions need the oplog, which only a replica set has.
/// The harness-started container is always initiated as a one-member replica
/// set (`rs0`) so the transaction tests really exercise those code paths (see
/// [`super::transactions_required`] / [`super::process_transaction_or_skip`]);
/// a skip on `TransactionError::UnsupportedIsolationLevel` is only possible
/// against an external, standalone `HFS_TEST_MONGODB_URL`. The replica set's
/// member address is fixed to `localhost:27017` (its own in-container
/// address), so the returned connection string carries
/// `directConnection=true` — otherwise the driver would try to discover the
/// replica set topology through that unreachable address instead of using the
/// mapped port directly. If neither a URL nor Docker is available the tests
/// skip.
mod shared_mongo {
    use std::time::{Duration, Instant};

    use testcontainers::ImageExt;
    use testcontainers::core::ExecCommand;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::mongo::Mongo;
    use tokio::sync::OnceCell;

    struct SharedMongo {
        connection_string: String,
        /// Kept alive for the duration of the test binary; the
        /// `container_cleanup` exit hook removes it at process exit.
        /// `None` when an external `HFS_TEST_MONGODB_URL` is used.
        _container: Option<testcontainers::ContainerAsync<Mongo>>,
    }

    static SHARED: OnceCell<Option<SharedMongo>> = OnceCell::const_new();

    /// Runs `rs.initiate` with an explicit member list so the single-node
    /// replica set advertises `localhost:27017` — its own in-container
    /// address — instead of letting it pick a random hostname the host could
    /// never resolve through the mapped port.
    ///
    /// We don't use `testcontainers_modules::mongo::Mongo::repl_set()` for
    /// this: its `Image::cmd()` (`--replSet rs`) is fully *replaced*, not
    /// merged, by the `with_cmd([...])` below — see
    /// `ImageExt::with_cmd` in testcontainers 0.27
    /// (`core/image/image_ext.rs`: `ContainerRequest { overridden_cmd: cmd,
    /// ..container_req }`) — so it wouldn't contribute anything once we
    /// supply our own full command. Its `exec_after_start` also just runs a
    /// bare `rs.initiate()`, which lets the node self-select the container's
    /// hostname as the sole member — unreachable from the host. Initiating
    /// explicitly here, then polling for a writable primary ourselves, gives
    /// full control over both.
    pub(super) async fn initiate_replica_set(container: &testcontainers::ContainerAsync<Mongo>) {
        let exec_result = container
            .exec(ExecCommand::new([
                "mongosh",
                "--quiet",
                "--eval",
                "rs.initiate({_id:\"rs0\",members:[{_id:0,host:\"localhost:27017\"}]})",
            ]))
            .await;
        match exec_result {
            // `stdout_to_vec` blocks until the eval finishes; the actual
            // success signal is the writable-primary poll below, since
            // rs.initiate() returns before the node has finished electing
            // itself primary.
            Ok(mut exec_result) => {
                let _ = exec_result.stdout_to_vec().await;
            }
            Err(err) => panic!(
                "shared_mongo: failed to exec `rs.initiate` on the Mongo testcontainer: {err}"
            ),
        }
    }

    /// Polls `db.hello().isWritablePrimary` until the single-node replica set
    /// has elected itself primary, so callers never race a connection attempt
    /// against a node still in `STARTUP2`/`SECONDARY`. Panics after 60s: at
    /// that point the harness's own container is broken, and letting every
    /// dependent test silently report "skip: no Docker" would hide that.
    pub(super) async fn wait_for_writable_primary(
        container: &testcontainers::ContainerAsync<Mongo>,
    ) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let exec_result = container
                .exec(ExecCommand::new([
                    "mongosh",
                    "--quiet",
                    "--eval",
                    "db.hello().isWritablePrimary",
                ]))
                .await;
            if let Ok(mut exec_result) = exec_result
                && let Ok(stdout) = exec_result.stdout_to_vec().await
                && String::from_utf8_lossy(&stdout).trim() == "true"
            {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "shared_mongo: replica set rs0 did not report a writable primary within \
                     60s of `rs.initiate` — the harness's Mongo container is broken"
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Why [`start_dedicated_replica_set`] returned no server. The two cases are
    /// separate because its callers do not treat them alike.
    pub(super) enum DedicatedMongodError {
        /// The container did not start, which is what a host without Docker gets.
        NotStarted(testcontainers::TestcontainersError),
        /// The container runs, but its host or mapped port could not be read.
        NoAddress(testcontainers::TestcontainersError),
    }

    /// Starts a mongo:9.0.8 single-member replica set (`rs0`) for one test or
    /// harness alone, and returns it with its URL. It has a writable primary when
    /// this returns. The container is removed when the first element is dropped.
    ///
    /// The command is `mongod --bind_ip_all --wiredTigerCacheSizeGB <wt_cache_gb>
    /// --replSet rs0` followed by `extra_flags`, in that order. Callers pass
    /// `--oplogSize` there too: without it mongod sizes the oplog from the free
    /// disk.
    ///
    /// What a failure means is the caller's choice: this neither skips nor reads
    /// `HFS_TEST_REQUIRE_MONGODB`. `initiate_replica_set` and
    /// `wait_for_writable_primary` still panic on a broken container.
    pub(super) async fn start_dedicated_replica_set(
        wt_cache_gb: &str,
        extra_flags: &[&str],
    ) -> Result<(testcontainers::ContainerAsync<Mongo>, String), DedicatedMongodError> {
        let command = [
            "mongod",
            "--bind_ip_all",
            "--wiredTigerCacheSizeGB",
            wt_cache_gb,
            "--replSet",
            "rs0",
            // As in `shared()`: keep mongod 9.0 from dropping profiler entries.
            "--setParameter",
            "internalQueryGlobalProfilingLockDeadlineMs=10000",
        ]
        .into_iter()
        .chain(extra_flags.iter().copied());
        let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
        let container = super::container_cleanup::with_cleanup_label(
            Mongo::default()
                .with_tag("9.0.8")
                .with_env_var("MONGO_TCMALLOC_PER_CPU_CACHE_SIZE_BYTES", "10485760")
                .with_label("github.run_id", &run_id)
                .with_cmd(command)
                .with_ulimit("nofile", 64000, Some(64000))
                .with_startup_timeout(Duration::from_secs(120)),
        )
        .start()
        .await
        .map_err(DedicatedMongodError::NotStarted)?;
        initiate_replica_set(&container).await;
        wait_for_writable_primary(&container).await;
        let (host, port) = match (
            container.get_host().await,
            container.get_host_port_ipv4(27017).await,
        ) {
            (Ok(host), Ok(port)) => (host, port),
            (Err(error), _) | (_, Err(error)) => {
                return Err(DedicatedMongodError::NoAddress(error));
            }
        };
        let url = format!("mongodb://{host}:{port}/?directConnection=true");
        Ok((container, url))
    }

    async fn shared() -> Option<&'static SharedMongo> {
        SHARED
            .get_or_init(|| async {
                // Prefer an explicitly provided mongo (fast local runs).
                if let Some(url) = super::test_mongo_url() {
                    return Some(SharedMongo {
                        connection_string: url,
                        _container: None,
                    });
                }
                // Otherwise start an ephemeral single-node replica-set Mongo
                // container; if Docker is unavailable, `start()` errors and
                // the suite skips (or fails when `HFS_TEST_REQUIRE_MONGODB` is set).
                let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
                // `SHARED` is a static and never dropped; the cleanup label
                // lets the exit hook remove the container.
                let container = super::container_cleanup::with_cleanup_label(
                    Mongo::default().with_tag("9.0.8")
                        .with_env_var("MONGO_TCMALLOC_PER_CPU_CACHE_SIZE_BYTES", "10485760")
                        .with_label("github.run_id", &run_id)
                        // Cap WiredTiger's cache. By default mongod sizes it to
                        // ~50% of *host* RAM (ignoring container limits), so on CI
                        // — where this container runs alongside ES/Postgres plus
                        // coverage-instrumented test binaries — it balloons and the
                        // host OOM-kills mongod mid-run (observed as connections
                        // refused / "unexpected end of file" on the last wave of
                        // tests). 0.25 GB is WiredTiger's floor and ample for the
                        // suite's tiny datasets. `--bind_ip_all` matches the stock
                        // image default and keeps the mapped port reachable once we
                        // supply our own command.
                        //
                        // `--replSet rs0` turns this into a (single-node) replica
                        // set: multi-document transactions need the oplog, which a
                        // standalone mongod does not have — every transaction test
                        // used to detect `UnsupportedIsolationLevel` and skip,
                        // vacuously "passing" without ever exercising the
                        // transaction Bundle code paths. `--oplogSize 128` (MB)
                        // keeps that oplog small on CI disks; mongod's own default
                        // sizing (a percentage of free disk) is unnecessary for
                        // this suite's tiny datasets.
                        .with_cmd([
                            "mongod",
                            "--bind_ip_all",
                            "--wiredTigerCacheSizeGB",
                            "0.25",
                            // `failCommand` (used by the bulk-submit retry tests)
                            // is only registered when test commands are enabled.
                            "--setParameter",
                            "enableTestCommands=1",
                            // mongod 9.0 gives each profiler write 1 ms to get its
                            // lock and silently drops the entry when it cannot;
                            // the plan tests then read an empty system.profile
                            // (#2636).
                            "--setParameter",
                            "internalQueryGlobalProfilingLockDeadlineMs=10000",
                            "--replSet",
                            "rs0",
                            "--oplogSize",
                            "128",
                            // #2326: a dropped test database's WiredTiger tables
                            // are freed at the first checkpoint (every 60 s) after
                            // the snapshot history window, which defaults to 300 s.
                            // 5 s frees them within about a minute of the drop.
                            // Nothing in the backend or the suite reads at an older
                            // cluster time (no `readConcern: snapshot` or
                            // `atClusterTime`), and an open transaction keeps its
                            // own snapshot whatever the window. A test that adds
                            // such a read needs a longer window.
                            "--setParameter",
                            "minSnapshotHistoryWindowInSeconds=5",
                        ])
                        // Every test creates its own uniquely-named database, and
                        // WiredTiger holds file handles open per collection/index
                        // across all of them. Each test's database is dropped after
                        // its test (#2311, `db_cleanup`), but its tables' file
                        // handles are released only at the first checkpoint after
                        // the snapshot history window above, so up to about a
                        // minute's worth of dropped test databases still hold
                        // handles alongside the running tests'. With 50+ test
                        // databases the stock container nofile limit is exhausted
                        // and index builds die with TooManyFilesOpen (error 264)
                        // late in the run. 64000 is mongod's own recommended
                        // minimum.
                        .with_ulimit("nofile", 64000, Some(64000))
                        .with_startup_timeout(std::time::Duration::from_secs(120)),
                )
                .start()
                .await;
                let container = match container {
                    Ok(container) => container,
                    Err(error) => {
                        super::skip_or_fail_unavailable(&format!(
                            "HFS_TEST_MONGODB_URL unset and the Mongo container did not start ({error})"
                        ));
                        return None;
                    }
                };

                initiate_replica_set(&container).await;
                wait_for_writable_primary(&container).await;

                let (host, port) = match (
                    container.get_host().await,
                    container.get_host_port_ipv4(27017).await,
                ) {
                    (Ok(host), Ok(port)) => (host, port),
                    (Err(error), _) | (_, Err(error)) => {
                        super::skip_or_fail_unavailable(&format!(
                            "the Mongo container has no reachable address ({error})"
                        ));
                        return None;
                    }
                };
                Some(SharedMongo {
                    // The replica set's sole member advertises
                    // `localhost:27017` (its address inside the container),
                    // which is unreachable from the host through the mapped
                    // port — `directConnection=true` stops the driver from
                    // trying to discover the topology through it and pins it
                    // to this one endpoint instead.
                    connection_string: format!("mongodb://{host}:{port}/?directConnection=true"),
                    _container: Some(container),
                })
            })
            .await
            .as_ref()
    }

    /// Connection string for the shared mongo, or `None` when no mongo is
    /// available (neither `HFS_TEST_MONGODB_URL` nor a startable container).
    pub(super) async fn connection_string() -> Option<String> {
        Some(shared().await?.connection_string.clone())
    }

    /// The shared mongo's connection string when a test has already resolved it,
    /// without starting anything: `None` before the first [`connection_string`]
    /// call and when no mongo is available. Synchronous, so the database sweeper
    /// (`db_cleanup`) can call it from its own thread.
    pub(super) fn started_connection_string() -> Option<String> {
        SHARED
            .get()?
            .as_ref()
            .map(|shared| shared.connection_string.clone())
    }
}

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

/// #2311: drops each test's database once its test has ended, so the shared
/// mongod holds only the databases of running tests.
#[path = "mongodb/db_cleanup.rs"]
mod db_cleanup;

/// The backend-agnostic tenant-id fidelity scenarios (issue #447), shared
/// verbatim with the SQLite and PostgreSQL suites.
///
/// `#[path]`-included rather than placed in `tests/common/`, which no test
/// target declares and cargo therefore never compiles (issue #306).
#[path = "multitenancy/tenant_id_fidelity_suite.rs"]
mod tenant_id_fidelity_suite;

#[path = "multitenancy/tenant_existence_suite.rs"]
mod tenant_existence_suite;

#[path = "common/sof_terminology_suite.rs"]
mod sof_terminology_suite;

/// Backend-agnostic `PUT/DELETE [type]?[criteria]` transaction scenarios
/// (#859), shared with the SQLite and PostgreSQL suites.
#[path = "transactions/conditional_url_suite.rs"]
mod conditional_url_suite;

/// Backend-agnostic bundle identity scenarios (#1894, #1934): forward
/// references, the overlap rule, no-op conditional deletes.
#[path = "transactions/bundle_identity_suite.rs"]
mod bundle_identity_suite;

/// The backend-agnostic day-precision date-boundary suite (issue #519) — the
/// #456 table that #463 pinned for SQLite only. Same `#[path]` arrangement.
#[path = "search/date_boundary_suite.rs"]
mod date_boundary_suite;

/// The backend-agnostic conditional-criteria suite (#1312). Same `#[path]`
/// arrangement.
#[path = "search/conditional_criteria_suite.rs"]
mod conditional_criteria_suite;

/// #1312: `family=Neal` / `identifier=ne123` name the right resource on every
/// conditional interaction. Needs the full registry: with only the embedded
/// parameters `family` and `identifier` are unknown and nothing ever matches.
#[tokio::test]
async fn mongodb_conditional_criteria_with_prefix_like_values() {
    let Some(backend) = create_backend_with_full_registry("cond_criteria_1312").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    conditional_criteria_suite::prefix_like_criteria_name_the_right_resource(
        &backend,
        "cond-criteria-1312",
        true,
    )
    .await;
}

/// #519: MongoDB's date handler was explicitly unverified. Needs the full
/// registry so `birthdate` extracts into the search index at write time.
#[tokio::test]
async fn mongodb_day_precision_date_boundaries() {
    let Some(backend) = create_backend_with_full_registry("date_boundary").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    date_boundary_suite::day_precision_boundaries(&backend, "date-boundary-519").await;
}

/// The backend-agnostic sub-day precision and date-validation suite (#1293,
/// #1295, #1296, #1297). Same `#[path]` arrangement.
#[path = "search/date_precision_suite.rs"]
mod date_precision_suite;

/// #1297: `eq` on a value with a time was `$eq` on its first instant, so a
/// second-precision search missed a stored `…:00.123`; and minute precision,
/// valid in FHIR search, was a 400. Needs the full registry so
/// `Procedure.date` extracts into the search index — the suite's positive
/// control fails loudly if it did not.
#[tokio::test]
async fn mongodb_sub_day_date_precision_and_validation() {
    let Some(backend) = create_backend_with_full_registry("date_precision").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    date_precision_suite::sub_day_precision_and_validation(&backend, "date-precision-1297").await;
}

/// The backend-agnostic suite for stored dateTimes with minutes but no
/// seconds (#1315). Same `#[path]` arrangement.
#[path = "search/date_minute_index_suite.rs"]
mod date_minute_index_suite;

/// #1315: a stored `…T09:20` is not RFC 3339, so `normalize_date_for_mongo`
/// returned `None`, the `search_index` document was skipped, and the resource
/// could not be found by that date parameter at all. Needs the full registry
/// so `Procedure.date` extracts — the suite's positive controls fail loudly if
/// it did not.
#[tokio::test]
async fn mongodb_minute_precision_stored_dates_are_indexed() {
    let Some(backend) = create_backend_with_full_registry("date_minute_index").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    date_minute_index_suite::minute_precision_stored_values_are_indexed(
        &backend,
        "date-minute-index-1315",
    )
    .await;
}

/// The backend-agnostic suite for Period and Timing range targets (#1391).
/// Same `#[path]` arrangement.
#[path = "search/date_period_suite.rs"]
mod date_period_suite;

/// #1391: a Period was indexed as two unrelated points, so `eq`/`ap`
/// over-matched, `sa`/`eb` could match on the wrong end and an open end was
/// an instant. It is one `[value_date, value_date_end)` range now. Needs the
/// full registry so `Encounter.date` and friends extract.
#[tokio::test]
async fn mongodb_date_period_targets_are_ranges() {
    let Some(backend) = create_backend_with_full_registry("date_period").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    date_period_suite::period_targets_are_ranges(&backend, "date-period-1391").await;
}

/// The backend-agnostic suite for `instant` targets (#2962). Same `#[path]`
/// arrangement.
#[path = "search/date_instant_suite.rs"]
mod date_instant_suite;

/// #2962: an `instant` written to the second was indexed as the whole second,
/// so `eq…:00.000Z` missed it and `gt…:00.500Z` found it. It is the point
/// `[t, t + 1 ms)` now; a `dateTime` keeps its range. Needs the full registry
/// so `DiagnosticReport.issued` extracts.
#[tokio::test]
async fn mongodb_date_instant_targets_are_points() {
    let Some(backend) = create_backend_with_full_registry("date_instant").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    date_instant_suite::instant_targets_are_points(&backend, "date-instant-2962").await;
}

/// A [`create_backend`] configured for `version`, with that version's search
/// parameters loaded.
async fn create_backend_for(test_name: &str, version: FhirVersion) -> Option<MongoBackend> {
    let connection_string = shared_mongo::connection_string().await?;
    build_backend(MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name(test_name),
        data_dir: Some(repo_data_dir()),
        fhir_version: version,
        ..Default::default()
    })
    .await
}

/// #2962: the backend's configured FHIR version decides which elements are
/// `instant`s; R6 makes `DiagnosticReport.issued` a `dateTime`.
#[cfg(feature = "R6")]
#[tokio::test]
async fn mongodb_date_instant_types_follow_an_r6_backend() {
    let Some(backend) = create_backend_for("date_instant_r6", FhirVersion::R6).await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    date_instant_suite::r6_backend_types_by_r6(&backend, "date-instant-r6").await;
}

/// The R4 control for the R6 case.
#[cfg(feature = "R4")]
#[tokio::test]
async fn mongodb_date_instant_types_follow_an_r4_backend() {
    let Some(backend) = create_backend_for("date_instant_r4", FhirVersion::R4).await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    date_instant_suite::r4_backend_types_by_r4(&backend, "date-instant-r4").await;
}

/// R5's `ImagingSelection.issued`, an `instant` that R4 does not have.
#[cfg(feature = "R5")]
#[tokio::test]
async fn mongodb_date_instant_types_follow_an_r5_backend() {
    let Some(backend) = create_backend_for("date_instant_r5", FhirVersion::R5).await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    date_instant_suite::r5_backend_types_by_r5(&backend, "date-instant-r5").await;
}

/// The backend-agnostic suite for quantity `Range` targets (#2602).
/// Same `#[path]` arrangement.
#[path = "search/quantity_range_suite.rs"]
mod quantity_range_suite;

/// #2602: a `Range` was not indexed for quantity parameters. It is one
/// closed `[value_quantity_value, value_quantity_high]` interval now. Needs
/// the full registry so `Condition.onset-age` and friends extract.
#[tokio::test]
async fn mongodb_quantity_range_targets_are_intervals() {
    let Some(backend) = create_backend_with_full_registry("quantity_range").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    quantity_range_suite::quantity_ranges_are_intervals(&backend, "quantity-range-2602").await;
}

/// The backend-agnostic suite for where `_sort` puts a missing value (#1606).
/// Same `#[path]` arrangement.
#[path = "search/sort_missing_suite.rs"]
mod sort_missing_suite;

/// #1606: MongoDB already sorted a missing value last in both directions; the
/// other backends now do too, and this pins it to the same shared data.
#[tokio::test]
async fn mongodb_missing_sort_values_sort_last() {
    let Some(backend) = create_backend_with_full_registry("sort_missing").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    sort_missing_suite::missing_sort_values_sort_last(&backend, "sort-missing-1606", true).await;
}

/// The backend-agnostic suite for paging through tied `last_updated` (#2603).
#[path = "search/tiebreak_order_suite.rs"]
mod tiebreak_order_suite;

/// #2603: resources sharing one `last_updated` page forward and back with no
/// gap or repeat, in the default, ascending and descending orders.
#[tokio::test]
async fn mongodb_tied_timestamps_page_without_gaps() {
    let Some(backend) = create_backend_with_full_registry("tiebreak_2603").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    let db = backend.get_database().await.unwrap();
    tiebreak_order_suite::tied_timestamps_page_without_gaps(
        &backend,
        "tiebreak-2603",
        async |tenant_id: &str, resource_type: &str| {
            use mongodb::bson::{DateTime as BsonDateTime, Document, doc};
            let at = BsonDateTime::from_millis(981_173_106_789);
            let result = db
                .collection::<Document>("resources")
                .update_many(
                    doc! { "tenant_id": tenant_id, "resource_type": resource_type },
                    doc! { "$set": { "last_updated": at } },
                )
                .await
                .unwrap();
            assert!(result.matched_count > 0, "no {resource_type} rows to pin");
        },
    )
    .await;
}

/// The backend-agnostic `_sort` suite for the `meta` parameters (#1711).
#[path = "search/sort_meta_suite.rs"]
mod sort_meta_suite;

/// #1711: an untyped meta-parameter sort read `value_string`, which those rows
/// do not have, so every resource was "missing" and id order won.
#[tokio::test]
async fn mongodb_meta_params_sort_by_value() {
    let Some(backend) = create_backend_with_full_registry("sort_meta").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    sort_meta_suite::meta_params_sort_by_value(&backend, "sort-meta-1711").await;
}

/// The backend-agnostic `_contained` suite (#1336, #1362, #1363). Same
/// `#[path]` arrangement.
#[path = "search/contained_suite.rs"]
mod contained_suite;

/// #1362: `matching_contained` proved "every criterion matched" by the set of
/// parameter *names*, so a repeated parameter was a disjunction. Needs the
/// full registry so the contained Observations index at all — the suite's
/// positive controls fail loudly if they did not.
#[tokio::test]
async fn mongodb_contained_repeated_parameters_are_anded() {
    let Some(backend) = create_backend_with_full_registry("contained_repeated").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    contained_suite::repeated_parameters_are_anded(&backend, "contained-repeated-1362").await;
}

/// #1363: `_`-parameters, composites and modifiers are applied under
/// `_contained`, or refused by name — never dropped.
#[tokio::test]
async fn mongodb_contained_criteria_are_applied_or_rejected() {
    let Some(backend) = create_backend_with_full_registry("contained_criteria").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    contained_suite::criteria_are_applied_or_rejected(&backend, "contained-criteria-1363").await;
}

/// #1383: `_contained` alone is every contained resource of the type;
/// `_total`, `search_count` and paging agree; compartment membership is
/// applied; `_has`, `_list` and chains are refused by name.
#[tokio::test]
async fn mongodb_contained_unconstrained_and_out_of_band_constraints() {
    let Some(backend) = create_backend_with_full_registry("contained_gaps").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    contained_suite::unconstrained_and_out_of_band_constraints(&backend, "contained-gaps-1383")
        .await;
}

/// #1407: `_sort` under `_contained` is applied or refused by name, and a
/// contained resource with nothing indexed but its id is still found.
#[tokio::test]
async fn mongodb_contained_sort_and_id_only_contained() {
    let Some(backend) = create_backend_with_full_registry("contained_sort").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    contained_suite::sort_and_id_only_contained(&backend, "contained-sort-1407").await;
}

/// The backend-agnostic `ap` prefix suite for number and quantity
/// (#1390). Same `#[path]` arrangement.
#[path = "search/ap_prefix_suite.rs"]
mod ap_prefix_suite;

/// The backend-agnostic `ap` suite for quantity composites
/// (#1390). Same `#[path]` arrangement.
#[path = "search/ap_relations_suite.rs"]
mod ap_relations_suite;

/// #1407: composites under `_contained` are matched within one contained
/// resource — a code pairs with the quantity of the *same* component, never
/// across components or sibling contained resources. Strict: unlike the
/// `criteria_are_applied_or_rejected` composite cases, which accept a refusal
/// naming the parameter, these cases demand the answer. Mixed criteria must
/// also match on the same contained resource.
#[tokio::test]
async fn mongodb_contained_composites_pair_within_one_resource() {
    let Some(backend) = create_backend_with_full_registry("contained_comp").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    contained_suite::contained_composites_pair_within_one_resource(
        &backend,
        "contained-composites-1407",
    )
    .await;
}

#[tokio::test]
async fn mongodb_contained_repeated_type_composite_and_modifier() {
    let Some(backend) = create_backend_with_full_registry("contained_comp_guard").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    contained_suite::repeated_type_composite_and_modifier(
        &backend,
        "contained-composite-guard-1407",
    )
    .await;
}

#[tokio::test]
async fn mongodb_repeated_type_composite_legacy_rows_require_reindex() {
    use helios_persistence::search::{ReindexOperation, ReindexRequest, ReindexStatus};
    use helios_persistence::types::ContainedMode;

    let Some(backend) = create_backend_with_full_registry("repeated_slot_legacy").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    let tenant = create_tenant("repeated-slot-legacy");
    let observation = json!({
        "resourceType": "Observation", "id": "top", "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "A"}]},
        "valueCodeableConcept": {"coding": [{"system": "http://example.org/value", "code": "B"}]}
    });
    backend
        .seed_create(
            &tenant,
            "Observation",
            observation.clone(),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let mut inside = observation;
    inside["id"] = json!("inside");
    backend
        .seed_create(
            &tenant,
            "DiagnosticReport",
            json!({
                "resourceType": "DiagnosticReport", "id": "report", "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "report"}]},
                "contained": [inside]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let pair = |value: &str| SearchParameter {
        name: "code-value-concept".to_string(),
        param_type: SearchParamType::Composite,
        values: vec![SearchValue::eq(value)],
        components: vec![
            CompositeSearchComponent {
                param_type: SearchParamType::Token,
                param_name: "code".to_string(),
            },
            CompositeSearchComponent {
                param_type: SearchParamType::Token,
                param_name: "value-concept".to_string(),
            },
        ],
        ..Default::default()
    };
    let query = |value: &str, contained| {
        let mut query = SearchQuery::new("Observation");
        query.parameters.push(pair(value));
        query.contained = contained;
        query.count = Some(1);
        query
    };
    assert_eq!(
        backend
            .search_count(&tenant, &query("A$B", ContainedMode::Off))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        backend
            .search_count(&tenant, &query("B$A", ContainedMode::Off))
            .await
            .unwrap(),
        0
    );

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap();
    let db = client.database(&backend.config().database_name);
    let own = db.collection::<Document>("search_index");
    let held = db.collection::<Document>("search_index_contained");
    let own_key = doc! {"tenant_id": tenant.tenant_id().as_str(), "resource_type": "Observation", "resource_id": "top", "param_name": "code-value-concept"};
    let held_key = doc! {"tenant_id": tenant.tenant_id().as_str(), "resource_type": "DiagnosticReport", "contained_type": "Observation", "param_name": "code-value-concept"};
    assert_eq!(
        own.update_many(own_key.clone(), doc! {"$unset": {"composite_slot": ""}})
            .await
            .unwrap()
            .modified_count,
        2
    );
    for outcome in [
        backend
            .search(&tenant, &query("A$B", ContainedMode::Off))
            .await
            .map(|_| ()),
        backend
            .search_count(&tenant, &query("A$B", ContainedMode::Off))
            .await
            .map(|_| ()),
    ] {
        let error = outcome.expect_err("legacy primary index must fail closed");
        assert!(error.to_string().contains("$reindex"), "{error:?}");
    }

    let transaction_entry = |value: &str| BundleEntry {
        criteria: None,
        method: BundleMethod::Post,
        url: "Observation".to_string(),
        resource: Some(
            json!({"resourceType": "Observation", "status": "final", "code": {"coding": [{"code": "new"}]}}),
        ),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some(format!("code-value-concept={value}")),
        full_url: None,
    };
    let error = backend
        .process_transaction(
            &tenant,
            vec![transaction_entry("A$B")],
            FhirVersion::default(),
        )
        .await
        .expect_err("legacy transactional index must fail closed");
    assert!(error.to_string().contains("$reindex"), "{error:?}");

    assert_eq!(
        held.update_many(held_key.clone(), doc! {"$unset": {"composite_slot": ""}})
            .await
            .unwrap()
            .modified_count,
        2
    );
    for mode in [ContainedMode::On, ContainedMode::Both] {
        for outcome in [
            backend
                .search(&tenant, &query("A$B", mode))
                .await
                .map(|_| ()),
            backend
                .search_count(&tenant, &query("A$B", mode))
                .await
                .map(|_| ()),
        ] {
            let error = outcome.expect_err("legacy contained index must fail closed");
            assert!(
                error.to_string().contains("$reindex"),
                "{mode:?}: {error:?}"
            );
        }
    }
    // A tenant-wide rebuild covers both the top-level Observation and the
    // DiagnosticReport that owns the contained Observation.
    let registries = backend.tenant_registries().clone();
    let backend = Arc::new(backend);
    let reindex = ReindexOperation::new(backend.clone(), registries);
    let job = reindex
        .start(
            tenant.clone(),
            ReindexRequest {
                clear_existing: false,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let progress = tokio::time::timeout(tokio::time::Duration::from_secs(30), async {
        loop {
            let progress = reindex.get_progress(&job).await.unwrap();
            if !progress.status.is_running() {
                break progress;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("tenant reindex timed out");
    assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
    assert!(progress.errors.is_empty(), "{progress:?}");
    assert!(progress.processed_resources >= 2, "{progress:?}");

    assert_eq!(
        backend
            .search_count(&tenant, &query("A$B", ContainedMode::Off))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        backend
            .search_count(&tenant, &query("B$A", ContainedMode::Off))
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        backend
            .search_count(&tenant, &query("A$B", ContainedMode::On))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        backend
            .search_count(&tenant, &query("B$A", ContainedMode::On))
            .await
            .unwrap(),
        0
    );
    let matched = backend
        .process_transaction(
            &tenant,
            vec![transaction_entry("A$B")],
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert_eq!(matched.entries[0].status, 200);
    let swapped = backend
        .process_transaction(
            &tenant,
            vec![transaction_entry("B$A")],
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert_eq!(swapped.entries[0].status, 201);
}

// Strict `_contained=both` dedup (#1407): a container of the searched type
// that also matches top-level is listed and counted once. Fails while the
// overlap is deduped per top-level page and double-counted in `_total`.
#[tokio::test]
async fn mongodb_contained_both_dedups_container_also_matching_top_level() {
    let Some(backend) = create_backend_with_full_registry("contained_both").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    contained_suite::both_dedups_container_also_matching_top_level(&backend, "contained-both-1407")
        .await;
}

/// The backend-agnostic suite for exponent-form number and quantity search
/// values (#1337). Same `#[path]` arrangement.
#[path = "search/number_exponent_suite.rs"]
mod number_exponent_suite;

/// #1337: `1e2` is one significant figure, `[50, 150)`. Needs the full
/// registry so `ChargeItem.factor-override` and `Observation.value-quantity`
/// extract. MongoDB has no canonical-unit quantity match, hence `false`.
#[tokio::test]
async fn mongodb_exponent_values_use_significant_figures() {
    let Some(backend) = create_backend_with_full_registry("number_exponent").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    number_exponent_suite::exponent_values_use_significant_figures(
        &backend,
        "number-exponent-1337",
        false,
    )
    .await;
}

/// #1390: one number/quantity `ap` window, shared by every backend. Needs the
/// full registry so `factor-override` and `value-quantity` extract. No
/// canonical-unit quantity match, hence `false`.
#[tokio::test]
async fn mongodb_ap_prefix_suite() {
    let Some(backend) = create_backend_with_full_registry("ap_prefix").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    ap_prefix_suite::ap_prefix(&backend, "ap-prefix-1390", false).await;
}

/// #1390: `ap` in the quantity component of a composite. Needs the full
/// registry so the composites and their components extract.
#[tokio::test]
async fn mongodb_ap_composite() {
    let Some(backend) = create_backend_with_full_registry("ap_composite").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    ap_relations_suite::ap_composite(&backend, "ap-composite-1390").await;
}

/// The backend-agnostic number / quantity validation suite (#1319, #1340).
/// Same `#[path]` arrangement.
#[path = "search/numeric_validation_suite.rs"]
mod numeric_validation_suite;

/// #1340: `probability=abc` was a `QueryParseError` here, and `ltinf` matched
/// every indexed row. Needs the full registry so `probability` and
/// `value-quantity` extract into the search index — the suite's positive
/// controls fail loudly if they did not.
#[tokio::test]
async fn mongodb_invalid_numbers_are_rejected_on_every_path() {
    let Some(backend) = create_backend_with_full_registry("numeric_validation").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    numeric_validation_suite::invalid_numbers_are_rejected_on_every_path(
        &backend,
        "numeric-validation-1340",
    )
    .await;
}

/// #1340: the same values as conditional criteria.
#[tokio::test]
async fn mongodb_invalid_numbers_are_rejected_in_conditional_criteria() {
    let Some(backend) = create_backend_with_full_registry("numeric_validation_cond").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    numeric_validation_suite::invalid_numbers_are_rejected_in_conditional_criteria(
        &backend,
        "numeric-validation-cond-1340",
    )
    .await;
}

/// The backend-agnostic `system|code` on `code` elements suite (#1379). Same
/// `#[path]` arrangement.
#[path = "search/token_code_system_suite.rs"]
mod token_code_system_suite;

/// The backend-agnostic `[system]|` on a system-only Identifier or Coding
/// suite (#2965). Same `#[path]` arrangement.
#[path = "search/token_system_only_suite.rs"]
mod token_system_only_suite;

/// The backend-agnostic empty search value suite (#1380). Same `#[path]`
/// arrangement.
#[path = "search/empty_value_suite.rs"]
mod empty_value_suite;

/// The backend-agnostic empty compartment membership suite (#2509). Same
/// `#[path]` arrangement.
#[path = "search/empty_compartment_suite.rs"]
mod empty_compartment_suite;

/// The backend-agnostic `_total` suite (#2283). Same `#[path]` arrangement.
#[path = "search/total_mode_suite.rs"]
mod total_mode_suite;

/// #1379: `gender=<system>|female` never matched a `code` element. Needs the
/// full registry so `gender`, `status` and `code` extract into the search
/// index — the suite's positive controls fail loudly if they did not.
#[tokio::test]
async fn mongodb_system_qualified_tokens_match_code_elements() {
    let Some(backend) = create_backend_with_full_registry("token_code_system").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    token_code_system_suite::system_qualified_tokens_match_code_elements(
        &backend,
        "token-code-system-1379",
    )
    .await;
}

/// #1379: a row indexed before the marker existed has no system at all and
/// keeps its old behaviour until the resource is reindexed.
#[tokio::test]
async fn mongodb_unmarked_code_rows_keep_their_old_behaviour() {
    let Some(backend) = create_backend_with_full_registry("token_code_system_old").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    let tenant =
        token_code_system_suite::seed_for_unmarked_rows(&backend, "token-code-system-old-1379")
            .await;
    let raw_client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let search_index: Collection<Document> = raw_client
        .database(&backend.config().database_name)
        .collection("search_index");
    let stripped = search_index
        .update_many(
            doc! { "tenant_id": tenant.tenant_id().as_str(), "param_name": "gender" },
            doc! { "$unset": { "value_token_system": "" } },
        )
        .await
        .expect("failed to strip the marker");
    assert_eq!(stripped.modified_count, 1);
    token_code_system_suite::unmarked_rows_keep_their_old_behaviour(&backend, &tenant).await;
}

/// #1379: the same predicate as a chain terminal.
#[tokio::test]
async fn mongodb_system_qualified_tokens_in_chains() {
    let Some(backend) = create_backend_with_full_registry("token_code_system_chain").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    token_code_system_suite::system_qualified_tokens_in_chains(
        &backend,
        "token-code-system-chain-1379",
    )
    .await;
}

/// #2965: `system|` matches an Identifier with no value and a Coding with no
/// code. Needs the full registry: `identifier` is not embedded.
#[tokio::test]
async fn mongodb_system_only_tokens_match_system_pipe() {
    let Some(backend) = create_backend_with_full_registry("token_system_only").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    token_system_only_suite::system_only_tokens_match_system_pipe(
        &backend,
        "token-system-only-2965",
    )
    .await;
}

/// The backend-agnostic conditional `If-Match` suite (#1381). Same `#[path]`
/// arrangement.
#[path = "search/conditional_if_match_suite.rs"]
mod conditional_if_match_suite;

/// #1381: `If-Match` is evaluated against the resource the criteria resolve
/// to, on conditional update, delete and patch (#1406). Needs the full
/// registry: `identifier` is not embedded.
#[tokio::test]
async fn mongodb_conditional_writes_honour_if_match() {
    let Some(backend) = create_backend_with_full_registry("cond_if_match_1381").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    conditional_if_match_suite::if_match_is_evaluated_against_the_resolved_match(
        &backend,
        "cond-if-match-1381",
        true,
    )
    .await;
}

/// #1381: of several writers holding the same `If-Match`, one writes.
#[tokio::test]
async fn mongodb_conditional_writers_with_the_same_if_match_admit_one() {
    let Some(backend) = create_backend_with_full_registry("cond_if_match_race_1381").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    conditional_if_match_suite::concurrent_writers_with_the_same_if_match_admit_one(
        &backend,
        "cond-if-match-race-1381",
    )
    .await;
}

/// #1380: `family=Zzz,` is a prefix match on `""`, which is every family name;
/// an empty value or alternative is an error on every search path. Needs the
/// spec search parameters.
#[tokio::test]
async fn mongodb_empty_values_are_rejected_on_every_path() {
    let Some(backend) = create_backend_with_full_registry("empty_value").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    empty_value_suite::empty_values_are_rejected_on_every_path(&backend, "empty-value-1380").await;
}

/// #2509: a compartment membership with no params or no reference matches
/// nothing, on the plain, complement (`:not`/`:missing`), sorted, counted and
/// `_contained` paths, where it used to be read as "no compartment". Needs the
/// spec search parameters.
#[tokio::test]
async fn mongodb_empty_compartment_membership_matches_nothing() {
    let Some(backend) = create_backend_with_full_registry("empty_compartment").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    empty_compartment_suite::empty_membership_matches_nothing_on_every_path(
        &backend,
        "empty-compartment-2509",
    )
    .await;
}

/// #2394: `value_reference` is stored normalized and old rows are rewritten
/// by the search-index builder.
#[path = "mongodb/reference_normalize.rs"]
mod reference_normalize;

/// #2283: a total is reported only when `_total` asks for one.
#[tokio::test]
async fn mongodb_total_mode_reported_only_when_requested() {
    let Some(backend) = create_backend_with_full_registry("total_mode").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    total_mode_suite::total_is_reported_only_when_requested(&backend, "total-mode-2283").await;
}

/// The backend-agnostic modifier parity suite (#1408). Same `#[path]`
/// arrangement.
#[path = "search/modifier_parity_suite.rs"]
mod modifier_parity_suite;

/// The backend-agnostic `_revinclude` reference-form suite (#2296). Same
/// `#[path]` arrangement.
#[path = "search/revinclude_reference_forms_suite.rs"]
mod revinclude_reference_forms_suite;

/// #1408: `:of-type`, reference `:identifier` and reference `:[type]` were
/// refused as unsupported modifiers. Needs the full registry.
#[tokio::test]
async fn mongodb_modifier_parity() {
    let Some(backend) = create_backend_with_full_registry("modifier_parity").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    modifier_parity_suite::every_valid_modifier_agrees_across_backends(
        &backend,
        "modifier-parity-1408",
        &[
            // Plain `Type/id` stays an exact match on MongoDB (index plan), so
            // it does not reach absolute URLs, versioned or foreign-base, and
            // `:not` therefore does NOT exclude them. Deliberate (#2394);
            // `ob-foreign` is likewise not matched here, unlike the other three
            // backends, which ignore the base.
            modifier_parity_suite::Divergence {
                label: "Observation?subject=Patient/p1",
                expect: modifier_parity_suite::Expect::Ids(&["ob-pat", "ob-ver"]),
            },
            modifier_parity_suite::Divergence {
                label: "Observation?subject=Patient/p1,Patient/nobody",
                expect: modifier_parity_suite::Expect::Ids(&["ob-pat", "ob-ver"]),
            },
            modifier_parity_suite::Divergence {
                label: "Observation?subject:not=Patient/p1",
                expect: modifier_parity_suite::Expect::Ids(&[
                    "ob-abs",
                    "ob-abs-ver",
                    "ob-foreign",
                    "ob-grp",
                    "ob-logical",
                    "ob-nosubj",
                ]),
            },
            modifier_parity_suite::Divergence {
                label: "Observation?subject:not=Patient/p1,Group/p1",
                expect: modifier_parity_suite::Expect::Ids(&[
                    "ob-abs",
                    "ob-abs-ver",
                    "ob-foreign",
                    "ob-logical",
                    "ob-nosubj",
                ]),
            },
            // `:above` a `_history/1` URL also finds the `_history/2` form
            // (SQLite returns only the unversioned `ob-abs`): the version
            // segment is not compared. Inconsistent across backends.
            modifier_parity_suite::Divergence {
                label: "Observation?subject:above=http://example.org/fhir/Patient/p1/_history/1",
                expect: modifier_parity_suite::Expect::Ids(&["ob-abs", "ob-abs-ver"]),
            },
            // MongoDB keeps the plain `Type/id` filter an exact match so it
            // stays on the reference index; its `_revinclude` has its own
            // filter that does reach absolute URLs.
            modifier_parity_suite::Divergence {
                label: "Observation?subject:Patient=p1",
                expect: modifier_parity_suite::Expect::Ids(&["ob-pat", "ob-ver"]),
            },
            // MongoDB keeps the plain `Type/id` filter an exact match so it
            // stays on the reference index; its `_revinclude` has its own
            // filter that does reach absolute URLs.
            modifier_parity_suite::Divergence {
                label: "Observation?subject:Patient=Patient/p1",
                expect: modifier_parity_suite::Expect::Ids(&["ob-pat", "ob-ver"]),
            },
            // MongoDB keeps the plain `Type/id` filter an exact match so it
            // stays on the reference index; its `_revinclude` has its own
            // filter that does reach absolute URLs.
            modifier_parity_suite::Divergence {
                label: "Observation?subject:Patient=Patient/p1/_history/2",
                expect: modifier_parity_suite::Expect::Ids(&["ob-pat", "ob-ver"]),
            },
            // MongoDB keeps the plain `Type/id` filter an exact match so it
            // stays on the reference index; its `_revinclude` has its own
            // filter that does reach absolute URLs.
            modifier_parity_suite::Divergence {
                label: "Observation?subject:Patient=p1,nobody",
                expect: modifier_parity_suite::Expect::Ids(&["ob-pat", "ob-ver"]),
            },
            // MongoDB keeps the plain `Type/id` filter an exact match so it
            // stays on the reference index; its `_revinclude` has its own
            // filter that does reach absolute URLs.
            modifier_parity_suite::Divergence {
                label: "Observation?subject:Patient=p1&code=9999-9",
                expect: modifier_parity_suite::Expect::Ids(&["ob-ver"]),
            },
        ],
    )
    .await;
}

/// #2296: `_revinclude` includes relative, versioned and absolute references
/// alike. Needs the full registry.
#[tokio::test]
async fn mongodb_revinclude_matches_every_reference_form() {
    let Some(backend) = create_backend_with_full_registry("revinclude_forms").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    revinclude_reference_forms_suite::revinclude_matches_every_reference_form(
        &backend,
        "revinclude-forms-2296",
        &[],
    )
    .await;
}

/// The backend-agnostic conditional patch suite (#1406). Same `#[path]`
/// arrangement.
#[path = "search/conditional_patch_suite.rs"]
mod conditional_patch_suite;

/// #1406: MongoDB had no `conditional_patch`; it now serves the trait's
/// provided implementation. Needs the full registry: `identifier` is not
/// embedded.
#[tokio::test]
async fn mongodb_conditional_patch() {
    let Some(backend) = create_backend_with_full_registry("cond_patch_1406").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    conditional_patch_suite::conditional_patch_resolves_gates_applies_and_swaps(
        &backend,
        "cond-patch-1406",
    )
    .await;
}

/// The backend-agnostic race suite for version-aware writes (#1404, #1405).
/// Same `#[path]` arrangement.
#[path = "search/versioned_write_race_suite.rs"]
mod versioned_write_race_suite;

/// #1403: the id-order `$reindex` walk and its catch-up rounds.
#[path = "mongodb/reindex_id_walk.rs"]
mod reindex_id_walk;

/// #1499: MongoDB honours `HFS_REINDEX_BATCH_BYTES` (PR2a).
#[path = "mongodb/reindex_pipeline.rs"]
mod reindex_pipeline;

/// #1500: MongoDB's `ReindexSource::fetch_resources_by_ids` override.
#[path = "mongodb/reindex_fetch_by_ids.rs"]
mod reindex_fetch_by_ids;

/// #1739: `$reindex` id ranges and `clearOnly`.
#[path = "mongodb/reindex_id_range.rs"]
mod reindex_id_range;

/// #2008: metadata-only `$reindex` backfills `missing_params`.
#[path = "mongodb/reindex_metadata_only.rs"]
mod reindex_metadata_only;

/// #1586: a transaction bundle the server aborts with a
/// `TransientTransactionError` is re-run instead of failing with a 400.
#[path = "mongodb/transaction_retry.rs"]
mod transaction_retry;

/// A single-resource write whose transaction the server aborts for a reason
/// other than a lost race (a chunk migration's `StaleConfig`) is run again.
#[path = "mongodb/write_abort_retry.rs"]
mod write_abort_retry;

/// A create of a minted id in a transaction sends no existence check and no
/// search-index delete; duplicates and concurrent creates of one id still end
/// as `AlreadyExists`.
#[path = "mongodb/create_commands.rs"]
mod create_commands;

/// #2271: a transient driver failure of a single-document read is `Unavailable`
/// (503); any other keeps its driver error as `Internal`'s source.
#[path = "mongodb/read_errors.rs"]
mod read_errors;

/// #2146: `purge` is one transaction where the deployment has them, a repeated
/// `purge` finishes a half-done one, and `purge_all` removes a type in batches of
/// ids, one transaction per batch.
#[path = "mongodb/purge.rs"]
mod purge;

/// #1776: transaction Bundles beyond `max_concurrent_transaction_bundles` wait
/// their turn. #1806: the gate's room is counted in entries, so small Bundles
/// share a slot and large ones take more than one.
#[path = "mongodb/transaction_bundle_admission.rs"]
mod transaction_bundle_admission;

/// #2351: `HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES` refuses a
/// transaction Bundle over its payload limit before admission.
#[path = "mongodb/transaction_bundle_payload_limit.rs"]
mod transaction_bundle_payload_limit;

/// #1776: measurement harness for concurrent transaction Bundles under
/// WiredTiger cache pressure. Ignored by default. #1806: also takes the weight
/// (entries per standard Bundle) the gate's room is counted in.
#[path = "mongodb/transaction_bundle_load.rs"]
mod transaction_bundle_load;

/// #1975: transaction Bundles of N+ entries write their search rows after the
/// commit; ledger, repair, conditional rule, ceiling.
#[path = "mongodb/deferred_search_index.rs"]
mod deferred_search_index;

/// #2294: chain and `_has` hops read ids and indexed reference values, not
/// bodies; the hooks agree with the trait defaults.
#[path = "mongodb/chain_has_projection.rs"]
mod chain_has_projection;

/// #2294: the backend-agnostic wide chain / nested `_has` suite (#1930), the
/// same wiring as `sqlite_tests.rs`.
/// Only the chain / `_has` half is wired here; the 70,000-value `_id` half
/// stays SQLite and PostgreSQL only, so its helpers go unused.
#[allow(dead_code)]
#[path = "search/large_id_set_suite.rs"]
mod large_id_set_suite;

#[tokio::test]
async fn mongodb_wide_chain_and_nested_has() {
    let Some(backend) = create_backend("wide_chain").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    large_id_set_suite::wide_chain_and_nested_has(&backend, "wide-chain-mongodb").await;
}

/// #1977: a transaction Bundle sends its creates in chunks with no existence
/// read; command counts from the profiler, reused ids, read-after-create.
#[path = "mongodb/bundle_create_chunks.rs"]
mod bundle_create_chunks;

/// #1748: potentially broad searches wait for a permit, so a read can still get
/// a pooled connection while they run.
#[path = "mongodb/broad_search_admission.rs"]
mod broad_search_admission;

/// #1828: `count_by_tenant` alone carries a `maxTimeMS` budget; its expiry is a
/// `BackendError::Timeout` and the next call succeeds.
#[path = "mongodb/count_by_tenant_budget.rs"]
mod count_by_tenant_budget;

/// #1910: `count_by_tenant` is a covered scan of `idx_resources_live_tenant`,
/// created by schema init on new and existing stores.
#[path = "mongodb/count_by_tenant_index.rs"]
mod count_by_tenant_index;

/// #2352: a build refuses a database whose schema_version is newer than its
/// own, and never lowers the recorded version.
#[path = "mongodb/schema_version_guard.rs"]
mod schema_version_guard;

/// #1602: a transaction entry's `ifNoneExist` applies `_id` / `_lastUpdated`
/// even alongside an indexed parameter.
#[path = "mongodb/ifnoneexist_resource_params.rs"]
mod ifnoneexist_resource_params;

/// #1976: lone-transaction ceiling with and without the version-1
/// `resource_history` copy, per WiredTiger cache size. Ignored by default.
#[path = "mongodb/v1_history_ceiling.rs"]
mod v1_history_ceiling;

/// #2258: a single-resource write whose topology check (`hello`) fails is an
/// error, never a write without a transaction; on the replica set its resource
/// and history row commit together.
#[path = "mongodb/single_write_topology.rs"]
mod single_write_topology;

/// #2411: a driver-reported change of the server's type (unreachable, or a
/// standalone server after a restart) forgets a backend's kept transactional
/// `hello` answer, so the next write asks again.
#[path = "mongodb/topology_events.rs"]
mod topology_events;

/// #2268: the #1391 reindex reminder needs `search_index` rows that were there
/// at boot; rows a fresh database takes during its first build never trigger it.
#[path = "mongodb/search_index_upgrade_warning.rs"]
mod search_index_upgrade_warning;

/// #2353: explain plans of every resource_history reader with and without
/// idx_history_resource_updated, and its drop at boot.
#[path = "mongodb/history_index_plans.rs"]
mod history_index_plans;

/// #2375: instance history pages match the pre-#2375 algorithm and read about one page of documents.
#[path = "mongodb/instance_history_paging.rs"]
mod instance_history_paging;

/// #1405: of several writers holding the same version, one `update` writes and
/// every loser is a `ConcurrencyError` — the server's `WriteConflict` used to
/// reach them as `BackendError::Internal`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn mongodb_concurrent_updates_from_the_same_version_admit_one() {
    let Some(backend) = create_backend("update_race_1405").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    versioned_write_race_suite::concurrent_updates_from_the_same_version_admit_one(
        std::sync::Arc::new(backend),
        "update-race-1405",
        10,
    )
    .await;
}

/// #1404: an update and a versioned delete of the same version: one wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn mongodb_concurrent_update_and_versioned_delete_admit_one() {
    let Some(backend) = create_backend("delete_race_1404").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    versioned_write_race_suite::concurrent_update_and_versioned_delete_admit_one(
        std::sync::Arc::new(backend),
        "delete-race-1404",
        10,
    )
    .await;
}

/// #1405: an update racing an unconditional delete — the one write that is
/// retried after a `WriteConflict` — leaves a contiguous history and no
/// `Internal` error.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn mongodb_concurrent_update_and_plain_delete_stay_consistent() {
    let Some(backend) = create_backend("plain_delete_race_1405").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    versioned_write_race_suite::concurrent_update_and_plain_delete_stay_consistent(
        std::sync::Arc::new(backend),
        "plain-delete-race-1405",
        10,
    )
    .await;
}

/// #1404: `delete_versioned` compares and deletes in one step.
#[tokio::test]
async fn mongodb_versioned_delete_is_a_compare_and_swap() {
    let Some(backend) = create_backend("delete_cas_1404").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    versioned_write_race_suite::versioned_delete_is_a_compare_and_swap(&backend, "delete-cas-1404")
        .await;
}

/// #1062: a comma-separated value list on one `SearchParameter` is OR per
/// FHIR (https://build.fhir.org/search.html#combining) — for date same as
/// every other type. Drives the real `SearchProvider::search` /
/// `search_count` path so the assertion is on behavior, not just the filter
/// document shape (see `value_list_tests` in `search_impl.rs` for that
/// Docker-free half of the pin).
///
/// This is deliberately distinct from the *repeated*-parameter form
/// (`?birthdate=ge...&birthdate=le...`), which is two separate
/// `SearchParameter` entries and is intersected, not OR-ed — case (d) below
/// guards that it is untouched (MANUAL_TESTING_MATRIX row 4.3 relies on it).
#[tokio::test]
async fn mongodb_comma_separated_date_values_are_ored() {
    let Some(backend) = create_backend_with_full_registry("comma_or_date").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    let tenant = create_tenant("tenant-comma-or-date");

    const BIRTHDATES: [&str; 3] = ["1985-05-05", "1995-10-02", "2005-01-01"];
    for (i, birth) in BIRTHDATES.iter().enumerate() {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({"id": format!("cod-{i}"), "birthDate": birth}),
                FhirVersion::default(),
            )
            .await
            .expect("seed patient");
    }

    // One `birthdate` SearchParameter carrying all the values
    // (a comma list), as opposed to `repeated_birthdate_query` below which
    // builds one SearchParameter per value.
    fn comma_birthdate_query(values: &[&str]) -> SearchQuery {
        SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "birthdate".to_string(),
            param_type: SearchParamType::Date,
            values: values.iter().map(|v| SearchValue::parse(v)).collect(),
            ..Default::default()
        })
    }

    fn repeated_birthdate_query(values: &[&str]) -> SearchQuery {
        let mut query = SearchQuery::new("Patient");
        for v in values {
            query = query.with_parameter(SearchParameter {
                name: "birthdate".to_string(),
                param_type: SearchParamType::Date,
                values: vec![SearchValue::parse(v)],
                ..Default::default()
            });
        }
        query
    }

    // Eventually-consistent search backends need the seed to land in the
    // index first; poll on the broadest query until all 3 are visible (same
    // idiom as `date_boundary_suite::day_precision_boundaries`).
    let visibility_probe = comma_birthdate_query(&["ge1900-01-01"]);
    for attempt in 0..60 {
        let visible = backend
            .search(&tenant, &visibility_probe)
            .await
            .expect("visibility probe")
            .resources
            .items
            .len();
        if visible == BIRTHDATES.len() {
            break;
        }
        assert!(
            attempt < 59,
            "cohort never became searchable: {visible}/{} visible",
            BIRTHDATES.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    // (a) Precondition: extraction really produced 3 rows, so a failure
    // below is never blamed on extraction instead of the fix under test.
    let precondition = backend
        .search(&tenant, &comma_birthdate_query(&["ge1900-01-01"]))
        .await
        .expect("precondition search");
    assert_eq!(
        precondition.resources.items.len(),
        3,
        "precondition: birthdate=ge1900-01-01 must see all 3 patients"
    );

    // (b) Disjoint comma list -> the union, not the empty set. Before the
    // fix the $and over one search_index row can never be satisfied by a
    // disjoint pair, `matching_resource_ids` short-circuits to an empty
    // set, and the whole search returns 0.
    let disjoint = comma_birthdate_query(&["1985-05-05", "2005-01-01"]);
    let disjoint_result = backend
        .search(&tenant, &disjoint)
        .await
        .expect("disjoint comma search");
    assert_eq!(
        disjoint_result.resources.items.len(),
        2,
        "birthdate=1985-05-05,2005-01-01 must return the union (FHIR comma = OR)"
    );
    let disjoint_count = backend
        .search_count(&tenant, &disjoint)
        .await
        .expect("disjoint comma count");
    assert_eq!(
        disjoint_count, 2,
        "search_count must agree with search() on the same query"
    );

    // (c) Range-shaped comma list -> the deliberate widening. Before the
    // fix this behaved as a closed range (1: only the 1995-10-02 patient).
    // After, it is "any date >= 1995-01-01 OR any date <= 1995-12-31" (in
    // FHIR terms, ge OR le), which every patient in this cohort satisfies —
    // the widening this fix pins on purpose (see PR description / issue
    // #1062 for the migration to the repeated form).
    let range_shaped = comma_birthdate_query(&["ge1995-01-01", "le1995-12-31"]);
    let range_result = backend
        .search(&tenant, &range_shaped)
        .await
        .expect("range-shaped comma search");
    assert_eq!(
        range_result.resources.items.len(),
        3,
        "birthdate=ge1995-01-01,le1995-12-31 widens to OR across all 3 patients"
    );

    // (d) Guard: the repeated-parameter form is a different mechanism (two
    // `SearchParameter` entries, intersected in `matching_resource_ids`)
    // and must be unaffected — it stays a closed range.
    let repeated = repeated_birthdate_query(&["ge1995-01-01", "le1995-12-31"]);
    let repeated_result = backend
        .search(&tenant, &repeated)
        .await
        .expect("repeated-parameter search");
    assert_eq!(
        repeated_result.resources.items.len(),
        1,
        "repeated birthdate parameters (ge&le) must still AND to a closed range"
    );
}

/// #1062, Number: same defect class as the date case above. `ChargeItem`
/// is chosen deliberately over `RiskAssessment.probability`: the latter is
/// an uncast choice element (`RiskAssessment.prediction.probability`) that
/// the schema-less extractor does not resolve, so a failure there would be
/// ambiguous between "extraction didn't run" and "the fix is wrong".
/// `ChargeItem.factorOverride` is a plain decimal path.
#[tokio::test]
async fn mongodb_comma_separated_number_values_are_ored() {
    let Some(backend) = create_backend_with_full_registry("comma_or_number").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    let tenant = create_tenant("tenant-comma-or-number");

    const FACTORS: [f64; 3] = [0.25, 0.75, 1.5];
    for (i, factor) in FACTORS.iter().enumerate() {
        backend
            .seed_create(
                &tenant,
                "ChargeItem",
                json!({
                    "id": format!("con-{i}"),
                    "status": "billable",
                    "factorOverride": factor,
                }),
                FhirVersion::default(),
            )
            .await
            .expect("seed chargeitem");
    }

    fn factor_query(values: &[&str]) -> SearchQuery {
        SearchQuery::new("ChargeItem").with_parameter(SearchParameter {
            name: "factor-override".to_string(),
            param_type: SearchParamType::Number,
            values: values.iter().map(|v| SearchValue::parse(v)).collect(),
            ..Default::default()
        })
    }

    let visibility_probe = factor_query(&["ge0"]);
    for attempt in 0..60 {
        let visible = backend
            .search(&tenant, &visibility_probe)
            .await
            .expect("visibility probe")
            .resources
            .items
            .len();
        if visible == FACTORS.len() {
            break;
        }
        assert!(
            attempt < 59,
            "cohort never became searchable: {visible}/{} visible",
            FACTORS.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    // (a) Precondition: proves ChargeItem.factorOverride actually extracts
    // into a `value_number` row, isolating that risk from the fix itself.
    let precondition = backend
        .search(&tenant, &visibility_probe)
        .await
        .expect("precondition search");
    assert_eq!(
        precondition.resources.items.len(),
        3,
        "precondition: factor-override=ge0 must see all 3 ChargeItems \
         (a failure here means ChargeItem.factorOverride did not extract, \
         which is unrelated to #1062 — see comma_separated_number_values_are_ored \
         in search_impl.rs for the extraction-free pin of the same fix)"
    );

    // (b) Disjoint comma list -> the union, not the empty set.
    let disjoint = factor_query(&["0.25", "1.5"]);
    let disjoint_result = backend
        .search(&tenant, &disjoint)
        .await
        .expect("disjoint comma search");
    assert_eq!(
        disjoint_result.resources.items.len(),
        2,
        "factor-override=0.25,1.5 must return the union (FHIR comma = OR)"
    );
}

fn create_tenant(tenant_id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(tenant_id), TenantPermissions::full_access())
}

/// The repo's `data/` directory, holding the spec SearchParameter files.
///
/// Every backend helper below passes it as `data_dir`. Left unset, the backend
/// falls back to `./data`, which does not exist under `cargo test` (the working
/// directory is `crates/persistence/`), so the registry silently ends up with
/// only the five embedded parameters and anything else — `identifier`, `name`,
/// … — indexes nothing: searches and `ifNoneExist` criteria then match nothing
/// and tests pass or fail vacuously (#1324). [`build_backend`] asserts the spec
/// file really loaded. Loading it costs ~150 ms per backend in a debug build.
fn repo_data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("data")
}

/// The default backend for a test: shared mongo, unique database, full spec
/// registry (see [`repo_data_dir`]).
async fn create_backend(test_name: &str) -> Option<MongoBackend> {
    create_backend_with_search_offloaded(test_name, false).await
}

/// True when a schema-init error means "the mongo server is not reachable"
/// (as opposed to a genuine schema/logic bug). On the shared CI docker host the
/// standalone container is periodically killed mid-run — the host is memory
/// pressured by other concurrent jobs — after which every remaining backend
/// can't select a server. We treat that as "mongo unavailable → skip", the same
/// way the suite already skips when Docker isn't present, rather than reporting
/// it as a test failure. A real schema bug produces a different error (e.g. a
/// command failure) and still fails hard.
fn msg_is_mongo_unavailable(msg: &str) -> bool {
    msg.contains("Server selection timeout")
        || msg.contains("No available servers")
        || msg.contains("Connection refused")
        || msg.contains("Connection reset by peer")
        || msg.contains("unexpected end of file")
        || msg.contains("connection closed")
        || msg.contains("SystemOverloadedError") // driver: server too busy to respond
        || msg.contains("os error 111") // Linux: connection refused
        || msg.contains("os error 104") // Linux: connection reset by peer
        || msg.contains("os error 10061") // Windows: connection refused
        // #2303: `classify_mongodb_error` answers a dropped connection, a cleared
        // pool or a failed server selection with this text and logs the driver
        // error instead.
        || msg.contains("the database is temporarily unavailable")
}

fn is_mongo_unavailable(err: &BackendError) -> bool {
    msg_is_mongo_unavailable(&format!("{err:?}"))
}

/// `StorageError` variant of [`is_mongo_unavailable`], for errors surfaced by a
/// resource/settings operation (not just schema init) once the shared container
/// has died mid-test. The backend already retries *transient* blips internally
/// (see the settings-store `retry_transient`), so an unavailability error that
/// still reaches a test means the container is genuinely gone — a legitimate
/// skip, not a masked bug (a real logic bug surfaces as a wrong value/assertion).
fn storage_err_is_mongo_unavailable(err: &StorageError) -> bool {
    msg_is_mongo_unavailable(&format!("{err:?}"))
}

/// The seeding writes of #2435, shared with every binary that compiles a converted suite.
#[path = "common/seeding.rs"]
mod seeding;
use seeding::SeedingStorage;

/// #2435: [`SeedingStorage`] runs a setup write again after an eviction rollback, and nothing else.
#[path = "mongodb/seeding_retry.rs"]
mod seeding_retry;

/// Builds a `MongoBackend` and runs schema initialization.
///
/// Returns `None` when the shared mongo has become unreachable, so callers skip
/// (see [`is_mongo_unavailable`]); a genuine schema-init failure still panics.
///
/// A short bounded retry absorbs a transient dropped handshake ("unexpected end
/// of file") that can hit `createCollection`/`createIndexes` (not retryable
/// writes) under load, without masking real bugs — those fail every attempt.
///
/// Turns the background `tuple_code` coverage check off (#3438): a composite
/// search in any test or timing harness (the `composite_plan` harnesses, for
/// one) must not start a background scan, or mark the tenant behind the
/// test's back. The tests of the check opt in through
/// [`build_backend_with_config_auto_check`].
async fn build_backend(mut config: MongoBackendConfig) -> Option<MongoBackend> {
    config.composite_tuple_auto_check = false;
    build_backend_with_config_auto_check(config).await
}

/// [`build_backend`], keeping `config.composite_tuple_auto_check` as given.
async fn build_backend_with_config_auto_check(
    mut config: MongoBackendConfig,
) -> Option<MongoBackend> {
    const MAX_ATTEMPTS: u32 = 3;
    config.max_connections = Some(config.effective_max_pool_size().min(TEST_BACKEND_MAX_POOL));
    // Generation-2 indexes are built after boot by default; tests assert
    // winning plans right after boot, so they wait for the build.
    config.index_build = IndexBuildMode::Inline;
    let mut attempt = 1;
    loop {
        let backend = MongoBackend::new(config.clone())
            .expect("failed to create MongoBackend for mongodb integration tests");
        match backend.initialize().await {
            Ok(()) => {
                // Positive control for the registry itself: a `data_dir` that
                // does not resolve only logs a warning and leaves the five
                // embedded parameters, which is exactly the vacuous-test trap
                // of #1324 — fail loudly instead.
                if let Some(data_dir) = &config.data_dir {
                    let registry = backend.search_param_registry(&create_tenant("registry-probe"));
                    assert!(
                        registry.read().get_param("Patient", "identifier").is_some(),
                        "spec SearchParameters did not load from {} — `Patient.identifier` \
                         is not registered, so search-dependent assertions would be vacuous",
                        data_dir.display()
                    );
                }
                return Some(backend);
            }
            Err(err) if attempt < MAX_ATTEMPTS && is_mongo_unavailable(&err) => {
                eprintln!(
                    "MongoDB schema init attempt {attempt}/{MAX_ATTEMPTS} failed \
                     ({err}); retrying"
                );
                tokio::time::sleep(std::time::Duration::from_millis(200 * u64::from(attempt)))
                    .await;
                attempt += 1;
            }
            Err(err) if is_mongo_unavailable(&err) => {
                skip_or_fail_unavailable(&format!(
                    "shared mongo unreachable after {MAX_ATTEMPTS} attempts ({err})"
                ));
                return None;
            }
            Err(err) => {
                panic!("failed to initialize MongoDB schema for integration tests: {err:?}")
            }
        }
    }
}

async fn create_backend_with_search_offloaded(
    test_name: &str,
    search_offloaded: bool,
) -> Option<MongoBackend> {
    let connection_string = shared_mongo::connection_string().await?;

    let config = MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name(test_name),
        search_offloaded,
        data_dir: Some(repo_data_dir()),
        // #3438: a composite search must not mark the tenant behind the
        // test's back; `composite_tuple` builds its own backends with it on.
        composite_tuple_auto_check: false,
        ..Default::default()
    };

    build_backend(config).await
}

/// Appends `param` (`key=value`) to `url`'s query string, using `?` if it has
/// none yet or `&` if it already does.
fn append_query_param(url: &str, param: &str) -> String {
    if url.contains('?') {
        format!("{url}&{param}")
    } else {
        format!("{url}?{param}")
    }
}

#[test]
fn test_append_query_param() {
    assert_eq!(
        append_query_param("mongodb://h:1/", "retryWrites=false"),
        "mongodb://h:1/?retryWrites=false"
    );
    assert_eq!(
        append_query_param("mongodb://h:1/?directConnection=true", "retryWrites=false"),
        "mongodb://h:1/?directConnection=true&retryWrites=false"
    );
}

/// A backend whose driver connections carry `app_name`, so a `failCommand`
/// failpoint configured with `data.appName` hits only this backend.
///
/// Used by the `failCommand` retry tests: the bulk-submit ones below and those
/// of the `write_abort_retry`, `transaction_retry`, `transaction_regressions`
/// and `transaction_bundle_payload_limit` modules. They assert on *this
/// module's own* bounded retry/attempt counting against a fail point's `times`
/// budget. Against a replica set the driver's own retryable-writes support (on
/// by default) transparently retries a dropped single-statement write once
/// before the error ever reaches this module's code, silently spending part of
/// the fail point's budget and changing (or erasing) the attempt counts these
/// tests assert on — so `retryWrites=false` is forced here to restore the
/// semantics they were written against: every dropped command must reach this
/// module's own retry loop.
///
/// The helper also sets the settling-read bound to
/// [`TEST_SETTLE_READ_MAX_TIME_MS`], so that the `write_abort_retry` tests of
/// an applied but unknown commit are settled on a slow host (#2419).
async fn create_backend_with_app_name(test_name: &str, app_name: &str) -> Option<MongoBackend> {
    let connection_string = shared_mongo::connection_string().await?;
    let connection_string = append_query_param(&connection_string, "retryWrites=false");
    let config = MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name(test_name),
        app_name: Some(app_name.to_string()),
        data_dir: Some(repo_data_dir()),
        settle_read_max_time_ms: TEST_SETTLE_READ_MAX_TIME_MS,
        ..Default::default()
    };
    build_backend(config).await
}

/// Counts documents in one of a test database's collections, through a plain
/// driver client (no failpoint `appName`, so never subject to one).
async fn count_docs(backend: &MongoBackend, collection: &str, filter: Document) -> u64 {
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for count_docs");
    client
        .database(&backend.config().database_name)
        .collection::<Document>(collection)
        .count_documents(filter)
        .await
        .unwrap()
}

/// Creates a backend whose registry is loaded from the repo's spec files, so
/// non-embedded search parameters (e.g. `value-quantity`) are active.
///
/// Since #1324 every helper does this, so this is [`create_backend`] under a
/// name that states the dependency at the call site.
async fn create_backend_with_full_registry(test_name: &str) -> Option<MongoBackend> {
    create_backend(test_name).await
}

/// A [`create_backend`] whose plan probes do not time out. The default probe
/// timeout is short enough that a loaded host times a probe out, and the
/// search then takes a different (still correct) plan than the one a
/// winning-plan assertion expects; a generous timeout keeps the plan fixed.
async fn create_backend_with_stable_probes(test_name: &str) -> Option<MongoBackend> {
    let connection_string = shared_mongo::connection_string().await?;
    build_backend(MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name(test_name),
        data_dir: Some(repo_data_dir()),
        probe_timeout_ms: 10_000,
        // #3438: the plan assertions expect pair validation until a `$reindex`.
        composite_tuple_auto_check: false,
        ..Default::default()
    })
    .await
}

async fn search_index_entry_count(
    backend: &MongoBackend,
    tenant: &TenantContext,
    resource_type: &str,
    resource_id: &str,
) -> u64 {
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for search_index assertions");
    let database = client.database(&backend.config().database_name);
    let search_index = database.collection::<Document>("search_index");

    search_index
        .count_documents(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
            "resource_id": resource_id,
        })
        .await
        .expect("failed to count search_index entries")
}

async fn mongodb_total_created_connections(connection_string: &str) -> Option<i64> {
    let client = raw_test_client(connection_string).await.ok()?;
    let status = client
        .database("admin")
        .run_command(doc! { "serverStatus": 1_i32 })
        .await
        .ok()?;
    let connections = status.get_document("connections").ok()?;

    connections
        .get_i64("totalCreated")
        .or_else(|_| connections.get_i32("totalCreated").map(i64::from))
        .ok()
}

#[tokio::test]
async fn mongodb_integration_readiness_check() {
    let Some(backend) = create_backend("readiness_check").await else {
        eprintln!(
            "Skipping mongodb_integration_readiness_check (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    // The `/_readiness` probe delegates to `Backend::health_check` via the
    // `ResourceStorage::readiness_check` override; a live mongo must report ready.
    let readiness = ResourceStorage::readiness_check(&backend).await;
    assert!(
        readiness.is_ok(),
        "readiness_check failed on a live mongodb: {:?}",
        readiness.err()
    );
}

/// The indexes queries hint by name, written out here rather than read from
/// the production list, so the test catches the list losing an entry.
/// `idx_resources_missing_params` is built after boot and required only once
/// built (#2001); `missing_index::mongodb_missing_index_follows_index_build_mode`
/// covers it.
const HINTED_INDEXES: [(&str, &str); 5] = [
    ("resources", "idx_resources_identity"),
    ("resources", "idx_resources_type_scan"),
    ("search_index", "idx_search_composite"),
    ("search_index", "idx_search_composite_slot_probe"),
    (
        "search_index_contained",
        "idx_search_contained_composite_slot_probe",
    ),
];

async fn drop_test_index(backend: &MongoBackend, collection: &str, index: &str) {
    raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name)
        .collection::<Document>(collection)
        .drop_index(index)
        .await
        .unwrap_or_else(|e| panic!("drop {collection}.{index}: {e}"));
}

async fn set_test_index_hidden(
    backend: &MongoBackend,
    collection: &str,
    index: &str,
    hidden: bool,
) {
    raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name)
        .run_command(doc! {
            "collMod": collection,
            "index": { "name": index, "hidden": hidden },
        })
        .await
        .unwrap_or_else(|e| panic!("set {collection}.{index} hidden={hidden}: {e}"));
}

/// The `Unavailable` message of a failed readiness check.
async fn readiness_failure(backend: &MongoBackend) -> String {
    match ResourceStorage::readiness_check(backend).await {
        Err(BackendError::Unavailable { message, .. }) => message,
        other => panic!("expected readiness to fail with Unavailable, got {other:?}"),
    }
}

/// Every index a query hints by name is a readiness prerequisite: dropping or
/// hiding one while the server runs fails readiness, naming the index, and
/// recreating (as startup does) or unhiding it restores readiness.
#[tokio::test]
async fn mongodb_integration_readiness_requires_every_hinted_index() {
    let Some(backend) = create_backend("readiness_hinted_indexes").await else {
        eprintln!(
            "Skipping mongodb_integration_readiness_requires_every_hinted_index (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    for (collection, index) in HINTED_INDEXES {
        ResourceStorage::readiness_check(&backend)
            .await
            .unwrap_or_else(|e| panic!("ready before dropping {collection}.{index}: {e:?}"));

        drop_test_index(&backend, collection, index).await;
        assert_eq!(
            readiness_failure(&backend).await,
            format!("Required query index is missing: {collection}.{index}")
        );

        backend.init_schema().await.expect("recreate the index");
        ResourceStorage::readiness_check(&backend)
            .await
            .unwrap_or_else(|e| panic!("ready again after recreating {collection}.{index}: {e:?}"));

        set_test_index_hidden(&backend, collection, index, true).await;
        assert_eq!(
            readiness_failure(&backend).await,
            format!("Required query index is hidden: {collection}.{index}")
        );

        set_test_index_hidden(&backend, collection, index, false).await;
        ResourceStorage::readiness_check(&backend)
            .await
            .unwrap_or_else(|e| panic!("ready again after unhiding {collection}.{index}: {e:?}"));
    }
}

/// A hinted search fails once its index is gone; readiness reports the same
/// condition instead of staying ready.
#[tokio::test]
async fn mongodb_integration_readiness_fails_when_a_hinted_search_would() {
    let Some(backend) = create_backend("readiness_hinted_search").await else {
        eprintln!(
            "Skipping mongodb_integration_readiness_fails_when_a_hinted_search_would (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("readiness-hinted-search");
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "ready-p", "birthDate": "1980-01-01"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let query = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("ready-p")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)));

    let found = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(found.resources.items.len(), 1);
    ResourceStorage::readiness_check(&backend)
        .await
        .expect("ready with every index present");

    drop_test_index(&backend, "search_index", "idx_search_composite").await;

    let error = backend
        .search(&tenant, &query)
        .await
        .expect_err("the hinted sort fails without its index")
        .to_string();
    assert!(
        error.contains("hint provided does not correspond to an existing index"),
        "the search failed for another reason: {error}"
    );
    assert_eq!(
        readiness_failure(&backend).await,
        "Required query index is missing: search_index.idx_search_composite"
    );
}

/// Value indexes built in the background are not hinted, so losing one does
/// not make the server unready.
#[tokio::test]
async fn mongodb_integration_readiness_ignores_background_value_indexes() {
    let Some(backend) = create_backend("readiness_value_index").await else {
        eprintln!(
            "Skipping mongodb_integration_readiness_ignores_background_value_indexes (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    drop_test_index(&backend, "search_index", "idx_search_date_v3").await;
    ResourceStorage::readiness_check(&backend)
        .await
        .expect("a missing background value index does not gate readiness");
}

#[tokio::test]
async fn mongodb_integration_create_read_update_delete() {
    let Some(backend) = create_backend("crud").await else {
        eprintln!(
            "Skipping mongodb_integration_create_read_update_delete (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-a");

    let created = backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "name": [{"family": "Phase2"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let read = backend
        .read(&tenant, "Patient", created.id())
        .await
        .unwrap();
    assert!(read.is_some());

    let updated = backend
        .update(
            &tenant,
            &created,
            json!({
                "resourceType": "Patient",
                "name": [{"family": "Updated"}]
            }),
        )
        .await
        .unwrap();

    assert_eq!(updated.version_id(), "2");
    assert_eq!(updated.content()["name"][0]["family"], "Updated");

    backend
        .delete(&tenant, "Patient", updated.id())
        .await
        .unwrap();

    let read_after_delete = backend.read(&tenant, "Patient", updated.id()).await;
    assert!(matches!(
        read_after_delete,
        Err(StorageError::Resource(ResourceError::Gone { .. }))
    ));
}

/// A `PUT` onto a deleted id restores the resource instead of failing.
///
/// FHIR permits a deleted resource to be brought back by a subsequent update
/// (http.html#delete). The restore continues the existing version chain — v1
/// create, v2 delete, v3 restore — rather than resetting to "1", and the
/// resource is readable again afterwards. Mirrors
/// `crud::delete_tests::test_delete_is_soft_delete`, which covers this path on
/// SQLite.
#[tokio::test]
async fn mongodb_integration_create_or_update_restores_deleted() {
    let Some(backend) = create_backend("restore_deleted").await else {
        eprintln!(
            "Skipping mongodb_integration_create_or_update_restores_deleted (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-restore");

    let created = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": "Original"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let id = created.id().to_string();
    assert_eq!(created.version_id(), "1");

    backend.seed_delete(&tenant, "Patient", &id).await.unwrap();

    let (restored, _created_new) = backend
        .create_or_update(
            &tenant,
            "Patient",
            &id,
            json!({"resourceType": "Patient", "name": [{"family": "Restored"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert_eq!(restored.content()["name"][0]["family"], "Restored");
    assert_eq!(
        restored.version_id(),
        "3",
        "restore should continue the version chain (v1 create, v2 delete, v3 restore)"
    );
    assert!(!restored.is_deleted());

    let read = backend
        .read(&tenant, "Patient", &id)
        .await
        .unwrap()
        .expect("restored resource must be readable");
    assert_eq!(read.version_id(), "3");
    assert_eq!(read.content()["name"][0]["family"], "Restored");
    assert!(backend.exists(&tenant, "Patient", &id).await.unwrap());

    // History keeps every version, including the deletion — which is only
    // returned when `include_deleted` is set (deleted versions are filtered out
    // by default on every backend).
    let history = backend
        .history_instance(
            &tenant,
            "Patient",
            &id,
            &HistoryParams::new().include_deleted(true),
        )
        .await
        .unwrap();
    assert_eq!(
        history.items.len(),
        3,
        "history should hold create, delete and restore"
    );
    assert_eq!(history.items[0].resource.version_id(), "3");
    assert!(!history.items[0].resource.is_deleted());
    assert!(
        history.items[1].resource.is_deleted(),
        "the middle version is the deletion"
    );
}

/// Restoring a deleted resource requires update permission.
#[tokio::test]
async fn mongodb_integration_restore_deleted_requires_permission() {
    let Some(backend) = create_backend("restore_deleted_permission").await else {
        eprintln!(
            "Skipping mongodb_integration_restore_deleted_requires_permission (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-restore-perm");

    let created = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let id = created.id().to_string();
    backend.seed_delete(&tenant, "Patient", &id).await.unwrap();

    let read_only = TenantContext::new(tenant.tenant_id().clone(), TenantPermissions::read_only());
    let result = backend
        .create_or_update(
            &read_only,
            "Patient",
            &id,
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await;
    assert!(
        matches!(result, Err(StorageError::Tenant(_))),
        "restore without update permission must be refused"
    );
}

/// `:exact` is case-sensitive; the default and `:contains` string matches are
/// not. MongoDB stores `value_string` as written and asks the server for a
/// case-insensitive regex for the insensitive variants.
#[tokio::test]
async fn mongodb_integration_string_exact_is_case_sensitive() {
    let Some(backend) = create_backend_with_full_registry("string_exact_case").await else {
        eprintln!(
            "Skipping mongodb_integration_string_exact_is_case_sensitive (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-exact");
    for family in ["Smith", "SMITH", "Smithson"] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "name": [{"family": family}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let exact = |value: &str| {
        SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "family".to_string(),
            param_type: SearchParamType::String,
            modifier: Some(SearchModifier::Exact),
            values: vec![SearchValue::eq(value)],
            chain: vec![],
            components: vec![],
        })
    };

    // Exactly the one resource spelled "Smith".
    let result = backend.search(&tenant, &exact("Smith")).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        1,
        ":exact=Smith must match only the 'Smith' spelling"
    );
    assert_eq!(
        result.resources.items[0].content()["name"][0]["family"],
        "Smith"
    );

    // A different casing must not match.
    let result = backend.search(&tenant, &exact("smith")).await.unwrap();
    assert!(
        result.resources.items.is_empty(),
        ":exact is case-sensitive, so 'smith' must not match 'Smith'"
    );

    // `:contains` is a case-insensitive substring match: "MITH" finds every
    // spelling regardless of case.
    let contains = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "family".to_string(),
        param_type: SearchParamType::String,
        modifier: Some(SearchModifier::Contains),
        values: vec![SearchValue::eq("MITH")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &contains).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        3,
        ":contains is case-insensitive"
    );

    // The default match stays case-insensitive (prefix), so it still finds all
    // three spellings.
    let insensitive = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "family".to_string(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq("smith")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &insensitive).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        3,
        "default string search is case-insensitive"
    );
}

/// #1083: a bare-id reference search (`subject=123`) must be index-bounded
/// (an `$in`/anchored-regex filter, every branch bounded — no unanchored
/// `$regex` scan) and the qualified form (`subject=Patient/123`) must keep
/// matching its own `_history` versions. Parity with SQLite's
/// `test_search_by_reference_does_not_match_extended_sibling_ids`
/// (`sqlite_tests.rs`), extended with a `Group/123` sibling target type, an
/// absolute-URL reference, and a `Practitioner/123` reference (Practitioner
/// is NOT a declared target of `Observation.subject` in R4) so the bare
/// form's declared-target widening, its anchored absolute-URL arm, and its
/// exclusion of undeclared target types are all exercised. Uses
/// `create_backend_with_full_registry` so `Observation.subject`'s real
/// declared target list (`Group`, `Device`, `Patient`, `Location`, per the
/// R4 spec bundle) is active.
#[tokio::test]
async fn mongodb_integration_reference_search_does_not_match_extended_sibling_ids() {
    let Some(backend) = create_backend_with_full_registry("reference_sibling_ids").await else {
        eprintln!(
            "Skipping mongodb_integration_reference_search_does_not_match_extended_sibling_ids (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-ref-siblings");

    // Every stored reference shares the "123" id fragment; only the first two
    // are the same resource (`Patient/123`, versioned).
    let refs = [
        ("obs-base", "Patient/123"),
        ("obs-versioned", "Patient/123/_history/2"),
        ("obs-dash", "Patient/123-4"),
        ("obs-dot", "Patient/123.5"),
        ("obs-digit", "Patient/1234"),
        ("obs-zero", "Patient/1230"),
        ("obs-short", "Patient/12"),
        ("obs-group", "Group/123"),
        ("obs-absolute", "http://example.org/fhir/Patient/123"),
        (
            "obs-absolute-versioned",
            "http://example.org/fhir/Patient/123/_history/3",
        ),
        ("obs-practitioner", "Practitioner/123"),
    ];
    for (id, reference) in refs {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "subject": {"reference": reference},
                    "code": {"coding": [{"code": "8867-4"}]}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let search = |value: &str| {
        SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq(value)],
            chain: vec![],
            components: vec![],
        })
    };

    // Bare id: matches every declared target type (Patient, Group) and the
    // absolute-URL reference and its `_history` version (via the anchored
    // `^https?://` arms), plus the qualified match's own `_history` version
    // — but none of the extended sibling ids (123-4, 123.5, 1234, 1230, 12),
    // and not `Practitioner/123` (Practitioner is not a declared target of
    // Observation.subject).
    let result = backend.search(&tenant, &search("123")).await.unwrap();
    let mut ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![
            "obs-absolute",
            "obs-absolute-versioned",
            "obs-base",
            "obs-group",
            "obs-versioned"
        ],
        "subject=123 must match every declared target type and the absolute-URL \
         reference (versioned and unversioned), plus _history versions, but not \
         extended sibling ids or undeclared target types (Practitioner)"
    );

    // Qualified `Patient/123`: exact type/id, plus its own `_history`
    // version — not `Group/123` and not either absolute-URL reference.
    let result = backend
        .search(&tenant, &search("Patient/123"))
        .await
        .unwrap();
    let mut ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec!["obs-base", "obs-versioned"],
        "subject=Patient/123 must match only Patient/123 and its _history versions"
    );

    // Qualified `Group/123`: the other target type, exactly.
    let result = backend.search(&tenant, &search("Group/123")).await.unwrap();
    let ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    assert_eq!(ids, vec!["obs-group"]);

    // The dash/dot siblings are themselves searchable, exactly, and don't
    // bleed into each other or into Patient/123.
    let result = backend
        .search(&tenant, &search("Patient/123-4"))
        .await
        .unwrap();
    let ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    assert_eq!(ids, vec!["obs-dash"]);

    let result = backend
        .search(&tenant, &search("Patient/123.5"))
        .await
        .unwrap();
    let ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    assert_eq!(ids, vec!["obs-dot"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongodb_integration_reuses_client_pool_under_concurrent_read_search() {
    let Some(connection_string) = shared_mongo::connection_string().await else {
        eprintln!(
            "Skipping mongodb_integration_reuses_client_pool_under_concurrent_read_search (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let config = MongoBackendConfig {
        connection_string: connection_string.clone(),
        database_name: build_test_database_name("client_pool_reuse"),
        max_connections: Some(8),
        data_dir: Some(repo_data_dir()),
        ..Default::default()
    };
    let Some(backend) = build_backend(config).await else {
        eprintln!(
            "Skipping mongodb_integration_reuses_client_pool_under_concurrent_read_search (shared mongo unreachable)"
        );
        return;
    };

    let tenant = create_tenant("tenant-client-pool");
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-client-pool",
                "identifier": [{
                    "system": "http://hospital.org/mrn",
                    "value": "MRN-CLIENT-POOL"
                }],
                "name": [{ "family": "Pool" }],
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let Some(before) = mongodb_total_created_connections(&connection_string).await else {
        eprintln!(
            "Skipping mongodb_integration_reuses_client_pool_under_concurrent_read_search (serverStatus unavailable)"
        );
        return;
    };

    let backend = Arc::new(backend);
    let mut tasks = Vec::new();
    for _ in 0..32 {
        let backend = backend.clone();
        let tenant = tenant.clone();
        tasks.push(tokio::spawn(async move {
            for _ in 0..20 {
                backend
                    .read(&tenant, "Patient", "patient-client-pool")
                    .await
                    .unwrap();

                let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
                    name: "identifier".to_string(),
                    param_type: SearchParamType::Token,
                    modifier: None,
                    values: vec![SearchValue::eq("http://hospital.org/mrn|MRN-CLIENT-POOL")],
                    chain: vec![],
                    components: vec![],
                });
                // Positive control: with `identifier` unregistered this
                // search matched nothing and never exercised the index.
                let found = backend.search(&tenant, &query).await.unwrap();
                assert_eq!(found.resources.items.len(), 1);
            }
        }));
    }

    for task in tasks {
        task.await.unwrap();
    }

    let Some(after) = mongodb_total_created_connections(&connection_string).await else {
        eprintln!(
            "Skipping mongodb_integration_reuses_client_pool_under_concurrent_read_search (serverStatus unavailable)"
        );
        return;
    };

    let created_during_test = after - before;
    // `totalCreated` is a server-global counter on the SHARED mongo, so
    // concurrently running neighbor tests (each with its own client pool)
    // inflate it — observed spilling past 50 on wide runners. The regression
    // this guards against (a fresh client per operation) creates at least one
    // connection per iteration: 8 tasks × 20 ops ≥ 160. A 120 ceiling keeps
    // that detectable while tolerating neighbor noise.
    assert!(
        created_during_test <= 120,
        "MongoDB backend should reuse one client pool; created {} connections during concurrent read/search",
        created_during_test
    );
}

#[tokio::test]
async fn mongodb_integration_transaction_bundle_create_and_resolve_references() {
    let Some(backend) = create_backend("bundle_create_resolve_references").await else {
        eprintln!(
            "Skipping mongodb_integration_transaction_bundle_create_and_resolve_references (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-bundle-resolve");

    let entries = vec![
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({
                "resourceType": "Patient",
                "name": [{"family": "BundleRefPatient"}]
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: Some("urn:uuid:new-patient".to_string()),
            criteria: None,
        },
        BundleEntry {
            method: BundleMethod::Post,
            url: "Observation".to_string(),
            resource: Some(json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
                "subject": {"reference": "urn:uuid:new-patient"}
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: Some("urn:uuid:new-observation".to_string()),
            criteria: None,
        },
    ];

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        entries,
        "mongodb_integration_transaction_bundle_create_and_resolve_references",
    )
    .await
    else {
        return;
    };

    assert_eq!(result.entries.len(), 2);
    assert_eq!(result.entries[0].status, 201);
    assert_eq!(result.entries[1].status, 201);

    let patient_location = result.entries[0]
        .location
        .as_deref()
        .expect("patient location should be present");
    let expected_patient_reference = patient_location
        .split("/_history")
        .next()
        .unwrap_or(patient_location)
        .to_string();

    let observation_location = result.entries[1]
        .location
        .as_deref()
        .expect("observation location should be present");
    let observation_id = extract_resource_id_from_location(observation_location);

    let observation = backend
        .read(&tenant, "Observation", &observation_id)
        .await
        .unwrap()
        .unwrap();

    let resolved_reference = observation.content()["subject"]["reference"]
        .as_str()
        .expect("resolved subject reference should be present");

    assert_eq!(resolved_reference, expected_patient_reference);
}

#[tokio::test]
async fn mongodb_integration_transaction_bundle_mixed_operations_and_idempotent_delete() {
    let Some(backend) = create_backend("bundle_mixed_operations").await else {
        eprintln!(
            "Skipping mongodb_integration_transaction_bundle_mixed_operations_and_idempotent_delete (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-bundle-mixed");

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "update-me",
                "name": [{"family": "BeforeUpdate"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "delete-me",
                "name": [{"family": "BeforeDelete"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let entries = vec![
        BundleEntry {
            method: BundleMethod::Delete,
            url: "Patient/delete-me".to_string(),
            resource: None,
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: None,
            criteria: None,
        },
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({
                "resourceType": "Patient",
                "id": "new-from-transaction",
                "name": [{"family": "CreatedInTransaction"}]
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: Some("urn:uuid:new-created".to_string()),
            criteria: None,
        },
        BundleEntry {
            method: BundleMethod::Put,
            url: "Patient/update-me".to_string(),
            resource: Some(json!({
                "resourceType": "Patient",
                "id": "update-me",
                "name": [{"family": "AfterUpdate"}]
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: None,
            criteria: None,
        },
    ];

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        entries,
        "mongodb_integration_transaction_bundle_mixed_operations_and_idempotent_delete",
    )
    .await
    else {
        return;
    };

    assert_eq!(result.entries.len(), 3);
    assert_eq!(result.entries[0].status, 204);
    assert_eq!(result.entries[0].effect, BundleEntryEffect::Deleted);
    assert_eq!(result.entries[1].status, 201);
    assert_eq!(result.entries[1].effect, BundleEntryEffect::Created);
    assert_eq!(result.entries[2].status, 200);
    assert_eq!(result.entries[2].effect, BundleEntryEffect::Updated);

    let updated = backend
        .read(&tenant, "Patient", "update-me")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.content()["name"][0]["family"], "AfterUpdate");

    let deleted = backend.read(&tenant, "Patient", "delete-me").await;
    assert!(matches!(
        deleted,
        Err(StorageError::Resource(ResourceError::Gone { .. }))
    ));

    let created = backend
        .read(&tenant, "Patient", "new-from-transaction")
        .await
        .unwrap();
    assert!(created.is_some());

    let idempotent_delete = vec![BundleEntry {
        method: BundleMethod::Delete,
        url: "Patient/non-existent-delete".to_string(),
        resource: None,
        if_match: None,
        if_none_match: None,
        if_none_exist: None,
        full_url: None,
        criteria: None,
    }];

    let Some(idempotent_result) = process_transaction_or_skip(
        &backend,
        &tenant,
        idempotent_delete,
        "mongodb_integration_transaction_bundle_mixed_operations_and_idempotent_delete/idempotent",
    )
    .await
    else {
        return;
    };

    assert_eq!(idempotent_result.entries.len(), 1);
    assert_eq!(idempotent_result.entries[0].status, 204);
    assert_eq!(
        idempotent_result.entries[0].effect,
        BundleEntryEffect::NotFound,
        "a delete of a missing resource is still 204 but removes nothing"
    );
}

#[tokio::test]
async fn mongodb_integration_transaction_if_none_exist_match_resolves_urn_references() {
    let Some(backend) = create_backend_with_full_registry("if_none_exist_urn").await else {
        eprintln!(
            "Skipping mongodb_integration_transaction_if_none_exist_match_resolves_urn_references (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-if-none-exist-urn");

    let existing = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://example.org/mrn", "value": "MRN-URN-1"}],
                "name": [{"family": "AlreadyThere"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let entries = vec![
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://example.org/mrn", "value": "MRN-URN-1"}],
                "name": [{"family": "Duplicate"}]
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: Some("identifier=http://example.org/mrn|MRN-URN-1".to_string()),
            full_url: Some("urn:uuid:patient".to_string()),
            criteria: None,
        },
        BundleEntry {
            method: BundleMethod::Post,
            url: "Observation".to_string(),
            resource: Some(json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"text": "test"},
                "subject": {"reference": "urn:uuid:patient"}
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: Some("urn:uuid:observation".to_string()),
            criteria: None,
        },
    ];

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        entries,
        "mongodb_integration_transaction_if_none_exist_match_resolves_urn_references",
    )
    .await
    else {
        return;
    };

    assert_eq!(
        result.entries[0].status, 200,
        "the match is answered, not duplicated"
    );
    assert_eq!(result.entries[0].effect, BundleEntryEffect::NoOp);
    assert_eq!(result.entries[1].status, 201);

    let observation = result.entries[1]
        .resource
        .as_ref()
        .expect("created observation is echoed");
    assert_eq!(
        observation["subject"]["reference"],
        json!(format!("Patient/{}", existing.id())),
        "a urn:uuid reference to a matched ifNoneExist entry must resolve to the match"
    );
}

#[tokio::test]
async fn mongodb_integration_transaction_bundle_conditional_headers() {
    let Some(backend) = create_backend_with_full_registry("bundle_conditional_headers").await
    else {
        eprintln!(
            "Skipping mongodb_integration_transaction_bundle_conditional_headers (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-bundle-conditional");

    let conditional_create = vec![BundleEntry {
        method: BundleMethod::Post,
        url: "Patient".to_string(),
        resource: Some(json!({
            "resourceType": "Patient",
            "identifier": [{"system": "http://example.org/mrn", "value": "MRN-TX-COND-1"}],
            "name": [{"family": "ConditionalCreate"}]
        })),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some("identifier=http://example.org/mrn|MRN-TX-COND-1".to_string()),
        full_url: Some("urn:uuid:conditional-create".to_string()),
        criteria: None,
    }];

    let Some(first_create) = process_transaction_or_skip(
        &backend,
        &tenant,
        conditional_create.clone(),
        "mongodb_integration_transaction_bundle_conditional_headers/create-first",
    )
    .await
    else {
        return;
    };
    assert_eq!(first_create.entries[0].status, 201);

    let Some(second_create) = process_transaction_or_skip(
        &backend,
        &tenant,
        conditional_create,
        "mongodb_integration_transaction_bundle_conditional_headers/create-second",
    )
    .await
    else {
        return;
    };
    assert_eq!(second_create.entries[0].status, 200);
    assert_eq!(second_create.entries[0].effect, BundleEntryEffect::NoOp);
    // A matched `ifNoneExist` names the match in `location`, exactly as a
    // fresh create names the row it wrote; that is what the transaction's
    // fullUrl → id map is built from (#511).
    assert_eq!(
        second_create.entries[0].location, first_create.entries[0].location,
        "the 200 entry must point at the resource the 201 entry created"
    );

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "if-match-target",
                "name": [{"family": "BeforeIfMatch"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let good_if_match = vec![BundleEntry {
        method: BundleMethod::Put,
        url: "Patient/if-match-target".to_string(),
        resource: Some(json!({
            "resourceType": "Patient",
            "id": "if-match-target",
            "name": [{"family": "AfterIfMatch"}]
        })),
        if_match: Some("W/\"1\"".to_string()),
        if_none_match: None,
        if_none_exist: None,
        full_url: None,
        criteria: None,
    }];

    let Some(good_if_match_result) = process_transaction_or_skip(
        &backend,
        &tenant,
        good_if_match,
        "mongodb_integration_transaction_bundle_conditional_headers/if-match-good",
    )
    .await
    else {
        return;
    };
    assert_eq!(good_if_match_result.entries[0].status, 200);

    let bad_if_match = vec![BundleEntry {
        method: BundleMethod::Put,
        url: "Patient/if-match-target".to_string(),
        resource: Some(json!({
            "resourceType": "Patient",
            "id": "if-match-target",
            "name": [{"family": "ShouldNotPersist"}]
        })),
        if_match: Some("W/\"999\"".to_string()),
        if_none_match: None,
        if_none_exist: None,
        full_url: None,
        criteria: None,
    }];

    match backend
        .process_transaction(&tenant, bad_if_match, FhirVersion::default())
        .await
    {
        Err(TransactionError::UnsupportedIsolationLevel { .. }) if transactions_required() => {
            panic!(
                "mongodb_integration_transaction_bundle_conditional_headers/if-match-bad: the \
                 harness's own Mongo container is a replica set and must support \
                 transactions; UnsupportedIsolationLevel here means the harness itself is \
                 broken"
            );
        }
        Err(TransactionError::UnsupportedIsolationLevel { .. }) => {
            eprintln!(
                "Skipping mongodb_integration_transaction_bundle_conditional_headers/if-match-bad (MongoDB topology does not support transactions)"
            );
            return;
        }
        Err(TransactionError::BundleError { .. }) => {}
        Err(other) => panic!("Unexpected transaction error: {}", other),
        Ok(_) => panic!("Expected if-match failure transaction to return BundleError"),
    }

    let read_after_bad_if_match = backend
        .read(&tenant, "Patient", "if-match-target")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read_after_bad_if_match.content()["name"][0]["family"],
        "AfterIfMatch"
    );
}

#[tokio::test]
async fn mongodb_integration_transaction_bundle_rolls_back_on_failure() {
    let Some(backend) = create_backend("bundle_rollback_failure").await else {
        eprintln!(
            "Skipping mongodb_integration_transaction_bundle_rolls_back_on_failure (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-bundle-rollback");

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "already-exists",
                "name": [{"family": "PreExisting"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let entries = vec![
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({
                "resourceType": "Patient",
                "id": "should-rollback",
                "name": [{"family": "ShouldRollback"}]
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: Some("urn:uuid:rollback-created".to_string()),
            criteria: None,
        },
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({
                "resourceType": "Patient",
                "id": "already-exists",
                "name": [{"family": "Duplicate"}]
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: Some("urn:uuid:rollback-fail".to_string()),
            criteria: None,
        },
    ];

    match backend
        .process_transaction(&tenant, entries, FhirVersion::default())
        .await
    {
        Err(TransactionError::UnsupportedIsolationLevel { .. }) if transactions_required() => {
            panic!(
                "mongodb_integration_transaction_bundle_rolls_back_on_failure: the harness's \
                 own Mongo container is a replica set and must support transactions; \
                 UnsupportedIsolationLevel here means the harness itself is broken"
            );
        }
        Err(TransactionError::UnsupportedIsolationLevel { .. }) => {
            eprintln!(
                "Skipping mongodb_integration_transaction_bundle_rolls_back_on_failure (MongoDB topology does not support transactions)"
            );
            return;
        }
        Err(TransactionError::BundleError { .. }) => {}
        Err(other) => panic!("Unexpected transaction error: {}", other),
        Ok(_) => panic!("Expected rollback scenario to fail transaction"),
    }

    let rolled_back = backend
        .read(&tenant, "Patient", "should-rollback")
        .await
        .unwrap();
    assert!(rolled_back.is_none());
}

#[tokio::test]
async fn mongodb_integration_tenant_isolation() {
    let Some(backend) = create_backend("tenant").await else {
        eprintln!(
            "Skipping mongodb_integration_tenant_isolation (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    let created = backend
        .seed_create(
            &tenant_a,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "shared-id",
                "name": [{"family": "TenantA"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let read_a = backend
        .read(&tenant_a, "Patient", created.id())
        .await
        .unwrap();
    assert!(read_a.is_some());

    let read_b = backend
        .read(&tenant_b, "Patient", created.id())
        .await
        .unwrap();
    assert!(read_b.is_none());

    let exists_a = backend
        .exists(&tenant_a, "Patient", created.id())
        .await
        .unwrap();
    let exists_b = backend
        .exists(&tenant_b, "Patient", created.id())
        .await
        .unwrap();
    assert!(exists_a);
    assert!(!exists_b);
}

#[tokio::test]
async fn mongodb_integration_count_and_batch() {
    let Some(backend) = create_backend("count_batch").await else {
        eprintln!(
            "Skipping mongodb_integration_count_and_batch (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-count");

    let mut ids = Vec::new();
    for idx in 0..3 {
        let created = backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": format!("obs-{}", idx),
                    "status": "final"
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        ids.push(created.id().to_string());
    }

    let count = backend.count(&tenant, Some("Observation")).await.unwrap();
    assert_eq!(count, 3);

    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let batch = backend
        .read_batch(&tenant, "Observation", &id_refs)
        .await
        .unwrap();
    assert_eq!(batch.len(), 3);
}

// ============================================================================
// Console Dashboard count_* tests
// ============================================================================

#[tokio::test]
async fn mongodb_integration_count_by_types() {
    let Some(backend) = create_backend("console_count_by_types").await else {
        eprintln!("Skipping mongodb_integration_count_by_types (set HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-console-count-by-types");

    // Seed a small deterministic dataset: 2 Patients, 1 Observation.
    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant, "Observation", json!({}), FhirVersion::default())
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
async fn mongodb_integration_count_all_types() {
    let Some(backend) = create_backend("console_count_all_types").await else {
        eprintln!("Skipping mongodb_integration_count_all_types (set HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-console-count-all-types");

    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant, "Observation", json!({}), FhirVersion::default())
        .await
        .unwrap();

    let counts = backend.count_all_types(&tenant).await.unwrap();
    let map: std::collections::HashMap<String, u64> = counts.into_iter().collect();
    assert_eq!(map.get("Patient"), Some(&2));
    assert_eq!(map.get("Observation"), Some(&1));
}

/// #1078: the write marker is empty for a fresh tenant, changes on every
/// create/update/delete, ignores other tenants, and counts recent rows.
#[tokio::test]
async fn mongodb_integration_latest_write_marker() {
    let Some(backend) = create_backend("console_latest_write_marker").await else {
        eprintln!("Skipping mongodb_integration_latest_write_marker (set HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-console-write-marker");
    let other = create_tenant("tenant-console-write-marker-other");
    let since = Some(chrono::Utc::now() - chrono::Duration::hours(1));

    let empty = backend
        .latest_write_marker(&tenant, since)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(empty.latest, None);
    assert_eq!(empty.recent_writes, Some(0));
    let unbounded = backend
        .latest_write_marker(&tenant, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unbounded.recent_writes, None);

    let created = backend
        .create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    let after_create = backend.latest_write_marker(&tenant, since).await.unwrap();
    assert_ne!(after_create, Some(empty));
    assert_eq!(after_create.unwrap().recent_writes, Some(1));

    backend
        .update(&tenant, &created, json!({"active": true}))
        .await
        .unwrap();
    let after_update = backend.latest_write_marker(&tenant, since).await.unwrap();
    assert_ne!(after_update, after_create);

    backend
        .delete(&tenant, "Patient", created.id())
        .await
        .unwrap();
    let after_delete = backend.latest_write_marker(&tenant, since).await.unwrap();
    assert_ne!(after_delete, after_update);
    assert_eq!(after_delete.unwrap().recent_writes, Some(3));

    backend
        .create(&other, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    assert_eq!(
        backend.latest_write_marker(&tenant, since).await.unwrap(),
        after_delete
    );
    let future = Some(chrono::Utc::now() + chrono::Duration::hours(1));
    let marker = backend
        .latest_write_marker(&tenant, future)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(marker.recent_writes, Some(0));
    assert!(marker.latest.is_some());
}

#[tokio::test]
async fn mongodb_integration_count_by_day() {
    let Some(backend) = create_backend("console_count_by_day").await else {
        eprintln!("Skipping mongodb_integration_count_by_day (set HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-console-count-by-day");

    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();

    // `since` = start of today (UTC midnight), built the same way the handler
    // does; `today` is derived from the same clock so this stays date-robust.
    let since = chrono::Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    let today = chrono::Utc::now().date_naive();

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

#[tokio::test]
async fn mongodb_integration_count_deltas_by_bucket() {
    let Some(backend) = create_backend("console_count_deltas").await else {
        eprintln!("Skipping mongodb_integration_count_deltas_by_bucket (set HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-console-count-deltas");

    let first = backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    // An update writes a v2 history row, which must contribute no delta — the
    // aggregation pipeline's `$switch` has to agree with the SQL backends' CASE.
    backend
        .seed_update(&tenant, &first, json!({"active": true}))
        .await
        .unwrap();

    let since = chrono::Utc::now() - chrono::Duration::minutes(5);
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

    backend
        .seed_delete(&tenant, "Patient", first.id())
        .await
        .unwrap();
    let rows = backend
        .count_deltas_by_bucket(&tenant, "Patient", since, 60)
        .await
        .unwrap();
    assert_eq!(rows.iter().map(|r| r.delta).sum::<i64>(), 1);
}

#[tokio::test]
async fn mongodb_integration_activity_histogram() {
    let Some(backend) = create_backend("console_activity_histogram").await else {
        eprintln!("Skipping mongodb_integration_activity_histogram (set HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-console-activity-histogram");

    // 3 writes for this tenant -> 3 resource_history rows.
    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant, "Observation", json!({}), FhirVersion::default())
        .await
        .unwrap();

    let since = chrono::Utc::now()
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
async fn mongodb_integration_count_by_tenant() {
    let Some(backend) = create_backend("console_count_by_tenant").await else {
        eprintln!("Skipping mongodb_integration_count_by_tenant (set HFS_TEST_MONGODB_URL)");
        return;
    };
    // Each test runs against a freshly-named database, so fixed tenant IDs are
    // isolated to this test's cross-tenant aggregate.
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    // tenant-a: 3 resources, tenant-b: 2 resources.
    backend
        .seed_create(&tenant_a, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant_a, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant_a, "Observation", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant_b, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_create(&tenant_b, "Observation", json!({}), FhirVersion::default())
        .await
        .unwrap();

    // Cross-tenant admin aggregate: takes NO TenantContext.
    let counts = backend.count_by_tenant().await.unwrap();
    let map: std::collections::HashMap<String, u64> = counts.into_iter().collect();
    assert_eq!(map.get("tenant-a"), Some(&3));
    assert_eq!(map.get("tenant-b"), Some(&2));

    // #1828: the budgeted aggregate keeps the live-resource semantics through
    // soft delete and restore, across tenants, and leaves registry-only and
    // data-only tenants to their own interfaces.
    let counts_now = || async {
        backend
            .count_by_tenant()
            .await
            .unwrap()
            .into_iter()
            .collect::<std::collections::HashMap<String, u64>>()
    };

    // tenant-c holds data but is never registered; tenant-registered-empty is
    // registered but holds nothing; tenant-d's only resource gets deleted.
    let tenant_c = create_tenant("tenant-c");
    let tenant_d = create_tenant("tenant-d");
    backend
        .seed_create(&tenant_c, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    let d1 = backend
        .seed_create(&tenant_d, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .register_tenant("tenant-registered-empty", None)
        .await
        .unwrap();

    let map = counts_now().await;
    assert_eq!(map.get("tenant-c"), Some(&1));
    assert_eq!(map.get("tenant-d"), Some(&1));
    assert_eq!(map.get("tenant-registered-empty"), None);

    // A soft delete in tenant-a lowers only its count.
    let a_victim = backend
        .seed_create(&tenant_a, "Observation", json!({}), FhirVersion::default())
        .await
        .unwrap();
    assert_eq!(counts_now().await.get("tenant-a"), Some(&4));
    backend
        .seed_delete(&tenant_a, "Observation", a_victim.id())
        .await
        .unwrap();
    let map = counts_now().await;
    assert_eq!(map.get("tenant-a"), Some(&3));
    assert_eq!(map.get("tenant-b"), Some(&2));

    // A tenant whose only resource is deleted drops out of the aggregate.
    backend
        .seed_delete(&tenant_d, "Patient", d1.id())
        .await
        .unwrap();
    assert_eq!(counts_now().await.get("tenant-d"), None);

    // Restoring it through create_or_update brings it back.
    backend
        .seed_put(
            &tenant_d,
            "Patient",
            d1.id(),
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let map = counts_now().await;
    assert_eq!(map.get("tenant-d"), Some(&1));
    assert_eq!(map.get("tenant-c"), Some(&1));
    assert_eq!(map.get("tenant-a"), Some(&3));

    // Registered-empty tenants come only from the registry; data-only tenants
    // only from the aggregate.
    let registered: Vec<String> = backend
        .list_tenants()
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.id)
        .collect();
    assert_eq!(registered, vec!["tenant-registered-empty".to_string()]);
}

/// #1672: MongoDB discovery is its grouped live count, complete in one
/// aggregate, so deleted resources do not count.
#[tokio::test]
async fn mongodb_integration_discover_tenants_reports_live_counts() {
    use helios_persistence::core::{
        CountBasis, DiscoveryCoverage, DiscoveryRequest, TenantDataEvidence,
    };
    let Some(backend) = create_backend("discover_tenants").await else {
        eprintln!(
            "Skipping mongodb_integration_discover_tenants_reports_live_counts (set HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant_a = create_tenant("tenant-a");
    let tenant_gone = create_tenant("tenant-gone");

    for resource_type in ["Patient", "Patient", "Observation"] {
        backend
            .seed_create(&tenant_a, resource_type, json!({}), FhirVersion::default())
            .await
            .unwrap();
    }
    let deleted = backend
        .seed_create(&tenant_a, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_delete(&tenant_a, "Patient", deleted.id())
        .await
        .unwrap();
    let only = backend
        .seed_create(&tenant_gone, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    backend
        .seed_delete(&tenant_gone, "Patient", only.id())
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

#[tokio::test]
async fn mongodb_integration_tenant_registry_crud() {
    let Some(backend) = create_backend("tenant_registry_crud").await else {
        eprintln!("Skipping mongodb_integration_tenant_registry_crud (set HFS_TEST_MONGODB_URL)");
        return;
    };

    assert!(backend.supports_tenant_registry());

    // Register in id order so the (created_at, id) sort is deterministic even
    // when both inserts land in the same second.
    let alpha = backend
        .register_tenant("tenant-alpha", Some("Acme Corp"))
        .await
        .unwrap();
    assert_eq!(alpha.id, "tenant-alpha");
    assert_eq!(alpha.display_name.as_deref(), Some("Acme Corp"));
    assert!(!alpha.created_at.is_empty());

    let beta = backend.register_tenant("tenant-beta", None).await.unwrap();
    assert_eq!(beta.id, "tenant-beta");
    assert_eq!(beta.display_name, None);
    assert!(!beta.created_at.is_empty());

    // get_tenant round-trips the registered records.
    let fetched_alpha = backend.get_tenant("tenant-alpha").await.unwrap().unwrap();
    assert_eq!(fetched_alpha, alpha);
    let fetched_beta = backend.get_tenant("tenant-beta").await.unwrap().unwrap();
    assert_eq!(fetched_beta, beta);
    assert_eq!(backend.get_tenant("tenant-missing").await.unwrap(), None);

    // Each test gets a fresh database, so the listing is exhaustive.
    let listed = backend.list_tenants().await.unwrap();
    assert_eq!(listed, vec![alpha.clone(), beta.clone()]);

    // Duplicate id hits the unique index on `id`.
    let duplicate = backend.register_tenant("tenant-alpha", None).await;
    assert!(duplicate.is_err());

    // Deregister removes the row once; repeating reports nothing deleted.
    assert!(backend.deregister_tenant("tenant-alpha").await.unwrap());
    assert!(!backend.deregister_tenant("tenant-alpha").await.unwrap());
    assert_eq!(backend.get_tenant("tenant-alpha").await.unwrap(), None);

    let remaining = backend.list_tenants().await.unwrap();
    assert_eq!(remaining, vec![beta]);
}

/// Raw handle on a test backend's database, through a plain driver client.
async fn purge_raw_db(backend: &MongoBackend) -> mongodb::Database {
    raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client")
        .database(&backend.config().database_name)
}

/// Seeds one bulk-submit change document (with a prior body) for a resource.
fn purge_change_doc(tenant: &str, resource_id: &str) -> Document {
    doc! {
        "tenant_id": tenant,
        "submitter": "sub",
        "submission_id": "s1",
        "change_id": format!("c-{resource_id}"),
        "manifest_id": "m1",
        "change_type": "update",
        "resource_type": "Patient",
        "resource_id": resource_id,
        "previous_version": "1",
        "new_version": "2",
        "previous_content": "{\"resourceType\":\"Patient\",\"name\":[{\"family\":\"Secret\"}]}",
    }
}

async fn purge_record_sync_failure(backend: &MongoBackend, tenant: &str, resource_id: &str) {
    use helios_persistence::composite::{
        SecondarySyncFailureLedger, SyncFailureKey, SyncFailureReport, SyncOperation,
    };
    let report = SyncFailureReport {
        key: SyncFailureKey {
            tenant_id: tenant.to_string(),
            resource_type: "Patient".to_string(),
            resource_id: resource_id.to_string(),
            backend_id: "es".to_string(),
        },
        operation: SyncOperation::Update,
        attempts: 3,
        error: "boom".to_string(),
        failed_at: chrono::Utc::now(),
    };
    assert!(backend.record_sync_failure(&report).await.unwrap());
}

/// Schema-driven completeness check for #2279: every collection that carries a
/// tenant id (top-level `tenant_id` or `_id.tenant_id`) must be empty for the
/// purged tenant, and a collection nobody classified fails the test so a new
/// one cannot be forgotten.
#[tokio::test]
async fn mongodb_integration_purge_tenant_data_leaves_no_tenant_rows() {
    let Some(backend) = create_backend("purge_tenant_complete").await else {
        eprintln!(
            "Skipping mongodb_integration_purge_tenant_data_leaves_no_tenant_rows (set HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    // Not tenant-keyed: the registry, per-user documents, login sessions,
    // the schema version marker, and the content-addressed `:missing` fingerprint catalogue shared by tenants.
    const EXEMPT: &[&str] = &[
        "tenants",
        "user_settings",
        "login_sessions",
        "missing_params_fingerprints",
        "schema_version",
        "bulk_submit_locks",
    ];
    // Tenant-keyed collections this test seeds, so they must hold rows first.
    const SEEDED: &[&str] = &[
        "resources",
        "resource_history",
        "bulk_submissions",
        "bulk_manifests",
        "bulk_entry_results",
        "bulk_submission_changes",
        "bulk_submit_files",
        "secondary_sync_failures",
        "search_layout",
    ];
    // Tenant-keyed collections that may legitimately be empty or absent here.
    const MAY_BE_EMPTY: &[&str] = &[
        "search_index",
        "search_index_contained",
        "search_index_pending",
        "bulk_provider_submissions",
        "sof_terminology_registry",
        "sof_terminology_rows",
    ];

    let tenant_a = create_tenant("tenant-purgec-a");
    let tenant_b = create_tenant("tenant-purgec-b");
    let db = purge_raw_db(&backend).await;

    for (tenant, id) in [
        ("tenant-purgec-a", &tenant_a),
        ("tenant-purgec-b", &tenant_b),
    ] {
        let created = backend
            .seed_create(id, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .seed_update(
                id,
                &created,
                json!({"resourceType": "Patient", "id": created.id()}),
            )
            .await
            .unwrap();
        let submission = doc! { "tenant_id": tenant, "submitter": "sub", "submission_id": "s1" };
        for collection in [
            "bulk_submissions",
            "bulk_manifests",
            "bulk_entry_results",
            "bulk_submit_files",
        ] {
            db.collection::<Document>(collection)
                .insert_one(submission.clone())
                .await
                .unwrap();
        }
        db.collection::<Document>("bulk_submission_changes")
            .insert_one(purge_change_doc(tenant, created.id()))
            .await
            .unwrap();
        purge_record_sync_failure(&backend, tenant, created.id()).await;
        // A `tuple_code` completeness marker, as a clean `$reindex` writes it.
        db.collection::<Document>("search_layout")
            .insert_one(doc! {
                "_id": format!("{tenant}|composite_tuple_code_v2"),
                "tenant_id": tenant,
                "layout": "composite_tuple_code_v2",
            })
            .await
            .unwrap();
    }

    let tenant_filter = |t: &str| doc! { "$or": [ { "tenant_id": t }, { "_id.tenant_id": t } ] };
    let names = db.list_collection_names().await.unwrap();
    for name in &names {
        let known = EXEMPT.contains(&name.as_str())
            || SEEDED.contains(&name.as_str())
            || MAY_BE_EMPTY.contains(&name.as_str());
        assert!(
            known,
            "collection `{name}` is not classified: if it carries a tenant id, seed it here \
             and delete it in purge_tenant_data; otherwise add it to EXEMPT"
        );
    }
    for name in SEEDED {
        assert!(names.iter().any(|n| n == name), "`{name}` was not created");
        let n = db
            .collection::<Document>(name)
            .count_documents(tenant_filter("tenant-purgec-a"))
            .await
            .unwrap();
        assert!(
            n > 0,
            "`{name}` must hold rows for the tenant before the purge"
        );
    }

    backend.purge_tenant_data("tenant-purgec-a").await.unwrap();

    for name in names.iter().filter(|n| !EXEMPT.contains(&n.as_str())) {
        let coll = db.collection::<Document>(name);
        let left = coll
            .count_documents(tenant_filter("tenant-purgec-a"))
            .await
            .unwrap();
        assert_eq!(left, 0, "`{name}` still holds rows for the purged tenant");
    }
    for name in SEEDED {
        let kept = db
            .collection::<Document>(name)
            .count_documents(tenant_filter("tenant-purgec-b"))
            .await
            .unwrap();
        assert!(kept > 0, "`{name}` lost the other tenant's rows");
    }
}

/// The single-resource purge blanks the resource's `previous_content` in the
/// bulk-submit change log (keeping the row) and drops its sync failures.
#[tokio::test]
async fn mongodb_integration_purge_clears_previous_content() {
    let Some(backend) = create_backend("purge_prev_content").await else {
        eprintln!(
            "Skipping mongodb_integration_purge_clears_previous_content (set HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-purgep");
    let p1 = backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    let p2 = backend
        .seed_create(&tenant, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    let db = purge_raw_db(&backend).await;
    let changes = db.collection::<Document>("bulk_submission_changes");
    for id in [p1.id(), p2.id()] {
        changes
            .insert_one(purge_change_doc("tenant-purgep", id))
            .await
            .unwrap();
        purge_record_sync_failure(&backend, "tenant-purgep", id).await;
    }

    backend.purge(&tenant, "Patient", p1.id()).await.unwrap();

    let purged = changes
        .find_one(doc! { "tenant_id": "tenant-purgep", "resource_id": p1.id() })
        .await
        .unwrap()
        .expect("the change row itself stays");
    assert_eq!(purged.get("previous_content"), Some(&Bson::Null));
    let other = changes
        .find_one(doc! { "tenant_id": "tenant-purgep", "resource_id": p2.id() })
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        other.get("previous_content"),
        Some(Bson::String(_))
    ));

    let failures = db.collection::<Document>("secondary_sync_failures");
    let count = |id: String| {
        let failures = failures.clone();
        async move {
            failures
                .count_documents(doc! { "_id.tenant_id": "tenant-purgep", "_id.resource_id": id })
                .await
                .unwrap()
        }
    };
    assert_eq!(count(p1.id().to_string()).await, 0);
    assert_eq!(count(p2.id().to_string()).await, 1);

    // The erasure is served by `idx_bulk_changes_resource`, not a scan of the
    // tenant's whole change log.
    let plan = db
        .run_command(doc! {
            "explain": {
                "update": "bulk_submission_changes",
                "updates": [{
                    "q": {
                        "tenant_id": "tenant-purgep",
                        "resource_type": "Patient",
                        "resource_id": p1.id(),
                    },
                    "u": { "$set": { "previous_content": Bson::Null } },
                    "multi": true,
                }],
            },
            "verbosity": "queryPlanner",
        })
        .await
        .unwrap();
    let winning = plan
        .get_document("queryPlanner")
        .and_then(|planner| planner.get_document("winningPlan"))
        .unwrap();
    assert!(
        winning.to_string().contains("idx_bulk_changes_resource"),
        "purge's previous_content erasure is not indexed: {winning}"
    );
}

#[tokio::test]
async fn mongodb_integration_purge_tenant_data() {
    let Some(backend) = create_backend("purge_tenant_data").await else {
        eprintln!("Skipping mongodb_integration_purge_tenant_data (set HFS_TEST_MONGODB_URL)");
        return;
    };

    let tenant_a = create_tenant("tenant-purge-a");
    let tenant_b = create_tenant("tenant-purge-b");

    let a1 = backend
        .seed_create(&tenant_a, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    let a2 = backend
        .seed_create(&tenant_a, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();
    let b1 = backend
        .seed_create(&tenant_b, "Patient", json!({}), FhirVersion::default())
        .await
        .unwrap();

    let removed = backend.purge_tenant_data("tenant-purge-a").await.unwrap();
    assert_eq!(removed, 2);

    // Tenant A's resources are hard-deleted (not merely soft-deleted).
    assert!(
        backend
            .read(&tenant_a, "Patient", a1.id())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        backend
            .read(&tenant_a, "Patient", a2.id())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(backend.count(&tenant_a, Some("Patient")).await.unwrap(), 0);

    // Tenant B is untouched.
    assert!(
        backend
            .read(&tenant_b, "Patient", b1.id())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(backend.count(&tenant_b, Some("Patient")).await.unwrap(), 1);
}

#[tokio::test]
async fn mongodb_integration_is_cluster_shared() {
    let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
    assert!(backend.is_cluster_shared());
}

#[tokio::test]
async fn mongodb_integration_create_or_update() {
    let Some(backend) = create_backend("create_or_update").await else {
        eprintln!(
            "Skipping mongodb_integration_create_or_update (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-cou");

    let (created, was_created) = backend
        .create_or_update(
            &tenant,
            "Patient",
            "patient-1",
            json!({
                "resourceType": "Patient",
                "name": [{"family": "First"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(was_created);
    assert_eq!(created.version_id(), "1");

    let (updated, was_created_again) = backend
        .create_or_update(
            &tenant,
            "Patient",
            "patient-1",
            json!({
                "resourceType": "Patient",
                "name": [{"family": "Second"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(!was_created_again);
    assert_eq!(updated.version_id(), "2");
}

#[tokio::test]
async fn mongodb_integration_versioned_storage_vread_and_list_versions() {
    let Some(backend) = create_backend("versioned_vread").await else {
        eprintln!(
            "Skipping mongodb_integration_versioned_storage_vread_and_list_versions (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-versioned");

    let v1 = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-v",
                "name": [{"family": "Version1"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let v2 = backend
        .seed_update(
            &tenant,
            &v1,
            json!({
                "resourceType": "Patient",
                "id": "patient-v",
                "name": [{"family": "Version2"}]
            }),
        )
        .await
        .unwrap();

    backend
        .seed_delete(&tenant, "Patient", v2.id())
        .await
        .unwrap();

    let read_v1 = backend
        .vread(&tenant, "Patient", v1.id(), "1")
        .await
        .unwrap()
        .unwrap();
    let read_v2 = backend
        .vread(&tenant, "Patient", v1.id(), "2")
        .await
        .unwrap()
        .unwrap();
    let read_v3 = backend
        .vread(&tenant, "Patient", v1.id(), "3")
        .await
        .unwrap()
        .unwrap();

    assert_eq!(read_v1.version_id(), "1");
    assert_eq!(read_v1.content()["name"][0]["family"], "Version1");
    assert_eq!(read_v2.version_id(), "2");
    assert_eq!(read_v2.content()["name"][0]["family"], "Version2");
    assert_eq!(read_v3.version_id(), "3");
    assert!(read_v3.deleted_at().is_some());

    let versions = backend
        .list_versions(&tenant, "Patient", v1.id())
        .await
        .unwrap();
    assert_eq!(versions, vec!["1", "2", "3"]);
}

#[tokio::test]
async fn mongodb_integration_update_with_match_and_delete_with_match() {
    let Some(backend) = create_backend("if_match").await else {
        eprintln!(
            "Skipping mongodb_integration_update_with_match_and_delete_with_match (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-if-match");

    let created = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-if-match",
                "name": [{"family": "Original"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let updated = backend
        .update_with_match(
            &tenant,
            "Patient",
            created.id(),
            "W/\"1\"",
            json!({
                "resourceType": "Patient",
                "id": created.id(),
                "name": [{"family": "Updated"}]
            }),
        )
        .await
        .unwrap();

    assert_eq!(updated.version_id(), "2");
    assert_eq!(updated.content()["name"][0]["family"], "Updated");

    let stale_update = backend
        .update_with_match(
            &tenant,
            "Patient",
            created.id(),
            "1",
            json!({
                "resourceType": "Patient",
                "id": created.id(),
                "name": [{"family": "ShouldFail"}]
            }),
        )
        .await;

    assert!(matches!(
        stale_update,
        Err(StorageError::Concurrency(
            ConcurrencyError::VersionConflict { .. }
        ))
    ));

    let stale_delete = backend
        .delete_with_match(&tenant, "Patient", created.id(), "1")
        .await;
    assert!(matches!(
        stale_delete,
        Err(StorageError::Concurrency(
            ConcurrencyError::VersionConflict { .. }
        ))
    ));

    backend
        .delete_with_match(&tenant, "Patient", created.id(), "2")
        .await
        .unwrap();
}

/// #1160 Task 4: `update` and `delete` must clear a resource's rows from
/// `search_index_contained`, not just `search_index` — otherwise the
/// contained-row collection accumulates rows for values that no longer exist
/// (an old contained Patient's name after the container is updated, or after
/// it's deleted outright).
///
/// Also covers `purge` and `purge_all`: a second holder is created and
/// purged directly, then a third is created and cleared via a type-level
/// purge (mirroring `crates/rest/src/handlers/purge.rs`, which calls
/// `PurgableStorage::purge`/`purge_all` straight off the backend — there is
/// no existing `.purge(`/`.purge_all(` test in this file to model a sibling
/// on, so this is that coverage).
///
/// And `ReindexTarget::clear_search_index` and `delete_search_entries`: a
/// fourth holder is cleared via a tenant-wide `clear_search_index` (the path
/// `reindex.rs` drives for `clear_existing: true`), and a fifth via a direct
/// `delete_search_entries` call (the default per-resource delete, otherwise
/// unreachable on MongoDB because `write_search_entries_page` overrides it,
/// but which must still keep the two-collection invariant).
#[tokio::test]
async fn mongodb_integration_update_and_delete_leave_no_orphan_contained_rows() {
    use helios_persistence::search::ReindexTarget;

    let Some(backend) = create_backend_with_full_registry("contained_orphans").await else {
        eprintln!(
            "Skipping mongodb_integration_update_and_delete_leave_no_orphan_contained_rows (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-contained-orphans");

    let with_contained = |id: &str, family: &str| {
        json!({
            "resourceType": "Observation",
            "id": id,
            "status": "final",
            "subject": { "reference": "#p" },
            "contained": [{
                "resourceType": "Patient",
                "id": "p",
                "name": [{ "family": family }]
            }]
        })
    };

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for search_index_contained assertions");
    let db = client.database(&backend.config().database_name);
    let contained = db.collection::<Document>("search_index_contained");
    let search_index = db.collection::<Document>("search_index");

    /// The sorted `value_string`s of the `name` rows for `resource_id ==
    /// "holder"` in `collection`. `value_string` is stored as written (see
    /// `build_search_index_document`'s `IndexValue::String` arm) — not
    /// folded or lower-cased — so the assertions below match the original
    /// casing of the seeded family names.
    async fn names(collection: &mongodb::Collection<Document>) -> Vec<String> {
        use futures::TryStreamExt;
        let rows: Vec<Document> = collection
            .find(doc! { "resource_id": "holder", "param_name": "name" })
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let mut values: Vec<String> = rows
            .into_iter()
            .filter_map(|r| r.get_str("value_string").ok().map(str::to_string))
            .collect();
        values.sort();
        values
    }

    let created = backend
        .seed_create(
            &tenant,
            "Observation",
            with_contained("holder", "First"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert_eq!(names(&contained).await, vec!["First"]);

    // Update: the old contained rows are gone, the new ones are there.
    let updated = backend
        .update(&tenant, &created, with_contained("holder", "Second"))
        .await
        .unwrap();
    assert_eq!(names(&contained).await, vec!["Second"]);

    // Delete: nothing left in either collection.
    backend
        .delete(&tenant, "Observation", updated.id())
        .await
        .unwrap();
    let key = doc! {
        "tenant_id": "tenant-contained-orphans",
        "resource_type": "Observation",
        "resource_id": "holder",
    };
    assert_eq!(contained.count_documents(key.clone()).await.unwrap(), 0);
    assert_eq!(search_index.count_documents(key).await.unwrap(), 0);

    // Purge: a second holder's contained rows are hard-deleted too (#1160
    // Task 4's `purge` change). There is no REST-independent way to purge
    // other than the trait method the REST handler calls directly.
    backend
        .seed_create(
            &tenant,
            "Observation",
            with_contained("holder-purge", "PurgeMe"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let purge_key = doc! {
        "tenant_id": "tenant-contained-orphans",
        "resource_type": "Observation",
        "resource_id": "holder-purge",
    };
    assert!(
        contained.count_documents(purge_key.clone()).await.unwrap() > 0,
        "precondition: the second holder's contained row must exist before purge"
    );
    backend
        .purge(&tenant, "Observation", "holder-purge")
        .await
        .unwrap();
    assert_eq!(
        contained.count_documents(purge_key.clone()).await.unwrap(),
        0
    );
    assert_eq!(search_index.count_documents(purge_key).await.unwrap(), 0);

    // Type-level purge (`purge_all`): clears every remaining Observation's
    // contained rows for the tenant too, not just `search_index` (#1160
    // Task 4). Mirrors how the REST layer calls it
    // (`crates/rest/src/handlers/purge.rs`, `purge.purge_all(tenant, type)`)
    // — no existing test in this file calls `purge_all`, so this invokes
    // the backend method directly, the same way the single-resource `purge`
    // coverage above does.
    backend
        .seed_create(
            &tenant,
            "Observation",
            with_contained("holder-purge-all", "PurgeAllMe"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let type_key = doc! {
        "tenant_id": "tenant-contained-orphans",
        "resource_type": "Observation",
    };
    assert!(
        contained.count_documents(type_key.clone()).await.unwrap() > 0,
        "precondition: an Observation's contained row must exist before purge_all"
    );
    backend.purge_all(&tenant, "Observation").await.unwrap();
    assert_eq!(
        contained.count_documents(type_key.clone()).await.unwrap(),
        0
    );
    assert_eq!(search_index.count_documents(type_key).await.unwrap(), 0);

    // `ReindexTarget::clear_search_index`: clears the tenant's contained
    // rows too, not just `search_index` (#1160 Task 4). This is the path
    // `reindex.rs` drives when a reindex runs with `clear_existing: true`;
    // a reindex scoped by `resource_types`/`resource_ids` never rewrites
    // out-of-scope containers, so their contained rows would otherwise be
    // left as orphans.
    backend
        .seed_create(
            &tenant,
            "Observation",
            with_contained("holder-clear", "ClearMe"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let tenant_key = doc! { "tenant_id": "tenant-contained-orphans" };
    assert!(
        contained.count_documents(tenant_key.clone()).await.unwrap() > 0,
        "precondition: a contained row must exist before clear_search_index"
    );
    backend.clear_search_index(&tenant).await.unwrap();
    assert_eq!(
        contained.count_documents(tenant_key.clone()).await.unwrap(),
        0
    );
    assert_eq!(search_index.count_documents(tenant_key).await.unwrap(), 0);

    // `ReindexTarget::delete_search_entries`: the default per-resource
    // delete — unreachable on MongoDB today because
    // `write_search_entries_page` is overridden, but still expected to keep
    // the two-collection invariant (#1160 Task 4) — clears both collections
    // for the id.
    backend
        .seed_create(
            &tenant,
            "Observation",
            with_contained("holder-per-entry", "PerEntryMe"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let entry_key = doc! {
        "tenant_id": "tenant-contained-orphans",
        "resource_type": "Observation",
        "resource_id": "holder-per-entry",
    };
    assert!(
        contained.count_documents(entry_key.clone()).await.unwrap() > 0,
        "precondition: the per-entry holder's contained row must exist before delete_search_entries"
    );
    backend
        .delete_search_entries(&tenant, "Observation", "holder-per-entry")
        .await
        .unwrap();
    assert_eq!(
        contained.count_documents(entry_key.clone()).await.unwrap(),
        0
    );
    assert_eq!(search_index.count_documents(entry_key).await.unwrap(), 0);
}

/// #1160 Task 4: the transaction-bundle delete path
/// (`delete_search_index_in_bundle_transaction`) must clear
/// `search_index_contained` too, not just `search_index`.
#[tokio::test]
async fn mongodb_integration_transaction_bundle_indexes_and_clears_contained_rows() {
    let Some(backend) = create_backend_with_full_registry("bundle_contained_orphans").await else {
        eprintln!(
            "Skipping mongodb_integration_transaction_bundle_indexes_and_clears_contained_rows (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-bundle-contained");

    let with_contained = json!({
        "resourceType": "Observation",
        "id": "bundle-holder",
        "status": "final",
        "subject": { "reference": "#p" },
        "contained": [{
            "resourceType": "Patient",
            "id": "p",
            "name": [{ "family": "BundleFamily" }]
        }]
    });

    let create_entries = vec![BundleEntry {
        criteria: None,
        method: BundleMethod::Put,
        url: "Observation/bundle-holder".to_string(),
        resource: Some(with_contained),
        if_match: None,
        if_none_match: None,
        if_none_exist: None,
        full_url: None,
    }];

    let Some(create_result) = process_transaction_or_skip(
        &backend,
        &tenant,
        create_entries,
        "mongodb_integration_transaction_bundle_indexes_and_clears_contained_rows/create",
    )
    .await
    else {
        return;
    };
    assert_eq!(create_result.entries[0].status, 201);

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for search_index_contained assertions");
    let db = client.database(&backend.config().database_name);
    let key = doc! {
        "tenant_id": "tenant-bundle-contained",
        "resource_type": "Observation",
        "resource_id": "bundle-holder",
    };
    let contained_count = db
        .collection::<Document>("search_index_contained")
        .count_documents(key.clone())
        .await
        .unwrap();
    assert!(
        contained_count > 0,
        "the contained Patient's values must be indexed after the create transaction"
    );

    let delete_entries = vec![BundleEntry {
        criteria: None,
        method: BundleMethod::Delete,
        url: "Observation/bundle-holder".to_string(),
        resource: None,
        if_match: None,
        if_none_match: None,
        if_none_exist: None,
        full_url: None,
    }];

    let Some(delete_result) = process_transaction_or_skip(
        &backend,
        &tenant,
        delete_entries,
        "mongodb_integration_transaction_bundle_indexes_and_clears_contained_rows/delete",
    )
    .await
    else {
        return;
    };
    assert_eq!(delete_result.entries[0].status, 204);

    assert_eq!(
        db.collection::<Document>("search_index_contained")
            .count_documents(key.clone())
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        db.collection::<Document>("search_index")
            .count_documents(key)
            .await
            .unwrap(),
        0
    );
}

/// #1160 Task 4: `purge_tenant_data` must clear `search_index_contained` for
/// the purged tenant too, not just `search_index`, and must leave other
/// tenants' contained rows untouched.
#[tokio::test]
async fn mongodb_integration_purge_tenant_clears_contained_rows() {
    let Some(backend) = create_backend_with_full_registry("purge_tenant_contained").await else {
        eprintln!(
            "Skipping mongodb_integration_purge_tenant_clears_contained_rows (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant_a = create_tenant("tenant-purge-contained-a");
    let tenant_b = create_tenant("tenant-purge-contained-b");

    let with_contained = |id: &str| {
        json!({
            "resourceType": "Observation",
            "id": id,
            "status": "final",
            "subject": { "reference": "#p" },
            "contained": [{
                "resourceType": "Patient",
                "id": "p",
                "name": [{ "family": "PurgeTenantFamily" }]
            }]
        })
    };

    backend
        .seed_create(
            &tenant_a,
            "Observation",
            with_contained("purge-a-holder"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant_b,
            "Observation",
            with_contained("purge-b-holder"),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for search_index_contained assertions");
    let db = client.database(&backend.config().database_name);
    let contained = db.collection::<Document>("search_index_contained");

    assert!(
        contained
            .count_documents(doc! { "tenant_id": "tenant-purge-contained-a" })
            .await
            .unwrap()
            > 0,
        "precondition: tenant A's contained rows must exist before purge"
    );

    backend
        .purge_tenant_data("tenant-purge-contained-a")
        .await
        .unwrap();

    assert_eq!(
        contained
            .count_documents(doc! { "tenant_id": "tenant-purge-contained-a" })
            .await
            .unwrap(),
        0
    );
    assert!(
        contained
            .count_documents(doc! { "tenant_id": "tenant-purge-contained-b" })
            .await
            .unwrap()
            > 0,
        "tenant B's contained rows must be untouched"
    );
}

#[tokio::test]
async fn mongodb_integration_history_providers() {
    let Some(backend) = create_backend("history_providers").await else {
        eprintln!(
            "Skipping mongodb_integration_history_providers (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-history");

    let patient_v1 = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-history",
                "name": [{"family": "One"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let patient_v2 = backend
        .seed_update(
            &tenant,
            &patient_v1,
            json!({
                "resourceType": "Patient",
                "id": "patient-history",
                "name": [{"family": "Two"}]
            }),
        )
        .await
        .unwrap();

    backend
        .seed_delete(&tenant, "Patient", patient_v2.id())
        .await
        .unwrap();

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-history",
                "status": "final"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let params = HistoryParams::new().count(20).include_deleted(true);

    let instance_history = backend
        .history_instance(&tenant, "Patient", patient_v1.id(), &params)
        .await
        .unwrap();
    assert_eq!(instance_history.items.len(), 3);
    assert_eq!(instance_history.items[0].resource.version_id(), "3");

    let type_history = backend
        .history_type(&tenant, "Patient", &params)
        .await
        .unwrap();
    assert!(type_history.items.len() >= 3);

    let system_history = backend.history_system(&tenant, &params).await.unwrap();
    assert!(system_history.items.len() >= 4);

    let instance_count = backend
        .history_instance_count(&tenant, "Patient", patient_v1.id())
        .await
        .unwrap();
    assert_eq!(instance_count, 3);

    let type_count = backend
        .history_type_count(&tenant, "Patient")
        .await
        .unwrap();
    assert_eq!(type_count, 3);

    let system_count = backend.history_system_count(&tenant).await.unwrap();
    assert!(system_count >= 4);
}

// ---------------------------------------------------------------------------
// #1053: history_type / history_system must page via a server-side sort +
// limit + cursor predicate rather than draining the whole history corpus into
// memory before sorting/paging in Rust. See the inline comments in
// history_type / history_system in mongodb/storage.rs.
// ---------------------------------------------------------------------------

use mongodb::Collection;

/// Seeds `obs_count` Observations with 3 versions each (create + 2 updates)
/// and returns the (id, version_id) history keys in creation order:
/// `hist-obs-0` v1, v2, v3, `hist-obs-1` v1, v2, v3, ...
async fn seed_type_history_corpus(
    backend: &MongoBackend,
    tenant: &TenantContext,
    obs_count: usize,
) -> Vec<(String, String)> {
    let mut keys = Vec::new();
    for i in 0..obs_count {
        let id = format!("hist-obs-{i}");
        let v1 = backend
            .seed_create(
                tenant,
                "Observation",
                json!({"resourceType": "Observation", "id": id, "status": "final"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        keys.push((id.clone(), "1".to_string()));

        let v2 = backend
            .seed_update(
                tenant,
                &v1,
                json!({"resourceType": "Observation", "id": id, "status": "amended"}),
            )
            .await
            .unwrap();
        keys.push((id.clone(), "2".to_string()));

        backend
            .seed_update(
                tenant,
                &v2,
                json!({"resourceType": "Observation", "id": id, "status": "final"}),
            )
            .await
            .unwrap();
        keys.push((id.clone(), "3".to_string()));
    }
    keys
}

/// Overwrites `last_updated` on one `resource_history` row directly, so tests
/// can pin a deterministic, wall-clock-independent ordering instead of
/// trusting back-to-back millisecond-resolution writes not to tie.
async fn stamp_history_last_updated(
    history: &Collection<Document>,
    tenant: &TenantContext,
    resource_type: &str,
    id: &str,
    version_id: &str,
    ts: mongodb::bson::DateTime,
) {
    let result = history
        .update_one(
            doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": resource_type,
                "id": id,
                "version_id": version_id,
            },
            doc! { "$set": { "last_updated": ts } },
        )
        .await
        .expect("failed to stamp resource_history.last_updated");
    assert_eq!(
        result.matched_count, 1,
        "expected exactly one history row for ({resource_type}, {id}, v{version_id})"
    );
}

fn history_ts(base_millis: i64, offset_secs: i64) -> mongodb::bson::DateTime {
    mongodb::bson::DateTime::from_millis(base_millis + offset_secs * 1000)
}

/// Pin for #1053: `history_type` must not read rows outside the requested
/// page. A `data`-less sentinel row sits at the *oldest* timestamp (well
/// outside the first two pages); today's unbounded `find` drains it into
/// `parse_history_row`, which errors on the missing payload even though the
/// sentinel is nowhere near the page being requested. After the fix the
/// server-side `sort + limit` means the sentinel is never fetched for a
/// small page, and assertion (3) below proves the sentinel is still live
/// (and still errors) once the requested window actually reaches it — so a
/// future tolerant parse that swallowed missing-payload rows could not make
/// this test pass vacuously.
#[tokio::test]
async fn mongodb_history_type_does_not_read_rows_outside_the_page() {
    let Some(backend) = create_backend("history_page_bounds").await else {
        eprintln!(
            "Skipping mongodb_history_type_does_not_read_rows_outside_the_page (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-history-page-bounds");

    // 10 Observations x 3 versions = 30 good history rows.
    seed_type_history_corpus(&backend, &tenant, 10).await;

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let database = client.database(&backend.config().database_name);
    let history: Collection<Document> = database.collection("resource_history");

    // Deterministic timestamps: row k (k = i*3 + (v-1)) gets base + k seconds,
    // so descending last_updated order is exactly descending k, with no ties.
    let base_millis = chrono::Utc::now().timestamp_millis() - 1_000_000;
    for i in 0..10usize {
        for v in 1..=3usize {
            let k = (i * 3 + (v - 1)) as i64;
            stamp_history_last_updated(
                &history,
                &tenant,
                "Observation",
                &format!("hist-obs-{i}"),
                &v.to_string(),
                history_ts(base_millis, k),
            )
            .await;
        }
    }

    // Sentinel: oldest timestamp of all, no `data` field, unique id so the
    // (tenant_id, resource_type, id, version_id) unique index is satisfied.
    history
        .insert_one(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": "Observation",
            "id": "sentinel-1053",
            "version_id": "1",
            "last_updated": history_ts(base_millis, -1000),
            "is_deleted": false,
            "fhir_version": "R4",
        })
        .await
        .expect("failed to insert sentinel history row");

    // Expected global order (newest first) is descending k: 29, 28, ..., 0.
    let expected: Vec<(String, String)> = (0..30i64)
        .rev()
        .map(|k| {
            let i = k / 3;
            let v = (k % 3) + 1;
            (format!("hist-obs-{i}"), v.to_string())
        })
        .collect();

    // --- Assertion (1): THE PIN ---
    let params = HistoryParams::new().count(10).include_deleted(true);
    let page1 = backend
        .history_type(&tenant, "Observation", &params)
        .await
        .expect(
            "history_type must not read past the requested page \
             (a data-less sentinel far outside the page must not surface)",
        );
    assert_eq!(page1.items.len(), 10);
    let page1_keys: Vec<(String, String)> = page1
        .items
        .iter()
        .map(|e| {
            (
                e.resource.id().to_string(),
                e.resource.version_id().to_string(),
            )
        })
        .collect();
    assert_eq!(page1_keys, expected[0..10]);
    assert!(page1.page_info.has_next);
    let next_cursor = page1
        .page_info
        .next_cursor
        .clone()
        .expect("expected a next_cursor for page 1");

    // --- Assertion (2): CURSOR CONSISTENCY ---
    let mut params2 = HistoryParams::new().count(10).include_deleted(true);
    params2.pagination = helios_persistence::types::Pagination::with_cursor(10, next_cursor);
    let page2 = backend
        .history_type(&tenant, "Observation", &params2)
        .await
        .expect("page 2 must succeed (its fetch window does not reach the sentinel)");
    assert_eq!(page2.items.len(), 10);
    let page2_keys: Vec<(String, String)> = page2
        .items
        .iter()
        .map(|e| {
            (
                e.resource.id().to_string(),
                e.resource.version_id().to_string(),
            )
        })
        .collect();
    assert_eq!(page2_keys, expected[10..20]);
    // Disjoint from page 1, contiguous with it.
    for key in &page2_keys {
        assert!(
            !page1_keys.contains(key),
            "page 2 repeated a page 1 row: {key:?}"
        );
    }

    // --- Assertion (3): CANARY PREMISE ---
    // A window wide enough to actually reach the sentinel must still error,
    // proving the sentinel is live and matches the filter (i.e. it is only
    // absent from assertion (1) because the page stopped short of it).
    let wide_params = HistoryParams::new().count(100).include_deleted(true);
    let err = backend
        .history_type(&tenant, "Observation", &wide_params)
        .await
        .expect_err("a window reaching the sentinel must surface its missing payload");
    let message = format!("{err}");
    assert!(
        message.contains("Missing history payload"),
        "expected a missing-payload error, got: {message}"
    );
}

/// Companion to the pin test: no sentinel, walks every page via `next_cursor`
/// and checks the full corpus comes back in the right order with no
/// duplicates or omissions. Includes one deliberate (last_updated, id) tie
/// pair placed strictly inside page 1, to pin that the version_id tie-break
/// (last_updated desc, id desc, version_id desc) survives in Rust once the
/// sort/limit/cursor predicate move server-side.
#[tokio::test]
async fn mongodb_history_type_paging_is_ordered_and_complete() {
    let Some(backend) = create_backend("history_paging_complete").await else {
        eprintln!(
            "Skipping mongodb_history_type_paging_is_ordered_and_complete (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-history-paging-complete");

    // 8 Observations x 3 versions = 24 rows, plus 2 extra versions on
    // "hist-obs-0" (v4, v5) sharing v3's timestamp to create a tie group that
    // straddles nothing but sits inside page 1 (count=5).
    seed_type_history_corpus(&backend, &tenant, 8).await;
    let obs0_v3 = backend
        .read(&tenant, "Observation", "hist-obs-0")
        .await
        .unwrap()
        .unwrap();
    let obs0_v4 = backend
        .seed_update(
            &tenant,
            &obs0_v3,
            json!({"resourceType": "Observation", "id": "hist-obs-0", "status": "final"}),
        )
        .await
        .unwrap();
    backend
        .seed_update(
            &tenant,
            &obs0_v4,
            json!({"resourceType": "Observation", "id": "hist-obs-0", "status": "final"}),
        )
        .await
        .unwrap();

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let database = client.database(&backend.config().database_name);
    let history: Collection<Document> = database.collection("resource_history");

    let base_millis = chrono::Utc::now().timestamp_millis() - 1_000_000;
    // 26 total rows: assign distinct k = 0..25 to every (id, version) except
    // that hist-obs-0's v4 and v5 both get k = 25 (the newest slot), forming
    // the deliberate tie: version_id 5 must sort before version_id 4.
    let mut k = 0i64;
    let mut expected_by_k: Vec<(i64, String, String)> = Vec::new();
    for i in 0..8usize {
        for v in 1..=3usize {
            expected_by_k.push((k, format!("hist-obs-{i}"), v.to_string()));
            stamp_history_last_updated(
                &history,
                &tenant,
                "Observation",
                &format!("hist-obs-{i}"),
                &v.to_string(),
                history_ts(base_millis, k),
            )
            .await;
            k += 1;
        }
    }
    // Tie pair: v4 and v5 of hist-obs-0 share the *next* timestamp (k = 25).
    let tie_k = k;
    for v in [4usize, 5usize] {
        stamp_history_last_updated(
            &history,
            &tenant,
            "Observation",
            "hist-obs-0",
            &v.to_string(),
            history_ts(base_millis, tie_k),
        )
        .await;
    }
    expected_by_k.push((tie_k, "hist-obs-0".to_string(), "5".to_string()));
    expected_by_k.push((tie_k, "hist-obs-0".to_string(), "4".to_string()));

    // Expected global order: descending k; within a k tie, descending
    // version_id (the Rust-side tie-break).
    let mut expected = expected_by_k;
    expected.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            b.2.parse::<i64>()
                .unwrap()
                .cmp(&a.2.parse::<i64>().unwrap())
        })
    });
    let expected: Vec<(String, String)> = expected.into_iter().map(|(_, id, v)| (id, v)).collect();
    assert_eq!(expected.len(), 26);
    // The tie pair (v5, v4) must be strictly inside page 1 (count=5): it's
    // rank 1-2 of 26, well inside the first 5.
    assert_eq!(expected[0], ("hist-obs-0".to_string(), "5".to_string()));
    assert_eq!(expected[1], ("hist-obs-0".to_string(), "4".to_string()));

    let mut all_rows: Vec<(String, String)> = Vec::new();
    let mut params = HistoryParams::new().count(5).include_deleted(true);
    loop {
        let page = backend
            .history_type(&tenant, "Observation", &params)
            .await
            .expect("paging through the full corpus must not error");
        let keys: Vec<(String, String)> = page
            .items
            .iter()
            .map(|e| {
                (
                    e.resource.id().to_string(),
                    e.resource.version_id().to_string(),
                )
            })
            .collect();
        all_rows.extend(keys);

        if page.page_info.has_next {
            let cursor = page
                .page_info
                .next_cursor
                .expect("has_next implies a cursor");
            params = HistoryParams::new().count(5).include_deleted(true);
            params.pagination = helios_persistence::types::Pagination::with_cursor(5, cursor);
        } else {
            break;
        }
    }

    assert_eq!(all_rows.len(), expected.len(), "row count mismatch");
    assert_eq!(all_rows, expected, "row order mismatch");
    let mut dedup_check = all_rows.clone();
    dedup_check.sort();
    dedup_check.dedup();
    assert_eq!(
        dedup_check.len(),
        all_rows.len(),
        "found duplicate rows across pages"
    );
}

/// Mirror of the pin test for `history_system`: sentinel row of a resource
/// type that already appears in the corpus, at the oldest timestamp, no
/// `data` field.
#[tokio::test]
async fn mongodb_history_system_does_not_read_rows_outside_the_page() {
    let Some(backend) = create_backend("history_system_page_bounds").await else {
        eprintln!(
            "Skipping mongodb_history_system_does_not_read_rows_outside_the_page (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-history-system-page-bounds");

    // 5 Patients + 5 Observations, 3 versions each = 30 rows.
    for i in 0..5usize {
        let id = format!("sys-pat-{i}");
        let v1 = backend
            .seed_create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": id, "name": [{"family": "X"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let v2 = backend
            .seed_update(
                &tenant,
                &v1,
                json!({"resourceType": "Patient", "id": id, "name": [{"family": "Y"}]}),
            )
            .await
            .unwrap();
        backend
            .seed_update(
                &tenant,
                &v2,
                json!({"resourceType": "Patient", "id": id, "name": [{"family": "Z"}]}),
            )
            .await
            .unwrap();
    }
    seed_type_history_corpus(&backend, &tenant, 5).await;

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let database = client.database(&backend.config().database_name);
    let history: Collection<Document> = database.collection("resource_history");

    // Deterministic, distinct timestamps across all 30 rows: Patients get
    // k = 0..14, Observations get k = 15..29 (so ordering is unambiguous by
    // timestamp alone; resource_type/id tie-break is covered by the type
    // history companion test).
    let base_millis = chrono::Utc::now().timestamp_millis() - 1_000_000;
    let mut expected: Vec<(String, String, String)> = Vec::new();
    let mut k = 0i64;
    for i in 0..5usize {
        for v in 1..=3usize {
            let id = format!("sys-pat-{i}");
            stamp_history_last_updated(
                &history,
                &tenant,
                "Patient",
                &id,
                &v.to_string(),
                history_ts(base_millis, k),
            )
            .await;
            expected.push(("Patient".to_string(), id, v.to_string()));
            k += 1;
        }
    }
    for i in 0..5usize {
        for v in 1..=3usize {
            let id = format!("hist-obs-{i}");
            stamp_history_last_updated(
                &history,
                &tenant,
                "Observation",
                &id,
                &v.to_string(),
                history_ts(base_millis, k),
            )
            .await;
            expected.push(("Observation".to_string(), id, v.to_string()));
            k += 1;
        }
    }
    expected.reverse(); // newest (highest k) first

    history
        .insert_one(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": "Patient",
            "id": "sentinel-1053-system",
            "version_id": "1",
            "last_updated": history_ts(base_millis, -1000),
            "is_deleted": false,
            "fhir_version": "R4",
        })
        .await
        .expect("failed to insert sentinel history row");

    let params = HistoryParams::new().count(10).include_deleted(true);
    let page1 = backend
        .history_system(&tenant, &params)
        .await
        .expect("history_system must not read past the requested page");
    assert_eq!(page1.items.len(), 10);
    let page1_keys: Vec<(String, String, String)> = page1
        .items
        .iter()
        .map(|e| {
            (
                e.resource.resource_type().to_string(),
                e.resource.id().to_string(),
                e.resource.version_id().to_string(),
            )
        })
        .collect();
    assert_eq!(page1_keys, expected[0..10]);
    assert!(page1.page_info.has_next);

    let wide_params = HistoryParams::new().count(100).include_deleted(true);
    let err = backend
        .history_system(&tenant, &wide_params)
        .await
        .expect_err("a window reaching the sentinel must surface its missing payload");
    assert!(
        format!("{err}").contains("Missing history payload"),
        "expected a missing-payload error"
    );
}

/// Scale-free plan guard: the winning plan for the *first* (no-cursor) page
/// must be a bounded index walk — sort and limit pushed to MongoDB, no
/// blocking in-memory SORT stage, and keys/docs examined bounded by
/// `_count`, not by the size of the corpus. Per code review: on a tiny
/// corpus the cursor-page query can legitimately choose a residual-filter
/// plan whose keysExamined scale with the cursor's rank rather than just
/// `_count` (still O(rank + count), still non-blocking) — so this test only
/// asserts the hard bound on the first page, where no cursor predicate is
/// involved and the index alone must satisfy the whole query.
#[tokio::test]
async fn mongodb_history_type_plan_is_a_bounded_index_walk() {
    let Some(backend) = create_backend("history_plan_guard").await else {
        eprintln!(
            "Skipping mongodb_history_type_plan_is_a_bounded_index_walk (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-history-plan-guard");

    seed_type_history_corpus(&backend, &tenant, 10).await; // 30 rows

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let db_name = backend.config().database_name.clone();
    let database = client.database(&db_name);

    if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
        eprintln!(
            "Skipping mongodb_history_type_plan_is_a_bounded_index_walk plan assertions: \
             {{profile: 2}} was refused ({e})"
        );
        return;
    }

    let params = HistoryParams::new().count(10).include_deleted(true);
    backend
        .history_type(&tenant, "Observation", &params)
        .await
        .expect("history_type must succeed");

    let _ = database.run_command(doc! { "profile": 0_i32 }).await;

    let profile: Collection<Document> = database.collection("system.profile");
    let opts = mongodb::options::FindOptions::builder()
        .sort(doc! { "ts": -1_i32 })
        .limit(20)
        .build();
    let mut cursor = profile
        .find(doc! {
            "ns": format!("{db_name}.resource_history"),
            "op": "query",
            "command.find": "resource_history",
        })
        .with_options(opts)
        .await
        .expect("failed to query system.profile");

    // Only the newest matching entry is of interest, so advance once rather
    // than looping (a `while` with an unconditional `break` trips
    // `clippy::never_loop`, which CI denies).
    let entry: Option<Document> = if cursor
        .advance()
        .await
        .expect("failed to advance profile cursor")
    {
        Some(
            cursor
                .deserialize_current()
                .expect("failed to deserialize profile entry"),
        )
    } else {
        None
    };
    let entry = entry.expect("expected a profiled find on resource_history");

    let command = entry
        .get_document("command")
        .expect("profile entry missing command");
    assert_eq!(
        command.get_document("sort").ok(),
        Some(&doc! { "last_updated": -1_i32, "id": -1_i32 })
    );
    let limit = command
        .get_i32("limit")
        .map(i64::from)
        .or_else(|_| command.get_i64("limit"))
        .expect("command missing limit");
    assert_eq!(limit, 11);

    // On MongoDB 5.0 `hasSortStage` is simply absent when there is no sort
    // stage — must not unwrap a missing field as an error.
    let has_sort_stage = entry.get_bool("hasSortStage").unwrap_or(false);
    assert!(
        !has_sort_stage,
        "expected no blocking sort stage on the first page"
    );

    let docs_examined = entry
        .get_i64("docsExamined")
        .or_else(|_| entry.get_i32("docsExamined").map(i64::from));
    let keys_examined = entry
        .get_i64("keysExamined")
        .or_else(|_| entry.get_i32("keysExamined").map(i64::from));
    if let Ok(d) = docs_examined {
        assert!(
            d <= 11,
            "docsExamined {d} exceeds count+1 (11) on the first page"
        );
    }
    if let Ok(k) = keys_examined {
        assert!(
            k <= 11,
            "keysExamined {k} exceeds count+1 (11) on the first page"
        );
    }

    let plan_summary = entry.get_str("planSummary").unwrap_or_default();
    assert!(
        plan_summary.contains("IXSCAN"),
        "expected an IXSCAN plan, got: {plan_summary}"
    );

    // Rebuild the inner find command from exactly what the server recorded
    // (command also carries $db/lsid/$readPreference, which explain rejects).
    let mut inner = Document::new();
    for key in ["find", "filter", "sort", "limit", "projection"] {
        if let Some(v) = command.get(key) {
            inner.insert(key, v.clone());
        }
    }
    let explain = database
        .run_command(doc! { "explain": inner, "verbosity": "executionStats" })
        .await
        .expect("explain of the recorded find command failed");

    let stats = explain
        .get_document("executionStats")
        .expect("explain missing executionStats");
    let total_keys = stats
        .get_i64("totalKeysExamined")
        .or_else(|_| stats.get_i32("totalKeysExamined").map(i64::from))
        .unwrap();
    let total_docs = stats
        .get_i64("totalDocsExamined")
        .or_else(|_| stats.get_i32("totalDocsExamined").map(i64::from))
        .unwrap();
    assert!(
        total_keys <= 11,
        "explain totalKeysExamined {total_keys} exceeds 11"
    );
    assert!(
        total_docs <= 11,
        "explain totalDocsExamined {total_docs} exceeds 11"
    );

    // Only the *winning* plan matters here. `explain` also carries
    // `queryPlanner.rejectedPlans` — other candidates the multi-planner
    // tried and discarded (e.g. via idx_history_identity), several of which
    // legitimately contain their own SORT stage. Scanning the whole explain
    // document (including rejected plans) would false-positive on those, so
    // only the winning plan tree is searched for a blocking SORT.
    let winning_plan = explain
        .get_document("queryPlanner")
        .expect("explain missing queryPlanner")
        .get_document("winningPlan")
        .expect("explain missing winningPlan");
    assert!(
        !contains_stage_named(winning_plan, "SORT"),
        "winning plan contains a blocking SORT stage: {winning_plan:?}"
    );
    let mut index_names = Vec::new();
    collect_index_names(winning_plan, &mut index_names);
    assert!(
        index_names.iter().any(|n| n == "idx_history_type_updated"),
        "expected idx_history_type_updated in the winning plan, got: {index_names:?}"
    );
}

/// Recursively searches a BSON document for a nested `"stage"` field equal
/// exactly to `name` (case-sensitive). Used to assert the *absence* of a
/// blocking `SORT` stage without false-positiving on the non-blocking
/// `SORT_MERGE`.
fn contains_stage_named(doc: &Document, name: &str) -> bool {
    if doc.get_str("stage").map(|s| s == name).unwrap_or(false) {
        return true;
    }
    for (_, v) in doc.iter() {
        match v {
            mongodb::bson::Bson::Document(d) => {
                if contains_stage_named(d, name) {
                    return true;
                }
            }
            mongodb::bson::Bson::Array(arr) => {
                for item in arr {
                    if let mongodb::bson::Bson::Document(d) = item {
                        if contains_stage_named(d, name) {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// Recursively collects every `"indexName"` field found anywhere in a BSON
/// document (explain output nests it under queryPlanner/winningPlan/inputStages).
fn collect_index_names(doc: &Document, out: &mut Vec<String>) {
    if let Ok(name) = doc.get_str("indexName") {
        out.push(name.to_string());
    }
    for (_, v) in doc.iter() {
        match v {
            mongodb::bson::Bson::Document(d) => collect_index_names(d, out),
            mongodb::bson::Bson::Array(arr) => {
                for item in arr {
                    if let mongodb::bson::Bson::Document(d) = item {
                        collect_index_names(d, out);
                    }
                }
            }
            _ => {}
        }
    }
}

/// #2603: checks that MongoDB serves the orders `(last_updated 1, id 1)` and
/// `(last_updated -1, id -1)` straight from `idx_resources_type_scan`, with
/// and without a cursor predicate, with no blocking SORT stage. The sort
/// documents are written by hand here, so this does NOT exercise the
/// backend's own sort; that is pinned by the unit test
/// `last_updated_sort_document_id_follows_the_sort_direction`.
#[tokio::test]
async fn mongodb_last_updated_ascending_page_uses_type_scan_without_sort() {
    let Some(backend) = create_backend("last_updated_asc_plan").await else {
        eprintln!(
            "Skipping mongodb_last_updated_ascending_page_uses_type_scan_without_sort (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-last-updated-asc-plan");
    create_cursor_paging_patients(&backend, &tenant, 9).await;

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let database = client.database(&backend.config().database_name);

    let base = doc! {
        "tenant_id": tenant.tenant_id().as_str(),
        "resource_type": "Patient",
        "is_deleted": false,
    };
    let mut with_cursor = base.clone();
    with_cursor.insert(
        "$or",
        vec![
            mongodb::bson::Bson::Document(
                doc! { "last_updated": { "$gt": mongodb::bson::DateTime::from_millis(0) } },
            ),
            mongodb::bson::Bson::Document(
                doc! { "last_updated": mongodb::bson::DateTime::from_millis(0), "id": { "$gt": "cp-1" } },
            ),
        ],
    );

    for (label, filter) in [("first page", base), ("cursor page", with_cursor)] {
        for sort in [
            doc! { "last_updated": 1_i32, "id": 1_i32 },
            doc! { "last_updated": -1_i32, "id": -1_i32 },
        ] {
            let explain = database
                .run_command(doc! {
                    "explain": {
                        "find": "resources",
                        "filter": filter.clone(),
                        "sort": sort.clone(),
                        "limit": 21_i32,
                    },
                    "verbosity": "queryPlanner",
                })
                .await
                .expect("explain failed");
            let winning_plan = explain
                .get_document("queryPlanner")
                .and_then(|q| q.get_document("winningPlan"))
                .expect("explain missing winningPlan");
            assert!(
                !contains_stage_named(winning_plan, "SORT"),
                "{label} {sort:?}: winning plan has a blocking SORT: {winning_plan:?}"
            );
            let mut index_names = Vec::new();
            collect_index_names(winning_plan, &mut index_names);
            assert!(
                index_names.iter().any(|n| n == "idx_resources_type_scan"),
                "{label} {sort:?}: expected idx_resources_type_scan, got {index_names:?}"
            );
        }
    }
}

#[tokio::test]
async fn mongodb_integration_history_delete_trial_use_not_supported() {
    let Some(backend) = create_backend("history_delete_not_supported").await else {
        eprintln!(
            "Skipping mongodb_integration_history_delete_trial_use_not_supported (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-history-not-supported");

    let created = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-history-delete",
                "name": [{"family": "TrialUse"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let delete_all_history = backend
        .delete_instance_history(&tenant, "Patient", created.id())
        .await;

    assert!(matches!(
        delete_all_history,
        Err(StorageError::Backend(
            BackendError::UnsupportedCapability { .. }
        ))
    ));

    let delete_single_version = backend
        .delete_version(&tenant, "Patient", created.id(), "1")
        .await;

    assert!(matches!(
        delete_single_version,
        Err(StorageError::Backend(
            BackendError::UnsupportedCapability { .. }
        ))
    ));
}

#[tokio::test]
async fn mongodb_integration_contained_search() {
    use helios_persistence::types::{ContainedMode, ContainedReturn};

    let Some(backend) = create_backend_with_full_registry("contained_search").await else {
        eprintln!(
            "Skipping mongodb_integration_contained_search (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-contained");

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs1",
                "status": "final",
                "code": { "coding": [{ "system": "http://loinc.org", "code": "1234-5" }] },
                "subject": { "reference": "#p1" },
                "contained": [{
                    "resourceType": "Patient",
                    "id": "p1",
                    "name": [{ "family": "Smith", "given": ["Contained"] }],
                    "gender": "male"
                }]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({ "resourceType": "Patient", "id": "top1", "name": [{ "family": "Smith" }] }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let name_query = |mode: ContainedMode, ret: ContainedReturn| {
        let mut q = SearchQuery::new("Patient");
        q.contained = mode;
        q.contained_return = ret;
        q.parameters.push(SearchParameter {
            name: "name".to_string(),
            param_type: SearchParamType::String,
            modifier: None,
            values: vec![SearchValue::eq("Smith")],
            chain: vec![],
            components: vec![],
        });
        q
    };

    // Default (_contained=off): only the top-level Patient.
    let off = backend
        .search(
            &tenant,
            &name_query(ContainedMode::Off, ContainedReturn::Container),
        )
        .await
        .unwrap();
    let off_urls: Vec<String> = off.resources.items.iter().map(|r| r.url()).collect();
    assert_eq!(off_urls, vec!["Patient/top1"]);

    // _contained=true: the container is returned.
    let on = backend
        .search(
            &tenant,
            &name_query(ContainedMode::On, ContainedReturn::Container),
        )
        .await
        .unwrap();
    let on_urls: Vec<String> = on.resources.items.iter().map(|r| r.url()).collect();
    assert_eq!(on_urls, vec!["Observation/obs1"]);

    // _containedType=contained: the contained Patient itself.
    let contained = backend
        .search(
            &tenant,
            &name_query(ContainedMode::On, ContainedReturn::Contained),
        )
        .await
        .unwrap();
    assert_eq!(contained.resources.items.len(), 1);
    assert_eq!(contained.resources.items[0].resource_type(), "Patient");
    assert_eq!(contained.resources.items[0].id(), "p1");

    // _contained=both: top-level + container.
    let both = backend
        .search(
            &tenant,
            &name_query(ContainedMode::Both, ContainedReturn::Container),
        )
        .await
        .unwrap();
    let mut both_urls: Vec<String> = both.resources.items.iter().map(|r| r.url()).collect();
    both_urls.sort();
    assert_eq!(both_urls, vec!["Observation/obs1", "Patient/top1"]);
}

#[tokio::test]
async fn mongodb_integration_contained_rows_are_written_to_their_own_collection() {
    let Some(backend) = create_backend_with_full_registry("contained_rows_split").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-contained-split");
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "holder", "status": "final",
                "code": { "coding": [{ "system": "http://loinc.org", "code": "OWN" }] },
                "subject": { "reference": "#p" },
                "contained": [{ "resourceType": "Patient", "id": "p", "name": [{ "family": "Inner" }] }]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    let own = db.collection::<Document>("search_index");
    let contained = db.collection::<Document>("search_index_contained");
    let key = doc! { "tenant_id": "tenant-contained-split", "resource_type": "Observation", "resource_id": "holder" };
    assert!(
        own.count_documents(key.clone()).await.unwrap() > 0,
        "own rows in search_index"
    );
    assert_eq!(
        own.count_documents(doc! { "is_contained": true })
            .await
            .unwrap(),
        0,
        "no contained row may land in search_index"
    );
    let inner = contained
        .find_one(doc! { "tenant_id": "tenant-contained-split", "contained_type": "Patient", "param_name": "name" })
        .await
        .unwrap()
        .expect("contained row in search_index_contained");
    assert_eq!(inner.get_str("resource_type"), Ok("Observation"));
    assert_eq!(inner.get_str("resource_id"), Ok("holder"));
    assert_eq!(inner.get_str("contained_local_id"), Ok("p"));
    assert!(
        !inner.contains_key("is_contained"),
        "is_contained is implied by the collection"
    );
}

/// Seeds `n` Observations, each containing a Patient named Smith, under ids
/// `obs-<i>` with contained local id `p`.
async fn seed_contained_smiths(backend: &MongoBackend, tenant: &TenantContext, n: usize) {
    for i in 0..n {
        backend
            .seed_create(
                tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": format!("obs-{i:02}"), "status": "final",
                    "code": { "coding": [{ "code": "1234-5" }] },
                    "subject": { "reference": "#p" },
                    "contained": [{ "resourceType": "Patient", "id": "p", "name": [{ "family": "Smith" }] }]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
}

fn contained_name_query(
    mode: helios_persistence::types::ContainedMode,
    count: u32,
    offset: u32,
    total: bool,
) -> SearchQuery {
    use helios_persistence::types::ContainedReturn;
    let mut q = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "name".into(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq("Smith")],
        chain: vec![],
        components: vec![],
    });
    q.contained = mode;
    q.contained_return = ContainedReturn::Container;
    q.count = Some(count);
    q.offset = Some(offset);
    q.total = if total {
        Some(TotalMode::Accurate)
    } else {
        None
    };
    q
}

#[tokio::test]
async fn mongodb_integration_contained_search_pages_on_the_server() {
    use futures::stream::TryStreamExt;
    use helios_persistence::types::ContainedMode;
    let Some(backend) = create_backend_with_full_registry("contained_paging").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-contained-paging");
    seed_contained_smiths(&backend, &tenant, 7).await;

    let page = |offset: u32| contained_name_query(ContainedMode::On, 3, offset, true);

    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    if db.run_command(doc! { "profile": 2_i32 }).await.is_ok() {
        let _ = backend.search(&tenant, &page(0)).await.unwrap();
        let _ = db.run_command(doc! { "profile": 0_i32 }).await;
        let reads = db
            .collection::<Document>("system.profile")
            .count_documents(doc! { "ns": format!("{}.resources", db.name()), "op": "query" })
            .await
            .unwrap();
        assert_eq!(
            reads, 1,
            "containers for one page must be fetched in a single find, not one read() per match"
        );
        let agg = db
            .collection::<Document>("system.profile")
            .find(doc! {
                "ns": format!("{}.search_index_contained", db.name()),
                "command.aggregate": "search_index_contained",
            })
            .await
            .unwrap()
            .try_collect::<Vec<Document>>()
            .await
            .unwrap();
        assert!(
            !agg.is_empty(),
            "the contained pipeline must run as an aggregate on search_index_contained"
        );
        // `planSummary` on this server carries only the winning plan's key
        // pattern, never the index name (see `mongodb_history_type_plan_is_a_bounded_index_walk`),
        // so the index name is confirmed via `explain` instead: rebuild the
        // aggregate command from exactly what the server recorded (`command`
        // also carries $db/lsid/$readPreference, which explain rejects) and
        // look for `idx_search_contained` in the winning plan.
        for op in &agg {
            let command = op
                .get_document("command")
                .expect("profile entry missing command");
            let mut inner = Document::new();
            for key in ["aggregate", "pipeline", "cursor"] {
                if let Some(v) = command.get(key) {
                    inner.insert(key, v.clone());
                }
            }
            let explain = db
                .run_command(doc! { "explain": inner, "verbosity": "queryPlanner" })
                .await
                .expect("explain of the recorded aggregate command failed");
            let mut index_names = Vec::new();
            collect_index_names(&explain, &mut index_names);
            assert!(
                index_names.iter().any(|n| n == "idx_search_contained"),
                "contained pipeline must use idx_search_contained, got: {index_names:?}"
            );
        }
    }

    let p0 = backend.search(&tenant, &page(0)).await.unwrap();
    let p1 = backend.search(&tenant, &page(3)).await.unwrap();
    let p2 = backend.search(&tenant, &page(6)).await.unwrap();
    let ids = |r: &helios_persistence::core::SearchResult| {
        r.resources
            .items
            .iter()
            .map(|x| x.id().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&p0), vec!["obs-00", "obs-01", "obs-02"]);
    assert_eq!(ids(&p1), vec!["obs-03", "obs-04", "obs-05"]);
    assert_eq!(ids(&p2), vec!["obs-06"]);
    assert_eq!(p0.total, Some(7));
    assert_eq!(p2.total, Some(7));
    // Without _total, no count is computed.
    let no_total = backend
        .search(
            &tenant,
            &contained_name_query(ContainedMode::On, 3, 0, false),
        )
        .await
        .unwrap();
    assert_eq!(no_total.total, None);
}

/// #1059 review F1: `_containedType=container` (the default) groups by the
/// container alone, so a container with multiple internal matches is one
/// slot in the page and one count in the total — not one per internal match.
#[tokio::test]
async fn mongodb_integration_contained_container_with_two_matches_counts_once() {
    use helios_persistence::types::{ContainedMode, ContainedReturn};
    let Some(backend) = create_backend_with_full_registry("contained_container_counts_once").await
    else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-contained-counts-once");

    // Two contained Patients named Smith in one Observation.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "obs-two", "status": "final",
                "subject": { "reference": "#p1" },
                "contained": [
                    { "resourceType": "Patient", "id": "p1", "name": [{ "family": "Smith" }] },
                    { "resourceType": "Patient", "id": "p2", "name": [{ "family": "Smith" }] }
                ]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    // One contained Patient named Smith in a second Observation.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "obs-one", "status": "final",
                "subject": { "reference": "#p3" },
                "contained": [
                    { "resourceType": "Patient", "id": "p3", "name": [{ "family": "Smith" }] }
                ]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // _containedType=container (default): one slot per container, total counts containers.
    let page0 = backend
        .search(
            &tenant,
            &contained_name_query(ContainedMode::On, 1, 0, true),
        )
        .await
        .unwrap();
    let urls: Vec<String> = page0.resources.items.iter().map(|x| x.url()).collect();
    assert_eq!(urls, vec!["Observation/obs-one"]);
    assert_eq!(page0.total, Some(2));

    let page1 = backend
        .search(
            &tenant,
            &contained_name_query(ContainedMode::On, 1, 1, true),
        )
        .await
        .unwrap();
    let urls: Vec<String> = page1.resources.items.iter().map(|x| x.url()).collect();
    assert_eq!(
        urls,
        vec!["Observation/obs-two"],
        "offset 1 returns the other container"
    );

    // _containedType=contained: one slot per contained entity (3: p1, p2, p3).
    let mut q = contained_name_query(ContainedMode::On, 10, 0, true);
    q.contained_return = ContainedReturn::Contained;
    let contained = backend.search(&tenant, &q).await.unwrap();
    assert_eq!(contained.resources.items.len(), 3);
    assert_eq!(contained.total, Some(3));
    let mut ids: Vec<String> = contained
        .resources
        .items
        .iter()
        .map(|x| x.id().to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["p1", "p2", "p3"]);
}

/// #1059 review N1: a multi-parameter AND must hold within one contained
/// entity, not across every entity a container happens to hold.
#[tokio::test]
async fn mongodb_integration_contained_multi_parameter_and_is_per_contained_entity() {
    use helios_persistence::types::{ContainedMode, ContainedReturn};
    let Some(backend) = create_backend_with_full_registry("contained_multi_param_per_entity").await
    else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-contained-multi-param");

    // `split`: the two conditions (name=Smith, gender=male) are each
    // satisfied, but by DIFFERENT contained Patients — must NOT match.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "split", "status": "final",
                "subject": { "reference": "#a" },
                "contained": [
                    { "resourceType": "Patient", "id": "a", "name": [{ "family": "Smith" }], "gender": "female" },
                    { "resourceType": "Patient", "id": "b", "name": [{ "family": "Jones" }], "gender": "male" }
                ]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    // `whole`: one contained Patient satisfies BOTH conditions — must match.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "whole", "status": "final",
                "subject": { "reference": "#c" },
                "contained": [
                    { "resourceType": "Patient", "id": "c", "name": [{ "family": "Smith" }], "gender": "male" }
                ]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let query = |contained_return: ContainedReturn| {
        let mut q = SearchQuery::new("Patient")
            .with_parameter(SearchParameter {
                name: "name".into(),
                param_type: SearchParamType::String,
                modifier: None,
                values: vec![SearchValue::eq("Smith")],
                chain: vec![],
                components: vec![],
            })
            .with_parameter(SearchParameter {
                name: "gender".into(),
                param_type: SearchParamType::Token,
                modifier: None,
                values: vec![SearchValue::eq("male")],
                chain: vec![],
                components: vec![],
            });
        q.contained = ContainedMode::On;
        q.contained_return = contained_return;
        q.total = Some(TotalMode::Accurate);
        q
    };

    // Container return: only `whole`, never `split`.
    let r = backend
        .search(&tenant, &query(ContainedReturn::Container))
        .await
        .unwrap();
    let urls: Vec<String> = r.resources.items.iter().map(|x| x.url()).collect();
    assert_eq!(urls, vec!["Observation/whole"]);
    assert_eq!(r.total, Some(1));

    // Contained return: only Patient `c`, the one entity that actually
    // matches both parameters.
    let r = backend
        .search(&tenant, &query(ContainedReturn::Contained))
        .await
        .unwrap();
    assert_eq!(r.resources.items.len(), 1);
    assert_eq!(r.resources.items[0].id(), "c");
}

#[tokio::test]
async fn mongodb_integration_contained_both_pages_across_the_top_level_boundary() {
    use helios_persistence::types::ContainedMode;
    let Some(backend) = create_backend_with_full_registry("contained_both_paging").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-contained-both");
    for i in 0..2 {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({ "resourceType": "Patient", "id": format!("top-{i}"), "name": [{ "family": "Smith" }] }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    seed_contained_smiths(&backend, &tenant, 7).await;

    let ids = |r: &helios_persistence::core::SearchResult| {
        r.resources
            .items
            .iter()
            .map(|x| x.url())
            .collect::<Vec<_>>()
    };
    // Page of 5 from offset 0: both top-level Patients, then the first three containers.
    // The top-level portion inherits the standard search's newest-first
    // default (`last_updated`/`id` desc, so `top-1` before `top-0`) while the
    // contained portion is sorted by container key (`obs-00`, `obs-01`, ...).
    let r = backend
        .search(
            &tenant,
            &contained_name_query(ContainedMode::Both, 5, 0, true),
        )
        .await
        .unwrap();
    assert_eq!(
        ids(&r),
        vec![
            "Patient/top-1",
            "Patient/top-0",
            "Observation/obs-00",
            "Observation/obs-01",
            "Observation/obs-02"
        ]
    );
    assert_eq!(r.total, Some(9));
    // Offset 5 lands inside the contained set: contained offset 3.
    let r = backend
        .search(
            &tenant,
            &contained_name_query(ContainedMode::Both, 5, 5, true),
        )
        .await
        .unwrap();
    assert_eq!(
        ids(&r),
        vec![
            "Observation/obs-03",
            "Observation/obs-04",
            "Observation/obs-05",
            "Observation/obs-06"
        ]
    );
    // Offset 1 straddles: one top-level, four containers. Skipping the first
    // (newest-first) top-level item leaves `top-0`.
    let r = backend
        .search(
            &tenant,
            &contained_name_query(ContainedMode::Both, 5, 1, false),
        )
        .await
        .unwrap();
    assert_eq!(
        ids(&r),
        vec![
            "Patient/top-0",
            "Observation/obs-00",
            "Observation/obs-01",
            "Observation/obs-02",
            "Observation/obs-03"
        ]
    );
}

/// #1160: a standard search must not match a container through a same-type
/// contained resource; `_contained=true` must, and `both` must return it once.
#[tokio::test]
async fn mongodb_integration_standard_search_ignores_same_type_contained_values() {
    use helios_persistence::types::{ContainedMode, ContainedReturn};
    let Some(backend) = create_backend_with_full_registry("same_type_contained").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-same-type-contained");
    // The holder's only `code = X` lives inside a contained Observation.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "holder", "status": "final",
                "code": { "coding": [{ "system": "http://loinc.org", "code": "OUTER" }] },
                "contained": [{
                    "resourceType": "Observation", "id": "inner", "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "X" }] }
                }]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let mut q = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code".into(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("X")],
        chain: vec![],
        components: vec![],
    });
    let r = backend.search(&tenant, &q).await.unwrap();
    assert!(
        r.resources.items.is_empty(),
        "standard search matched through a contained value: {:?}",
        r.resources
            .items
            .iter()
            .map(|x| x.url())
            .collect::<Vec<_>>()
    );
    assert_eq!(backend.search_count(&tenant, &q).await.unwrap(), 0);

    q.contained = ContainedMode::On;
    q.contained_return = ContainedReturn::Container;
    let r = backend.search(&tenant, &q).await.unwrap();
    assert_eq!(
        r.resources
            .items
            .iter()
            .map(|x| x.url())
            .collect::<Vec<_>>(),
        vec!["Observation/holder"]
    );

    q.contained = ContainedMode::Both;
    let r = backend.search(&tenant, &q).await.unwrap();
    assert_eq!(
        r.resources
            .items
            .iter()
            .map(|x| x.url())
            .collect::<Vec<_>>(),
        vec!["Observation/holder"]
    );
}

/// Cross-type containment is unchanged: the Observation is found as the
/// container of a Patient match only under `_contained`.
#[tokio::test]
async fn mongodb_integration_cross_type_contained_search_still_returns_the_container() {
    use helios_persistence::types::{ContainedMode, ContainedReturn};
    let Some(backend) = create_backend_with_full_registry("cross_type_contained").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-cross-type-contained");
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "obs", "status": "final",
                "subject": { "reference": "#p" },
                "contained": [{ "resourceType": "Patient", "id": "p", "name": [{ "family": "Crosstype" }] }]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let mut q = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "name".into(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq("Crosstype")],
        chain: vec![],
        components: vec![],
    });
    assert!(
        backend
            .search(&tenant, &q)
            .await
            .unwrap()
            .resources
            .items
            .is_empty()
    );
    q.contained = ContainedMode::On;
    q.contained_return = ContainedReturn::Container;
    let r = backend.search(&tenant, &q).await.unwrap();
    assert_eq!(
        r.resources
            .items
            .iter()
            .map(|x| x.url())
            .collect::<Vec<_>>(),
        vec!["Observation/obs"]
    );
}

#[tokio::test]
async fn mongodb_integration_contained_both_dedupes_a_container_that_is_also_a_top_level_match() {
    use helios_persistence::types::{ContainedMode, ContainedReturn};
    let Some(backend) = create_backend_with_full_registry("contained_both_dedupe").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-contained-dedupe");
    // (a) A top-level Patient match that is ALSO the container of a
    // contained match: its own name is Smith and it contains another
    // Patient named Smith. Before #1160 every same-type container was a
    // top-level match through its contained rows, so this case was not a
    // real dedupe.
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient", "id": "dual", "name": [{ "family": "Smith" }],
                "contained": [{ "resourceType": "Patient", "id": "inner", "name": [{ "family": "Smith" }] }]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    // (b) An Observation that matches only through the contained path: the
    // top-level search is for type Patient and never sees Observation-typed
    // index rows, so this container is invisible to the top-level portion.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "obs-holder", "status": "final",
                "subject": { "reference": "#p" },
                "contained": [{ "resourceType": "Patient", "id": "p", "name": [{ "family": "Smith" }] }]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    // (c) A non-match, to prove filtering.
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({ "resourceType": "Patient", "id": "plain", "name": [{ "family": "Jones" }] }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let mut q = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "name".into(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq("Smith")],
        chain: vec![],
        components: vec![],
    });
    q.contained = ContainedMode::Both;
    q.contained_return = ContainedReturn::Container;
    q.count = Some(10);
    q.total = Some(TotalMode::Accurate);
    let r = backend.search(&tenant, &q).await.unwrap();
    let urls: Vec<String> = r.resources.items.iter().map(|x| x.url()).collect();
    // `dual` appears once (top-level first, deduped out of the contained
    // portion); `obs-holder` only ever surfaces via the contained portion.
    assert_eq!(
        urls,
        vec!["Patient/dual", "Observation/obs-holder"],
        "dual must appear once, top-level first"
    );
    // The overlap contributes once to both the result set and its count.
    assert_eq!(r.total, Some(2));
    assert_eq!(backend.search_count(&tenant, &q).await.unwrap(), 2);

    // Paging across the top-level/contained boundary must not return the
    // overlapping container again or leave an empty slot on the second page.
    q.count = Some(1);
    for (offset, expected) in [
        (0, vec!["Patient/dual"]),
        (1, vec!["Observation/obs-holder"]),
        (2, vec![]),
    ] {
        q.offset = Some(offset);
        let page = backend.search(&tenant, &q).await.unwrap();
        assert_eq!(
            page.resources
                .items
                .iter()
                .map(|x| x.url())
                .collect::<Vec<_>>(),
            expected,
            "unexpected page at offset {offset}"
        );
        assert_eq!(page.total, Some(2), "wrong total at offset {offset}");
    }
}

#[tokio::test]
async fn mongodb_integration_search_quantity() {
    let Some(backend) = create_backend_with_full_registry("search_quantity").await else {
        eprintln!(
            "Skipping mongodb_integration_search_quantity (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-quantity");

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-weight",
                "status": "final",
                "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7" }] },
                "valueQuantity": { "value": 72.5, "unit": "kg", "system": "http://unitsofmeasure.org" }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let query = |prefix: SearchPrefix, value: &str| {
        SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "value-quantity".to_string(),
            param_type: SearchParamType::Quantity,
            modifier: None,
            values: vec![SearchValue::new(prefix, value)],
            chain: vec![],
            components: vec![],
        })
    };

    // ge70 matches (72.5 >= 70).
    let result = backend
        .search(&tenant, &query(SearchPrefix::Ge, "70"))
        .await
        .unwrap();
    assert_eq!(
        result.resources.items.len(),
        1,
        "value-quantity ge70 → 1 hit"
    );
    assert_eq!(result.resources.items[0].id(), "obs-weight");

    // ge100 does not match.
    let result = backend
        .search(&tenant, &query(SearchPrefix::Ge, "100"))
        .await
        .unwrap();
    assert!(result.resources.items.is_empty(), "ge100 → no hit");

    // Quantity with a matching unit code.
    let result = backend
        .search(
            &tenant,
            &query(SearchPrefix::Ge, "70|http://unitsofmeasure.org|kg"),
        )
        .await
        .unwrap();
    assert_eq!(result.resources.items.len(), 1, "ge70 with kg unit → 1 hit");

    // Non-matching unit code excludes.
    let result = backend
        .search(
            &tenant,
            &query(SearchPrefix::Ge, "70|http://unitsofmeasure.org|lb"),
        )
        .await
        .unwrap();
    assert!(result.resources.items.is_empty(), "wrong unit → no hit");
}

/// #1011: `eq`/`ne` on quantity use the implicit-precision range derived
/// from the value's textual form, while `gt` compares against the exact
/// value — same weights (kg) as the SQLite/PostgreSQL/Elasticsearch
/// counterparts of this test.
#[tokio::test]
async fn mongodb_quantity_eq_ne_use_implicit_precision() {
    let Some(backend) = create_backend_with_full_registry("quantity_eq_ne_precision").await else {
        eprintln!(
            "Skipping mongodb_quantity_eq_ne_use_implicit_precision (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-quantity-eq-ne");

    const WEIGHTS: [(&str, f64); 4] = [
        ("obs-55-4", 55.4),
        ("obs-58-5", 58.5),
        ("obs-60-2", 60.2),
        ("obs-64-5", 64.5),
    ];
    for (id, weight) in WEIGHTS {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7" }] },
                    "valueQuantity": { "value": weight, "unit": "kg", "system": "http://unitsofmeasure.org" }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let query = |prefix: SearchPrefix, value: &str| {
        SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "value-quantity".to_string(),
            param_type: SearchParamType::Quantity,
            modifier: None,
            values: vec![SearchValue::new(prefix, value)],
            chain: vec![],
            components: vec![],
        })
    };

    async fn ids_for(
        backend: &MongoBackend,
        tenant: &TenantContext,
        query: SearchQuery,
    ) -> Vec<String> {
        let mut ids: Vec<String> = backend
            .search(tenant, &query)
            .await
            .unwrap()
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        ids.sort();
        ids
    }

    // eq60 -> [59.5, 60.5): only 60.2.
    let ids = ids_for(&backend, &tenant, query(SearchPrefix::Eq, "60")).await;
    assert_eq!(ids, vec!["obs-60-2"], "eq60 -> {{60.2}}");

    // eq60.0 -> [59.95, 60.05): empty, 60.2 falls outside the tighter range.
    let ids = ids_for(&backend, &tenant, query(SearchPrefix::Eq, "60.0")).await;
    assert!(ids.is_empty(), "eq60.0 -> {{}}, got {ids:?}");

    // eq60.2 -> [60.15, 60.25): only 60.2.
    let ids = ids_for(&backend, &tenant, query(SearchPrefix::Eq, "60.2")).await;
    assert_eq!(ids, vec!["obs-60-2"], "eq60.2 -> {{60.2}}");

    // ne60 -> outside [59.5, 60.5): everything but 60.2.
    let ids = ids_for(&backend, &tenant, query(SearchPrefix::Ne, "60")).await;
    assert_eq!(
        ids,
        vec!["obs-55-4", "obs-58-5", "obs-64-5"],
        "ne60 -> {{55.4, 58.5, 64.5}}"
    );

    // gt60 and gt60.0 compare against the exact value 60: both match 60.2 and 64.5.
    let ids = ids_for(&backend, &tenant, query(SearchPrefix::Gt, "60")).await;
    assert_eq!(ids, vec!["obs-60-2", "obs-64-5"], "gt60 -> {{60.2, 64.5}}");
    let ids = ids_for(&backend, &tenant, query(SearchPrefix::Gt, "60.0")).await;
    assert_eq!(
        ids,
        vec!["obs-60-2", "obs-64-5"],
        "gt60.0 -> {{60.2, 64.5}}"
    );
}

#[tokio::test]
async fn mongodb_integration_compartment_search() {
    // Compartment membership: a resource joins the Patient compartment if it
    // references the patient via ANY of the membership params (`subject` OR
    // `performer`). Resources for another patient must be excluded.
    use helios_persistence::types::CompartmentMembership;

    let Some(backend) = create_backend_with_full_registry("compartment_search").await else {
        eprintln!(
            "Skipping mongodb_integration_compartment_search (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-compartment");

    // In the compartment via `subject`.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-subject",
                "status": "final",
                "code": {"text": "hr"},
                "subject": {"reference": "Patient/p1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // In the compartment via the NON-first param `performer` only.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-performer",
                "status": "final",
                "code": {"text": "hr"},
                "subject": {"reference": "Patient/p2"},
                "performer": [{"reference": "Patient/p1"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Not in the compartment (references another patient).
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-other",
                "status": "final",
                "code": {"text": "hr"},
                "subject": {"reference": "Patient/p2"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let mut query = SearchQuery::new("Observation");
    query.compartment = Some(CompartmentMembership {
        params: vec!["subject".to_string(), "performer".to_string()],
        reference: "Patient/p1".to_string(),
    });

    let result = backend.search(&tenant, &query).await.unwrap();
    let ids: Vec<String> = result
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect();

    assert!(
        ids.contains(&"obs-subject".to_string()),
        "compartment must include the resource linked via `subject`"
    );
    assert!(
        ids.contains(&"obs-performer".to_string()),
        "compartment must include the resource linked via `performer`"
    );
    assert!(
        !ids.contains(&"obs-other".to_string()),
        "compartment must exclude resources of another patient"
    );
}

#[tokio::test]
async fn mongodb_integration_search_token_string_and_offset_pagination() {
    let Some(backend) = create_backend_with_full_registry("search_token_string").await else {
        eprintln!(
            "Skipping mongodb_integration_search_token_string_and_offset_pagination (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search");

    for (id, mrn, family) in [
        ("patient-search-1", "MRN-SEARCH-1", "Smith"),
        ("patient-search-2", "MRN-SEARCH-2", "Smiley"),
        ("patient-search-3", "MRN-SEARCH-3", "Jones"),
    ] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": id,
                    "identifier": [{"system": "http://hospital.org/mrn", "value": mrn}],
                    "name": [{"family": family}],
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let token_query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("http://hospital.org/mrn|MRN-SEARCH-1")],
        chain: vec![],
        components: vec![],
    });

    let token_result = backend.search(&tenant, &token_query).await.unwrap();
    assert_eq!(token_result.resources.items.len(), 1);
    assert_eq!(token_result.resources.items[0].id(), "patient-search-1");

    let mut string_query = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "name".to_string(),
            param_type: SearchParamType::String,
            modifier: None,
            values: vec![SearchValue::eq("Smi")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("_id"))
        .with_count(1);

    let first_page = backend.search(&tenant, &string_query).await.unwrap();
    assert_eq!(first_page.resources.items.len(), 1);
    assert!(first_page.resources.page_info.has_next);
    let first_id = first_page.resources.items[0].id().to_string();

    string_query.offset = Some(1);
    let second_page = backend.search(&tenant, &string_query).await.unwrap();
    assert_eq!(second_page.resources.items.len(), 1);
    assert_ne!(second_page.resources.items[0].id(), first_id);
}

#[tokio::test]
async fn mongodb_integration_search_cursor_pagination_roundtrip() {
    let Some(backend) = create_backend("search_cursor_roundtrip").await else {
        eprintln!(
            "Skipping mongodb_integration_search_cursor_pagination_roundtrip (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-cursor");

    for id in ["patient-cursor-1", "patient-cursor-2", "patient-cursor-3"] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": id,
                    "name": [{"family": format!("Cursor-{}", id)}],
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    let query = SearchQuery::new("Patient").with_count(1);

    let page1 = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(page1.resources.items.len(), 1);
    assert!(page1.resources.page_info.has_next);
    assert!(!page1.resources.page_info.has_previous);

    let first_id = page1.resources.items[0].id().to_string();
    let next_cursor = page1
        .resources
        .page_info
        .next_cursor
        .clone()
        .expect("first page should include next cursor");

    let page2 = backend
        .search(&tenant, &query.clone().with_cursor(next_cursor))
        .await
        .unwrap();

    assert_eq!(page2.resources.items.len(), 1);
    assert!(page2.resources.page_info.has_previous);
    let second_id = page2.resources.items[0].id().to_string();
    assert_ne!(second_id, first_id);

    let previous_cursor = page2
        .resources
        .page_info
        .previous_cursor
        .clone()
        .expect("second page should include previous cursor");

    let page_back = backend
        .search(&tenant, &query.with_cursor(previous_cursor))
        .await
        .unwrap();

    assert_eq!(page_back.resources.items.len(), 1);
    assert_eq!(page_back.resources.items[0].id(), first_id.as_str());
}

/// Creates Patients `cp-1..cp-n` (inclusive, `n <= 9`) in the given tenant.
///
/// The backend's default sort is `last_updated desc, id desc` and the ids are
/// created in ascending order, so the listing is `cp-n .. cp-1` even when two
/// creates share a millisecond.
async fn create_cursor_paging_patients(backend: &MongoBackend, tenant: &TenantContext, n: usize) {
    assert!(
        n <= 9,
        "single-digit ids keep lexical and creation order aligned"
    );
    for i in 1..=n {
        backend
            .seed_create(
                tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("cp-{i}"),
                    "name": [{"family": "CursorPaging"}]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
}

/// Collects the resource ids of a search result's page, in page order.
fn page_ids(result: &helios_persistence::core::SearchResult) -> Vec<String> {
    result
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect()
}

/// Follows `cursor` with the same query.
async fn follow(
    backend: &MongoBackend,
    tenant: &TenantContext,
    query: &SearchQuery,
    cursor: &Option<String>,
) -> helios_persistence::core::SearchResult {
    backend
        .search(
            tenant,
            &query
                .clone()
                .with_cursor(cursor.clone().expect("cursor should be present")),
        )
        .await
        .unwrap()
}

/// #1057: the issue's repro. Five Patients at `_count=2`, paged forward twice
/// and then back. The backward hop over-fetches a probe row, and dropping it
/// after the reverse (instead of before) shifted the window by one.
#[tokio::test]
async fn mongodb_integration_cursor_paging_backward_keeps_adjacent_rows() {
    let Some(backend) = create_backend("cursor_backward_adjacent").await else {
        eprintln!(
            "Skipping mongodb_integration_cursor_paging_backward_keeps_adjacent_rows (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-cursor-backward-adjacent");
    create_cursor_paging_patients(&backend, &tenant, 5).await;

    let query = SearchQuery::new("Patient").with_count(2);

    let page1 = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(page_ids(&page1), vec!["cp-5", "cp-4"]);

    let page2 = follow(
        &backend,
        &tenant,
        &query,
        &page1.resources.page_info.next_cursor,
    )
    .await;
    assert_eq!(page_ids(&page2), vec!["cp-3", "cp-2"]);

    let page3 = follow(
        &backend,
        &tenant,
        &query,
        &page2.resources.page_info.next_cursor,
    )
    .await;
    assert_eq!(page_ids(&page3), vec!["cp-1"]);
    assert!(!page3.resources.page_info.has_next);

    // The buggy code returned ["cp-4", "cp-3"] here.
    let back2 = follow(
        &backend,
        &tenant,
        &query,
        &page3.resources.page_info.previous_cursor,
    )
    .await;
    assert_eq!(page_ids(&back2), vec!["cp-3", "cp-2"]);
    assert!(back2.resources.page_info.has_previous);
    assert!(back2.resources.page_info.has_next);

    let back1 = follow(
        &backend,
        &tenant,
        &query,
        &back2.resources.page_info.previous_cursor,
    )
    .await;
    assert_eq!(page_ids(&back1), vec!["cp-5", "cp-4"]);
    assert!(!back1.resources.page_info.has_previous);
    assert!(back1.resources.page_info.previous_cursor.is_none());
    assert!(back1.resources.page_info.has_next);
}

/// Walks forward through 7 Patients 3 at a time, then all the way back via
/// `previous_cursor` and forward again (1 -> 2 -> 3 -> 2 -> 1 -> 2), asserting
/// identical page contents and flags on every hop. Mirrors the SQLite and
/// PostgreSQL round trips from #1079 (#1057).
#[tokio::test]
async fn mongodb_integration_cursor_paging_round_trip_previous() {
    let Some(backend) = create_backend("cursor_round_trip_previous").await else {
        eprintln!(
            "Skipping mongodb_integration_cursor_paging_round_trip_previous (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-cursor-round-trip");
    create_cursor_paging_patients(&backend, &tenant, 7).await;

    let query = SearchQuery::new("Patient").with_count(3);

    let page1 = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(page_ids(&page1), vec!["cp-7", "cp-6", "cp-5"]);
    assert!(!page1.resources.page_info.has_previous);
    assert!(page1.resources.page_info.previous_cursor.is_none());
    assert!(page1.resources.page_info.has_next);
    assert!(page1.resources.page_info.next_cursor.is_some());

    let page2 = follow(
        &backend,
        &tenant,
        &query,
        &page1.resources.page_info.next_cursor,
    )
    .await;
    assert_eq!(page_ids(&page2), vec!["cp-4", "cp-3", "cp-2"]);
    assert!(page2.resources.page_info.has_previous);
    assert!(page2.resources.page_info.previous_cursor.is_some());
    assert!(page2.resources.page_info.has_next);

    let page3 = follow(
        &backend,
        &tenant,
        &query,
        &page2.resources.page_info.next_cursor,
    )
    .await;
    assert_eq!(page_ids(&page3), vec!["cp-1"]);
    assert!(page3.resources.page_info.has_previous);
    assert!(page3.resources.page_info.previous_cursor.is_some());
    assert!(!page3.resources.page_info.has_next);
    assert!(page3.resources.page_info.next_cursor.is_none());

    // Page 3 -> page 2 must be exact, including order. This is the hop a
    // pop-after-reverse implementation gets wrong: it drops the nearest row
    // and keeps the farthest one.
    let back2 = follow(
        &backend,
        &tenant,
        &query,
        &page3.resources.page_info.previous_cursor,
    )
    .await;
    assert_eq!(page_ids(&back2), page_ids(&page2));
    assert!(back2.resources.page_info.has_previous);
    assert!(back2.resources.page_info.previous_cursor.is_some());
    assert!(back2.resources.page_info.has_next);
    assert!(back2.resources.page_info.next_cursor.is_some());

    let back1 = follow(
        &backend,
        &tenant,
        &query,
        &back2.resources.page_info.previous_cursor,
    )
    .await;
    assert_eq!(page_ids(&back1), page_ids(&page1));
    assert!(!back1.resources.page_info.has_previous);
    assert!(back1.resources.page_info.previous_cursor.is_none());
    assert!(back1.resources.page_info.has_next);
    assert!(back1.resources.page_info.next_cursor.is_some());

    let again2 = follow(
        &backend,
        &tenant,
        &query,
        &back1.resources.page_info.next_cursor,
    )
    .await;
    assert_eq!(page_ids(&again2), page_ids(&page2));
    assert!(again2.resources.page_info.has_previous);
    assert!(again2.resources.page_info.has_next);
}

/// Backward from page 2 of a 4-item, count-3 listing has no probe row beyond
/// page 1, so `has_previous` must be false and no `previous_cursor` is
/// produced — it is no longer hardcoded from "a cursor was supplied" (#1057).
#[tokio::test]
async fn mongodb_integration_cursor_paging_backward_from_page_two_has_no_previous() {
    let Some(backend) = create_backend("cursor_backward_no_previous").await else {
        eprintln!(
            "Skipping mongodb_integration_cursor_paging_backward_from_page_two_has_no_previous (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-cursor-backward-no-previous");
    create_cursor_paging_patients(&backend, &tenant, 4).await;

    let query = SearchQuery::new("Patient").with_count(3);

    let page1 = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(page_ids(&page1), vec!["cp-4", "cp-3", "cp-2"]);

    let page2 = follow(
        &backend,
        &tenant,
        &query,
        &page1.resources.page_info.next_cursor,
    )
    .await;
    assert_eq!(page_ids(&page2), vec!["cp-1"]);
    assert!(page2.resources.page_info.has_previous);
    assert!(!page2.resources.page_info.has_next);

    let back1 = follow(
        &backend,
        &tenant,
        &query,
        &page2.resources.page_info.previous_cursor,
    )
    .await;
    assert_eq!(page_ids(&back1), vec!["cp-4", "cp-3", "cp-2"]);
    assert!(!back1.resources.page_info.has_previous);
    assert!(back1.resources.page_info.previous_cursor.is_none());
    assert!(back1.resources.page_info.has_next);
    assert!(back1.resources.page_info.next_cursor.is_some());
}

/// #1058: a page sorted by `_id` minted a `next` cursor that the same query
/// then rejected (and whose predicate compared `last_updated` anyway). The
/// cursor now pages over the sorted field, so following `next` from page to
/// page yields the listing in `_id` order with no row skipped or repeated.
#[tokio::test]
async fn mongodb_integration_search_cursor_pagination_sorted_by_id() {
    let Some(backend) = create_backend("search_cursor_sort_id").await else {
        eprintln!(
            "Skipping mongodb_integration_search_cursor_pagination_sorted_by_id (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-cursor-sort-id");

    // Created in reverse id order so `_id` order differs from the default
    // `_lastUpdated` order: a cursor that still compared `last_updated`
    // would not produce these pages.
    for id in ["cp-5", "cp-4", "cp-3", "cp-2", "cp-1"] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": id,
                    "name": [{"family": format!("Cursor-{}", id)}],
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    let page_ids = |result: &helios_persistence::core::SearchResult| -> Vec<String> {
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect()
    };

    let query = SearchQuery::new("Patient")
        .with_count(2)
        .with_sort(SortDirective::parse("_id"));

    let page1 = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(page_ids(&page1), vec!["cp-1", "cp-2"]);
    assert!(page1.resources.page_info.has_next);
    assert!(!page1.resources.page_info.has_previous);
    assert!(page1.resources.page_info.previous_cursor.is_none());
    let next1 = page1
        .resources
        .page_info
        .next_cursor
        .clone()
        .expect("page 1 of an _id-sorted listing mints a next cursor");

    // The advertised `next` link carries the request's `_sort` (the REST
    // layer substitutes only `_cursor` into the self link), so the backend
    // sees the same sort plus the cursor: this used to be a 400.
    let page2 = backend
        .search(&tenant, &query.clone().with_cursor(next1))
        .await
        .expect("following the next link of an _id-sorted page must succeed");
    assert_eq!(page_ids(&page2), vec!["cp-3", "cp-4"]);
    assert!(page2.resources.page_info.has_next);
    assert!(page2.resources.page_info.has_previous);
    let next2 = page2
        .resources
        .page_info
        .next_cursor
        .clone()
        .expect("page 2 mints a next cursor");

    let page3 = backend
        .search(&tenant, &query.clone().with_cursor(next2))
        .await
        .unwrap();
    assert_eq!(page_ids(&page3), vec!["cp-5"]);
    assert!(!page3.resources.page_info.has_next);
    assert!(page3.resources.page_info.next_cursor.is_none());

    // Back from page 2 lands on page 1, in `_id` order.
    let previous2 = page2
        .resources
        .page_info
        .previous_cursor
        .clone()
        .expect("page 2 mints a previous cursor");
    let back1 = backend
        .search(&tenant, &query.clone().with_cursor(previous2))
        .await
        .expect("following the previous link of an _id-sorted page must succeed");
    assert_eq!(page_ids(&back1), vec!["cp-1", "cp-2"]);

    // Descending: same corpus, reverse walk.
    let desc = SearchQuery::new("Patient")
        .with_count(2)
        .with_sort(SortDirective::parse("-_id"));
    let d1 = backend.search(&tenant, &desc).await.unwrap();
    assert_eq!(page_ids(&d1), vec!["cp-5", "cp-4"]);
    let d2 = backend
        .search(
            &tenant,
            &desc
                .clone()
                .with_cursor(d1.resources.page_info.next_cursor.clone().unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(page_ids(&d2), vec!["cp-3", "cp-2"]);
    let d3 = backend
        .search(
            &tenant,
            &desc
                .clone()
                .with_cursor(d2.resources.page_info.next_cursor.clone().unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(page_ids(&d3), vec!["cp-1"]);
    assert!(!d3.resources.page_info.has_next);
}

/// #1058, `_lastUpdated` spelled out: an explicit `-_lastUpdated` is the
/// default order and pages identically to it; ascending `_lastUpdated` walks
/// the other way. Both used to advertise a cursor the next request rejected.
#[tokio::test]
async fn mongodb_integration_search_cursor_pagination_sorted_by_last_updated() {
    let Some(backend) = create_backend("search_cursor_sort_last_updated").await else {
        eprintln!(
            "Skipping mongodb_integration_search_cursor_pagination_sorted_by_last_updated (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-cursor-sort-lu");

    for id in ["lu-1", "lu-2", "lu-3"] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": id,
                    "name": [{"family": format!("Cursor-{}", id)}],
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        // Distinct `last_updated` values (millisecond precision in BSON).
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    let walk = |query: SearchQuery| {
        let backend = &backend;
        let tenant = &tenant;
        async move {
            let mut ids = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let q = match cursor.take() {
                    Some(c) => query.clone().with_cursor(c),
                    None => query.clone(),
                };
                let page = backend
                    .search(tenant, &q)
                    .await
                    .expect("following a next link of a _lastUpdated-sorted page must succeed");
                assert_eq!(page.resources.items.len(), 1);
                ids.push(page.resources.items[0].id().to_string());
                if !page.resources.page_info.has_next {
                    assert!(page.resources.page_info.next_cursor.is_none());
                    break;
                }
                cursor = Some(
                    page.resources
                        .page_info
                        .next_cursor
                        .clone()
                        .expect("has_next implies a next cursor"),
                );
                assert!(ids.len() <= 3, "next links must terminate");
            }
            ids
        }
    };

    let newest_first = walk(
        SearchQuery::new("Patient")
            .with_count(1)
            .with_sort(SortDirective::parse("-_lastUpdated")),
    )
    .await;
    assert_eq!(newest_first, vec!["lu-3", "lu-2", "lu-1"]);

    let default_order = walk(SearchQuery::new("Patient").with_count(1)).await;
    assert_eq!(default_order, newest_first);

    let oldest_first = walk(
        SearchQuery::new("Patient")
            .with_count(1)
            .with_sort(SortDirective::parse("_lastUpdated")),
    )
    .await;
    assert_eq!(oldest_first, vec!["lu-1", "lu-2", "lu-3"]);
}

/// #1058: a sort with no keyset (two directives) mints no cursor at all, so
/// nothing advertises a link the backend would reject; it pages by offset.
/// A cursor sent with such a sort anyway is rejected up front rather than
/// applied to the wrong field.
#[tokio::test]
async fn mongodb_integration_search_multi_field_sort_mints_no_cursor() {
    let Some(backend) = create_backend("search_multi_sort_no_cursor").await else {
        eprintln!(
            "Skipping mongodb_integration_search_multi_field_sort_mints_no_cursor (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-multi-sort");

    for id in ["ms-1", "ms-2", "ms-3"] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": id}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let query = SearchQuery::new("Patient")
        .with_count(2)
        .with_sort(SortDirective::parse("_lastUpdated"))
        .with_sort(SortDirective::parse("_id"));

    let page1 = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(page1.resources.items.len(), 2);
    assert!(page1.resources.page_info.has_next);
    assert!(
        page1.resources.page_info.next_cursor.is_none(),
        "a multi-field sort has no keyset and must not advertise a cursor"
    );
    assert!(page1.resources.page_info.previous_cursor.is_none());

    let mut offset_query = query.clone();
    offset_query.offset = Some(2);
    let page2 = backend.search(&tenant, &offset_query).await.unwrap();
    assert_eq!(page2.resources.items.len(), 1);
    assert!(!page2.resources.page_info.has_next);
    assert!(page2.resources.page_info.has_previous);
    assert!(page2.resources.page_info.next_cursor.is_none());
    assert!(page2.resources.page_info.previous_cursor.is_none());

    // Borrow a well-formed cursor from a keyset-paged query and replay it
    // against the multi-field sort.
    let borrowed = backend
        .search(&tenant, &SearchQuery::new("Patient").with_count(1))
        .await
        .unwrap()
        .resources
        .page_info
        .next_cursor
        .expect("default sort mints a cursor");
    let err = backend
        .search(&tenant, &query.with_cursor(borrowed))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Search(helios_persistence::error::SearchError::QueryParseError { .. })
        ),
        "unexpected error: {err:?}"
    );
}

#[tokio::test]
async fn mongodb_integration_search_missing_not_and_param_sort() {
    let Some(backend) = create_backend_with_full_registry("search_missing_not_sort").await else {
        eprintln!(
            "Skipping mongodb_integration_search_missing_not_and_param_sort (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-missing-not-sort");

    for (id, gender, birth_date) in [
        ("patient-mns-1", Some("male"), Some("1990-05-01")),
        ("patient-mns-2", Some("female"), Some("1975-03-20")),
        ("patient-mns-3", None, Some("2001-11-11")),
        ("patient-mns-4", Some("female"), None),
    ] {
        let mut resource = json!({
            "resourceType": "Patient",
            "id": id,
            "name": [{"family": format!("Mns-{}", id)}],
        });
        if let Some(gender) = gender {
            resource["gender"] = json!(gender);
        }
        if let Some(birth_date) = birth_date {
            resource["birthDate"] = json!(birth_date);
        }
        backend
            .seed_create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
    }

    let ids = |result: &helios_persistence::core::SearchResult| {
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>()
    };

    // :missing=true — only the patient with no gender at all.
    let missing_true = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "gender".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Missing),
        values: vec![SearchValue::eq("true")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &missing_true).await.unwrap();
    assert_eq!(ids(&result), vec!["patient-mns-3"]);

    // :missing=false — everyone with a gender value.
    let missing_false = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "gender".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Missing),
        values: vec![SearchValue::eq("false")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &missing_false).await.unwrap();
    let mut got = ids(&result);
    got.sort();
    assert_eq!(got, vec!["patient-mns-1", "patient-mns-2", "patient-mns-4"]);

    // :not — excludes matches AND includes resources without the value (per spec).
    let not_male = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "gender".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Not),
        values: vec![SearchValue::eq("male")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &not_male).await.unwrap();
    let mut got = ids(&result);
    got.sort();
    assert_eq!(got, vec!["patient-mns-2", "patient-mns-3", "patient-mns-4"]);

    // _sort by an indexed date parameter, ascending; the patient without a
    // birthDate sorts last.
    let sorted = SearchQuery::new("Patient")
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)));
    let result = backend.search(&tenant, &sorted).await.unwrap();
    assert_eq!(
        ids(&result),
        vec![
            "patient-mns-2",
            "patient-mns-1",
            "patient-mns-3",
            "patient-mns-4"
        ]
    );

    // Descending; keyed resources reverse, the unkeyed one still sorts last.
    let sorted_desc = SearchQuery::new("Patient")
        .with_sort(SortDirective::parse("-birthdate").with_param_type(Some(SearchParamType::Date)));
    let result = backend.search(&tenant, &sorted_desc).await.unwrap();
    assert_eq!(
        ids(&result),
        vec![
            "patient-mns-3",
            "patient-mns-1",
            "patient-mns-2",
            "patient-mns-4"
        ]
    );

    // Param sort composes with filters and offset pagination.
    let mut filtered_sorted = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "gender".to_string(),
            param_type: SearchParamType::Token,
            modifier: Some(SearchModifier::Missing),
            values: vec![SearchValue::eq("false")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)))
        .with_count(2);
    let page1 = backend.search(&tenant, &filtered_sorted).await.unwrap();
    assert_eq!(ids(&page1), vec!["patient-mns-2", "patient-mns-1"]);
    assert!(page1.resources.page_info.has_next);
    assert!(page1.resources.page_info.next_cursor.is_none());

    filtered_sorted.offset = Some(2);
    let page2 = backend.search(&tenant, &filtered_sorted).await.unwrap();
    assert_eq!(ids(&page2), vec!["patient-mns-4"]);
    assert!(!page2.resources.page_info.has_next);
    assert!(page2.resources.page_info.has_previous);
}

/// #1564: both parameter-sort paths use every key, keep missing values last,
/// and return stable offset pages and totals against an unchanged dataset.
#[tokio::test]
async fn mongodb_integration_sort_by_multiple_search_parameters() {
    let Some(backend) = create_backend_with_full_registry("sort_multiple_params").await else {
        eprintln!(
            "Skipping mongodb_integration_sort_by_multiple_search_parameters (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-sort-multiple-params");
    for (id, family, birth_date, active) in [
        ("ms-brown", Some("Brown"), Some("1980-01-01"), true),
        ("ms-adams", Some("Adams"), Some("1980-01-01"), true),
        ("ms-z-adams", Some("Adams"), Some("1980-01-01"), true),
        ("ms-clark", Some("Clark"), Some("1970-06-15"), true),
        ("ms-nofamily", None, Some("1980-01-01"), true),
        // IDs deliberately oppose the family-name order.
        ("ms-z-nobirth", Some("Aaron"), None, true),
        ("ms-a-nobirth", Some("Zulu"), None, true),
        ("ms-neither-a", None, None, true),
        ("ms-neither-z", None, None, true),
        ("ms-excluded", Some("Baker"), Some("1980-01-01"), false),
    ] {
        let mut resource = json!({ "resourceType": "Patient", "id": id, "active": active });
        if let Some(family) = family {
            resource["name"] = json!([{ "family": family }]);
        }
        if let Some(birth_date) = birth_date {
            resource["birthDate"] = json!(birth_date);
        }
        backend
            .seed_create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
    }
    let ids = |result: &helios_persistence::core::SearchResult| {
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>()
    };
    let birthdate =
        |spec: &str| SortDirective::parse(spec).with_param_type(Some(SearchParamType::Date));
    let family =
        |spec: &str| SortDirective::parse(spec).with_param_type(Some(SearchParamType::String));
    let active = || SearchParameter {
        name: "active".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("true")],
        chain: vec![],
        components: vec![],
    };
    let cases = [
        (
            "birthdate,family",
            birthdate("birthdate"),
            family("family"),
            vec![
                "ms-clark",
                "ms-adams",
                "ms-z-adams",
                "ms-excluded",
                "ms-brown",
                "ms-nofamily",
                "ms-z-nobirth",
                "ms-a-nobirth",
                "ms-neither-a",
                "ms-neither-z",
            ],
        ),
        (
            "birthdate,-family",
            birthdate("birthdate"),
            family("-family"),
            vec![
                "ms-clark",
                "ms-brown",
                "ms-excluded",
                "ms-adams",
                "ms-z-adams",
                "ms-nofamily",
                "ms-a-nobirth",
                "ms-z-nobirth",
                "ms-neither-a",
                "ms-neither-z",
            ],
        ),
        (
            "-birthdate,family",
            birthdate("-birthdate"),
            family("family"),
            vec![
                "ms-adams",
                "ms-z-adams",
                "ms-excluded",
                "ms-brown",
                "ms-nofamily",
                "ms-clark",
                "ms-z-nobirth",
                "ms-a-nobirth",
                "ms-neither-a",
                "ms-neither-z",
            ],
        ),
    ];
    for (label, first, second, expected) in cases {
        for filtered in [false, true] {
            let mut query = SearchQuery::new("Patient")
                .with_sort(first.clone())
                .with_sort(second.clone());
            query.total = Some(TotalMode::Accurate);
            if filtered {
                query = query.with_parameter(active());
            }
            let expected: Vec<&str> = expected
                .iter()
                .copied()
                .filter(|id| !filtered || *id != "ms-excluded")
                .collect();
            let result = backend.search(&tenant, &query).await.unwrap();
            assert_eq!(ids(&result), expected, "filtered={filtered} {label}");
            assert_eq!(
                result.resources.page_info.total,
                Some(expected.len() as u64)
            );
            let mut paged = Vec::new();
            // Include the first empty page beyond the final resource.
            let end = expected.len().div_ceil(2) * 2;
            for offset in (0..=end).step_by(2) {
                let mut page_query = query.clone().with_count(2);
                page_query.offset = Some(offset as u32);
                let page = backend.search(&tenant, &page_query).await.unwrap();
                assert!(page.resources.page_info.next_cursor.is_none());
                assert_eq!(page.resources.page_info.total, Some(expected.len() as u64));
                assert_eq!(
                    page.resources.page_info.has_next,
                    offset + 2 < expected.len(),
                    "filtered={filtered} {label} @{offset}"
                );
                paged.extend(ids(&page));
            }
            assert_eq!(paged, expected, "filtered={filtered} paged {label}");
        }
    }

    // Test the server's sort-field boundary on both execution paths. Repeated
    // keys are redundant but valid and exercise the generated field count.
    for filtered in [false, true] {
        let mut query = SearchQuery::new("Patient");
        query.total = Some(TotalMode::Accurate);
        if filtered {
            query = query.with_parameter(active());
        }
        for _ in 0..15 {
            query = query.with_sort(birthdate("birthdate"));
        }
        let result = backend.search(&tenant, &query).await.unwrap();
        let single = if filtered {
            SearchQuery::new("Patient")
                .with_parameter(active())
                .with_sort(birthdate("birthdate"))
        } else {
            SearchQuery::new("Patient").with_sort(birthdate("birthdate"))
        };
        assert_eq!(
            ids(&result),
            ids(&backend.search(&tenant, &single).await.unwrap())
        );
        // A trailing `_id` uses the tie-breaker slot, not a sort key: 15
        // parameter keys plus `_id` fit, in descending id order.
        let with_id = query.clone().with_sort(SortDirective::parse("-_id"));
        let single_with_id = single.clone().with_sort(SortDirective::parse("-_id"));
        assert_eq!(
            ids(&backend.search(&tenant, &with_id).await.unwrap()),
            ids(&backend.search(&tenant, &single_with_id).await.unwrap()),
            "filtered={filtered} 15 keys + -_id"
        );

        query = query.with_sort(family("family"));
        let err = backend.search(&tenant, &query).await.unwrap_err();
        match err {
            StorageError::Search(SearchError::QueryParseError { message }) => assert_eq!(
                message,
                "MongoDB supports at most 15 search-parameter sort keys"
            ),
            other => panic!("unexpected sort-limit error: {other:?}"),
        }
        // A 16th parameter key is still refused when `_id` follows it.
        let err = backend
            .search(&tenant, &query.with_sort(SortDirective::parse("_id")))
            .await
            .unwrap_err();
        match err {
            StorageError::Search(SearchError::QueryParseError { message }) => assert_eq!(
                message,
                "MongoDB supports at most 15 search-parameter sort keys"
            ),
            other => panic!("unexpected sort-limit error with _id: {other:?}"),
        }
    }

    // A trailing `_id` sets the direction of the id tie-break on both paths:
    // the 1980-01-01 ties and the Patients without a birthDate reverse; the
    // birthDate order and missing-last are unchanged.
    for filtered in [false, true] {
        for (label, sort, expected) in [
            (
                "birthdate,_id",
                vec![birthdate("birthdate"), SortDirective::parse("_id")],
                vec![
                    "ms-clark",
                    "ms-adams",
                    "ms-brown",
                    "ms-excluded",
                    "ms-nofamily",
                    "ms-z-adams",
                    "ms-a-nobirth",
                    "ms-neither-a",
                    "ms-neither-z",
                    "ms-z-nobirth",
                ],
            ),
            (
                "birthdate,-_id",
                vec![birthdate("birthdate"), SortDirective::parse("-_id")],
                vec![
                    "ms-clark",
                    "ms-z-adams",
                    "ms-nofamily",
                    "ms-excluded",
                    "ms-brown",
                    "ms-adams",
                    "ms-z-nobirth",
                    "ms-neither-z",
                    "ms-neither-a",
                    "ms-a-nobirth",
                ],
            ),
            (
                "-birthdate,-_id",
                vec![birthdate("-birthdate"), SortDirective::parse("-_id")],
                vec![
                    "ms-z-adams",
                    "ms-nofamily",
                    "ms-excluded",
                    "ms-brown",
                    "ms-adams",
                    "ms-clark",
                    "ms-z-nobirth",
                    "ms-neither-z",
                    "ms-neither-a",
                    "ms-a-nobirth",
                ],
            ),
            (
                "birthdate,family,-_id",
                vec![
                    birthdate("birthdate"),
                    family("family"),
                    SortDirective::parse("-_id"),
                ],
                vec![
                    "ms-clark",
                    "ms-z-adams",
                    "ms-adams",
                    "ms-excluded",
                    "ms-brown",
                    "ms-nofamily",
                    "ms-z-nobirth",
                    "ms-a-nobirth",
                    "ms-neither-z",
                    "ms-neither-a",
                ],
            ),
        ] {
            let mut query = SearchQuery::new("Patient");
            if filtered {
                query = query.with_parameter(active());
            }
            for directive in sort {
                query = query.with_sort(directive);
            }
            let expected: Vec<&str> = expected
                .into_iter()
                .filter(|id| !filtered || *id != "ms-excluded")
                .collect();
            let result = backend.search(&tenant, &query).await.unwrap();
            assert_eq!(ids(&result), expected, "filtered={filtered} {label}");

            // Offset pages over the same sort neither skip nor repeat.
            let mut paged = Vec::new();
            for offset in (0..expected.len()).step_by(2) {
                let mut page_query = query.clone();
                page_query.count = Some(2);
                page_query.offset = Some(offset as u32);
                paged.extend(ids(&backend.search(&tenant, &page_query).await.unwrap()));
            }
            assert_eq!(paged, expected, "filtered={filtered} paged {label}");
        }

        // An ascending trailing `_id` is the default order.
        let mut with_id = SearchQuery::new("Patient")
            .with_sort(birthdate("-birthdate"))
            .with_sort(SortDirective::parse("_id"));
        let mut without_id = SearchQuery::new("Patient").with_sort(birthdate("-birthdate"));
        if filtered {
            with_id = with_id.with_parameter(active());
            without_id = without_id.with_parameter(active());
        }
        assert_eq!(
            ids(&backend.search(&tenant, &with_id).await.unwrap()),
            ids(&backend.search(&tenant, &without_id).await.unwrap()),
            "filtered={filtered} -birthdate,_id"
        );
    }

    // Removing the final tie-breaker must not hide an earlier reserved key.
    for other in ["_id", "-_lastUpdated", "_score"] {
        for middle in [false, true] {
            let mut mixed = SearchQuery::new("Patient")
                .with_sort(birthdate("birthdate"))
                .with_sort(SortDirective::parse(other));
            if middle {
                mixed = mixed.with_sort(family("family"));
            }
            mixed = mixed.with_sort(SortDirective::parse("-_id"));
            let err = backend.search(&tenant, &mixed).await.unwrap_err();
            match err {
                StorageError::Search(SearchError::QueryParseError { message }) => assert_eq!(
                    message,
                    format!(
                        "MongoDB cannot combine _sort={} with a search-parameter sort; \
                         sort by search parameters, optionally followed by _id",
                        SortDirective::parse(other).parameter
                    )
                ),
                other => panic!("unexpected mixed-sort error: {other:?}"),
            }
        }
    }

    // These are persistence-layer errors; the REST layer maps them to HTTP 400.
    // `_id` is accepted only as the last key; first, it is still refused.
    for other in ["_id", "-_lastUpdated", "_score"] {
        for reserved_first in [false, true] {
            if other == "_id" && !reserved_first {
                continue;
            }
            let reserved = SortDirective::parse(other);
            let expected = format!(
                "MongoDB cannot combine _sort={} with a search-parameter sort; \
                 sort by search parameters, optionally followed by _id",
                reserved.parameter
            );
            let mixed = if reserved_first {
                SearchQuery::new("Patient")
                    .with_sort(reserved)
                    .with_sort(birthdate("birthdate"))
            } else {
                SearchQuery::new("Patient")
                    .with_sort(birthdate("birthdate"))
                    .with_sort(reserved)
            };
            match backend.search(&tenant, &mixed).await.unwrap_err() {
                StorageError::Search(SearchError::QueryParseError { message }) => {
                    assert_eq!(message, expected)
                }
                err => panic!("{other}: unexpected error: {err:?}"),
            }
        }
    }
}

/// #1564: `_sort` names reach the backend unvalidated, so a `$`-prefixed one
/// must be matched as a literal parameter name, not evaluated as an
/// aggregation field path or variable. Unevaluated, it names no indexed
/// parameter and leaves the order to the other key; evaluated, `$` and
/// `$$nope` failed the aggregation and `$param_name` matched every row.
#[tokio::test]
async fn mongodb_integration_sort_param_name_is_a_literal() {
    let Some(backend) = create_backend_with_full_registry("sort_param_name_literal").await else {
        eprintln!(
            "Skipping mongodb_integration_sort_param_name_is_a_literal (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-sort-param-name-literal");
    for (id, family, birth_date) in [
        ("sl-a", "Clark", "1970-01-01"),
        ("sl-b", "Adams", "1990-01-01"),
        ("sl-c", "Brown", "1980-01-01"),
    ] {
        let resource = json!({
            "resourceType": "Patient",
            "id": id,
            "name": [{ "family": family }],
            "birthDate": birth_date,
        });
        backend
            .seed_create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
    }
    let family = || SortDirective::parse("family").with_param_type(Some(SearchParamType::String));
    let all_ids = || SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![
            SearchValue::eq("sl-a"),
            SearchValue::eq("sl-b"),
            SearchValue::eq("sl-c"),
        ],
        chain: vec![],
        components: vec![],
    };
    for name in ["$", "$$nope", "$$ROOT", "$param_name", "$value_date"] {
        for name_first in [false, true] {
            for filtered in [false, true] {
                let unknown = SortDirective::parse(name);
                let mut query = SearchQuery::new("Patient");
                query = if name_first {
                    query.with_sort(unknown).with_sort(family())
                } else {
                    query.with_sort(family()).with_sort(unknown)
                };
                if filtered {
                    query = query.with_parameter(all_ids());
                }
                let result = backend.search(&tenant, &query).await.unwrap_or_else(|err| {
                    panic!("_sort name {name} (first={name_first}, filtered={filtered}): {err:?}")
                });
                let ids: Vec<String> = result
                    .resources
                    .items
                    .iter()
                    .map(|r| r.id().to_string())
                    .collect();
                assert_eq!(
                    ids,
                    vec!["sl-b", "sl-c", "sl-a"],
                    "_sort name {name} (first={name_first}, filtered={filtered})"
                );
            }
        }
    }
}

/// #1002: `url:below`/`url:above` on MongoDB must be segment-aware, the same
/// way SQLite and Elasticsearch already are — a `:below=http://example.org/fhir`
/// must not match `http://example.org/fhirx/...` just because it shares the
/// literal prefix.
#[tokio::test]
async fn mongodb_integration_uri_below_and_above_are_segment_aware() {
    let Some(backend) = create_backend_with_full_registry("uri_below_above").await else {
        eprintln!(
            "Skipping mongodb_integration_uri_below_and_above_are_segment_aware (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-uri-below-above");

    for (id, url) in [
        ("vs-root", "http://example.org/fhir"),
        ("vs-a", "http://example.org/fhir/ValueSet/a"),
        ("vs-x", "http://example.org/fhirx/ValueSet/b"),
    ] {
        backend
            .seed_create(
                &tenant,
                "ValueSet",
                json!({
                    "resourceType": "ValueSet",
                    "id": id,
                    "status": "active",
                    "url": url,
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let ids = |result: &helios_persistence::core::SearchResult| {
        let mut ids = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };

    // `:below=http://example.org/fhir` — the value itself, and anything
    // under `.../fhir/`. `vs-x` shares the literal prefix but is under
    // `.../fhirx/`, a different path segment, so it must NOT match.
    let mut below = SearchQuery::new("ValueSet").with_parameter(SearchParameter {
        name: "url".to_string(),
        param_type: SearchParamType::Uri,
        modifier: Some(SearchModifier::Below),
        values: vec![SearchValue::eq("http://example.org/fhir")],
        chain: vec![],
        components: vec![],
    });
    below.total = Some(TotalMode::Accurate);
    let result = backend.search(&tenant, &below).await.unwrap();
    assert_eq!(ids(&result), vec!["vs-a", "vs-root"]);
    assert_eq!(result.total, Some(2));

    // `:above=http://example.org/fhir/ValueSet/a` — the value and its
    // path-segment parents down to the authority; `vs-root` is one of those
    // parents, `vs-x` is not.
    let above_a = SearchQuery::new("ValueSet").with_parameter(SearchParameter {
        name: "url".to_string(),
        param_type: SearchParamType::Uri,
        modifier: Some(SearchModifier::Above),
        values: vec![SearchValue::eq("http://example.org/fhir/ValueSet/a")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &above_a).await.unwrap();
    assert_eq!(ids(&result), vec!["vs-a", "vs-root"]);

    // `:above=http://example.org/fhirx/ValueSet/b` — only `vs-x` and its own
    // parents; `vs-root` (a different scheme+authority path) never matches.
    let above_x = SearchQuery::new("ValueSet").with_parameter(SearchParameter {
        name: "url".to_string(),
        param_type: SearchParamType::Uri,
        modifier: Some(SearchModifier::Above),
        values: vec![SearchValue::eq("http://example.org/fhirx/ValueSet/b")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &above_x).await.unwrap();
    assert_eq!(ids(&result), vec!["vs-x"]);

    // No modifier: exact match only.
    let exact = SearchQuery::new("ValueSet").with_parameter(SearchParameter {
        name: "url".to_string(),
        param_type: SearchParamType::Uri,
        modifier: None,
        values: vec![SearchValue::eq("http://example.org/fhir")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &exact).await.unwrap();
    assert_eq!(ids(&result), vec!["vs-root"]);
}

/// #1002: `:below` must stay a single anchored regex so `idx_search_uri_v2`
/// stays bounded rather than falling back to a full collection scan.
#[tokio::test]
async fn mongodb_integration_uri_below_search_is_a_covered_v2_scan() {
    let Some(backend) = create_backend_with_stable_probes("covered_uri_below").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-covered-uri-below");
    for i in 0..20 {
        backend
            .seed_create(
                &tenant,
                "ValueSet",
                json!({
                    "resourceType": "ValueSet", "id": format!("vs{i}"), "status": "active",
                    "url": format!("http://example.org/fhir/ValueSet/{i}")
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    for i in 0..5 {
        backend
            .seed_create(
                &tenant,
                "ValueSet",
                json!({
                    "resourceType": "ValueSet", "id": format!("other{i}"), "status": "active",
                    "url": format!("http://example.org/other/ValueSet/{i}")
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    let q = SearchQuery::new("ValueSet").with_parameter(SearchParameter {
        name: "url".into(),
        param_type: SearchParamType::Uri,
        modifier: Some(SearchModifier::Below),
        values: vec![SearchValue::eq("http://example.org/fhir")],
        chain: vec![],
        components: vec![],
    });
    assert_search_index_ops_are_covered(
        &db,
        async {
            let r = backend.search(&tenant, &q).await.unwrap();
            assert_eq!(r.resources.items.len(), 20);
        },
        &["idx_search_uri_v2"],
    )
    .await;
}

/// #1056: a MongoDB parameter-sorted page's rows, `has_next` and `total` must
/// all derive from one id sequence. `_id`/`_lastUpdated` are resource-level
/// predicates that never reach the search index, so before the fix they
/// narrowed the page fetch but not the ordering/count `has_next`/`total` were
/// computed from — a page could come back short, or even empty, while
/// `has_next`/`total` still reflected the wider, unfiltered set. A stale
/// search-index row (a deleted resource's leftover entry, or an orphan row)
/// produced the same symptom by occupying a slot in the ordering that the
/// page fetch would then drop.
#[tokio::test]
async fn mongodb_integration_param_sorted_page_is_one_result_set() {
    let Some(backend) = create_backend_with_full_registry("param_sorted_page_one_result_set").await
    else {
        eprintln!(
            "Skipping mongodb_integration_param_sorted_page_is_one_result_set (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-psors");

    for n in 1..=6u32 {
        let birth_date = format!("199{}-01-01", n - 1);
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("patient-psors-{n}"),
                    "name": [{"family": format!("Psors-{n}")}],
                    "birthDate": birth_date,
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let ids = |result: &helios_persistence::core::SearchResult| {
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>()
    };

    // A. `_id` subset — the issue's exact symptom. `_id` narrows the
    // resource-level fetch but `matched_ids` (search-index derived) never
    // saw it, so the ordering/count `has_next`/`total` were computed from
    // stayed at all six patients.
    let mut id_subset = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![
                SearchValue::eq("patient-psors-3"),
                SearchValue::eq("patient-psors-4"),
                SearchValue::eq("patient-psors-5"),
                SearchValue::eq("patient-psors-6"),
            ],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)))
        .with_count(2);
    id_subset.total = Some(TotalMode::Accurate);

    let page1 = backend.search(&tenant, &id_subset).await.unwrap();
    assert_eq!(ids(&page1), vec!["patient-psors-3", "patient-psors-4"]);
    assert!(page1.resources.page_info.has_next);
    assert!(!page1.resources.page_info.has_previous);
    assert_eq!(page1.total, Some(4));
    assert_eq!(page1.resources.page_info.total, Some(4));

    id_subset.offset = Some(2);
    let page2 = backend.search(&tenant, &id_subset).await.unwrap();
    assert_eq!(ids(&page2), vec!["patient-psors-5", "patient-psors-6"]);
    assert!(!page2.resources.page_info.has_next);
    assert!(page2.resources.page_info.has_previous);
    assert_eq!(page2.total, Some(4));

    id_subset.offset = None;
    id_subset.total = Some(TotalMode::None);
    let page_no_total = backend.search(&tenant, &id_subset).await.unwrap();
    assert_eq!(page_no_total.total, None);

    // B. `_lastUpdated` window — same defect, reached via a date range
    // instead of explicit ids. `cut` is compared with second precision
    // (`SecondsFormat::Secs`, per the resource-level date filter's implied-
    // period semantics for a value with no fractional seconds), so it must
    // land in a whole second strictly after the six creates above — this
    // sleep guarantees that regardless of how fast setup ran.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let cut = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let p2 = backend
        .read(&tenant, "Patient", "patient-psors-2")
        .await
        .unwrap()
        .unwrap();
    backend
        .seed_update(
            &tenant,
            &p2,
            json!({
                "resourceType": "Patient",
                "id": "patient-psors-2",
                "name": [{"family": "Psors-2-Updated"}],
                "birthDate": "1991-01-01",
            }),
        )
        .await
        .unwrap();

    let p5 = backend
        .read(&tenant, "Patient", "patient-psors-5")
        .await
        .unwrap()
        .unwrap();
    backend
        .seed_update(
            &tenant,
            &p5,
            json!({
                "resourceType": "Patient",
                "id": "patient-psors-5",
                "name": [{"family": "Psors-5-Updated"}],
                "birthDate": "1994-01-01",
            }),
        )
        .await
        .unwrap();

    let mut last_updated_window = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "_lastUpdated".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::new(
                SearchPrefix::Gt,
                cut.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            )],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)))
        .with_count(1);
    last_updated_window.total = Some(TotalMode::Accurate);

    let page1 = backend.search(&tenant, &last_updated_window).await.unwrap();
    assert_eq!(ids(&page1), vec!["patient-psors-2"]);
    assert!(page1.resources.page_info.has_next);
    assert_eq!(page1.total, Some(2));

    last_updated_window.offset = Some(1);
    let page2 = backend.search(&tenant, &last_updated_window).await.unwrap();
    assert_eq!(ids(&page2), vec!["patient-psors-5"]);
    assert!(!page2.resources.page_info.has_next);
    assert_eq!(page2.total, Some(2));

    // C. Deleted resource — `delete` removes the resource's search-index
    // rows and `all_resource_ids` excludes it, so this pins that a deleted
    // resource neither occupies a page slot nor counts toward `total`.
    backend
        .seed_delete(&tenant, "Patient", "patient-psors-6")
        .await
        .unwrap();

    let mut all_sorted = SearchQuery::new("Patient")
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)))
        .with_count(10);
    all_sorted.total = Some(TotalMode::Accurate);
    let result = backend.search(&tenant, &all_sorted).await.unwrap();
    assert_eq!(
        ids(&result),
        vec![
            "patient-psors-1",
            "patient-psors-2",
            "patient-psors-3",
            "patient-psors-4",
            "patient-psors-5",
        ]
    );
    assert!(!result.resources.page_info.has_next);
    assert_eq!(result.total, Some(5));

    // D. Stale search-index row — an orphan row (no matching live resource)
    // sorts first (epoch value) but must not shorten the page.
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for search_index fixture");
    let database = client.database(&backend.config().database_name);
    let search_index = database.collection::<Document>("search_index");
    search_index
        .insert_one(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": "Patient",
            "resource_id": "patient-psors-ghost",
            "param_name": "birthdate",
            "param_url": "http://hl7.org/fhir/SearchParameter/individual-birthdate",
            "value_date": mongodb::bson::DateTime::from_millis(0),
            "value_date_precision": "day",
        })
        .await
        .expect("failed to insert stale search_index row");

    let mut ghost_sorted = SearchQuery::new("Patient")
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)))
        .with_count(2);
    ghost_sorted.total = Some(TotalMode::Accurate);
    let result = backend.search(&tenant, &ghost_sorted).await.unwrap();
    assert_eq!(ids(&result), vec!["patient-psors-1", "patient-psors-2"]);
    assert!(result.resources.page_info.has_next);
    assert_eq!(result.total, Some(5));
}

/// #1040: `_sort` used to order by running an aggregation (`$group`, sorted
/// server-side) over every search-index row of the *whole resource type*,
/// then a second type-wide `distinct` pass to drop stale rows, and only
/// after both of those filter by the query's matched ids. On a large type
/// that never returns even when the filtered result is tiny. The ordering
/// aggregation must instead be bounded to the candidate set the query
/// already matched: chunked `$in` on the composite index, ordered
/// client-side, with the unkeyed tail drawn from the candidate set itself
/// rather than a type-wide `distinct`.
#[tokio::test]
async fn mongodb_integration_param_sort_is_bounded_by_the_candidate_set() {
    // The plan guard below needs the bounded plan, which a timed-out probe changes.
    let Some(backend) = create_backend_with_stable_probes("param_sort_bounded").await else {
        eprintln!(
            "Skipping mongodb_integration_param_sort_is_bounded_by_the_candidate_set (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-bps");

    for n in 1..=40u32 {
        let id = format!("patient-bps-{n:02}");
        let gender = if matches!(n, 5 | 17 | 29 | 33) {
            "female"
        } else {
            "male"
        };
        let mut resource = json!({
            "resourceType": "Patient",
            "id": id,
            "name": [{"family": format!("Bps-{n}")}],
            "gender": gender,
        });
        if n != 33 {
            let birth_year = 1950 + n;
            resource["birthDate"] = json!(format!("{birth_year}-01-01"));
        }
        backend
            .seed_create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
    }

    let ids = |result: &helios_persistence::core::SearchResult| {
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>()
    };

    let gender_filter = || SearchParameter {
        name: "gender".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("female")],
        chain: vec![],
        components: vec![],
    };

    let mut ascending = SearchQuery::new("Patient")
        .with_parameter(gender_filter())
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)))
        .with_count(2);
    ascending.total = Some(TotalMode::Accurate);

    let page1 = backend.search(&tenant, &ascending).await.unwrap();
    assert_eq!(ids(&page1), vec!["patient-bps-05", "patient-bps-17"]);
    assert!(page1.resources.page_info.has_next);
    assert_eq!(page1.total, Some(4));

    ascending.offset = Some(2);
    let page2 = backend.search(&tenant, &ascending).await.unwrap();
    assert_eq!(ids(&page2), vec!["patient-bps-29", "patient-bps-33"]);
    assert!(!page2.resources.page_info.has_next);
    assert_eq!(page2.total, Some(4));

    let mut descending = SearchQuery::new("Patient")
        .with_parameter(gender_filter())
        .with_sort(SortDirective::parse("-birthdate").with_param_type(Some(SearchParamType::Date)))
        .with_count(10);
    descending.total = Some(TotalMode::Accurate);
    let result = backend.search(&tenant, &descending).await.unwrap();
    assert_eq!(
        ids(&result),
        vec![
            "patient-bps-29",
            "patient-bps-17",
            "patient-bps-05",
            "patient-bps-33",
        ]
    );
    assert_eq!(result.total, Some(4));

    // Ghost rows: write two orphan search_index entries for a resource that
    // was never created. If `allowed` were still taken straight from
    // `distinct` over `search_index` (pre-fix), the gender row would make
    // this dead id match the filter, take a page slot ahead of a live one,
    // get dropped by the page fetch, and inflate `total` by one (#1056's
    // failure mode reopened on the filtered sorted path, #1040). Resolving
    // `allowed` through `resource_level_ids` (is_deleted: false) must keep
    // both ghost rows out of the candidate set entirely.
    let raw_client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let raw_db = raw_client.database(&backend.config().database_name);
    let search_index: Collection<Document> = raw_db.collection("search_index");
    search_index
        .insert_many(vec![
            doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": "Patient",
                "resource_id": "patient-bps-ghost",
                "param_name": "gender",
                "param_url": "http://hl7.org/fhir/SearchParameter/individual-gender",
                "value_token_system": "http://hl7.org/fhir/administrative-gender",
                "value_token_code": "female",
            },
            doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": "Patient",
                "resource_id": "patient-bps-ghost",
                "param_name": "birthdate",
                "param_url": "http://hl7.org/fhir/SearchParameter/individual-birthdate",
                "value_date": mongodb::bson::DateTime::from_millis(0),
                "value_date_precision": "day",
            },
        ])
        .await
        .expect("failed to insert ghost search_index rows");

    ascending.offset = None;
    let page1_with_ghost = backend.search(&tenant, &ascending).await.unwrap();
    assert_eq!(
        ids(&page1_with_ghost),
        vec!["patient-bps-05", "patient-bps-17"]
    );
    assert!(page1_with_ghost.resources.page_info.has_next);
    assert_eq!(page1_with_ghost.total, Some(4));

    let result_with_ghost = backend.search(&tenant, &descending).await.unwrap();
    assert_eq!(
        ids(&result_with_ghost),
        vec![
            "patient-bps-29",
            "patient-bps-17",
            "patient-bps-05",
            "patient-bps-33",
        ]
    );
    assert_eq!(result_with_ghost.total, Some(4));

    // Plan guard: the ordering aggregation over `search_index` must be a
    // bounded index walk over the candidate set (`idx_search_composite`,
    // hinted, `resource_id: {$in: [...]}`), not a type-wide scan, and the
    // type-wide `distinct` pass over `resources` must not run at all.
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let db_name = backend.config().database_name.clone();
    let database = client.database(&db_name);

    if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
        eprintln!(
            "Skipping mongodb_integration_param_sort_is_bounded_by_the_candidate_set plan assertions: \
             {{profile: 2}} was refused ({e})"
        );
        return;
    }

    let _ = backend.search(&tenant, &descending).await.unwrap();

    let _ = database.run_command(doc! { "profile": 0_i32 }).await;

    let profile: Collection<Document> = database.collection("system.profile");
    let opts = mongodb::options::FindOptions::builder()
        .sort(doc! { "ts": -1_i32 })
        .limit(20)
        .build();
    let mut cursor = profile
        .find(doc! {
            "ns": format!("{db_name}.search_index"),
            "command.aggregate": "search_index",
        })
        .with_options(opts)
        .await
        .expect("failed to query system.profile");

    // Only the newest matching entry is of interest, so advance once rather
    // than looping (a `while` with an unconditional `break` trips
    // `clippy::never_loop`, which CI denies).
    let entry: Option<Document> = if cursor
        .advance()
        .await
        .expect("failed to advance profile cursor")
    {
        Some(
            cursor
                .deserialize_current()
                .expect("failed to deserialize profile entry"),
        )
    } else {
        None
    };
    let entry = entry.expect("expected a profiled aggregate on search_index");

    let plan_summary = entry.get_str("planSummary").unwrap_or_default();
    assert!(
        plan_summary.contains("resource_id: 1"),
        "expected the composite index (naming resource_id) in the plan, got: {plan_summary}"
    );

    let keys_examined = entry
        .get_i64("keysExamined")
        .or_else(|_| entry.get_i32("keysExamined").map(i64::from))
        .expect("profile entry missing keysExamined");
    assert!(
        keys_examined <= 12,
        "keysExamined {keys_examined} exceeds the bounded-candidate-set budget (<=12)"
    );

    let command = entry
        .get_document("command")
        .expect("profile entry missing command");
    let pipeline = command
        .get_array("pipeline")
        .expect("profile entry missing pipeline");
    let first_stage = pipeline
        .first()
        .and_then(mongodb::bson::Bson::as_document)
        .expect("pipeline[0] is not a document");
    let match_stage = first_stage
        .get_document("$match")
        .expect("pipeline[0] missing $match");
    assert!(
        match_stage.contains_key("resource_id"),
        "expected $match to filter by resource_id, got: {match_stage:?}"
    );

    let distinct_on_resources = profile
        .count_documents(doc! { "command.distinct": "resources" })
        .await
        .expect("failed to count distinct-on-resources profile entries");
    assert_eq!(
        distinct_on_resources, 0,
        "the bounded path must not run a type-wide distinct on resources"
    );
}

/// #1040: the parameter-sort aggregation mapped `Quantity` sorts to
/// `value_number`, but the search-index writer stores quantity values in
/// `value_quantity_value` — so `_sort=value-quantity` matched nothing and
/// silently degraded to id order.
#[tokio::test]
async fn mongodb_integration_param_sort_by_quantity_orders_by_value() {
    let Some(backend) = create_backend_with_full_registry("param_sort_quantity").await else {
        eprintln!(
            "Skipping mongodb_integration_param_sort_by_quantity_orders_by_value (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-psqty");

    for (id, value) in [
        ("obs-qty-a", 150.0),
        ("obs-qty-b", 5.0),
        ("obs-qty-c", 42.0),
    ] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7" }] },
                    "valueQuantity": {
                        "value": value,
                        "unit": "kg",
                        "system": "http://unitsofmeasure.org",
                        "code": "kg"
                    }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let ids = |result: &helios_persistence::core::SearchResult| {
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>()
    };

    let ascending = SearchQuery::new("Observation")
        .with_sort(
            SortDirective::parse("value-quantity").with_param_type(Some(SearchParamType::Quantity)),
        )
        .with_count(10);
    let result = backend.search(&tenant, &ascending).await.unwrap();
    assert_eq!(ids(&result), vec!["obs-qty-b", "obs-qty-c", "obs-qty-a"]);

    let descending = SearchQuery::new("Observation")
        .with_sort(
            SortDirective::parse("-value-quantity")
                .with_param_type(Some(SearchParamType::Quantity)),
        )
        .with_count(10);
    let result = backend.search(&tenant, &descending).await.unwrap();
    assert_eq!(ids(&result), vec!["obs-qty-a", "obs-qty-c", "obs-qty-b"]);

    // The bounded path (a candidate set from a `code` filter) must honour
    // the same quantity mapping.
    let filtered_ascending = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("29463-7")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(
            SortDirective::parse("value-quantity").with_param_type(Some(SearchParamType::Quantity)),
        )
        .with_count(10);
    let result = backend.search(&tenant, &filtered_ascending).await.unwrap();
    assert_eq!(ids(&result), vec!["obs-qty-b", "obs-qty-c", "obs-qty-a"]);
}

/// #1055: `_id`/`_lastUpdated` used to bypass the generic modifier dispatch
/// entirely, so `:not` returned the exact inverse of the request and
/// `:missing` compared the boolean literal against the id/date fields
/// (`_lastUpdated:missing` even 400'd, since "true"/"false" is not a date).
#[tokio::test]
async fn mongodb_integration_search_id_and_last_updated_modifiers() {
    let Some(backend) = create_backend_with_full_registry("id_last_updated_modifiers").await else {
        eprintln!(
            "Skipping mongodb_integration_search_id_and_last_updated_modifiers (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-id-modifiers");

    for id in ["patient-idm-1", "patient-idm-2", "patient-idm-3"] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": id,
                    "name": [{"family": format!("Idm-{}", id)}],
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let ids = |result: &helios_persistence::core::SearchResult| {
        let mut got = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>();
        got.sort();
        got
    };

    // Control: plain `_id=patient-idm-1` is unaffected by this change.
    let plain = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("patient-idm-1")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &plain).await.unwrap();
    assert_eq!(ids(&result), vec!["patient-idm-1"]);
    assert_eq!(backend.search_count(&tenant, &plain).await.unwrap(), 1);

    // `_id:not=patient-idm-1` -> everyone EXCEPT patient-idm-1. Before the
    // fix this returned ONLY patient-idm-1 (the exact inverse) with count 1.
    let not_one = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Not),
        values: vec![SearchValue::eq("patient-idm-1")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &not_one).await.unwrap();
    assert_eq!(ids(&result), vec!["patient-idm-2", "patient-idm-3"]);
    assert_eq!(backend.search_count(&tenant, &not_one).await.unwrap(), 2);

    // `_id:not=patient-idm-1,patient-idm-2` -> only patient-idm-3.
    let not_two = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Not),
        values: vec![
            SearchValue::eq("patient-idm-1"),
            SearchValue::eq("patient-idm-2"),
        ],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &not_two).await.unwrap();
    assert_eq!(ids(&result), vec!["patient-idm-3"]);

    // `_id:missing=false` -> every live resource of the type. Before the fix
    // this returned nothing (the filter compared ids against the string
    // "false").
    let id_missing_false = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Missing),
        values: vec![SearchValue::eq("false")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &id_missing_false).await.unwrap();
    assert_eq!(
        ids(&result),
        vec!["patient-idm-1", "patient-idm-2", "patient-idm-3"]
    );

    // `_id:missing=true` -> empty. NOT a discriminator on its own: `{id:
    // "true"}` matched nothing before the fix too, so this passes either way
    // — the filter-shape unit tests above are what actually pin this case.
    let id_missing_true = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Missing),
        values: vec![SearchValue::eq("true")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &id_missing_true).await.unwrap();
    assert!(ids(&result).is_empty());

    // `_lastUpdated:missing=false` -> every live resource. Before the fix
    // this was a hard 400 (`Invalid date value 'false'`).
    let lu_missing_false = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_lastUpdated".to_string(),
        param_type: SearchParamType::Date,
        modifier: Some(SearchModifier::Missing),
        values: vec![SearchValue::eq("false")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &lu_missing_false).await.unwrap();
    assert_eq!(
        ids(&result),
        vec!["patient-idm-1", "patient-idm-2", "patient-idm-3"]
    );

    // `_lastUpdated:missing=true` -> empty. Before the fix this was a hard
    // 400 (`Invalid date value 'true'`), not an empty bundle.
    let lu_missing_true = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_lastUpdated".to_string(),
        param_type: SearchParamType::Date,
        modifier: Some(SearchModifier::Missing),
        values: vec![SearchValue::eq("true")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &lu_missing_true).await.unwrap();
    assert!(ids(&result).is_empty());
}

/// #1528 review round 2 finding 2: no test combined a positive `_id` seed
/// with `:not`, `:missing`, a compartment, or a top-level composite — the
/// path that replaces `matching_resource_ids_complement_only` for a positive
/// `_id` (`seeded_matching_resource_ids` with an empty `normal`, and the
/// `hint: true` branches of `retain_matching_candidates` it drives) had no
/// coverage for any of them. Each case here is also checked with
/// `search_count`.
#[tokio::test]
async fn mongodb_integration_search_id_seed_with_not_missing_compartment_and_composite() {
    let Some(backend) =
        create_backend_with_full_registry("id_seed_not_missing_compartment_composite").await
    else {
        eprintln!(
            "Skipping mongodb_integration_search_id_seed_with_not_missing_compartment_and_composite \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-id-seed-not-missing-compartment");

    let ids = |result: &helios_persistence::core::SearchResult| {
        let mut got = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>();
        got.sort();
        got
    };

    // --- _id=a,b & status:not=amended -> [a] ----------------------------
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idn-a",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "idn-code"}]},
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idn-b",
                "status": "amended",
                "code": {"coding": [{"system": "http://loinc.org", "code": "idn-code"}]},
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let id_not = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("obs-idn-a"), SearchValue::eq("obs-idn-b")],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "status".to_string(),
            param_type: SearchParamType::Token,
            modifier: Some(SearchModifier::Not),
            values: vec![SearchValue::eq("amended")],
            chain: vec![],
            components: vec![],
        });
    let result = backend
        .search(&tenant, &id_not)
        .await
        .expect("_id seed plus status:not must stay inside the seed");
    assert_eq!(
        ids(&result),
        vec!["obs-idn-a"],
        "obs-idn-b has status=amended and must be excluded by :not"
    );
    assert_eq!(backend.search_count(&tenant, &id_not).await.unwrap(), 1);

    // --- _id=a,c & code:missing=true/false -> [c] / [a] ------------------
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idm-with-code",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "idm-code"}]},
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idm-no-code",
                "status": "final",
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let id_missing_true = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![
                SearchValue::eq("obs-idm-with-code"),
                SearchValue::eq("obs-idm-no-code"),
            ],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            modifier: Some(SearchModifier::Missing),
            values: vec![SearchValue::eq("true")],
            chain: vec![],
            components: vec![],
        });
    let result = backend
        .search(&tenant, &id_missing_true)
        .await
        .expect("_id seed plus code:missing=true must stay inside the seed");
    assert_eq!(
        ids(&result),
        vec!["obs-idm-no-code"],
        "only the resource with no `code` at all satisfies :missing=true"
    );
    assert_eq!(
        backend
            .search_count(&tenant, &id_missing_true)
            .await
            .unwrap(),
        1
    );

    let id_missing_false = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![
                SearchValue::eq("obs-idm-with-code"),
                SearchValue::eq("obs-idm-no-code"),
            ],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            modifier: Some(SearchModifier::Missing),
            values: vec![SearchValue::eq("false")],
            chain: vec![],
            components: vec![],
        });
    let result = backend
        .search(&tenant, &id_missing_false)
        .await
        .expect("_id seed plus code:missing=false must stay inside the seed");
    assert_eq!(
        ids(&result),
        vec!["obs-idm-with-code"],
        "only the resource that actually has `code` satisfies :missing=false"
    );
    assert_eq!(
        backend
            .search_count(&tenant, &id_missing_false)
            .await
            .unwrap(),
        1
    );

    // --- _id + compartment + status:not -----------------------------------
    use helios_persistence::types::CompartmentMembership;

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idc-member-final",
                "status": "final",
                "subject": {"reference": "Patient/idc-p1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idc-member-amended",
                "status": "amended",
                "subject": {"reference": "Patient/idc-p1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idc-non-member",
                "status": "final",
                "subject": {"reference": "Patient/idc-p2"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let mut id_compartment_not = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![
            SearchValue::eq("obs-idc-member-final"),
            SearchValue::eq("obs-idc-member-amended"),
            SearchValue::eq("obs-idc-non-member"),
        ],
        chain: vec![],
        components: vec![],
    });
    id_compartment_not = id_compartment_not.with_parameter(SearchParameter {
        name: "status".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Not),
        values: vec![SearchValue::eq("amended")],
        chain: vec![],
        components: vec![],
    });
    id_compartment_not.compartment = Some(CompartmentMembership {
        params: vec!["subject".to_string()],
        reference: "Patient/idc-p1".to_string(),
    });

    let result = backend
        .search(&tenant, &id_compartment_not)
        .await
        .expect("_id seed plus compartment plus status:not must stay inside the seed");
    assert_eq!(
        ids(&result),
        vec!["obs-idc-member-final"],
        "the amended member is excluded by :not and the non-member is excluded by the \
         compartment, leaving only the final member"
    );
    assert_eq!(
        backend
            .search_count(&tenant, &id_compartment_not)
            .await
            .unwrap(),
        1
    );

    // --- _id + component-code-value-quantity, with the seed driving -------
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idcc-hit",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}]},
                "component": [{
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
                    "valueQuantity": {
                        "value": 120,
                        "unit": "mmHg",
                        "system": "http://unitsofmeasure.org"
                    }
                }]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-idcc-seed-nomatch",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}]},
                "component": [{
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
                    "valueQuantity": {
                        "value": 50,
                        "unit": "mmHg",
                        "system": "http://unitsofmeasure.org"
                    }
                }]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    // Match the composite but sit outside the `_id` seed -- proves the
    // *seed*, not just the composite filter, is doing the constraining, and
    // pads the composite's total population past the 2-id seed so the seed
    // wins the driver race.
    for id in ["obs-idcc-outside-1", "obs-idcc-outside-2"] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}]},
                    "component": [{
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
                        "valueQuantity": {
                            "value": 130,
                            "unit": "mmHg",
                            "system": "http://unitsofmeasure.org"
                        }
                    }]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let id_composite = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![
                SearchValue::eq("obs-idcc-hit"),
                SearchValue::eq("obs-idcc-seed-nomatch"),
            ],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "component-code-value-quantity".to_string(),
            param_type: SearchParamType::Composite,
            modifier: None,
            values: vec![SearchValue::eq("8480-6$gt100")],
            chain: vec![],
            components: vec![
                CompositeSearchComponent {
                    param_type: SearchParamType::Token,
                    param_name: "component-code".to_string(),
                },
                CompositeSearchComponent {
                    param_type: SearchParamType::Quantity,
                    param_name: "component-value-quantity".to_string(),
                },
            ],
        });

    // The 2-id seed is smaller than the composite's 3-match population
    // (obs-idcc-hit plus the two outside-seed hits), so the seed drives here
    // — exercising the composite-pair-check branch of
    // `retain_matching_candidates` under `hint: true`, which no other
    // composite test in this file reaches (they all go through the
    // `hint: false` driver-cursor branch instead).
    let result = backend
        .search(&tenant, &id_composite)
        .await
        .expect("_id seed plus a composite must stay inside the seed");
    assert_eq!(
        ids(&result),
        vec!["obs-idcc-hit"],
        "obs-idcc-seed-nomatch is in the seed but fails the composite; the two outside-seed \
         hits match the composite but are outside the seed"
    );
    assert_eq!(
        backend.search_count(&tenant, &id_composite).await.unwrap(),
        1
    );
}

/// The `:missing` / `:not` complements, the unfiltered parameter sort and the
/// compartment restriction collect resource ids. A `distinct` reply is one BSON
/// document and fails past 16 MB (about 345,000 UUID-length ids) however few
/// rows a request asks for, so none of these may use `distinct`: the profiler
/// must show no `distinct` on `resources` or `search_index`. The results must
/// stay the same, including with a deleted resource and a stale `search_index`
/// row for a resource that no longer exists.
#[tokio::test]
async fn mongodb_integration_id_set_queries_do_not_use_distinct() {
    use helios_persistence::types::CompartmentMembership;

    let Some(backend) = create_backend_with_full_registry("id_sets_no_distinct").await else {
        eprintln!(
            "Skipping mongodb_integration_id_set_queries_do_not_use_distinct (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-id-sets-no-distinct");
    for (id, gender, birth_date) in [
        ("nd-a", Some("female"), "1990-01-01"),
        ("nd-b", Some("male"), "1970-01-01"),
        ("nd-c", None, "1980-01-01"),
        ("nd-deleted", Some("female"), "2000-01-01"),
    ] {
        let mut patient = json!({ "resourceType": "Patient", "id": id, "birthDate": birth_date });
        if let Some(gender) = gender {
            patient["gender"] = json!(gender);
        }
        backend
            .seed_create(&tenant, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }
    for (id, subject, status) in [
        ("nd-o1", "Patient/nd-a", "final"),
        ("nd-o2", "Patient/nd-a", "cancelled"),
        ("nd-o3", "Patient/nd-b", "final"),
    ] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": status,
                    "code": { "text": "id-set" },
                    "subject": { "reference": subject },
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    backend
        .seed_delete(&tenant, "Patient", "nd-deleted")
        .await
        .unwrap();

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let db_name = backend.config().database_name.clone();
    let database = client.database(&db_name);

    // Stale rows: copies of nd-a's gender and birthdate rows for a resource
    // that does not exist.
    let search_index: Collection<Document> = database.collection("search_index");
    let mut rows = search_index
        .find(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": "Patient",
            "resource_id": "nd-a",
            "param_name": { "$in": ["gender", "birthdate"] },
        })
        .await
        .unwrap();
    let mut stale = Vec::new();
    while rows.advance().await.unwrap() {
        let mut row: Document = rows.deserialize_current().unwrap();
        row.remove("_id");
        row.insert("resource_id", "nd-stale");
        stale.push(row);
    }
    assert_eq!(stale.len(), 2, "nd-a has one gender and one birthdate row");
    search_index.insert_many(stale).await.unwrap();

    let token = |name: &str, modifier: SearchModifier, value: &str| SearchParameter {
        name: name.to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(modifier),
        values: vec![SearchValue::eq(value)],
        chain: vec![],
        components: vec![],
    };
    let mut compartment_not = SearchQuery::new("Observation").with_parameter(token(
        "status",
        SearchModifier::Not,
        "cancelled",
    ));
    compartment_not.compartment = Some(CompartmentMembership {
        params: vec!["subject".to_string()],
        reference: "Patient/nd-a".to_string(),
    });
    let queries = [
        (
            "gender:missing=true",
            SearchQuery::new("Patient").with_parameter(token(
                "gender",
                SearchModifier::Missing,
                "true",
            )),
            vec!["nd-c"],
        ),
        (
            "gender:missing=false",
            SearchQuery::new("Patient").with_parameter(token(
                "gender",
                SearchModifier::Missing,
                "false",
            )),
            vec!["nd-a", "nd-b"],
        ),
        (
            "gender:not=male",
            SearchQuery::new("Patient").with_parameter(token(
                "gender",
                SearchModifier::Not,
                "male",
            )),
            vec!["nd-a", "nd-c"],
        ),
        (
            "_sort=birthdate",
            SearchQuery::new("Patient").with_sort(
                SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)),
            ),
            vec!["nd-b", "nd-c", "nd-a"],
        ),
        (
            "Patient/nd-a compartment, status:not=cancelled",
            compartment_not,
            vec!["nd-o1"],
        ),
    ];
    let ids = |result: &helios_persistence::core::SearchResult, sorted: bool| {
        let mut ids: Vec<String> = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        if !sorted {
            ids.sort();
        }
        ids
    };

    // Results first, unconditionally, so a server that refuses profiling still
    // leaves a checked test.
    for (label, query, expected) in &queries {
        let result = backend.search(&tenant, query).await.unwrap();
        assert_eq!(ids(&result, !query.sort.is_empty()), *expected, "{label}");
    }

    if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
        eprintln!(
            "Skipping mongodb_integration_id_set_queries_do_not_use_distinct profiler \
             assertions: {{profile: 2}} was refused ({e})"
        );
        return;
    }
    for (label, query, _) in &queries {
        backend
            .search(&tenant, query)
            .await
            .unwrap_or_else(|e| panic!("{label}: {e}"));
    }
    let _ = database.run_command(doc! { "profile": 0_i32 }).await;

    let profile: Collection<Document> = database.collection("system.profile");
    let namespaces = [
        format!("{db_name}.resources"),
        format!("{db_name}.search_index"),
    ];
    let recorded = profile
        .count_documents(doc! { "ns": { "$in": namespaces.to_vec() } })
        .await
        .expect("failed to count profile entries");
    assert!(recorded > 0, "the profiler recorded the searches");
    let distinct = profile
        .count_documents(doc! {
            "ns": { "$in": namespaces.to_vec() },
            "command.distinct": { "$exists": true },
        })
        .await
        .expect("failed to count distinct commands");
    assert_eq!(
        distinct, 0,
        "id sets must be read through a cursor, not distinct"
    );
}

/// Complement searches (`:missing=false`, `:not`) must return every matching
/// resource, not just the first cursor batch.
#[tokio::test]
async fn mongodb_integration_complement_search_reads_complete_pages() {
    let Some(backend) = create_backend_with_full_registry("id_sets_multiple_batches").await else {
        eprintln!(
            "Skipping mongodb_integration_complement_search_reads_complete_pages (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-id-sets-multiple-batches");
    // Exceeds the default initial cursor batch MongoDB returns for a find.
    let expected: Vec<String> = (0..300).map(|i| format!("batch-{i:03}")).collect();
    for id in &expected {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({ "resourceType": "Patient", "id": id, "gender": "female" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let queries = [
        (SearchModifier::Missing, "false"),
        (SearchModifier::Not, "male"),
    ]
    .into_iter()
    .map(|(modifier, value)| {
        SearchQuery::new("Patient")
            .with_count(expected.len() as u32)
            .with_parameter(SearchParameter {
                name: "gender".to_string(),
                param_type: SearchParamType::Token,
                modifier: Some(modifier),
                values: vec![SearchValue::eq(value)],
                chain: vec![],
                components: vec![],
            })
    })
    .collect::<Vec<_>>();

    for query in &queries {
        let result = backend.search(&tenant, query).await.unwrap();
        let mut actual: Vec<String> = result
            .resources
            .items
            .iter()
            .map(|resource| resource.id().to_string())
            .collect();
        actual.sort();
        assert_eq!(actual, expected, "query={query:?}");
        assert!(!result.resources.page_info.has_next);
    }
}

/// #1528: `_id` never bounded what `matching_resource_ids` read from
/// `search_index` — a single `_id` plus an unrelated normal parameter drove
/// entirely off that parameter's own population, however large. With enough
/// rows for that parameter this hits the 300,000-id cap (`TooManyResults`,
/// a 422) even though the query can only ever match the one requested id.
/// This test stays far below the cap (a plain profiler assertion instead) so
/// it runs in milliseconds; `mongodb_integration_large_id_seed_with_selective_term_drives_from_the_term`
/// below is what actually exercises the driver-competition logic the cap
/// motivates.
#[tokio::test]
async fn mongodb_integration_search_id_bounds_a_broad_term() {
    let Some(backend) = create_backend_with_full_registry("id_bounds_broad_term").await else {
        eprintln!(
            "Skipping mongodb_integration_search_id_bounds_a_broad_term (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-id-bounds-broad-term");

    for (id, status) in [("obs-ibt-a", "final"), ("obs-ibt-b", "amended")] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": status,
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7" }] },
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    // A broad `status=final` population: pre-fix, the driver cursor for the
    // lone normal parameter has to read every one of these before `_id` is
    // ever consulted.
    let raw_client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let raw_db = raw_client.database(&backend.config().database_name);
    let search_index: Collection<Document> = raw_db.collection("search_index");
    let synthetic: Vec<Document> = (0..2000)
        .map(|n| {
            doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": "Observation",
                "resource_id": format!("syn-ibt-{n}"),
                "param_name": "status",
                "param_url": "http://hl7.org/fhir/SearchParameter/Observation-status",
                "value_token_system": "http://hl7.org/fhir/observation-status",
                "value_token_code": "final",
            }
        })
        .collect();
    search_index
        .insert_many(synthetic)
        .await
        .expect("failed to insert synthetic search_index rows");

    let query = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("obs-ibt-a")],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "status".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("final")],
            chain: vec![],
            components: vec![],
        });

    // Functional check first, unconditionally (#1528 review finding 6): if
    // the server below refuses profiling, the test must still have verified
    // correctness rather than exiting having checked nothing at all.
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("_id plus a broad term must not scan that term's whole population");
    assert_eq!(
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>(),
        vec!["obs-ibt-a".to_string()]
    );

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let db_name = backend.config().database_name.clone();
    let database = client.database(&db_name);
    if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
        eprintln!(
            "Skipping mongodb_integration_search_id_bounds_a_broad_term plan assertions: \
             {{profile: 2}} was refused ({e})"
        );
        return;
    }

    let _ = backend
        .search(&tenant, &query)
        .await
        .expect("_id plus a broad term must not scan that term's whole population");

    let _ = database.run_command(doc! { "profile": 0_i32 }).await;

    // Sum every `search_index` command's `keysExamined` in the window,
    // including `getmore` continuations (a driver cursor spanning more than
    // one batch would otherwise hide its cost from a query-only count).
    let profile: Collection<Document> = database.collection("system.profile");
    let mut cursor = profile
        .find(doc! { "ns": format!("{db_name}.search_index") })
        .await
        .expect("failed to query system.profile");
    let mut total_keys_examined: i64 = 0;
    while cursor
        .advance()
        .await
        .expect("failed to advance profile cursor")
    {
        let entry: Document = cursor
            .deserialize_current()
            .expect("failed to deserialize profile entry");
        if let Ok(k) = entry
            .get_i64("keysExamined")
            .or_else(|_| entry.get_i32("keysExamined").map(i64::from))
        {
            total_keys_examined += k;
        }
    }
    assert!(
        total_keys_examined <= 50,
        "keysExamined {total_keys_examined} — `_id=obs-ibt-a&status=final` must not scan \
         the 2,000-row `status=final` population to find the one requested id"
    );
}

/// #1528: a seed of several hundred `_id` values — realistic once a chain,
/// `_has` or `_list` resolves to one (`search/chain_resolver.rs`,
/// `search/list_resolver.rs`) — combined with a broad `date` range must stay
/// bounded by the *seed*, not by the date population, and must use
/// `idx_search_composite` (the only index a seeded check can be hinted onto;
/// `distinct` cannot take a hint).
#[tokio::test]
async fn mongodb_integration_search_id_seed_of_600_bounds_a_date_range() {
    let Some(backend) = create_backend_with_full_registry("id_seed_600_date_range").await else {
        eprintln!(
            "Skipping mongodb_integration_search_id_seed_of_600_bounds_a_date_range (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-id-seed-600-date");

    let hit_ids = ["obs-s600-hit-0", "obs-s600-hit-1", "obs-s600-hit-2"];
    for id in hit_ids {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7" }] },
                    "effectiveDateTime": "2020-06-01",
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    // ~10k synthetic `date` rows the seed must NOT be bounded by. (#1528
    // review finding 1: at 2,000 rows the fixed cost — a ~601-key seed probe
    // plus ~600 seeded keys — and the unfixed cost — scanning the whole
    // population — landed too close together (2,003 examined against a
    // 2,000 budget) to reliably fail if the fix regressed; 10,000 widens
    // that margin by 5x while the fixed cost stays flat, since it tracks the
    // seed's size, not the population's.)
    let raw_client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let raw_db = raw_client.database(&backend.config().database_name);
    let search_index: Collection<Document> = raw_db.collection("search_index");
    let synthetic: Vec<Document> = (0..10_000)
        .map(|n| {
            doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": "Observation",
                "resource_id": format!("syn-s600-{n}"),
                "param_name": "date",
                "param_url": "http://hl7.org/fhir/SearchParameter/Observation-date",
                "value_date": mongodb::bson::DateTime::from_millis(1_590_000_000_000),
                "value_date_end": mongodb::bson::DateTime::from_millis(1_590_000_000_001),
                "value_date_precision": "second",
            }
        })
        .collect();
    search_index
        .insert_many(synthetic)
        .await
        .expect("failed to insert synthetic search_index date rows");

    // 600 `_id` values: the 3 real hits plus 597 of the synthetic ids (which
    // have a matching `date` row but are not live resources, so they drop
    // out at the final `resources` fetch — only correctness-neutral padding
    // to reach a realistic chain-resolved seed size).
    let seed_ids: Vec<SearchValue> = hit_ids
        .iter()
        .map(|id| SearchValue::eq(*id))
        .chain((0..597).map(|n| SearchValue::eq(format!("syn-s600-{n}"))))
        .collect();
    assert_eq!(seed_ids.len(), 600);

    let query = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: seed_ids,
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "date".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::new(SearchPrefix::Ge, "2000")],
            chain: vec![],
            components: vec![],
        })
        .with_count(10);

    // Functional check first, unconditionally (#1528 review finding 6): if
    // the server below refuses profiling, the test must still have verified
    // correctness rather than exiting having checked nothing at all.
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("a 600-id seed plus a date range must not hit the id-set cap");
    let mut ids: Vec<String> = result
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["obs-s600-hit-0", "obs-s600-hit-1", "obs-s600-hit-2"]
    );

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let db_name = backend.config().database_name.clone();
    let database = client.database(&db_name);
    if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
        eprintln!(
            "Skipping mongodb_integration_search_id_seed_of_600_bounds_a_date_range plan \
             assertions: {{profile: 2}} was refused ({e})"
        );
        return;
    }

    let _ = backend
        .search(&tenant, &query)
        .await
        .expect("a 600-id seed plus a date range must not hit the id-set cap");

    let _ = database.run_command(doc! { "profile": 0_i32 }).await;

    // #1528 review finding 1: every v2 value index (`idx_search_date_v3`
    // included) ends its key pattern in `resource_id` (`search_index_catalog.rs`),
    // so an *unhinted* IXSCAN on the date population also satisfies
    // `planSummary.contains("resource_id: 1")` — this pinned nothing, and
    // would have passed on origin/main's own (unfixed) driver-cursor plan for
    // this same query too. Pin the literal hint on the bounded membership
    // aggregate instead of inferring access from a plan-summary field name.
    let profile: Collection<Document> = database.collection("system.profile");
    let mut cursor = profile
        .find(doc! { "ns": format!("{db_name}.search_index") })
        .await
        .expect("failed to query system.profile");
    let mut total_keys_examined: i64 = 0;
    let mut saw_composite_hint = false;
    while cursor
        .advance()
        .await
        .expect("failed to advance profile cursor")
    {
        let entry: Document = cursor
            .deserialize_current()
            .expect("failed to deserialize profile entry");
        if let Ok(k) = entry
            .get_i64("keysExamined")
            .or_else(|_| entry.get_i32("keysExamined").map(i64::from))
        {
            total_keys_examined += k;
        }
        if let Ok(command) = entry.get_document("command")
            && command.get_str("aggregate") == Ok("search_index")
            && command.get_str("hint") == Ok("idx_search_composite")
        {
            saw_composite_hint = true;
        }
    }
    assert!(
        saw_composite_hint,
        "expected a membership aggregate on search_index hinted onto idx_search_composite, \
         proving a seeded check ran"
    );
    assert!(
        total_keys_examined <= 2_000,
        "keysExamined {total_keys_examined} — a 600-id seed must not scan the 10,000-row \
         `date` population"
    );
}

/// #1528: a seed always driving is a speed regression once chains/`_has`/
/// `_list` can push tens or hundreds of thousands of ids into `_id` with no
/// cap (`search/chain_resolver.rs`) — a sibling parameter that is far more
/// selective must still win the driver slot and drive in roughly one round
/// trip, not one per 512-id chunk of the seed.
#[tokio::test]
async fn mongodb_integration_large_id_seed_with_selective_term_drives_from_the_term() {
    let Some(backend) = create_backend_with_full_registry("large_seed_selective_term").await else {
        eprintln!(
            "Skipping mongodb_integration_large_id_seed_with_selective_term_drives_from_the_term \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-large-seed-selective-term");

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-lsst-hit",
                "status": "final",
                "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7-lsst-only" }] },
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-lsst-other",
                "status": "final",
                "code": { "coding": [{ "system": "http://loinc.org", "code": "other-code" }] },
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // A chain/`_has`/`_list` resolution with no cap (#1528) can realistically
    // push tens of thousands of ids into `_id`.
    let mut seed_values: Vec<SearchValue> = (0..50_000)
        .map(|n| SearchValue::eq(format!("absent-lsst-{n}")))
        .collect();
    seed_values.push(SearchValue::eq("obs-lsst-hit"));

    let query = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: seed_values,
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("29463-7-lsst-only")],
            chain: vec![],
            components: vec![],
        });

    // Functional check first, unconditionally (#1528 review finding 6): if
    // the server below refuses profiling, the test must still have verified
    // correctness rather than exiting having checked nothing at all.
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("a large _id seed plus a selective term must not hit the id-set cap");
    assert_eq!(
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>(),
        vec!["obs-lsst-hit".to_string()]
    );

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let db_name = backend.config().database_name.clone();
    let database = client.database(&db_name);
    if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
        eprintln!(
            "Skipping mongodb_integration_large_id_seed_with_selective_term_drives_from_the_term \
             plan assertions: {{profile: 2}} was refused ({e})"
        );
        return;
    }

    let _ = backend
        .search(&tenant, &query)
        .await
        .expect("a large _id seed plus a selective term must not hit the id-set cap");

    let _ = database.run_command(doc! { "profile": 0_i32 }).await;

    // The selective term must drive: a handful of `search_index` commands
    // total (the driver-selection probe plus one driver find), never one per
    // 512-id chunk of the 50,001-id seed (which would be about 98).
    let profile: Collection<Document> = database.collection("system.profile");
    let command_count = profile
        .count_documents(doc! { "ns": format!("{db_name}.search_index") })
        .await
        .expect("failed to count profile entries");
    assert!(
        command_count <= 5,
        "expected the selective `code` term to drive (a handful of search_index commands), \
         got {command_count} — the _id seed must have driven instead"
    );
}

/// #1528 review finding 3: `matching_resource_ids`'s in-memory
/// `candidates.retain(|id| seed.contains(id))` (right after a *normal*
/// parameter — not the seed — wins the driver race) has no test that fails
/// if it's deleted. None of the three tests above exercise it: in the first
/// two the seed itself drives, and in the third the driver's one surviving
/// candidate is already inside the seed. This sets up a driver whose
/// surviving candidates are only *mostly* outside the seed.
///
/// Note the functional `assert_eq!` below is a sanity check only: even with
/// the `retain` deleted, the 300 outside-seed synthetic ids have no
/// `resources` row, and `build_resource_filter` re-applies `_id` against
/// `resources`, so they could never reach `result.resources` either way. The
/// actual regression guard is the profiler assertion further down —
/// `smallest_in_len <= 3` — which fails if the sibling `status` check ever
/// sees the undrained 303 instead of the (at most 3) seed-intersected
/// candidates.
#[tokio::test]
async fn mongodb_integration_id_seed_bounds_a_non_seed_drivers_sibling_check() {
    let Some(backend) = create_backend_with_full_registry("id_seed_bounds_non_seed_driver").await
    else {
        eprintln!(
            "Skipping mongodb_integration_id_seed_bounds_a_non_seed_drivers_sibling_check \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-id-seed-non-seed-driver");

    let hit_ids = ["obs-tgap-hit-0", "obs-tgap-hit-1", "obs-tgap-hit-2"];
    for id in hit_ids {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7-tgap-only" }] },
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let raw_client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let raw_db = raw_client.database(&backend.config().database_name);
    let search_index: Collection<Document> = raw_db.collection("search_index");

    // 597 synthetic ids INSIDE the seed: a `status=final` row only, no
    // `code` row — padding to a realistic seed size, and proof the seed
    // intersection isn't a no-op (these must NOT survive, either, since they
    // never match `code`).
    let in_seed_synthetic: Vec<Document> = (0..597)
        .map(|n| {
            doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": "Observation",
                "resource_id": format!("syn-tgap-in-{n}"),
                "param_name": "status",
                "param_url": "http://hl7.org/fhir/SearchParameter/Observation-status",
                "value_token_system": "http://hl7.org/fhir/observation-status",
                "value_token_code": "final",
            }
        })
        .collect();
    search_index
        .insert_many(in_seed_synthetic)
        .await
        .expect("failed to insert in-seed synthetic rows");

    // 300 synthetic ids OUTSIDE the seed: both a `code` row (so `code` drives
    // with a population of 303, well under the 600-id seed) and a
    // `status=final` row, so that if the seed intersection were skipped
    // they'd also survive the sibling `status` check — widening that check's
    // `resource_id: $in` to up to 303 entries, which the profiler assertion
    // below catches. They can never appear in `result.resources` regardless,
    // since they have no `resources` row.
    let mut outside_seed_synthetic = Vec::with_capacity(600);
    for n in 0..300 {
        let id = format!("syn-tgap-out-{n}");
        outside_seed_synthetic.push(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": "Observation",
            "resource_id": &id,
            "param_name": "code",
            "param_url": "http://hl7.org/fhir/SearchParameter/Observation-code",
            "value_token_system": "http://loinc.org",
            "value_token_code": "29463-7-tgap-only",
        });
        outside_seed_synthetic.push(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": "Observation",
            "resource_id": &id,
            "param_name": "status",
            "param_url": "http://hl7.org/fhir/SearchParameter/Observation-status",
            "value_token_system": "http://hl7.org/fhir/observation-status",
            "value_token_code": "final",
        });
    }
    search_index
        .insert_many(outside_seed_synthetic)
        .await
        .expect("failed to insert outside-seed synthetic rows");

    // 600-id seed: the 3 real hits plus the 597 in-seed synthetic ids. `code`
    // matches 303 ids (300 outside-seed + the 3 hits) — less than 600, so
    // `code` (not the seed) wins the driver race.
    let seed_ids: Vec<SearchValue> = hit_ids
        .iter()
        .map(|id| SearchValue::eq(*id))
        .chain((0..597).map(|n| SearchValue::eq(format!("syn-tgap-in-{n}"))))
        .collect();
    assert_eq!(seed_ids.len(), 600);

    let query = SearchQuery::new("Observation")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: seed_ids,
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("29463-7-tgap-only")],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "status".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("final")],
            chain: vec![],
            components: vec![],
        });

    // Functional check first, unconditionally (#1528 review finding 6).
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("a non-seed driver's sibling check must still stay inside the _id seed");
    let mut ids: Vec<String> = result
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["obs-tgap-hit-0", "obs-tgap-hit-1", "obs-tgap-hit-2"],
        "sanity check only, not the regression guard: the synthetic ids have no `resources` \
         row, so `build_resource_filter` keeps them out of the result regardless of whether \
         the seed-intersection `retain` under test even runs — see the `smallest_in_len` \
         profiler assertion below for the check that actually catches its removal"
    );

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let db_name = backend.config().database_name.clone();
    let database = client.database(&db_name);
    if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
        eprintln!(
            "Skipping mongodb_integration_id_seed_bounds_a_non_seed_drivers_sibling_check plan \
             assertions: {{profile: 2}} was refused ({e})"
        );
        return;
    }

    let _ = backend
        .search(&tenant, &query)
        .await
        .expect("a non-seed driver's sibling check must still stay inside the _id seed");

    let _ = database.run_command(doc! { "profile": 0_i32 }).await;

    // The sibling status aggregation must carry only the seed-intersected
    // candidates (at most 3), not the 303 IDs returned by the code driver.
    fn find_resource_id_in_len(doc: &Document) -> Option<usize> {
        if let Ok(sub) = doc.get_document("resource_id")
            && let Ok(arr) = sub.get_array("$in")
        {
            return Some(arr.len());
        }
        for (_, v) in doc.iter() {
            match v {
                Bson::Document(d) => {
                    if let Some(n) = find_resource_id_in_len(d) {
                        return Some(n);
                    }
                }
                Bson::Array(items) => {
                    for item in items {
                        if let Bson::Document(d) = item
                            && let Some(n) = find_resource_id_in_len(d)
                        {
                            return Some(n);
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    let profile: Collection<Document> = database.collection("system.profile");
    let mut cursor = profile
        .find(doc! {
            "ns": format!("{db_name}.search_index"),
            "command.aggregate": "search_index",
        })
        .await
        .expect("failed to query system.profile");
    let mut smallest_in_len: Option<usize> = None;
    while cursor
        .advance()
        .await
        .expect("failed to advance profile cursor")
    {
        let entry: Document = cursor
            .deserialize_current()
            .expect("failed to deserialize profile entry");
        let command = entry
            .get_document("command")
            .expect("profile entry missing command");
        if let Some(n) = find_resource_id_in_len(command) {
            smallest_in_len = Some(smallest_in_len.map_or(n, |prev| prev.min(n)));
        }
    }
    let smallest_in_len = smallest_in_len
        .expect("expected an aggregate command on search_index checking `resource_id: $in`");
    assert!(
        smallest_in_len <= 3,
        "resource_id $in had {smallest_in_len} entries — the sibling `status` check must only \
         ever see the (at most 3) candidates left after intersecting with the _id seed, not the \
         303 the `code` driver actually read"
    );
}

/// #1528 review finding 4: a compartment-only query (no normal params, no
/// `:missing`/`:not`) combined with an `_id` seed must not always walk the
/// *seed* in 512-id chunks — a compartment's own membership is usually a
/// small, natural population (a few hundred encounters for one patient),
/// unrelated to the size of a resolved `_id` seed, which a chain/`_has`/
/// `_list` can make far larger. Probing the membership filter first, bounded
/// to `|seed|+1`, must let a small compartment answer in about one query
/// instead of one per seed chunk.
#[tokio::test]
async fn mongodb_integration_large_id_seed_with_small_compartment_drives_from_the_compartment() {
    use helios_persistence::types::CompartmentMembership;

    let Some(backend) = create_backend_with_full_registry("large_seed_small_compartment").await
    else {
        eprintln!(
            "Skipping mongodb_integration_large_id_seed_with_small_compartment_drives_from_the_compartment \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-large-seed-small-compartment");

    // In the compartment AND in the seed: must be in the result.
    for id in ["obs-lsc-a", "obs-lsc-b", "obs-lsc-c"] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "subject": {"reference": "Patient/lsc-p1"}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    // In the compartment but NOT in the seed: must be excluded (`_id` AND
    // compartment, not compartment alone).
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-lsc-unseeded-member",
                "status": "final",
                "subject": {"reference": "Patient/lsc-p1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    // In the seed but NOT in the compartment: must be excluded.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-lsc-other-patient",
                "status": "final",
                "subject": {"reference": "Patient/lsc-p2"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // A chain/`_has`/`_list` resolution with no cap (#1528) can realistically
    // push tens of thousands of ids into `_id`.
    let mut seed_values: Vec<SearchValue> = (0..50_000)
        .map(|n| SearchValue::eq(format!("absent-lsc-{n}")))
        .collect();
    seed_values.push(SearchValue::eq("obs-lsc-a"));
    seed_values.push(SearchValue::eq("obs-lsc-b"));
    seed_values.push(SearchValue::eq("obs-lsc-c"));
    seed_values.push(SearchValue::eq("obs-lsc-other-patient"));

    let mut query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: seed_values,
        chain: vec![],
        components: vec![],
    });
    query.compartment = Some(CompartmentMembership {
        params: vec!["subject".to_string()],
        reference: "Patient/lsc-p1".to_string(),
    });

    // Functional check first, unconditionally (#1528 review finding 6).
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("a large _id seed plus a small compartment must not hit the id-set cap");
    let mut ids: Vec<String> = result
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["obs-lsc-a", "obs-lsc-b", "obs-lsc-c"],
        "must be exactly the seed intersected with compartment membership"
    );

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect raw MongoDB client");
    let db_name = backend.config().database_name.clone();
    let database = client.database(&db_name);
    if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
        eprintln!(
            "Skipping mongodb_integration_large_id_seed_with_small_compartment_drives_from_the_compartment \
             plan assertions: {{profile: 2}} was refused ({e})"
        );
        return;
    }

    let _ = backend
        .search(&tenant, &query)
        .await
        .expect("a large _id seed plus a small compartment must not hit the id-set cap");

    let _ = database.run_command(doc! { "profile": 0_i32 }).await;

    // The small compartment must drive: a membership probe plus one
    // `distinct`, never one hinted `find` per 512-id chunk of the 50,004-id
    // seed (which would be about 98).
    let profile: Collection<Document> = database.collection("system.profile");
    let command_count = profile
        .count_documents(doc! { "ns": format!("{db_name}.search_index") })
        .await
        .expect("failed to count profile entries");
    assert!(
        command_count <= 6,
        "expected the small compartment to drive (a probe plus one distinct, with headroom for \
         incidental commands — same margin as the analogous selective-term test above), got \
         {command_count} — the _id seed must have driven instead"
    );
}

/// The in-DB runner compiles no compartment predicate, so a run carrying
/// `patient`/`group` filters is handed to the in-process engine over a scan
/// of the same collection instead of failing as uncompilable — and answers
/// the rows the SQL runners answer for the same filters. An unfiltered run
/// still takes the aggregation pipeline.
#[tokio::test]
async fn mongodb_integration_sof_runner_compartment_filters_fall_back_in_process() {
    use helios_persistence::core::sof_runner::{SofRunner, ViewFilters};
    use tokio_stream::StreamExt;

    let Some(backend) = create_backend("sof_compartment_fallback").await else {
        eprintln!(
            "Skipping mongodb_integration_sof_runner_compartment_filters_fall_back_in_process (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-sof-compartment-fallback");

    for resource in [
        json!({ "resourceType": "Patient", "id": "sof-p1" }),
        json!({ "resourceType": "Patient", "id": "sof-p2" }),
        json!({
            "resourceType": "Group",
            "id": "sof-g1",
            "type": "person",
            "actual": true,
            "member": [{ "entity": { "reference": "Patient/sof-p1" } }]
        }),
        json!({
            "resourceType": "Observation",
            "id": "sof-o1",
            "status": "final",
            "code": { "text": "x" },
            "subject": { "reference": "Patient/sof-p1" }
        }),
        json!({
            "resourceType": "Observation",
            "id": "sof-o2",
            "status": "final",
            "code": { "text": "x" },
            "subject": { "reference": "Patient/sof-p2" }
        }),
    ] {
        let resource_type = resource["resourceType"].as_str().unwrap().to_string();
        backend
            .seed_create(&tenant, &resource_type, resource, FhirVersion::default())
            .await
            .unwrap();
    }

    async fn observation_ids(
        runner: &dyn SofRunner,
        tenant: &TenantContext,
        filters: ViewFilters,
    ) -> Vec<String> {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{ "column": [{ "path": "id", "name": "obs_id" }] }]
        });
        let mut stream = runner
            .run_view(tenant, view, filters)
            .await
            .expect("run_view must succeed");
        let mut ids = Vec::new();
        while let Some(row) = stream.next().await {
            let row = row.expect("row must not be an error");
            ids.push(row["obs_id"].as_str().unwrap().to_string());
        }
        ids.sort();
        ids
    }

    let runner = backend.sof_runner().expect("MongoDB provides a SOF runner");

    assert_eq!(
        observation_ids(runner.as_ref(), &tenant, ViewFilters::default()).await,
        vec!["sof-o1", "sof-o2"]
    );
    assert_eq!(
        observation_ids(
            runner.as_ref(),
            &tenant,
            ViewFilters {
                patient: vec!["Patient/sof-p2".to_string()],
                ..Default::default()
            },
        )
        .await,
        vec!["sof-o2"]
    );
    assert_eq!(
        observation_ids(
            runner.as_ref(),
            &tenant,
            ViewFilters {
                group: vec!["Group/sof-g1".to_string()],
                ..Default::default()
            },
        )
        .await,
        vec!["sof-o1"]
    );
}

/// Exercises the streaming scan path introduced in issue #1060.
///
/// Seeds CHUNK_SIZE + 100 Observations split across two patients, then runs the
/// SOF in-process runner with a patient compartment filter. The corpus forces the
/// cursor to be read in more than one CHUNK_SIZE batch, verifying that batching
/// across the streaming path produces a correct, complete result set without
/// materialising the full Observation collection into memory.
#[tokio::test]
async fn mongodb_integration_sof_scan_streams_across_multiple_batches() {
    use helios_persistence::core::sof_runner::{SofRunner, ViewFilters};
    use tokio_stream::StreamExt;

    // CHUNK_SIZE inside in_process.rs is 1024.  We seed 1_124 Observations
    // (1_024 + 100) so the cursor must produce at least two batches.
    const CHUNK_SIZE: usize = 1024;
    const P1_COUNT: usize = CHUNK_SIZE + 50;
    const P2_COUNT: usize = 50;

    let Some(backend) = create_backend("sof_scan_multi_batch").await else {
        eprintln!(
            "Skipping mongodb_integration_sof_scan_streams_across_multiple_batches \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-sof-multi-batch");

    for resource in [
        json!({ "resourceType": "Patient", "id": "mb-p1" }),
        json!({ "resourceType": "Patient", "id": "mb-p2" }),
    ] {
        let rt = resource["resourceType"].as_str().unwrap().to_string();
        backend
            .seed_create(&tenant, &rt, resource, FhirVersion::default())
            .await
            .unwrap();
    }

    for i in 0..P1_COUNT {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": { "text": "x" },
                    "subject": { "reference": "Patient/mb-p1" }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap_or_else(|e| panic!("p1 obs {i}: {e}"));
    }

    for i in 0..P2_COUNT {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": { "text": "x" },
                    "subject": { "reference": "Patient/mb-p2" }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap_or_else(|e| panic!("p2 obs {i}: {e}"));
    }

    let view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{ "column": [{ "path": "id", "name": "obs_id" }] }]
    });

    async fn collect_ids(
        runner: &dyn SofRunner,
        tenant: &TenantContext,
        view: serde_json::Value,
        filters: ViewFilters,
    ) -> Vec<String> {
        let mut stream = runner
            .run_view(tenant, view, filters)
            .await
            .expect("run_view");
        let mut ids = Vec::new();
        while let Some(row) = stream.next().await {
            ids.push(row.expect("row")["obs_id"].as_str().unwrap().to_string());
        }
        ids
    }

    let runner = backend
        .sof_runner()
        .expect("MongoDB backend must provide a SOF runner");

    // Unfiltered: all observations are returned.
    let all = collect_ids(
        runner.as_ref(),
        &tenant,
        view.clone(),
        ViewFilters::default(),
    )
    .await;
    assert_eq!(
        all.len(),
        P1_COUNT + P2_COUNT,
        "unfiltered run must return all {} observations",
        P1_COUNT + P2_COUNT
    );

    // Patient filter on mb-p1: only P1_COUNT rows, spanning more than one CHUNK_SIZE batch.
    let p1_rows = collect_ids(
        runner.as_ref(),
        &tenant,
        view.clone(),
        ViewFilters {
            patient: vec!["Patient/mb-p1".to_string()],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        p1_rows.len(),
        P1_COUNT,
        "patient filter on mb-p1 must return exactly {} observations",
        P1_COUNT
    );

    // Patient filter on mb-p2: only P2_COUNT rows.
    let p2_rows = collect_ids(
        runner.as_ref(),
        &tenant,
        view,
        ViewFilters {
            patient: vec!["Patient/mb-p2".to_string()],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        p2_rows.len(),
        P2_COUNT,
        "patient filter on mb-p2 must return exactly {} observations",
        P2_COUNT
    );

    // p1 and p2 row sets must be disjoint — no observation can belong to both.
    let p1_set: std::collections::HashSet<_> = p1_rows.iter().collect();
    let p2_set: std::collections::HashSet<_> = p2_rows.iter().collect();
    assert!(
        p1_set.is_disjoint(&p2_set),
        "patient filters must return non-overlapping observations"
    );
}

/// The in-database aggregate (typed `ViewRow` cursor) and the patient/group
/// fallback `find` both honour `sof_cursor_batch_size` (#2161): with 1,200
/// Observations and a batch of 512 each scan needs three server replies, and
/// the result must still be complete with no row repeated.
#[tokio::test]
async fn mongodb_integration_sof_scan_spans_several_cursor_batches() {
    use helios_persistence::core::sof_runner::ViewFilters;
    use tokio_stream::StreamExt;

    const OBSERVATIONS: usize = 1200;
    const BATCH: u32 = 512;

    let Some(connection_string) = shared_mongo::connection_string().await else {
        eprintln!(
            "Skipping mongodb_integration_sof_scan_spans_several_cursor_batches \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let Some(backend) = build_backend(MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name("sof_scan_cursor_batches"),
        data_dir: Some(repo_data_dir()),
        sof_cursor_batch_size: BATCH,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    assert_eq!(backend.config().sof_cursor_batch_size, BATCH);
    let tenant = create_tenant("tenant-sof-cursor-batches");

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({ "resourceType": "Patient", "id": "cb-p1" }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    for i in 0..OBSERVATIONS {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": { "text": "x" },
                    "subject": { "reference": "Patient/cb-p1" }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap_or_else(|e| panic!("obs {i}: {e}"));
    }

    let view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{ "column": [{ "path": "id", "name": "obs_id" }] }]
    });
    let runner = backend
        .sof_runner()
        .expect("MongoDB backend must provide a SOF runner");

    for (label, filters) in [
        ("in-database aggregate", ViewFilters::default()),
        (
            "patient fallback find",
            ViewFilters {
                patient: vec!["Patient/cb-p1".to_string()],
                ..Default::default()
            },
        ),
    ] {
        let mut stream = runner
            .run_view(&tenant, view.clone(), filters)
            .await
            .unwrap_or_else(|e| panic!("{label}: run_view: {e}"));
        let mut ids = Vec::new();
        while let Some(row) = stream.next().await {
            let row = row.unwrap_or_else(|e| panic!("{label}: row: {e}"));
            ids.push(row["obs_id"].as_str().unwrap().to_string());
        }
        assert_eq!(ids.len(), OBSERVATIONS, "{label}: row count");
        let distinct: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(
            distinct.len(),
            OBSERVATIONS,
            "{label}: ids must be distinct"
        );
    }
}

/// The HL7/sql-on-fhir PR #410 example views (plus the hand-checked corner
/// cases) return exactly the in-process engine's rows through the native
/// aggregation-pipeline runner.
#[cfg(feature = "R4")]
#[tokio::test]
async fn mongodb_integration_sof_pr410_views_match_in_process_reference() {
    use helios_persistence::core::sof_runner::ViewFilters;
    use std::collections::BTreeMap;
    use tokio_stream::StreamExt;

    let Some(backend) = create_backend("sof_pr410_views").await else {
        eprintln!(
            "Skipping mongodb_integration_sof_pr410_views_match_in_process_reference \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-sof-pr410");
    for (resource_type, resource) in sof_pr410_views::resources() {
        backend
            .seed_create(&tenant, &resource_type, resource, FhirVersion::R4)
            .await
            .expect("seed PR #410 resource");
    }
    let runner = backend.sof_runner().expect("MongoDB provides a SOF runner");
    assert_eq!(runner.runner_name(), "mongo-indb");

    type Row = BTreeMap<String, serde_json::Value>;
    let sorted = |mut rows: Vec<Row>| {
        rows.sort_by_key(|r| serde_json::to_string(r).unwrap_or_default());
        rows
    };
    let mut failures = Vec::new();
    for case in sof_pr410_views::pr410_cases()
        .into_iter()
        .chain(sof_pr410_views::extra_cases())
    {
        let got = match runner
            .run_view(&tenant, case.view, ViewFilters::default())
            .await
        {
            Ok(mut stream) => {
                let mut rows = Vec::new();
                while let Some(row) = stream.next().await {
                    let row = row.expect("row must not be an error");
                    rows.push(
                        row.as_object()
                            .expect("object")
                            .clone()
                            .into_iter()
                            .collect(),
                    );
                }
                sorted(rows)
            }
            Err(e) => {
                failures.push(format!("{}: {e}", case.name));
                continue;
            }
        };
        let want = sorted(
            case.expected
                .iter()
                .map(|r| r.as_object().expect("row").clone().into_iter().collect())
                .collect(),
        );
        if got != want {
            failures.push(format!("{}:\n  got:  {got:?}\n  want: {want:?}", case.name));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn mongodb_integration_sof_since_filter() {
    use helios_persistence::core::sof_runner::{SofRunner, ViewFilters};
    use tokio_stream::StreamExt;

    // MongoDB uses a native in-DB aggregation runner for unfiltered queries.
    // The in-process streaming runner (where our `since` filter lives) is
    // activated only when a patient/group compartment filter forces the fallback.
    // Both observations belong to the same patient so the patient filter does not
    // change the expected result set — it just ensures the in-process path is taken.

    let Some(backend) = create_backend("sof_since_filter").await else {
        eprintln!(
            "Skipping mongodb_integration_sof_since_filter \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-sof-since");

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({ "resourceType": "Patient", "id": "since-pt-1" }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "since-obs-before",
                "status": "final",
                "code": { "text": "x" },
                "subject": { "reference": "Patient/since-pt-1" }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let stored_before = backend
        .read(&tenant, "Observation", "since-obs-before")
        .await
        .unwrap()
        .unwrap();
    // `since` is inclusive (#1707), so cut off 1 ms after the first resource's
    // stamp (MongoDB stores milliseconds) to exclude it.
    let before_at = stored_before.last_modified();
    let cutoff = before_at + chrono::Duration::milliseconds(1);

    // Ensure the second resource gets a strictly later timestamp.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "since-obs-after",
                "status": "final",
                "code": { "text": "x" },
                "subject": { "reference": "Patient/since-pt-1" }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{ "column": [{ "path": "id", "name": "obs_id" }] }]
    });

    async fn collect_ids_since(
        runner: &dyn SofRunner,
        tenant: &TenantContext,
        view: serde_json::Value,
        filters: ViewFilters,
    ) -> Vec<String> {
        let mut stream = runner
            .run_view(tenant, view, filters)
            .await
            .expect("run_view");
        let mut ids = Vec::new();
        while let Some(row) = stream.next().await {
            ids.push(row.expect("row")["obs_id"].as_str().unwrap().to_string());
        }
        ids.sort();
        ids
    }

    let runner = backend
        .sof_runner()
        .expect("MongoDB must provide a SOF runner");

    // Patient filter forces the in-process runner. Without `since`, both
    // observations are returned.
    let patient_filter = ViewFilters {
        patient: vec!["Patient/since-pt-1".to_string()],
        ..Default::default()
    };

    let all = collect_ids_since(
        runner.as_ref(),
        &tenant,
        view.clone(),
        patient_filter.clone(),
    )
    .await;
    assert!(
        all.contains(&"since-obs-before".to_string()),
        "in-process run without since must include before-cutoff observation: {all:?}"
    );
    assert!(
        all.contains(&"since-obs-after".to_string()),
        "in-process run without since must include after-cutoff observation: {all:?}"
    );

    // Patient filter + since: only the after-cutoff observation.
    let filtered = collect_ids_since(
        runner.as_ref(),
        &tenant,
        view.clone(),
        ViewFilters {
            patient: vec!["Patient/since-pt-1".to_string()],
            since: Some(cutoff),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        filtered,
        vec!["since-obs-after"],
        "since={cutoff:?} must exclude before-cutoff and return only after-cutoff: {filtered:?}"
    );

    // Patient filter + since exactly at the first resource's stamp: inclusive,
    // so both observations.
    let at = collect_ids_since(
        runner.as_ref(),
        &tenant,
        view.clone(),
        ViewFilters {
            patient: vec!["Patient/since-pt-1".to_string()],
            since: Some(before_at),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        at,
        vec!["since-obs-after", "since-obs-before"],
        "since={before_at:?} is inclusive and must keep the resource stamped at it: {at:?}"
    );

    // Patient filter + future cutoff: nothing.
    let future_cutoff = cutoff + chrono::Duration::hours(1);
    let empty = collect_ids_since(
        runner.as_ref(),
        &tenant,
        view,
        ViewFilters {
            patient: vec!["Patient/since-pt-1".to_string()],
            since: Some(future_cutoff),
            ..Default::default()
        },
    )
    .await;
    assert!(
        empty.is_empty(),
        "since set in the future must return no observations: {empty:?}"
    );
}

#[tokio::test]
async fn mongodb_integration_conditional_create_exists() {
    let Some(backend) = create_backend_with_full_registry("conditional_create").await else {
        eprintln!(
            "Skipping mongodb_integration_conditional_create_exists (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-conditional-create");

    let created = backend
        .conditional_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-COND-1"}],
                "name": [{"family": "Original"}],
            }),
            "identifier=http://hospital.org/mrn|MRN-COND-1",
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let created_id = match created {
        ConditionalCreateResult::Created(resource) => resource.id().to_string(),
        other => panic!("expected Created result, got {:?}", other),
    };

    let second = backend
        .conditional_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-COND-1"}],
                "name": [{"family": "Duplicate"}],
            }),
            "identifier=http://hospital.org/mrn|MRN-COND-1",
            FhirVersion::default(),
        )
        .await
        .unwrap();

    match second {
        ConditionalCreateResult::Exists(existing) => assert_eq!(existing.id(), created_id),
        other => panic!("expected Exists result, got {:?}", other),
    }
}

#[tokio::test]
async fn mongodb_integration_conditional_update_delete_and_no_match() {
    let Some(backend) = create_backend_with_full_registry("conditional_update_delete").await else {
        eprintln!(
            "Skipping mongodb_integration_conditional_update_delete_and_no_match (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-conditional-update-delete");

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-cond-update",
                "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-COND-UPDATE"}],
                "name": [{"family": "Before"}],
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let updated = backend
        .conditional_update(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-cond-update",
                "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-COND-UPDATE"}],
                "name": [{"family": "After"}],
            }),
            "identifier=http://hospital.org/mrn|MRN-COND-UPDATE",
            false,
            FhirVersion::default(),
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();

    let updated_id = match updated {
        ConditionalUpdateResult::Updated(resource) => {
            assert_eq!(resource.content()["name"][0]["family"], "After");
            resource.id().to_string()
        }
        other => panic!("expected Updated result, got {:?}", other),
    };

    let deleted = backend
        .conditional_delete(
            &tenant,
            "Patient",
            "identifier=http://hospital.org/mrn|MRN-COND-UPDATE",
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    assert!(matches!(deleted, ConditionalDeleteResult::Deleted(_)));

    let no_match = backend
        .conditional_delete(
            &tenant,
            "Patient",
            "identifier=http://hospital.org/mrn|MRN-COND-UPDATE",
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    assert!(matches!(no_match, ConditionalDeleteResult::NoMatch));

    let read_after_delete = backend.read(&tenant, "Patient", &updated_id).await;
    assert!(matches!(
        read_after_delete,
        Err(StorageError::Resource(ResourceError::Gone { .. }))
    ));
}

/// #1344: a criterion naming a search parameter the server does not know
/// (`identifer` for `identifier`) used to match nothing, so a conditional
/// create made a duplicate and a conditional delete answered as if there had
/// been nothing to delete. It is refused, and nothing is written.
#[tokio::test]
async fn mongodb_integration_conditional_writes_refuse_an_unknown_parameter() {
    let Some(backend) = create_backend_with_full_registry("conditional_unknown_parameter").await
    else {
        eprintln!(
            "Skipping mongodb_integration_conditional_writes_refuse_an_unknown_parameter (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-conditional-unknown-parameter");
    let criteria = "identifer=http://hospital.org/mrn|MRN-UNKNOWN-1";
    let patient = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-UNKNOWN-1"}],
        "name": [{"family": "Original"}],
    });

    backend
        .seed_create(&tenant, "Patient", patient.clone(), FhirVersion::default())
        .await
        .unwrap();

    let is_refused = |error: &StorageError, context: &str| {
        assert!(
            matches!(
                error,
                StorageError::Search(SearchError::QueryParseError { message })
                    if message.contains("'identifer'")
            ),
            "{context}: expected a QueryParseError naming 'identifer', got {error:?}"
        );
    };

    let created = backend
        .conditional_create(
            &tenant,
            "Patient",
            patient.clone(),
            criteria,
            FhirVersion::default(),
        )
        .await;
    is_refused(
        &created.expect_err("conditional create"),
        "conditional create",
    );

    let updated = backend
        .conditional_update(
            &tenant,
            "Patient",
            patient,
            criteria,
            true,
            FhirVersion::default(),
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await;
    is_refused(
        &updated.expect_err("conditional update"),
        "conditional update",
    );

    let deleted = backend
        .conditional_delete(
            &tenant,
            "Patient",
            criteria,
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await;
    is_refused(
        &deleted.expect_err("conditional delete"),
        "conditional delete",
    );

    assert_eq!(
        backend.count(&tenant, Some("Patient")).await.unwrap(),
        1,
        "nothing was written or deleted"
    );
}

#[tokio::test]
async fn mongodb_integration_conditional_create_multiple_matches() {
    let Some(backend) = create_backend_with_full_registry("conditional_multiple_matches").await
    else {
        eprintln!(
            "Skipping mongodb_integration_conditional_create_multiple_matches (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-conditional-multi");

    for (id, system) in [
        ("patient-cond-multi-1", "http://system-a.org"),
        ("patient-cond-multi-2", "http://system-b.org"),
    ] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": id,
                    "identifier": [{"system": system, "value": "SHARED-VALUE"}],
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let result = backend
        .conditional_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"value": "SHARED-VALUE"}],
            }),
            "identifier=SHARED-VALUE",
            FhirVersion::default(),
        )
        .await
        .unwrap();

    match result {
        ConditionalCreateResult::MultipleMatches(count) => assert_eq!(count, 2),
        other => panic!("expected MultipleMatches result, got {:?}", other),
    }
}

/// Was `..._not_supported`, asserting `UnsupportedCapability`: MongoDB had no
/// `conditional_patch` until #1406. `_id` is one of the embedded parameters,
/// so this needs no spec registry; `mongodb_conditional_patch` is the full
/// suite.
#[tokio::test]
async fn mongodb_integration_conditional_patch_is_supported() {
    let Some(backend) = create_backend("conditional_patch_supported").await else {
        eprintln!(
            "Skipping mongodb_integration_conditional_patch_is_supported (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-conditional-patch");
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "cond-patch-1", "active": false}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let result = backend
        .conditional_patch(
            &tenant,
            "Patient",
            "_id=cond-patch-1",
            &PatchFormat::MergePatch(json!({ "active": true })),
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();

    match result {
        helios_persistence::core::ConditionalPatchResult::Patched(stored) => {
            assert_eq!(stored.id(), "cond-patch-1");
            assert_eq!(stored.version_id(), "2");
            assert_eq!(stored.content()["active"], json!(true));
        }
        other => panic!("expected Patched, got {:?}", other),
    }
}

#[tokio::test]
async fn mongodb_integration_search_parameter_create_registers_active() {
    let Some(backend) = create_backend("search_param_create_active").await else {
        eprintln!(
            "Skipping mongodb_integration_search_parameter_create_registers_active (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-param-create-active");

    backend
        .create(
            &tenant,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": "mongo-custom-patient-nickname",
                "url": "http://example.org/fhir/SearchParameter/mongo-custom-patient-nickname",
                "name": "MongoPatientNickname",
                "status": "active",
                "code": "mongo-nickname",
                "base": ["Patient"],
                "type": "string",
                "expression": "Patient.name.where(use='nickname').given"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    let param = registry.get_param("Patient", "mongo-nickname");
    assert!(
        param.is_some(),
        "Active SearchParameter should be registered"
    );

    let param = param.unwrap();
    assert_eq!(
        param.url,
        "http://example.org/fhir/SearchParameter/mongo-custom-patient-nickname"
    );
    assert_eq!(param.status, SearchParameterStatus::Active);
}

/// The TTL-cache refresh (#235) rebuilds the registry's stored parameters from
/// what the database currently holds: a parameter written by a cluster-mate
/// enters resolution on the next refresh, and a deleted one leaves it. This is
/// the SQLite integration test's contract exercised over the Mongo cursor path.
#[tokio::test]
async fn mongodb_integration_refresh_rebuilds_stored_parameters() {
    let Some(backend) = create_backend("search_param_refresh").await else {
        eprintln!(
            "Skipping mongodb_integration_refresh_rebuilds_stored_parameters (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-param-refresh");
    let other = create_tenant("tenant-search-param-other");

    backend
        .create(
            &tenant,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": "mongo-refresh-nickname",
                "url": "http://example.org/fhir/SearchParameter/mongo-refresh-nickname",
                "name": "MongoRefreshNickname",
                "status": "active",
                "code": "mongo-refresh-nickname",
                "base": ["Patient"],
                "type": "string",
                "expression": "Patient.name.where(use='nickname').given"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // The write refreshes the stored-param cache: the parameter resolves for its
    // tenant and is isolated from others.
    {
        let reg = backend.search_param_registry(&tenant);
        assert!(
            reg.read()
                .get_param("Patient", "mongo-refresh-nickname")
                .is_some(),
            "visible to the owning tenant after the write"
        );
    }
    {
        let reg = backend.search_param_registry(&other);
        assert!(
            reg.read()
                .get_param("Patient", "mongo-refresh-nickname")
                .is_none(),
            "isolated from other tenants"
        );
    }

    // The TTL refresh drops the cached per-tenant registries; the next access
    // re-reads storage (how a cluster-mate's write becomes visible).
    let _ = backend
        .search_param_registry(&tenant)
        .read()
        .get_param("Patient", "mongo-refresh-nickname");
    backend
        .refresh_stored_search_parameters()
        .await
        .expect("refresh from storage");
    assert_eq!(backend.tenant_registries().cached_tenant_count(), 0);

    // Delete it from storage; it leaves the owning tenant's resolution.
    backend
        .delete(&tenant, "SearchParameter", "mongo-refresh-nickname")
        .await
        .unwrap();
    let reg = backend.search_param_registry(&tenant);
    assert!(
        reg.read()
            .get_param("Patient", "mongo-refresh-nickname")
            .is_none(),
        "gone after the delete"
    );
}

#[tokio::test]
async fn mongodb_integration_search_parameter_create_draft_not_registered() {
    let Some(backend) = create_backend("search_param_create_draft").await else {
        eprintln!(
            "Skipping mongodb_integration_search_parameter_create_draft_not_registered (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-param-create-draft");

    backend
        .create(
            &tenant,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": "mongo-custom-draft-param",
                "url": "http://example.org/fhir/SearchParameter/mongo-custom-draft-param",
                "name": "MongoDraftParam",
                "status": "draft",
                "code": "mongo-draft",
                "base": ["Patient"],
                "type": "string",
                "expression": "Patient.extension('draft')"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    let param = registry.get_param("Patient", "mongo-draft");
    assert!(
        param.is_none(),
        "Draft SearchParameter should not be registered"
    );
}

#[tokio::test]
async fn mongodb_integration_search_parameter_update_status_change() {
    let Some(backend) = create_backend("search_param_update_status").await else {
        eprintln!(
            "Skipping mongodb_integration_search_parameter_update_status_change (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-param-update-status");

    let created = backend
        .seed_create(
            &tenant,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": "mongo-custom-status-change",
                "url": "http://example.org/fhir/SearchParameter/mongo-custom-status-change",
                "name": "MongoStatusChange",
                "status": "active",
                "code": "mongo-statuschange",
                "base": ["Condition"],
                "type": "token",
                "expression": "Condition.code"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    {
        let reg = backend.search_param_registry(&tenant);
        let registry = reg.read();
        let param = registry.get_param("Condition", "mongo-statuschange");
        assert!(
            param.is_some(),
            "Parameter should be registered after create"
        );
        assert_eq!(
            param.unwrap().status,
            SearchParameterStatus::Active,
            "Initial status should be active"
        );
    }

    backend
        .update(
            &tenant,
            &created,
            json!({
                "resourceType": "SearchParameter",
                "id": "mongo-custom-status-change",
                "url": "http://example.org/fhir/SearchParameter/mongo-custom-status-change",
                "name": "MongoStatusChange",
                "status": "retired",
                "code": "mongo-statuschange",
                "base": ["Condition"],
                "type": "token",
                "expression": "Condition.code"
            }),
        )
        .await
        .unwrap();

    // A per-tenant registry overlays only a tenant's *active* stored params, so
    // retiring the parameter removes it from that tenant's search resolution.
    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    assert!(
        registry
            .get_param("Condition", "mongo-statuschange")
            .is_none(),
        "a retired custom parameter should no longer resolve for the tenant"
    );
}

#[tokio::test]
async fn mongodb_integration_search_parameter_delete_unregisters() {
    let Some(backend) = create_backend("search_param_delete_unregister").await else {
        eprintln!(
            "Skipping mongodb_integration_search_parameter_delete_unregisters (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-param-delete");

    backend
        .seed_create(
            &tenant,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": "mongo-custom-to-delete",
                "url": "http://example.org/fhir/SearchParameter/mongo-custom-to-delete",
                "name": "MongoToDelete",
                "status": "active",
                "code": "mongo-todelete",
                "base": ["Observation"],
                "type": "token",
                "expression": "Observation.code"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    {
        let reg = backend.search_param_registry(&tenant);
        let registry = reg.read();
        assert!(
            registry
                .get_param("Observation", "mongo-todelete")
                .is_some()
        );
    }

    backend
        .delete(&tenant, "SearchParameter", "mongo-custom-to-delete")
        .await
        .unwrap();

    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    assert!(
        registry
            .get_param("Observation", "mongo-todelete")
            .is_none(),
        "Deleted SearchParameter should be unregistered"
    );
}

#[tokio::test]
async fn mongodb_integration_search_offloaded_prevents_search_index_writes() {
    let Some(backend) =
        create_backend_with_search_offloaded("search_offloaded_no_index", true).await
    else {
        eprintln!(
            "Skipping mongodb_integration_search_offloaded_prevents_search_index_writes (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-offloaded");

    let created = backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "mongo-offloaded-patient",
                "name": [{"family": "Offloaded"}],
                "identifier": [{"system": "http://hospital.org/mrn", "value": "OFFLOADED-1"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let resource_id = created.id().to_string();

    let after_create = search_index_entry_count(&backend, &tenant, "Patient", &resource_id).await;
    assert_eq!(
        after_create, 0,
        "search_index should remain empty when search_offloaded=true (create)"
    );

    let updated = backend
        .update(
            &tenant,
            &created,
            json!({
                "resourceType": "Patient",
                "id": "mongo-offloaded-patient",
                "name": [{"family": "StillOffloaded"}],
                "identifier": [{"system": "http://hospital.org/mrn", "value": "OFFLOADED-1"}]
            }),
        )
        .await
        .unwrap();

    let after_update = search_index_entry_count(&backend, &tenant, "Patient", &resource_id).await;
    assert_eq!(
        after_update, 0,
        "search_index should remain empty when search_offloaded=true (update)"
    );

    backend
        .delete(&tenant, "Patient", updated.id())
        .await
        .unwrap();

    let after_delete = search_index_entry_count(&backend, &tenant, "Patient", &resource_id).await;
    assert_eq!(
        after_delete, 0,
        "search_index should remain empty when search_offloaded=true (delete)"
    );
}

/// Schema v9 replaces `idx_resources_type_deleted` with a longer index that also
/// carries the `$reindex` page order (#1021). The old index is that index's
/// strict prefix, so keeping both would cost a second B-tree on every write for
/// no reader — the migration has to actually drop it, on a deployment that
/// already has it.
#[tokio::test]
async fn mongodb_integration_schema_v9_swaps_in_the_reindex_scan_index() {
    let Some(backend) = create_backend("schema_v9_index_swap").await else {
        eprintln!(
            "Skipping mongodb_integration_schema_v9_swaps_in_the_reindex_scan_index (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for index assertions");
    let database = client.database(&backend.config().database_name);
    let resources = database.collection::<Document>("resources");

    async fn index_names(collection: &mongodb::Collection<Document>) -> Vec<String> {
        use futures::stream::TryStreamExt;
        collection
            .list_indexes()
            .await
            .expect("list indexes")
            .try_collect::<Vec<_>>()
            .await
            .expect("collect indexes")
            .into_iter()
            .filter_map(|i| i.options.and_then(|o| o.name))
            .collect()
    }

    // Put the collection back into its v8 shape: the superseded index present,
    // the new one absent, as an upgraded deployment finds it.
    let _ = resources.drop_index("idx_resources_type_scan").await;
    resources
        .create_index(
            mongodb::IndexModel::builder()
                .keys(doc! { "tenant_id": 1_i32, "resource_type": 1_i32, "is_deleted": 1_i32 })
                .options(Some(
                    mongodb::options::IndexOptions::builder()
                        .name(Some("idx_resources_type_deleted".to_string()))
                        .build(),
                ))
                .build(),
        )
        .await
        .expect("recreate the v7 index");
    assert!(
        index_names(&resources)
            .await
            .contains(&"idx_resources_type_deleted".to_string())
    );

    backend.init_schema().await.expect("re-run schema init");

    let names = index_names(&resources).await;
    assert!(
        names.contains(&"idx_resources_type_scan".to_string()),
        "the reindex page order must be indexed, got {names:?}"
    );
    assert!(
        !names.contains(&"idx_resources_type_deleted".to_string()),
        "the superseded prefix must be dropped, not kept beside it, got {names:?}"
    );

    // Idempotent: the second run finds nothing to drop, which is also the
    // fresh-deployment path.
    backend
        .init_schema()
        .await
        .expect("schema init is idempotent");
    let names = index_names(&resources).await;
    assert!(names.contains(&"idx_resources_type_scan".to_string()));
    assert!(!names.contains(&"idx_resources_type_deleted".to_string()));
}

#[tokio::test]
async fn mongodb_integration_standalone_search_writes_search_index() {
    let Some(backend) = create_backend("search_index_written_standalone").await else {
        eprintln!(
            "Skipping mongodb_integration_standalone_search_writes_search_index (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-standalone");

    let created = backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "mongo-standalone-patient",
                "name": [{"family": "Indexed"}],
                "identifier": [{"system": "http://hospital.org/mrn", "value": "INDEXED-1"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let count = search_index_entry_count(&backend, &tenant, "Patient", created.id()).await;
    assert!(
        count > 0,
        "search_index should contain entries in standalone mode"
    );
    // `count > 0` alone is satisfied by the embedded `_id`/`_lastUpdated`
    // rows; a spec-registered parameter proves the resource was really indexed.
    let identifier_rows = count_docs(
        &backend,
        "search_index",
        doc! { "resource_id": created.id(), "param_name": "identifier" },
    )
    .await;
    assert!(
        identifier_rows > 0,
        "the Patient's `identifier` must be indexed"
    );
}

/// #1064: `MongoBackend` had no `write_search_entries_page` override, so
/// `$reindex` fell through to `ReindexTarget`'s default loop — per resource,
/// one `delete_many` (`delete_search_entries`) followed by ANOTHER
/// `delete_many` plus one `insert_many` (`write_search_entries` ->
/// `index_resource`). An 8-resource page issued 16 deletes and 8 inserts
/// instead of 1 and 1, strictly sequential.
///
/// MongoDB's per-database profiler is the seam that proves the command
/// count: every test here gets a unique database
/// (`build_test_database_name`), so `system.profile` is immune to the other
/// integration tests running in parallel against the shared container — the
/// reason a `serverStatus` counter would not work here.
#[tokio::test]
async fn mongodb_integration_reindex_page_batches_index_writes() {
    use futures::stream::TryStreamExt;
    use helios_persistence::search::ReindexTarget;
    use helios_persistence::types::StoredResource;

    let Some(backend) = create_backend("reindex_page_batches").await else {
        eprintln!(
            "Skipping mongodb_integration_reindex_page_batches_index_writes (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("reindex-page-tenant");

    let make_patient = |n: usize| {
        StoredResource::from_storage(
            "Patient",
            format!("page-{n}"),
            "1",
            tenant.tenant_id().clone(),
            json!({
                "resourceType": "Patient",
                "id": format!("page-{n}"),
                "name": [{"family": format!("Paged{n}")}]
            }),
            chrono::Utc::now(),
            chrono::Utc::now(),
            None,
            FhirVersion::default(),
        )
    };

    let page: Vec<StoredResource> = (0..8).map(make_patient).collect();
    let untouched = make_patient(8);

    // Seed: every resource — the page plus one that will NOT be reindexed —
    // already has search_index rows, as a prior write or reindex would leave
    // them. This also runs the override once before the profiled window, so
    // that window measures only the second rebuild below.
    let mut seed = page.clone();
    seed.push(untouched.clone());
    let seed_outcomes = backend.write_search_entries_page(&tenant, &seed).await;
    assert!(
        seed_outcomes.iter().all(|o| o.is_ok()),
        "seeding failed: {seed_outcomes:?}"
    );

    let mut before_counts = Vec::with_capacity(page.len());
    for resource in &page {
        let count = search_index_entry_count(&backend, &tenant, "Patient", resource.id()).await;
        assert!(
            count > 0,
            "resource {} should already be indexed",
            resource.id()
        );
        before_counts.push(count);
    }
    let untouched_before =
        search_index_entry_count(&backend, &tenant, "Patient", untouched.id()).await;
    assert!(untouched_before > 0);

    let db = backend.get_database().await.unwrap();
    let profiling_enabled = db.run_command(doc! { "profile": 2_i32 }).await.is_ok();
    if !profiling_enabled {
        eprintln!(
            "mongodb_integration_reindex_page_batches_index_writes: server refused \
             {{profile: 2}} (likely a managed/shared HFS_TEST_MONGODB_URL); skipping the \
             command-count assertions and running the contract assertions only"
        );
    }

    let outcomes = backend.write_search_entries_page(&tenant, &page).await;

    if profiling_enabled {
        db.run_command(doc! { "profile": 0_i32 })
            .await
            .expect("failed to disable profiling");

        let ns = format!("{}.search_index", db.name());
        let entries: Vec<Document> = db
            .collection::<Document>("system.profile")
            .find(doc! { "ns": ns.as_str() })
            .await
            .expect("failed to read system.profile")
            .try_collect()
            .await
            .expect("failed to collect system.profile");

        assert!(
            !entries.is_empty(),
            "profiler produced no entries for {ns} — the assertions below would be vacuous"
        );

        let removes = entries
            .iter()
            .filter(|e| e.get_str("op").ok() == Some("remove"))
            .count();
        let inserts = entries
            .iter()
            .filter(|e| e.get_str("op").ok() == Some("insert"))
            .count();

        assert!(
            removes <= 1,
            "a reindex page must issue at most one delete_many, got {removes}: {entries:?}"
        );
        assert!(
            inserts <= 1,
            "a reindex page must issue at most one insert_many, got {inserts}: {entries:?}"
        );
        let writes = entries
            .iter()
            .filter(|e| matches!(e.get_str("op").ok(), Some("remove" | "insert" | "update")))
            .count();
        assert!(
            writes <= 2,
            "a reindex page must issue at most 2 write commands total, got {writes}: {entries:?}"
        );
        // The only other commands are the page's two verification reads of
        // this collection: the row ids left after its delete and the row ids
        // present after its insert.
        let reads = entries.len() - writes;
        assert!(
            reads <= 2,
            "a reindex page issues two verification reads besides its writes, got {reads}: {entries:?}"
        );
    }

    // Contract, checked whether or not profiling was available: one outcome
    // per resource, in order, each reporting the rows actually present, and
    // the rewrite left the row count for each resource unchanged (a
    // delete-then-rewrite of identical content).
    assert_eq!(outcomes.len(), page.len());
    for (i, (outcome, resource)) in outcomes.iter().zip(&page).enumerate() {
        let count = outcome
            .as_ref()
            .unwrap_or_else(|e| panic!("resource {i} failed: {e:?}"));
        let actual = search_index_entry_count(&backend, &tenant, "Patient", resource.id()).await;
        assert_eq!(
            *count as u64, actual,
            "resource {i} reported count must match rows actually present"
        );
        assert_eq!(
            actual, before_counts[i],
            "resource {i} row count drifted across the rebuild"
        );
    }

    // Scoping: the ninth Patient, not in the page, must be untouched — proves
    // the single grouped `delete_many` is scoped by the page's resource ids
    // and did not wipe the tenant's other rows.
    let untouched_after =
        search_index_entry_count(&backend, &tenant, "Patient", untouched.id()).await;
    assert_eq!(
        untouched_after, untouched_before,
        "the page's delete_many must not touch resources outside the page"
    );
}

/// #1064: `write_search_entries` used to report `extract(..).len()` — the
/// container's own extracted values — even though `index_resource` (and,
/// after the fix, `write_search_entries_page`) also inserts `_contained`
/// rows for anything nested under `contained`. The reported count therefore
/// undercounted whenever a resource has `contained` entries. Uses the full
/// registry so both the Observation's own parameters and the contained
/// Patient's `name` are guaranteed to extract, not just whichever handful
/// ship in the embedded default registry.
#[tokio::test]
async fn mongodb_integration_reindex_page_counts_contained_entries() {
    use helios_persistence::search::ReindexTarget;
    use helios_persistence::types::StoredResource;

    let Some(backend) = create_backend_with_full_registry("reindex_page_contained").await else {
        eprintln!(
            "Skipping mongodb_integration_reindex_page_counts_contained_entries (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("reindex-contained-tenant");

    let with_contained = StoredResource::from_storage(
        "Observation",
        "obs-contained",
        "1",
        tenant.tenant_id().clone(),
        json!({
            "resourceType": "Observation",
            "id": "obs-contained",
            "status": "final",
            "contained": [{
                "resourceType": "Patient",
                "id": "inner",
                "name": [{"family": "Contained"}]
            }],
            "subject": {"reference": "#inner"},
            "code": {"coding": [{"system": "http://loinc.org", "code": "1234-5"}]}
        }),
        chrono::Utc::now(),
        chrono::Utc::now(),
        None,
        FhirVersion::default(),
    );

    let outcomes = backend
        .write_search_entries_page(&tenant, std::slice::from_ref(&with_contained))
        .await;
    assert_eq!(
        outcomes.len(),
        1,
        "one outcome per resource, not per document"
    );
    let reported = outcomes[0]
        .as_ref()
        .unwrap_or_else(|e| panic!("reindex failed: {e:?}"));

    // Own rows land in `search_index`; contained rows now land in their own
    // collection, `search_index_contained` (#1160), so the reported total —
    // which still counts both, per the doc comment on
    // `write_search_entries_page` — is checked against the sum of both
    // collections rather than `search_index` alone.
    let own_actual =
        search_index_entry_count(&backend, &tenant, "Observation", "obs-contained").await;

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for search_index assertions");
    let database = client.database(&backend.config().database_name);
    let contained_rows = database
        .collection::<Document>("search_index_contained")
        .count_documents(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": "Observation",
            "resource_id": "obs-contained",
        })
        .await
        .expect("failed to count search_index_contained rows");
    assert!(
        contained_rows > 0,
        "the contained Patient's values must be indexed alongside the container"
    );

    assert_eq!(
        *reported as u64,
        own_actual + contained_rows,
        "reported entry count must match rows actually written, including _contained rows"
    );
}

/// #1403 PR0: MongoDB is the only writer that measures its own phases in this
/// PR. Every call goes through `&dyn ReindexTarget` to prove dynamic dispatch
/// reaches MongoDB's override rather than the trait's zero-measuring default
/// (S1 "default-method trap").
#[tokio::test]
async fn mongodb_integration_reindex_page_reports_phase_stats() {
    use helios_persistence::search::{ReindexPageStats, ReindexTarget};
    use helios_persistence::types::StoredResource;

    let Some(backend) = create_backend_with_full_registry("reindex_page_phase_stats").await else {
        eprintln!(
            "Skipping mongodb_integration_reindex_page_reports_phase_stats (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("reindex-phase-stats-tenant");
    let target: &dyn ReindexTarget = &backend;

    // Step 1: seed 8 Patients.
    let patients: Vec<StoredResource> = (0..8)
        .map(|i| {
            StoredResource::from_storage(
                "Patient",
                format!("phase-stats-{i}"),
                "1",
                tenant.tenant_id().clone(),
                json!({
                    "resourceType": "Patient",
                    "id": format!("phase-stats-{i}"),
                    "name": [{"family": "Stats"}],
                    "gender": "female",
                    "birthDate": "1990-01-01"
                }),
                chrono::Utc::now(),
                chrono::Utc::now(),
                None,
                FhirVersion::default(),
            )
        })
        .collect();
    let mut first = ReindexPageStats::default();
    let outcomes = target
        .write_search_entries_page_timed(&tenant, &patients, &mut first)
        .await;
    assert!(outcomes.iter().all(|r| r.is_ok()), "{outcomes:?}");
    assert_eq!(first.deleted_entries, 0, "the database is unique per test");
    assert!(first.inserted_entries > 0);
    assert_eq!(first.insert_commands, 1);
    assert!(first.extract > std::time::Duration::ZERO);
    assert!(first.delete > std::time::Duration::ZERO);
    assert!(first.insert > std::time::Duration::ZERO);

    // Step 2: rewrite the same page.
    let mut second = ReindexPageStats::default();
    let outcomes = target
        .write_search_entries_page_timed(&tenant, &patients, &mut second)
        .await;
    assert!(outcomes.iter().all(|r| r.is_ok()), "{outcomes:?}");
    assert_eq!(second.deleted_entries, first.inserted_entries);
    assert_eq!(second.inserted_entries, first.inserted_entries);
    let mut total_after_rewrite = 0u64;
    for p in &patients {
        total_after_rewrite += search_index_entry_count(&backend, &tenant, "Patient", p.id()).await;
    }
    assert_eq!(total_after_rewrite, first.inserted_entries);

    // Step 3: contained.
    let with_contained = StoredResource::from_storage(
        "Observation",
        "phase-stats-contained",
        "1",
        tenant.tenant_id().clone(),
        json!({
            "resourceType": "Observation",
            "id": "phase-stats-contained",
            "status": "final",
            "contained": [{
                "resourceType": "Patient",
                "id": "inner",
                "name": [{"family": "Contained"}]
            }],
            "subject": {"reference": "#inner"},
            "code": {"coding": [{"system": "http://loinc.org", "code": "1234-5"}]}
        }),
        chrono::Utc::now(),
        chrono::Utc::now(),
        None,
        FhirVersion::default(),
    );
    let mut third = ReindexPageStats::default();
    let outcomes = target
        .write_search_entries_page_timed(&tenant, std::slice::from_ref(&with_contained), &mut third)
        .await;
    assert!(outcomes.iter().all(|r| r.is_ok()), "{outcomes:?}");
    let own_rows =
        search_index_entry_count(&backend, &tenant, "Observation", "phase-stats-contained").await;
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("failed to connect MongoDB client for search_index_contained assertions");
    let database = client.database(&backend.config().database_name);
    let contained_rows = database
        .collection::<Document>("search_index_contained")
        .count_documents(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": "Observation",
            "resource_id": "phase-stats-contained",
        })
        .await
        .expect("failed to count search_index_contained rows");
    assert!(contained_rows > 0);
    assert_eq!(third.inserted_entries, own_rows + contained_rows);
    assert_eq!(third.insert_commands, 2);

    // Step 4: offloaded.
    let Some(offloaded) =
        create_backend_with_search_offloaded("reindex_page_phase_stats_offloaded", true).await
    else {
        eprintln!("Skipping the offloaded step (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let offloaded_target: &dyn ReindexTarget = &offloaded;
    let mut offloaded_stats = ReindexPageStats::default();
    let outcomes = offloaded_target
        .write_search_entries_page_timed(&tenant, &patients, &mut offloaded_stats)
        .await;
    assert!(outcomes.iter().all(|r| matches!(r, Ok(0))), "{outcomes:?}");
    assert_eq!(offloaded_stats, ReindexPageStats::default());
}

/// Guard for the `is_search_offloaded()` short-circuit the batched override
/// needs. The default loop honors the flag via `delete_search_entries` and
/// `write_search_entries`'s own guards; the page override has to reproduce
/// it directly rather than issuing commands a search-offloaded backend must
/// never run. Passes both before and after #1064 — it pins the guard, not
/// the defect.
#[tokio::test]
async fn mongodb_integration_reindex_page_is_a_no_op_when_search_offloaded() {
    use helios_persistence::search::ReindexTarget;
    use helios_persistence::types::StoredResource;

    let Some(backend) = create_backend_with_search_offloaded("reindex_page_offloaded", true).await
    else {
        eprintln!(
            "Skipping mongodb_integration_reindex_page_is_a_no_op_when_search_offloaded (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("reindex-offloaded-tenant");

    let resources: Vec<StoredResource> = (0..2)
        .map(|n| {
            StoredResource::from_storage(
                "Patient",
                format!("offloaded-{n}"),
                "1",
                tenant.tenant_id().clone(),
                json!({
                    "resourceType": "Patient",
                    "id": format!("offloaded-{n}"),
                    "name": [{"family": format!("Offloaded{n}")}]
                }),
                chrono::Utc::now(),
                chrono::Utc::now(),
                None,
                FhirVersion::default(),
            )
        })
        .collect();

    let outcomes = backend.write_search_entries_page(&tenant, &resources).await;
    assert_eq!(outcomes.len(), 2);
    for outcome in &outcomes {
        assert_eq!(*outcome.as_ref().unwrap(), 0usize);
    }

    for resource in &resources {
        let count = search_index_entry_count(&backend, &tenant, "Patient", resource.id()).await;
        assert_eq!(count, 0, "search-offloaded backend must write nothing");
    }
}

#[tokio::test]
async fn mongodb_integration_search_parameter_registry_updates_when_offloaded() {
    let Some(backend) =
        create_backend_with_search_offloaded("search_param_offloaded_registry", true).await
    else {
        eprintln!(
            "Skipping mongodb_integration_search_parameter_registry_updates_when_offloaded (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-search-param-offloaded");

    let created = backend
        .create(
            &tenant,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": "mongo-offloaded-search-param",
                "url": "http://example.org/fhir/SearchParameter/mongo-offloaded-search-param",
                "name": "MongoOffloadedSearchParam",
                "status": "active",
                "code": "mongo-offloaded-code",
                "base": ["Patient"],
                "type": "token",
                "expression": "Patient.identifier"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    {
        let reg = backend.search_param_registry(&tenant);
        let registry = reg.read();
        let param = registry.get_param("Patient", "mongo-offloaded-code");
        assert!(
            param.is_some(),
            "Active SearchParameter should register when offloaded"
        );
        assert_eq!(param.unwrap().status, SearchParameterStatus::Active);
    }

    let search_index_count =
        search_index_entry_count(&backend, &tenant, "SearchParameter", created.id()).await;
    assert_eq!(
        search_index_count, 0,
        "SearchParameter resources should not write Mongo search_index when offloaded"
    );

    backend
        .delete(&tenant, "SearchParameter", created.id())
        .await
        .unwrap();

    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    assert!(
        registry
            .get_param("Patient", "mongo-offloaded-code")
            .is_none(),
        "Deleted SearchParameter should unregister when offloaded"
    );
}

#[tokio::test]
async fn mongodb_integration_resolve_include_and_revinclude() {
    let Some(connection_string) = shared_mongo::connection_string().await else {
        eprintln!(
            "Skipping mongodb_integration_resolve_include_and_revinclude (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    // Point at the workspace-root spec file so that the registry knows about
    // Observation.subject — without it, no reference index entries get written
    // and revinclude resolution would have nothing to match.
    let workspace_data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("data");
    let config = MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name("includes"),
        data_dir: Some(workspace_data_dir),
        ..Default::default()
    };
    let Some(backend) = build_backend(config).await else {
        eprintln!(
            "Skipping mongodb_integration_resolve_include_and_revinclude (shared mongo unreachable)"
        );
        return;
    };

    let tenant = create_tenant("tenant-includes");

    let patient = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "name": [{"family": "Includer"}],
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let observation = backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "status": "final",
                "subject": {"reference": format!("Patient/{}", patient.id())},
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let forward = IncludeDirective {
        include_type: IncludeType::Include,
        source_type: "Observation".to_string(),
        search_param: "subject".to_string(),
        target_type: Some("Patient".to_string()),
        iterate: false,
    };
    let included = backend
        .resolve_includes(&tenant, std::slice::from_ref(&observation), &[forward])
        .await
        .expect("forward include resolution must succeed");
    assert_eq!(included.len(), 1, "exactly one Patient should be included");
    assert_eq!(included[0].resource_type(), "Patient");
    assert_eq!(included[0].id(), patient.id());

    let reverse = IncludeDirective {
        include_type: IncludeType::Revinclude,
        source_type: "Observation".to_string(),
        search_param: "subject".to_string(),
        target_type: None,
        iterate: false,
    };
    let revincluded = backend
        .resolve_revincludes(
            &tenant,
            std::slice::from_ref(&patient),
            std::slice::from_ref(&reverse),
        )
        .await
        .expect("revinclude resolution must succeed");
    assert_eq!(
        revincluded.len(),
        1,
        "exactly one Observation should be revincluded"
    );
    assert_eq!(revincluded[0].resource_type(), "Observation");
    assert_eq!(revincluded[0].id(), observation.id());

    let query = SearchQuery::new("Patient").with_include(reverse);
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("search with _revinclude must not be rejected");
    assert!(
        result
            .resources
            .items
            .iter()
            .any(|r| r.resource_type() == "Patient" && r.id() == patient.id()),
        "primary results should still contain the Patient"
    );
    assert!(
        result
            .included
            .iter()
            .any(|r| r.resource_type() == "Observation" && r.id() == observation.id()),
        "search() should populate `included` from revinclude resolution"
    );
}

/// Like [`create_backend_with_full_registry`] but with a custom
/// `max_included_resources` cap (#1061), so cap/truncation tests can use a
/// small fixture instead of exercising the 1000-resource default.
async fn create_backend_with_full_registry_and_cap(
    test_name: &str,
    max_included_resources: usize,
) -> Option<MongoBackend> {
    let connection_string = shared_mongo::connection_string().await?;
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))?;
    let config = MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name(test_name),
        data_dir: Some(data_dir),
        max_included_resources,
        ..Default::default()
    };
    build_backend(config).await
}

/// #1061 part (a): `resolve_revincludes` must resolve the referring id set via
/// a driver-paged `find` against `search_index`, never via
/// `Collection::distinct` — a `distinct` reply is a single BSON document
/// capped at 16 MiB by mongod (error 17217 past ~372k 36-char ids), which is
/// exactly the failure mode this fix removes.
///
/// Enables the per-database profiler around a *direct* `resolve_revincludes`
/// call (not `search()`, which would also route through the fenced
/// `matching_resource_ids` — itself still `distinct`-based pending #999 — and
/// pollute the profiled window with an unrelated `distinct`), then asserts
/// `system.profile` recorded zero `distinct` commands against `search_index`
/// and at least one `find` — the second assertion is what keeps the first
/// from being vacuously true if profiling silently failed to enable.
#[tokio::test]
async fn mongodb_revinclude_streams_ids_without_distinct() {
    let Some(backend) = create_backend_with_full_registry("revinclude_no_distinct").await else {
        eprintln!(
            "Skipping mongodb_revinclude_streams_ids_without_distinct (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-revinclude-profiler");

    let patient = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": "Streamed"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    for i in 0..12 {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "subject": {"reference": format!("Patient/{}", patient.id())},
                    "code": {"coding": [{"code": format!("stream-{i}")}]}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let Some(connection_string) = shared_mongo::connection_string().await else {
        eprintln!(
            "Skipping mongodb_revinclude_streams_ids_without_distinct (shared mongo unreachable)"
        );
        return;
    };
    let raw_client = raw_test_client(&connection_string)
        .await
        .expect("failed to build raw test client");
    let db = raw_client.database(&backend.config().database_name);

    let profiling_enabled = db.run_command(doc! { "profile": 2_i32 }).await.is_ok();
    if !profiling_enabled {
        eprintln!(
            "mongodb_revinclude_streams_ids_without_distinct: server refused {{profile: 2}} \
             (likely a managed/shared HFS_TEST_MONGODB_URL); skipping"
        );
        return;
    }

    let revinclude = IncludeDirective {
        include_type: IncludeType::Revinclude,
        source_type: "Observation".to_string(),
        search_param: "subject".to_string(),
        target_type: None,
        iterate: false,
    };
    let result = backend
        .resolve_revincludes(
            &tenant,
            std::slice::from_ref(&patient),
            std::slice::from_ref(&revinclude),
        )
        .await
        .expect("resolve_revincludes must succeed");

    db.run_command(doc! { "profile": 0_i32 })
        .await
        .expect("failed to disable profiling");

    assert_eq!(
        result.len(),
        12,
        "all 12 Observations should resolve under the default 1000 cap"
    );

    let ns = format!("{}.search_index", db.name());
    let profile = db.collection::<Document>("system.profile");
    let distinct_count = profile
        .count_documents(doc! { "ns": ns.as_str(), "command.distinct": "search_index" })
        .await
        .expect("failed to count distinct commands in system.profile");
    let find_count = profile
        .count_documents(doc! { "ns": ns.as_str(), "command.find": "search_index" })
        .await
        .expect("failed to count find commands in system.profile");

    assert_eq!(
        distinct_count, 0,
        "resolve_revincludes must not issue `distinct` against search_index"
    );
    assert!(
        find_count >= 1,
        "resolve_revincludes must issue `find` against search_index (find_count=0 would mean \
         profiling silently captured nothing, making the distinct_count==0 assertion vacuous)"
    );
}

/// #2394: the normalized `_revinclude` filter is a two-field `$or`
/// (`value_reference` / `value_reference_target`). The same shape once defeated
/// the index on the plain reference search, so check on a real server that the
/// recorded `find` never falls back to a collection scan and examines only
/// about as many documents as it returns.
#[tokio::test]
async fn mongodb_revinclude_normalized_or_filter_uses_indexes() {
    let Some(backend) = create_backend_with_full_registry("revinclude_or_explain").await else {
        eprintln!(
            "Skipping mongodb_revinclude_normalized_or_filter_uses_indexes (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-revinclude-explain");
    let patient = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "target"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    for i in 0..1500 {
        let reference = match i {
            0..=2 => format!("Patient/{}", patient.id()),
            3 => format!("http://example.org/fhir/Patient/{}", patient.id()),
            _ => format!("Patient/other-{i}"),
        };
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "subject": {"reference": reference},
                    "code": {"coding": [{"code": format!("c-{i}")}]}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    backend.wait_for_search_index_build().await;

    let Some(cs) = shared_mongo::connection_string().await else {
        return;
    };
    let db = raw_test_client(&cs)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    if db.run_command(doc! { "profile": 2_i32 }).await.is_err() {
        eprintln!("server refused {{profile: 2}}; skipping");
        return;
    }
    let revinclude = IncludeDirective {
        include_type: IncludeType::Revinclude,
        source_type: "Observation".to_string(),
        search_param: "subject".to_string(),
        target_type: None,
        iterate: false,
    };
    let result = backend
        .resolve_revincludes(
            &tenant,
            std::slice::from_ref(&patient),
            std::slice::from_ref(&revinclude),
        )
        .await
        .expect("resolve_revincludes");
    db.run_command(doc! { "profile": 0_i32 }).await.unwrap();
    assert_eq!(result.len(), 4, "3 relative + 1 absolute referrer");

    use futures::stream::TryStreamExt;
    let profile = db.collection::<Document>("system.profile");
    let entries: Vec<Document> = profile
        .find(doc! {
            "ns": format!("{}.search_index", db.name()),
            "command.find": "search_index",
        })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(entries.len(), 2, "one find per reference field");
    let mut total_docs = 0;
    for entry in &entries {
        let command = entry.get_document("command").unwrap();
        let mut inner = Document::new();
        for key in ["find", "filter", "sort", "limit", "projection", "hint"] {
            if let Some(v) = command.get(key) {
                inner.insert(key, v.clone());
            }
        }
        let explain = db
            .run_command(doc! { "explain": inner, "verbosity": "executionStats" })
            .await
            .unwrap();
        let plan = format!(
            "{:?}",
            explain
                .get_document("queryPlanner")
                .unwrap()
                .get("winningPlan")
        );
        let stats = explain.get_document("executionStats").unwrap();
        let num = |k: &str| {
            stats
                .get_i64(k)
                .or_else(|_| stats.get_i32(k).map(i64::from))
                .unwrap()
        };
        let (keys, docs) = (num("totalKeysExamined"), num("totalDocsExamined"));
        eprintln!(
            "REVINCLUDE-EXPLAIN filter={:?} keys={keys} docs={docs}",
            command.get("filter")
        );
        assert!(!plan.contains("COLLSCAN"), "collection scan: {plan}");
        total_docs += docs;
    }
    assert!(
        total_docs <= 50,
        "examined {total_docs} documents for 4 matches"
    );
}

/// #1061 part (b): the referring set must be bounded at
/// `max_included_resources`, applied per directive, with truncation signaled
/// by a synthetic `OperationOutcome` (`search.mode = outcome`) rather than
/// silently dropped — proven both through the unsorted `search()` path and
/// through the fenced `search_param_sorted` path (#1040/#1056), which carries
/// its own duplicate copy of the include-resolution block and must not be
/// missed by this fix.
#[tokio::test]
async fn mongodb_revinclude_caps_included_and_signals_truncation() {
    let Some(backend) =
        create_backend_with_full_registry_and_cap("revinclude_cap_truncation", 5).await
    else {
        eprintln!(
            "Skipping mongodb_revinclude_caps_included_and_signals_truncation (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-revinclude-cap");

    let patient = backend
        .seed_create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": "Capped"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    for i in 0..12 {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "subject": {"reference": format!("Patient/{}", patient.id())},
                    "code": {"coding": [{"code": format!("cap-{i}")}]}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let revinclude = IncludeDirective {
        include_type: IncludeType::Revinclude,
        source_type: "Observation".to_string(),
        search_param: "subject".to_string(),
        target_type: None,
        iterate: false,
    };
    let id_filter = SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq(patient.id())],
        chain: vec![],
        components: vec![],
    };

    let query = SearchQuery::new("Patient")
        .with_parameter(id_filter.clone())
        .with_include(revinclude.clone());
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("search with _revinclude must succeed");

    assert!(
        result
            .resources
            .items
            .iter()
            .any(|r| r.id() == patient.id()),
        "primary page must still contain the Patient"
    );

    let observation_count = result
        .included
        .iter()
        .filter(|r| r.resource_type() == "Observation")
        .count();
    assert_eq!(
        observation_count, 5,
        "included Observations must be capped at max_included_resources (5), not all 12"
    );

    let outcomes: Vec<_> = result
        .included
        .iter()
        .filter(|r| r.resource_type() == "OperationOutcome")
        .collect();
    assert_eq!(
        outcomes.len(),
        1,
        "exactly one truncation marker, got: {:?}",
        result
            .included
            .iter()
            .map(|r| format!("{}/{}", r.resource_type(), r.id()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        outcomes[0].id(),
        helios_persistence::core::INCLUDE_TRUNCATION_OUTCOME_ID
    );
    let issue = &outcomes[0].content()["issue"][0];
    assert_eq!(issue["severity"], "warning");
    let diagnostics = issue["diagnostics"].as_str().expect("diagnostics text");
    assert!(
        diagnostics.contains('5'),
        "diagnostics should name the limit (5): {diagnostics}"
    );
    assert!(
        diagnostics.contains("HFS_MONGODB_MAX_INCLUDED_RESOURCES"),
        "diagnostics should name the env var: {diagnostics}"
    );

    // The fenced `search_param_sorted` path (lines ~727-831) carries its own
    // duplicate include-resolution block — prove the cap and the marker
    // apply there too, since this fix must not touch that fenced code to get
    // it right.
    let sorted_query = SearchQuery::new("Patient")
        .with_parameter(id_filter)
        .with_include(revinclude)
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)));
    let sorted_result = backend
        .search(&tenant, &sorted_query)
        .await
        .expect("sorted search with _revinclude must succeed");
    let sorted_observation_count = sorted_result
        .included
        .iter()
        .filter(|r| r.resource_type() == "Observation")
        .count();
    assert_eq!(
        sorted_observation_count, 5,
        "the sorted path (search_param_sorted) must apply the same per-directive cap"
    );
    let sorted_outcome_count = sorted_result
        .included
        .iter()
        .filter(|r| r.resource_type() == "OperationOutcome")
        .count();
    assert_eq!(
        sorted_outcome_count, 1,
        "the sorted path must carry the truncation marker too"
    );
}

/// #1063: MongoDB's inline `resolve_includes` never even looks at
/// `IncludeDirective::iterate` — it applies every directive against the
/// SAME primary result set on every pass, so a directive whose `source_type`
/// only matches a resource introduced by an earlier hop (here: `Patient`,
/// produced by hop 1) contributes nothing. This proves both halves of that:
/// MongoDB's own `search()` stops at hop 1, and composing it with
/// `resolve_includes_iterate_continuation` — the composition the REST guard
/// performs — reaches hop 2 without re-returning hop 1's Patient.
#[tokio::test]
async fn mongodb_include_iterate_follows_the_second_hop() {
    let Some(backend) = create_backend_with_full_registry("include_iterate_second_hop").await
    else {
        eprintln!(
            "Skipping mongodb_include_iterate_follows_the_second_hop (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-include-iterate");

    let (org, _) = backend
        .seed_put(
            &tenant,
            "Organization",
            "org-iter-1",
            json!({"resourceType": "Organization", "id": "org-iter-1", "name": "Iterate Org"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let (patient, _) = backend
        .seed_put(
            &tenant,
            "Patient",
            "patient-iter-1",
            json!({
                "resourceType": "Patient",
                "id": "patient-iter-1",
                "name": [{"family": "Iterate"}],
                "managingOrganization": {"reference": "Organization/org-iter-1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let observation = backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "status": "final",
                "subject": {"reference": "Patient/patient-iter-1"},
                "code": {"coding": [{"code": "iter"}]}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let includes = vec![
        IncludeDirective {
            include_type: IncludeType::Include,
            source_type: "Observation".to_string(),
            search_param: "subject".to_string(),
            target_type: Some("Patient".to_string()),
            iterate: false,
        },
        IncludeDirective {
            include_type: IncludeType::Include,
            source_type: "Patient".to_string(),
            search_param: "organization".to_string(),
            target_type: Some("Organization".to_string()),
            iterate: true,
        },
    ];

    let mut query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq(observation.id())],
        chain: vec![],
        components: vec![],
    });
    for directive in &includes {
        query = query.with_include(directive.clone());
    }

    let result = backend
        .search(&tenant, &query)
        .await
        .expect("search must succeed");

    assert!(
        result
            .included
            .iter()
            .any(|r| r.resource_type() == "Patient"),
        "hop 1 (Observation:subject) should resolve inline"
    );
    assert!(
        !result
            .included
            .iter()
            .any(|r| r.resource_type() == "Organization"),
        "MongoDB's inline resolution must NOT itself chase :iterate hops — that's what makes \
         this the REST guard's job (#1063)"
    );

    // The composition `execute_search_bundle`'s `IterativePass::Continuation`
    // branch performs.
    let continuation = helios_persistence::core::resolve_includes_iterate_continuation(
        &backend,
        &tenant,
        &result.resources.items,
        &includes,
        &result.included,
    )
    .await
    .expect("continuation must succeed");

    assert_eq!(
        continuation.len(),
        1,
        "continuation should return exactly the Organization, got: {:?}",
        continuation
            .iter()
            .map(|r| format!("{}/{}", r.resource_type(), r.id()))
            .collect::<Vec<_>>()
    );
    assert_eq!(continuation[0].resource_type(), "Organization");
    assert_eq!(continuation[0].id(), org.id());

    let mut all_included: Vec<String> = result
        .included
        .iter()
        .map(|r| format!("{}/{}", r.resource_type(), r.id()))
        .collect();
    all_included.extend(
        continuation
            .iter()
            .map(|r| format!("{}/{}", r.resource_type(), r.id())),
    );
    let unique: std::collections::HashSet<&String> = all_included.iter().collect();
    assert_eq!(
        all_included.len(),
        unique.len(),
        "no duplicates across hop 1 + continuation: {all_included:?}"
    );
    assert!(all_included.contains(&format!("Patient/{}", patient.id())));
    assert!(all_included.contains(&format!("Organization/{}", org.id())));
}

// ============================================================================
// _include delegation to the shared registry-driven resolver (#1075)
// ============================================================================

/// Sorted `(resource_type, id)` pairs, for exact-set assertions regardless of
/// the order resources were fetched in. Excludes the synthetic truncation
/// marker, which carries no meaningful `(type, id)` pair for this comparison.
fn include_type_ids(
    resources: &[helios_persistence::types::StoredResource],
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = resources
        .iter()
        .filter(|r| !helios_persistence::core::is_include_truncation_marker(r))
        .map(|r| (r.resource_type().to_string(), r.id().to_string()))
        .collect();
    pairs.sort();
    pairs
}

/// Seeds the fixture shared by the `_include` delegation tests: `org-1`,
/// `pat-1` (managed by `org-1`), an Encounter with a real `serviceProvider`
/// reference (`enc-org`) and one with a conditional reference (`enc-cond`),
/// both referencing `pat-1` via `subject`.
async fn seed_include_fixture(backend: &MongoBackend, tenant: &TenantContext) {
    backend
        .seed_put(
            tenant,
            "Organization",
            "org-1",
            json!({
                "resourceType": "Organization",
                "id": "org-1",
                "name": "Include Org"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .seed_put(
            tenant,
            "Patient",
            "pat-1",
            json!({
                "resourceType": "Patient",
                "id": "pat-1",
                "name": [{"family": "Include"}],
                "managingOrganization": {"reference": "Organization/org-1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .seed_put(
            tenant,
            "Encounter",
            "enc-cond",
            json!({
                "resourceType": "Encounter",
                "id": "enc-cond",
                "status": "finished",
                "class": {"code": "AMB"},
                "subject": {"reference": "Patient/pat-1"},
                "serviceProvider": {
                    "reference": "Organization?identifier=http://example.org/org|dept-9"
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .seed_put(
            tenant,
            "Encounter",
            "enc-org",
            json!({
                "resourceType": "Encounter",
                "id": "enc-org",
                "status": "finished",
                "class": {"code": "AMB"},
                "subject": {"reference": "Patient/pat-1"},
                "serviceProvider": {"reference": "Organization/org-1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
}

/// `IncludeProvider::resolve_includes` delegates to the shared,
/// registry-driven resolver: a conditional `serviceProvider` reference never
/// resolves to an included resource, a real one resolves to exactly its
/// target, and resolving the same target from two source resources dedupes
/// it (#1075). This is the behaviour the previous inline extractor got wrong,
/// since it looked `service-provider` up as a literal `service-provider` JSON
/// field instead of the actual `serviceProvider` element.
#[tokio::test]
async fn mongodb_include_service_provider_returns_only_targets() {
    let Some(backend) = create_backend_with_full_registry("include_service_provider_targets").await
    else {
        eprintln!(
            "Skipping mongodb_include_service_provider_returns_only_targets (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-include-service-provider");
    seed_include_fixture(&backend, &tenant).await;

    let enc_cond = backend
        .read(&tenant, "Encounter", "enc-cond")
        .await
        .unwrap()
        .expect("enc-cond must exist");
    let enc_org = backend
        .read(&tenant, "Encounter", "enc-org")
        .await
        .unwrap()
        .expect("enc-org must exist");

    let service_provider = IncludeDirective {
        include_type: IncludeType::Include,
        source_type: "Encounter".to_string(),
        search_param: "service-provider".to_string(),
        target_type: None,
        iterate: false,
    };

    let both = backend
        .resolve_includes(
            &tenant,
            &[enc_cond.clone(), enc_org.clone()],
            std::slice::from_ref(&service_provider),
        )
        .await
        .unwrap();
    assert_eq!(
        include_type_ids(&both),
        vec![("Organization".to_string(), "org-1".to_string())]
    );

    let cond_only = backend
        .resolve_includes(
            &tenant,
            std::slice::from_ref(&enc_cond),
            std::slice::from_ref(&service_provider),
        )
        .await
        .unwrap();
    assert!(cond_only.is_empty());

    let subject = IncludeDirective {
        include_type: IncludeType::Include,
        source_type: "Encounter".to_string(),
        search_param: "subject".to_string(),
        target_type: None,
        iterate: false,
    };

    let subjects = backend
        .resolve_includes(&tenant, &[enc_cond, enc_org], &[subject])
        .await
        .unwrap();
    assert_eq!(
        include_type_ids(&subjects),
        vec![("Patient".to_string(), "pat-1".to_string())]
    );
}

/// `IncludeProvider::resolve_includes` honors `target_type`: a filter that
/// doesn't match the reference's actual type resolves to nothing, and one
/// that does resolves to exactly the target.
#[tokio::test]
async fn mongodb_include_target_type_filters_included() {
    let Some(backend) = create_backend_with_full_registry("include_target_type_filters").await
    else {
        eprintln!(
            "Skipping mongodb_include_target_type_filters_included (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-include-target-type");
    seed_include_fixture(&backend, &tenant).await;

    let enc_org = backend
        .read(&tenant, "Encounter", "enc-org")
        .await
        .unwrap()
        .expect("enc-org must exist");

    let wrong_target = IncludeDirective {
        include_type: IncludeType::Include,
        source_type: "Encounter".to_string(),
        search_param: "service-provider".to_string(),
        target_type: Some("Patient".to_string()),
        iterate: false,
    };
    let filtered_out = backend
        .resolve_includes(
            &tenant,
            std::slice::from_ref(&enc_org),
            std::slice::from_ref(&wrong_target),
        )
        .await
        .unwrap();
    assert!(filtered_out.is_empty());

    let right_target = IncludeDirective {
        include_type: IncludeType::Include,
        source_type: "Encounter".to_string(),
        search_param: "service-provider".to_string(),
        target_type: Some("Organization".to_string()),
        iterate: false,
    };
    let matched = backend
        .resolve_includes(
            &tenant,
            std::slice::from_ref(&enc_org),
            std::slice::from_ref(&right_target),
        )
        .await
        .unwrap();
    assert_eq!(
        include_type_ids(&matched),
        vec![("Organization".to_string(), "org-1".to_string())]
    );
}

/// `search()`'s hop-1 inline contract (#1063) is preserved by the delegated
/// resolver: the primary page still contains both Encounters and `included`
/// is exactly the resolved Organization, with no truncation marker.
#[tokio::test]
async fn mongodb_search_resolves_first_hop_include_inline() {
    let Some(backend) = create_backend_with_full_registry("include_search_hop1_inline").await
    else {
        eprintln!(
            "Skipping mongodb_search_resolves_first_hop_include_inline (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-include-search-hop1");
    seed_include_fixture(&backend, &tenant).await;

    let service_provider = IncludeDirective {
        include_type: IncludeType::Include,
        source_type: "Encounter".to_string(),
        search_param: "service-provider".to_string(),
        target_type: None,
        iterate: false,
    };
    let query = SearchQuery::new("Encounter").with_include(service_provider);

    let result = backend
        .search(&tenant, &query)
        .await
        .expect("search with _include must succeed");

    let mut ids: Vec<String> = result
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["enc-cond".to_string(), "enc-org".to_string()]);

    assert_eq!(
        include_type_ids(&result.included),
        vec![("Organization".to_string(), "org-1".to_string())]
    );
    assert!(
        !result
            .included
            .iter()
            .any(helios_persistence::core::is_include_truncation_marker),
        "no truncation marker expected when the cap was never hit"
    );
}

/// The per-directive cap (#1061) still applies through the delegated
/// resolver: `search()` returns exactly `max_included_resources` real
/// Organizations plus one truncation marker naming the directive and the
/// MongoDB-specific env var to raise it.
#[tokio::test]
async fn mongodb_include_caps_included_and_signals_truncation() {
    let Some(backend) =
        create_backend_with_full_registry_and_cap("include_caps_truncation", 2).await
    else {
        eprintln!(
            "Skipping mongodb_include_caps_included_and_signals_truncation (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-include-caps");

    for suffix in ["a", "b", "c", "d"] {
        let org_id = format!("org-cap-{suffix}");
        backend
            .seed_put(
                &tenant,
                "Organization",
                &org_id,
                json!({
                    "resourceType": "Organization",
                    "id": org_id,
                    "name": format!("Cap Org {suffix}")
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let enc_id = format!("enc-cap-{suffix}");
        backend
            .seed_put(
                &tenant,
                "Encounter",
                &enc_id,
                json!({
                    "resourceType": "Encounter",
                    "id": enc_id,
                    "status": "finished",
                    "class": {"code": "AMB"},
                    "serviceProvider": {"reference": format!("Organization/org-cap-{suffix}")}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let service_provider = IncludeDirective {
        include_type: IncludeType::Include,
        source_type: "Encounter".to_string(),
        search_param: "service-provider".to_string(),
        target_type: None,
        iterate: false,
    };
    let query = SearchQuery::new("Encounter").with_include(service_provider);

    let result = backend
        .search(&tenant, &query)
        .await
        .expect("search with _include must succeed");

    let organization_count = result
        .included
        .iter()
        .filter(|r| r.resource_type() == "Organization")
        .count();
    assert_eq!(
        organization_count, 2,
        "included Organizations must be capped at max_included_resources (2), not all 4"
    );

    let markers: Vec<_> = result
        .included
        .iter()
        .filter(|r| helios_persistence::core::is_include_truncation_marker(r))
        .collect();
    assert_eq!(
        markers.len(),
        1,
        "exactly one truncation marker, got: {:?}",
        result
            .included
            .iter()
            .map(|r| format!("{}/{}", r.resource_type(), r.id()))
            .collect::<Vec<_>>()
    );

    let diagnostics = markers[0].content()["issue"][0]["diagnostics"]
        .as_str()
        .expect("diagnostics text")
        .to_string();
    assert!(
        diagnostics.contains("_include=Encounter:service-provider"),
        "diagnostics should name the truncated directive: {diagnostics}"
    );
    assert!(
        diagnostics.contains("HFS_MONGODB_MAX_INCLUDED_RESOURCES"),
        "diagnostics should name the env var: {diagnostics}"
    );
}

// The unreachable-server test that used to live here now sits alongside the same
// contract for every other backend, in `tests/backend_error_handling.rs`. It needs
// no server, so it did not belong in a suite whose tests all skip without one —
// and its `mongodb_integration_*` name implied a Docker dependency it never had.

// ============================================================================
// Per-user settings store
// ============================================================================

/// A user key unique to each test, so tests sharing a database don't collide on
/// the single-document-per-user `user_settings` collection.
fn unique_user_key(prefix: &str) -> String {
    format!("{}|{}", prefix, uuid::Uuid::new_v4().simple())
}

/// Backend provisioning for the settings-store tests.
///
/// Delegates to the suite-wide [`super::create_backend`] so these tests share
/// the single, memory-capped Mongo container (and its pool cap + init gate)
/// rather than starting a *second* standalone container in the same test
/// binary. Two containers doubled the footprint on the shared CI docker host —
/// and this one was uncapped, so its WiredTiger cache sized to ~50% of host RAM
/// — which contributed to mongod being OOM-killed mid-run. The settings store
/// uses version-conditioned writes rather than multi-document transactions, so
/// a standalone (non replica-set) Mongo is sufficient. When neither a URL nor
/// Docker is available the tests skip.
mod settings_mongo {
    use super::MongoBackend;

    /// Returns a schema-initialised backend against the shared mongo, or `None`
    /// when no mongo is available (skip).
    pub(super) async fn backend(test_name: &str) -> Option<MongoBackend> {
        super::create_backend(test_name).await
    }
}

/// `delete_settings` removes the document and reports whether one existed —
/// the primitive the #270 legacy-key migration uses to move a document rather
/// than leave a duplicate copy behind.
#[tokio::test]
async fn mongodb_integration_settings_delete_is_idempotent() {
    let Some(backend) = settings_mongo::backend("settings_delete").await else {
        eprintln!(
            "Skipping mongodb_integration_settings_delete_is_idempotent (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let user = unique_user_key("delete");

    // Absent is not an error, and reports "nothing removed".
    assert!(!backend.delete_settings(&user).await.unwrap());

    backend
        .put_settings(&user, json!({"theme": "dark"}), None)
        .await
        .unwrap();
    assert!(backend.get_settings(&user).await.unwrap().is_some());

    assert!(backend.delete_settings(&user).await.unwrap());
    assert!(backend.get_settings(&user).await.unwrap().is_none());
    assert!(!backend.delete_settings(&user).await.unwrap());
}

// ── Web UI login sessions (#1481) ──────────────────────────────────────
//
// The `SessionPersistence` contract the auth crate's `SessionStore` relies
// on: conditional writes by version, pending logins consumed exactly once,
// kinds kept apart, and a sweep by `expires_at`.

fn login_session(id: &str) -> helios_auth::PersistedSession {
    let now = chrono::Utc::now();
    helios_auth::PersistedSession {
        id: id.to_string(),
        principal: helios_auth::SessionPrincipal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp".to_string(),
            name: Some("Demo User".to_string()),
            preferred_username: None,
            email: None,
            picture: None,
        },
        access_token: "at-1".to_string(),
        access_expires_at: now + chrono::TimeDelta::minutes(5),
        refresh_token: Some("rt-1".to_string()),
        id_token: None,
        last_seen: now,
        created_at: now,
        version: 0,
    }
}

fn pending_login(id: &str) -> helios_auth::PersistedPending {
    helios_auth::PersistedPending {
        id: id.to_string(),
        state: "state-1".to_string(),
        code_verifier: "verifier-1".to_string(),
        next: "/ui/resources".to_string(),
        started_at: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn mongodb_integration_login_session_round_trips_with_its_version() {
    use helios_auth::{SaveOutcome, SessionPersistence};
    let Some(backend) = settings_mongo::backend("login_round_trip").await else {
        eprintln!(
            "Skipping mongodb_integration_login_session_round_trips_with_its_version (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let id = unique_user_key("login-session");
    assert!(backend.load_session(&id).await.unwrap().is_none());

    let saved = backend
        .save_session(&login_session(&id), Some(0))
        .await
        .unwrap();
    assert_eq!(saved, SaveOutcome::Saved(1));

    let loaded = backend.load_session(&id).await.unwrap().unwrap();
    assert_eq!(loaded.version, 1);
    assert_eq!(loaded.access_token, "at-1");
    assert_eq!(loaded.principal.display(), "Demo User");

    let mut newer = loaded.clone();
    newer.access_token = "at-2".to_string();
    assert_eq!(
        backend.save_session(&newer, Some(1)).await.unwrap(),
        SaveOutcome::Saved(2)
    );
    assert_eq!(
        backend
            .load_session(&id)
            .await
            .unwrap()
            .unwrap()
            .access_token,
        "at-2"
    );
    backend.delete_session(&id).await.unwrap();
    assert!(backend.load_session(&id).await.unwrap().is_none());
    backend.delete_session(&id).await.unwrap();
}

#[tokio::test]
async fn mongodb_integration_login_session_stale_version_is_a_conflict() {
    use helios_auth::{SaveOutcome, SessionPersistence};
    let Some(backend) = settings_mongo::backend("login_conflict").await else {
        eprintln!(
            "Skipping mongodb_integration_login_session_stale_version_is_a_conflict (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let id = unique_user_key("login-conflict");
    backend
        .save_session(&login_session(&id), Some(0))
        .await
        .unwrap();
    let mut stale = login_session(&id);
    stale.access_token = "at-stale".to_string();
    assert_eq!(
        backend.save_session(&stale, Some(0)).await.unwrap(),
        SaveOutcome::Conflict { current: 1 }
    );
    assert_eq!(
        backend.save_session(&stale, Some(7)).await.unwrap(),
        SaveOutcome::Conflict { current: 1 }
    );
    assert_eq!(
        backend
            .load_session(&id)
            .await
            .unwrap()
            .unwrap()
            .access_token,
        "at-1"
    );
    let missing = unique_user_key("login-missing");
    assert_eq!(
        backend
            .save_session(&login_session(&missing), Some(1))
            .await
            .unwrap(),
        SaveOutcome::Conflict { current: 0 }
    );
    assert_eq!(
        backend.save_session(&stale, None).await.unwrap(),
        SaveOutcome::Saved(2)
    );
    backend.delete_session(&id).await.unwrap();
}

#[tokio::test]
async fn mongodb_integration_pending_login_is_consumed_exactly_once_and_kinds_do_not_cross() {
    use helios_auth::SessionPersistence;
    let Some(backend) = settings_mongo::backend("login_pending").await else {
        eprintln!(
            "Skipping mongodb_integration_pending_login_is_consumed_exactly_once_and_kinds_do_not_cross (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let id = unique_user_key("pending");
    backend.save_pending(&pending_login(&id)).await.unwrap();
    let loaded = backend.load_pending(&id).await.unwrap().unwrap();
    assert_eq!(loaded.state, "state-1");
    assert_eq!(loaded.next, "/ui/resources");
    assert!(backend.load_session(&id).await.unwrap().is_none());
    backend.delete_session(&id).await.unwrap();
    assert!(backend.load_pending(&id).await.unwrap().is_some());

    assert!(backend.delete_pending(&id).await.unwrap());
    assert!(!backend.delete_pending(&id).await.unwrap());
    assert!(backend.load_pending(&id).await.unwrap().is_none());
}

#[tokio::test]
async fn mongodb_integration_login_sweep_drops_only_what_has_expired() {
    use helios_auth::SessionPersistence;
    let Some(backend) = settings_mongo::backend("login_sweep").await else {
        eprintln!(
            "Skipping mongodb_integration_login_sweep_drops_only_what_has_expired (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let idle_id = unique_user_key("sweep-idle");
    let live_id = unique_user_key("sweep-live");
    let old_id = unique_user_key("sweep-old");
    let fresh_id = unique_user_key("sweep-fresh");
    let mut idle = login_session(&idle_id);
    idle.last_seen = chrono::Utc::now() - chrono::TimeDelta::hours(9);
    backend.save_session(&idle, None).await.unwrap();
    backend
        .save_session(&login_session(&live_id), None)
        .await
        .unwrap();
    let mut old = pending_login(&old_id);
    old.started_at = chrono::Utc::now() - chrono::TimeDelta::minutes(11);
    backend.save_pending(&old).await.unwrap();
    backend
        .save_pending(&pending_login(&fresh_id))
        .await
        .unwrap();

    // Other tests share the collection, so only what this test planted is
    // asserted on, not the count.
    backend.sweep(chrono::Utc::now()).await.unwrap();
    assert!(backend.load_session(&idle_id).await.unwrap().is_none());
    assert!(backend.load_session(&live_id).await.unwrap().is_some());
    assert!(backend.load_pending(&old_id).await.unwrap().is_none());
    assert!(backend.load_pending(&fresh_id).await.unwrap().is_some());
    backend.delete_session(&live_id).await.unwrap();
    backend.delete_pending(&fresh_id).await.unwrap();
}

#[tokio::test]
async fn mongodb_integration_settings_get_missing_is_none() {
    let Some(backend) = settings_mongo::backend("settings_missing").await else {
        eprintln!(
            "Skipping mongodb_integration_settings_get_missing_is_none (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let user = unique_user_key("missing");
    assert!(backend.get_settings(&user).await.unwrap().is_none());
}

#[tokio::test]
async fn mongodb_integration_settings_put_get_and_version() {
    let Some(backend) = settings_mongo::backend("settings_round_trip").await else {
        eprintln!(
            "Skipping mongodb_integration_settings_put_get_and_version (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let user = unique_user_key("round-trip");
    let doc = json!({"theme": "dark", "recentQueries": {"Patient": ["name=smith"]}});

    let stored = backend
        .put_settings(&user, doc.clone(), None)
        .await
        .unwrap();
    assert_eq!(stored.version, 1);

    let fetched = backend.get_settings(&user).await.unwrap().unwrap();
    assert_eq!(fetched.document, doc);
    assert_eq!(fetched.version, 1);

    // A second unconditional write replaces the document and bumps the version.
    let second = backend
        .put_settings(&user, json!({"theme": "light"}), None)
        .await
        .unwrap();
    assert_eq!(second.version, 2);
    assert_eq!(second.document, json!({"theme": "light"}));
}

#[tokio::test]
async fn mongodb_integration_settings_patch_merges_and_deletes() {
    let Some(backend) = settings_mongo::backend("settings_patch").await else {
        eprintln!(
            "Skipping mongodb_integration_settings_patch_merges_and_deletes (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let user = unique_user_key("patch");
    backend
        .put_settings(
            &user,
            json!({"theme": "dark", "defaultTenant": "acme"}),
            None,
        )
        .await
        .unwrap();

    let patched = backend
        .patch_settings(
            &user,
            json!({"theme": "light", "defaultTenant": null}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(patched.document, json!({"theme": "light"}));
    assert_eq!(patched.version, 2);
}

#[tokio::test]
async fn mongodb_integration_settings_patch_on_missing_creates_document() {
    let Some(backend) = settings_mongo::backend("settings_patch_create").await else {
        eprintln!(
            "Skipping mongodb_integration_settings_patch_on_missing_creates_document (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let user = unique_user_key("patch-create");
    let patched = backend
        .patch_settings(&user, json!({"theme": "dark"}), None)
        .await
        .unwrap();
    assert_eq!(patched.document, json!({"theme": "dark"}));
    assert_eq!(patched.version, 1);
}

#[tokio::test]
async fn mongodb_integration_settings_optimistic_lock() {
    let Some(backend) = settings_mongo::backend("settings_lock").await else {
        eprintln!(
            "Skipping mongodb_integration_settings_optimistic_lock (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let user = unique_user_key("lock");

    // `Some(0)` asserts "does not exist yet" — succeeds for the first write.
    backend
        .put_settings(&user, json!({"a": 1}), Some(0))
        .await
        .unwrap(); // version 1

    // A stale precondition against an existing document is rejected.
    let err = backend
        .put_settings(&user, json!({"a": 2}), Some(0))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        StorageError::Concurrency(ConcurrencyError::OptimisticLockFailure { .. })
    ));

    // A matching precondition succeeds and bumps the version.
    let ok = backend
        .put_settings(&user, json!({"a": 2}), Some(1))
        .await
        .unwrap();
    assert_eq!(ok.version, 2);
}

#[tokio::test]
async fn mongodb_integration_settings_concurrent_patches_serialize() {
    let Some(backend) = settings_mongo::backend("settings_concurrent").await else {
        eprintln!(
            "Skipping mongodb_integration_settings_concurrent_patches_serialize (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let backend = Arc::new(backend);
    let user = unique_user_key("concurrent");

    // Deliberately do NOT seed a document: the racers start from version 0, so
    // exactly one wins the initial insert and the rest hit the unique-index
    // duplicate-key path and retry into the version-conditioned update. This
    // exercises both the insert race and the update race in one test.
    //
    // Fire many unconditional single-key merge-patches concurrently. The
    // version-conditioned write + retry loop must serialize them so every key
    // survives (no lost updates) despite the read-modify-write race.
    let mut handles = Vec::new();
    for i in 0..12 {
        let backend = backend.clone();
        let user = user.clone();
        handles.push(tokio::spawn(async move {
            backend
                .patch_settings(&user, json!({ format!("k{i}"): i }), None)
                .await
        }));
    }
    for h in handles {
        match h.await.expect("patch task panicked") {
            Ok(_) => {}
            // The container died mid-test (it survived the backend's transient
            // retry). That is infra, not a serialization bug — which would show
            // up as a lost update in the assertions below — so skip.
            Err(err) if storage_err_is_mongo_unavailable(&err) => {
                eprintln!(
                    "Skipping mongodb_integration_settings_concurrent_patches_serialize \
                     (shared mongo died mid-test: {err:?})"
                );
                return;
            }
            Err(err) => panic!("patch_settings failed: {err:?}"),
        }
    }

    let final_doc = match backend.get_settings(&user).await {
        Ok(Some(doc)) => doc,
        Ok(None) => panic!("settings document missing after 12 successful patches"),
        Err(err) if storage_err_is_mongo_unavailable(&err) => {
            eprintln!(
                "Skipping mongodb_integration_settings_concurrent_patches_serialize \
                 (shared mongo died mid-test: {err:?})"
            );
            return;
        }
        Err(err) => panic!("get_settings failed: {err:?}"),
    };
    let obj = final_doc.document.as_object().unwrap();
    for i in 0..12 {
        assert_eq!(
            obj.get(&format!("k{i}")),
            Some(&json!(i)),
            "key k{i} was lost to a read-modify-write race"
        );
    }
    // 12 patches, each a distinct successful write from version 0 upward.
    assert_eq!(final_doc.version, 12);
}

/// A row whose `data` is not valid JSON must surface a backend error on read,
/// rather than panicking or silently returning an empty document. Mirrors the
/// SQLite/PostgreSQL `user_settings` decode-error coverage.
#[tokio::test]
async fn mongodb_integration_settings_get_surfaces_decode_error() {
    let Some(backend) = settings_mongo::backend("settings_decode_err").await else {
        eprintln!(
            "Skipping mongodb_integration_settings_get_surfaces_decode_error (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let user = unique_user_key("corrupt");

    // Write a row whose `data` blob is not valid JSON, bypassing the store.
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("connect raw mongo client");
    let db = client.database(&backend.config().database_name);
    db.collection::<Document>("user_settings")
        .insert_one(doc! {
            "user_key": &user,
            "data": "not json",
            "version": 1_i64,
            "updated_at": mongodb::bson::DateTime::from_millis(0),
        })
        .await
        .expect("insert corrupt user_settings row");

    let err = backend.get_settings(&user).await.unwrap_err();
    assert!(matches!(err, StorageError::Backend(_)));
}

/// Issue #313: a tenant purge must reach the PHI-derived query strings a client
/// stores in its settings document, which are keyed by *user* and so are not
/// touched by the tenant-scoped deletes in `purge_tenant_data`.
///
/// The MongoDB-specific risk this proves is the write shape: with no
/// multi-document transaction available, the sweep rewrites each document with a
/// version-conditioned update, and it must remove exactly the named tenant's
/// subtree — which is why it edits the parsed document rather than `$unset`ing a
/// dotted path (`admin_tenants::validate_tenant_id` permits tenant ids containing
/// `.`, which a dotted path would misparse).
#[tokio::test]
async fn mongodb_integration_purge_tenant_settings() {
    let Some(backend) = settings_mongo::backend("settings_tenant_purge").await else {
        eprintln!(
            "Skipping mongodb_integration_purge_tenant_settings (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let user = unique_user_key("tenant-purge");
    let dotted = unique_user_key("tenant-purge-dotted");

    backend
        .put_settings(
            &user,
            json!({
                "theme": "dark",
                "byTenant": {
                    "acme": {"savedQueries": {"Patient": {"q": {"query": "name=smith"}}}},
                    "beta": {"savedQueries": {"Patient": {"q": {"query": "name=jones"}}}}
                }
            }),
            None,
        )
        .await
        .unwrap();
    // A tenant id containing a dot: `$unset: {"byTenant.a.b": 1}` would target
    // `byTenant.a` → `b`, the wrong node.
    backend
        .put_settings(
            &dotted,
            json!({"byTenant": {"a.b": {"savedQueries": {"Patient": {"q": {}}}}}}),
            None,
        )
        .await
        .unwrap();

    let before = backend.get_settings(&user).await.unwrap().unwrap();
    backend.purge_tenant_settings("acme").await.unwrap();

    let after = backend.get_settings(&user).await.unwrap().unwrap();
    assert_eq!(after.document["theme"], "dark");
    assert!(after.document["byTenant"].get("acme").is_none());
    assert_eq!(
        after.document["byTenant"]["beta"]["savedQueries"]["Patient"]["q"]["query"],
        "name=jones"
    );
    assert!(
        !serde_json::to_string(&after.document)
            .unwrap()
            .contains("smith"),
        "purged content must not survive in the stored document"
    );
    assert_eq!(
        after.version,
        before.version + 1,
        "the version must bump so a stale ETag cannot write the content back"
    );

    // The dotted tenant is purgeable, and only by its own id.
    backend.purge_tenant_settings("a").await.unwrap();
    let dotted_doc = backend.get_settings(&dotted).await.unwrap().unwrap();
    assert!(
        dotted_doc.document["byTenant"].get("a.b").is_some(),
        "purging 'a' must not touch the tenant literally named 'a.b'"
    );
    backend.purge_tenant_settings("a.b").await.unwrap();
    let dotted_doc = backend.get_settings(&dotted).await.unwrap().unwrap();
    assert_eq!(dotted_doc.document, json!({}));
}

// ============================================================================
// Issue #447 — tenant-id fidelity
// ============================================================================
//
// The #447 defect is S3's: it *derives* a key prefix from the tenant id, and
// `trim_matches('/')` made that derivation many-to-one. MongoDB derives
// nothing — documents carry a `tenant_id` field matched exactly, under the
// default (case-sensitive) collation — so the scoping is the identity mapping
// and the defect cannot occur here.
//
// That is a code reading, and a code reading is exactly what let the same
// defect class sit undiscovered in the two backends that *do* derive (#384 on
// Elasticsearch, #447 on S3). So it is checked against a real server, where
// BSON matching and collation are the engine's behaviour rather than the Rust's.
//
// Each test gets its own database (`build_test_database_name`), so a fixed base
// id is safe here.

#[tokio::test]
async fn mongodb_integration_distinct_tenant_ids_never_share_data() {
    let Some(backend) = create_backend("tenant_fidelity").await else {
        eprintln!(
            "Skipping mongodb_integration_distinct_tenant_ids_never_share_data (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    tenant_id_fidelity_suite::distinct_tenant_ids_never_share_data(&backend, "acme").await;
}

#[tokio::test]
async fn mongodb_integration_purging_one_tenant_leaves_the_look_alikes_intact() {
    let Some(backend) = create_backend("tenant_fidelity_purge").await else {
        eprintln!(
            "Skipping mongodb_integration_purging_one_tenant_leaves_the_look_alikes_intact (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    tenant_id_fidelity_suite::purging_one_tenant_leaves_the_look_alikes_intact(&backend, "acme")
        .await;
}

/// #2185: the SQL-on-FHIR terminology store contract, with the tenant's row
/// chunks and registry entries as the residue.
#[tokio::test]
async fn mongodb_integration_sof_terminology_store_suite() {
    let Some(backend) = create_backend("sof_terminology").await else {
        eprintln!(
            "Skipping mongodb_integration_sof_terminology_store_suite (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let db = backend.get_database().await.expect("database");
    let residue = move |tenant: String| {
        let db = db.clone();
        Box::pin(async move {
            let rows = db
                .collection::<mongodb::bson::Document>("sof_terminology_rows")
                .count_documents(mongodb::bson::doc! { "tenant_id": &tenant })
                .await
                .unwrap() as usize;
            let entries = db
                .collection::<mongodb::bson::Document>("sof_terminology_registry")
                .find_one(mongodb::bson::doc! { "tenant_id": &tenant })
                .await
                .unwrap()
                .map_or(0, |doc| {
                    let registry: serde_json::Value =
                        serde_json::from_str(doc.get_str("registry").unwrap()).unwrap();
                    registry["entries"].as_array().map_or(0, Vec::len)
                });
            rows + entries
        }) as futures::future::BoxFuture<'static, usize>
    };
    sof_terminology_suite::run_all(&backend, "sof-term", Some(&residue)).await;
}

/// #1912: the tenant-scoped existence probe answers as `count_by_tenant` did.
#[tokio::test]
async fn mongodb_integration_tenant_has_resources_matches_discovery() {
    let Some(backend) = create_backend("tenant_existence").await else {
        eprintln!(
            "Skipping mongodb_integration_tenant_has_resources_matches_discovery (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    tenant_existence_suite::tenant_has_resources_matches_discovery(&backend, "exist", false).await;
    tenant_existence_suite::child_data_is_not_the_parents(&backend, "exist").await;
}

// ===========================================================================
// Bulk Data Submit ($bulk-submit)
//
// MongoDB hosts the whole submit surface — the ingestion engine and the REST
// worker's job store — so these cover both halves: ingest through the streaming
// engine, and claim/heartbeat/fence/finish through the lease layer.
// ===========================================================================

mod bulk_submit {
    use super::*;

    use helios_persistence::core::bulk_submit::{CANCELLED_ABORT_REASON, CancelToken};
    use helios_persistence::core::{
        BulkEntryOutcome, BulkProcessingOptions, BulkSubmitProvider, BulkSubmitRollbackProvider,
        ChangeType, DefaultSubmitWorker, IMPORT_MODE_PARAMETER_URL, LeaseError,
        ManifestFetchParams, ManifestPublicationStatus, ManifestStatus, NdjsonEntry, RemoteFile,
        RemoteManifest, StreamingBulkSubmitProvider, SubmissionId, SubmissionStatus,
        SubmitClaimStrategy, SubmitFileRecord, SubmitInputFetcher, SubmitWorkerStorage, WorkerId,
    };
    use helios_persistence::error::StorageResult;
    use std::collections::HashMap;
    use std::time::Duration;

    fn lease_duration() -> Duration {
        Duration::from_secs(60)
    }

    /// Creates a submission with one fetchable manifest — the shape the REST
    /// kickoff handler produces.
    ///
    /// `pub(super)` so the sibling `#[path]`-included `reindex_id_walk.rs`
    /// module can reach it as `super::bulk_submit::seed` (#1403 P11).
    pub(super) async fn seed(
        backend: &MongoBackend,
        tenant: &TenantContext,
    ) -> (SubmissionId, String) {
        let id = SubmissionId::generate("data-provider");
        backend.create_submission(tenant, &id, None).await.unwrap();
        let manifest = backend
            .add_manifest(
                tenant,
                &id,
                Some("https://provider.example/manifest.json"),
                None,
            )
            .await
            .unwrap();
        (id, manifest.manifest_id)
    }

    /// Serves a fixed manifest and its NDJSON files from memory.
    struct MockFetcher {
        manifest: RemoteManifest,
        files: HashMap<String, Vec<u8>>,
    }

    #[async_trait::async_trait]
    impl SubmitInputFetcher for MockFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &helios_persistence::TenantId,
            _url: &str,
            _headers: &[(String, String)],
            _oauth: &[String],
            _key: Option<&serde_json::Value>,
        ) -> StorageResult<RemoteManifest> {
            Ok(self.manifest.clone())
        }

        async fn open_file_stream(
            &self,
            _tenant: &helios_persistence::TenantId,
            url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
            _key: Option<&serde_json::Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            let data = self.files.get(url).cloned().unwrap_or_default();
            let len = data.len() as u64;
            Ok((
                Box::new(tokio::io::BufReader::new(std::io::Cursor::new(data))),
                Some(len),
            ))
        }
    }

    /// `failCommand` is one server-global failpoint: every `configureFailPoint`
    /// replaces its configuration. Tests that use it hold this lock for their
    /// whole duration; `data.appName` keeps them from touching the rest of the
    /// suite, which keeps running in parallel.
    static FAILPOINT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A `failCommand` failpoint scoped to one client's `appName`.
    pub(super) struct FailPoint {
        admin: mongodb::Database,
        initial_count: i64,
        _lock: Option<tokio::sync::MutexGuard<'static, ()>>,
    }

    impl FailPoint {
        /// Configures `failCommand` on the shared server for connections whose
        /// `appName` is `app_name`. Returns `None`, after printing why, when no
        /// Mongo is available or the server was not started with
        /// `enableTestCommands=1` (an external `HFS_TEST_MONGODB_URL`).
        pub(super) async fn enable(
            app_name: &str,
            data: Document,
            mode: Document,
        ) -> Option<FailPoint> {
            let lock = FAILPOINT_LOCK.lock().await;
            let Some(connection_string) = shared_mongo::connection_string().await else {
                eprintln!("Skipping failpoint test (requires Docker or HFS_TEST_MONGODB_URL)");
                return None;
            };
            Self::enable_on(&connection_string, app_name, data, mode, Some(lock)).await
        }

        /// Configures `failCommand` on a dedicated server at `connection_string`.
        /// Callers are responsible for serialising failpoints on that server.
        pub(super) async fn enable_at(
            connection_string: &str,
            app_name: &str,
            data: Document,
            mode: Document,
        ) -> Option<FailPoint> {
            Self::enable_on(connection_string, app_name, data, mode, None).await
        }

        async fn enable_on(
            connection_string: &str,
            app_name: &str,
            mut data: Document,
            mode: Document,
            lock: Option<tokio::sync::MutexGuard<'static, ()>>,
        ) -> Option<FailPoint> {
            let admin = Client::with_uri_str(connection_string)
                .await
                .unwrap()
                .database("admin");
            let enabled = admin
                .run_command(doc! { "getParameter": 1, "enableTestCommands": 1 })
                .await
                .ok()
                .and_then(|r| r.get_bool("enableTestCommands").ok())
                .unwrap_or(false);
            if !enabled {
                eprintln!(
                    "Skipping failpoint test: mongod was not started with \
                     --setParameter enableTestCommands=1"
                );
                return None;
            }
            data.insert("appName", app_name);
            let response = admin
                .run_command(doc! {
                    "configureFailPoint": "failCommand",
                    "mode": mode,
                    "data": data,
                })
                .await
                .expect("configureFailPoint failCommand");
            let initial_count = match response.get("count") {
                Some(Bson::Int32(count)) => i64::from(*count),
                Some(Bson::Int64(count)) => *count,
                count => panic!("configureFailPoint returned an invalid count: {count:?}"),
            };
            Some(FailPoint {
                admin,
                initial_count,
                _lock: lock,
            })
        }

        /// Waits until this configuration has matched `additional` commands.
        ///
        /// The limit only stops a hung test; it is not a latency check. Callers
        /// wait for hit after hit of a failpoint that holds each one for up to
        /// 10 s, with backend work between hits, and a loaded CI runner
        /// stretched one such gap past the former 10 s limit (#3029).
        pub(super) async fn wait_until_entered(&self, additional: i64) {
            self.admin
                .run_command(doc! {
                    "waitForFailPoint": "failCommand",
                    "timesEntered": self.initial_count + additional,
                    "maxTimeMS": 60_000_i64,
                })
                .await
                .expect("waitForFailPoint failCommand");
        }

        /// Whether this configuration matches `additional` commands within
        /// `max_time_ms`; `false` when the server's wait times out first.
        pub(super) async fn entered_within(&self, additional: i64, max_time_ms: i64) -> bool {
            match self
                .admin
                .run_command(doc! {
                    "waitForFailPoint": "failCommand",
                    "timesEntered": self.initial_count + additional,
                    "maxTimeMS": max_time_ms,
                })
                .await
            {
                Ok(_) => true,
                Err(error) if matches!(error.kind.as_ref(), mongodb::error::ErrorKind::Command(command) if command.code == 50) => {
                    false
                }
                Err(error) => panic!("waitForFailPoint failed unexpectedly: {error}"),
            }
        }

        /// Turns the failpoint off and releases the lock. Call at the end of
        /// every test; a `times`-bounded failpoint that is never turned off
        /// still only affects its own `appName`.
        pub(super) async fn off(self) {
            let _ = self
                .admin
                .run_command(doc! { "configureFailPoint": "failCommand", "mode": "off" })
                .await;
        }

        /// [`Self::off`], returning how many commands this configuration
        /// matched: turning a failpoint off reports its lifetime `count`
        /// (the same figure `enable` reads as `initial_count`), so the
        /// difference is the number of times *this* test's failpoint fired.
        /// Lets a test assert "the bundle ran exactly N times" (#1586).
        pub(super) async fn off_and_count(self) -> i64 {
            let response = self
                .admin
                .run_command(doc! { "configureFailPoint": "failCommand", "mode": "off" })
                .await
                .expect("configureFailPoint failCommand off");
            let final_count = match response.get("count") {
                Some(Bson::Int32(count)) => i64::from(*count),
                Some(Bson::Int64(count)) => *count,
                count => panic!("configureFailPoint off returned an invalid count: {count:?}"),
            };
            final_count - self.initial_count
        }
    }

    /// Pins the failpoint plumbing every retry test relies on: it fires for the
    /// scoped `appName`, is spent after `times`, and does not touch another client.
    #[tokio::test]
    async fn failpoint_hits_only_the_scoped_app_name() {
        let Some(connection_string) = shared_mongo::connection_string().await else {
            eprintln!(
                "Skipping failpoint_hits_only_the_scoped_app_name (requires Docker or HFS_TEST_MONGODB_URL)"
            );
            return;
        };
        let Some(fail_point) = FailPoint::enable(
            "fp-smoke-target",
            doc! { "failCommands": ["insert"], "closeConnection": true },
            doc! { "times": 1 },
        )
        .await
        else {
            return;
        };

        let client_for = |app_name: &str| {
            let connection_string = connection_string.clone();
            let app_name = app_name.to_string();
            async move {
                let mut options = mongodb::options::ClientOptions::parse(&connection_string)
                    .await
                    .unwrap();
                options.app_name = Some(app_name);
                // Against a replica set the driver's own retryable-writes
                // support would transparently retry the dropped `insert`
                // once, on a fresh connection, before this test ever sees an
                // error — defeating the one-shot failpoint this test exists
                // to pin down. Force it off so the failpoint's single hit is
                // what this client actually observes.
                options.retry_writes = Some(false);
                Client::with_options(options).unwrap()
            }
        };
        let db_name = build_test_database_name("failpoint_smoke");

        let target = client_for("fp-smoke-target").await;
        let coll = target.database(&db_name).collection::<Document>("smoke");
        let first = coll.insert_one(doc! { "n": 1 }).await;
        assert!(
            matches!(
                first.as_ref().map_err(|e| e.kind.as_ref()),
                Err(mongodb::error::ErrorKind::Io(_))
            ),
            "the scoped client's first insert is dropped: {first:?}"
        );
        coll.insert_one(doc! { "n": 2 })
            .await
            .expect("the failpoint is spent after one use");

        let other = client_for("fp-smoke-other").await;
        other
            .database(&db_name)
            .collection::<Document>("smoke")
            .insert_one(doc! { "n": 3 })
            .await
            .expect("a client with another appName is unaffected");

        fail_point.off().await;
    }

    #[tokio::test]
    async fn test_process_entries_creates_and_updates() {
        let Some(backend) = create_backend("submit_process_entries").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let entries = vec![
            NdjsonEntry::new(
                1,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "gender": "female"}),
            ),
            NdjsonEntry::new(2, "Patient", json!({"resourceType": "Patient"})),
        ];
        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                entries,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.is_success()));
        assert!(results[0].created && results[1].created);

        // The resource really landed in the FHIR store, not just the job store.
        let stored = backend
            .read(&tenant, "Patient", "p1")
            .await
            .unwrap()
            .expect("submitted Patient is readable");
        assert_eq!(stored.content()["gender"], json!("female"));

        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.success, 2);
        assert_eq!(counts.total, 2);

        // Re-submitting the same id is an update, and the change log records it
        // so an abort can roll it back.
        let update = vec![NdjsonEntry::new(
            1,
            "Patient",
            json!({"resourceType": "Patient", "id": "p1", "gender": "male"}),
        )];
        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                update,
                &BulkProcessingOptions::new()
                    .with_file_url("https://provider.example/second.ndjson"),
            )
            .await
            .unwrap();
        assert!(results[0].is_success() && !results[0].created);

        let changes = backend.list_changes(&tenant, &id, 100, 0).await.unwrap();
        assert!(
            changes.iter().any(|c| c.change_type == ChangeType::Update),
            "an update must be recorded for rollback, got {changes:?}"
        );
    }

    /// `HFS_BULK_SUBMIT_DEFER_INDEXING` (#903) was a no-op on this backend: the
    /// per-entry path reached the search index through `create`/`update`, which
    /// have no way to be told to skip it, so a "fast load" still wrote ~21
    /// `search_index` documents per resource (#1000). The batched ingest owns
    /// the index write, so the switch now actually defers it — and the resource,
    /// its history and its receipt still land, because deferring is only ever
    /// about the derived index.
    #[tokio::test]
    async fn test_defer_indexing_skips_the_search_index_but_stores_everything_else() {
        let Some(backend) = create_backend("submit_defer_indexing").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": "deferred",
                        "name": [{"family": "Deferred"}]
                    }),
                )],
                &BulkProcessingOptions::new().with_defer_indexing(true),
            )
            .await
            .unwrap();
        assert!(results[0].is_success());

        assert_eq!(
            search_index_entry_count(&backend, &tenant, "Patient", "deferred").await,
            0,
            "deferred indexing must not write search_index documents"
        );
        assert!(
            backend
                .read(&tenant, "Patient", "deferred")
                .await
                .unwrap()
                .is_some(),
            "the resource itself is stored either way"
        );
        assert_eq!(
            backend
                .list_versions(&tenant, "Patient", "deferred")
                .await
                .unwrap()
                .len(),
            1,
            "history is stored either way"
        );

        // The default still indexes, so the switch is what makes the difference.
        backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    2,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": "indexed",
                        "name": [{"family": "Indexed"}]
                    }),
                )],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        assert!(
            search_index_entry_count(&backend, &tenant, "Patient", "indexed").await > 0,
            "without the switch the batch still indexes inline"
        );
    }

    /// #1160, spec-mandated: bulk-submit ingest is a separate code path from
    /// `create`/`update` (it owns its own index write, see
    /// `test_defer_indexing_skips_the_search_index_but_stores_everything_else`
    /// above), so it must independently be proven to route a container's
    /// contained rows into `search_index_contained` rather than `search_index`,
    /// and to clear the old contained rows on re-ingest exactly like any other
    /// ingest path's delete-then-insert.
    #[tokio::test]
    async fn mongodb_integration_bulk_ingest_writes_and_reclears_contained_rows() {
        // The minimal embedded registry `create_backend` uses only indexes
        // generic Resource-level parameters (`_id`, `_lastUpdated`, ...);
        // `Patient.name`/`family` need the full spec registry to be active.
        let Some(backend) = create_backend_with_full_registry("submit_contained_rows").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let observation_with_contained_name = |family: &str| {
            json!({
                "resourceType": "Observation",
                "id": "holder",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                "contained": [
                    {
                        "resourceType": "Patient",
                        "id": "p",
                        "name": [{"family": family}]
                    }
                ],
                "subject": {"reference": "#p"}
            })
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Observation",
                    observation_with_contained_name("First"),
                )],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        assert!(results[0].is_success() && results[0].created);

        let client = raw_test_client(&backend.config().connection_string)
            .await
            .unwrap();
        let db = client.database(&backend.config().database_name);
        let search_index = db.collection::<Document>("search_index");
        let contained = db.collection::<Document>("search_index_contained");

        assert!(
            search_index
                .count_documents(doc! {
                    "tenant_id": tenant.tenant_id().as_str(),
                    "resource_type": "Observation",
                    "resource_id": "holder",
                })
                .await
                .unwrap()
                > 0,
            "the container's own rows land in search_index"
        );
        assert_eq!(
            search_index
                .count_documents(doc! { "resource_id": "holder", "is_contained": true })
                .await
                .unwrap(),
            0,
            "generation-3 contained rows never carry is_contained on search_index"
        );

        let name_row = contained
            .find_one(doc! {
                "resource_type": "Observation",
                "resource_id": "holder",
                "contained_local_id": "p",
                "param_name": "name",
            })
            .await
            .unwrap()
            .expect("the contained Patient's name row lands in search_index_contained");
        assert!(!name_row.contains_key("is_contained"));
        assert_eq!(name_row.get_str("value_string"), Ok("First"));

        // Re-ingest the same id, with the contained Patient renamed. This
        // backend's ingest path treats a repeat id as an update (see
        // `test_process_entries_creates_and_updates` above), so no base
        // version is required.
        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    2,
                    "Observation",
                    observation_with_contained_name("Second"),
                )],
                &BulkProcessingOptions::new()
                    .with_file_url("https://provider.example/second.ndjson"),
            )
            .await
            .unwrap();
        assert!(results[0].is_success() && !results[0].created);

        use futures::TryStreamExt;
        let name_rows: Vec<Document> = contained
            .find(doc! {
                "resource_type": "Observation",
                "resource_id": "holder",
                "contained_local_id": "p",
                "param_name": "name",
            })
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(
            name_rows.len(),
            1,
            "re-ingest must clear the old contained row before writing the new one: {name_rows:?}"
        );
        assert_eq!(name_rows[0].get_str("value_string"), Ok("Second"));
    }

    /// A batch is planned against an overlay of its own staged writes, so an id
    /// repeated inside one batch versions forward exactly as it did when every
    /// entry was its own round trip: one history row per entry, the last
    /// entry's content stored, and one rollback record per entry.
    #[tokio::test]
    async fn test_repeated_id_in_one_batch_versions_forward() {
        let Some(backend) = create_backend("submit_repeated_id").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let entries = (1..=3)
            .map(|n| {
                NdjsonEntry::new(
                    n,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": "repeated",
                        "gender": if n == 3 { "male" } else { "female" },
                    }),
                )
            })
            .collect();
        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                entries,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.is_success()));
        assert!(
            results[0].created && !results[1].created && !results[2].created,
            "only the first entry creates, got {results:?}"
        );

        let stored = backend
            .read(&tenant, "Patient", "repeated")
            .await
            .unwrap()
            .expect("the repeated id is stored once");
        assert_eq!(stored.version_id(), "3");
        assert_eq!(stored.content()["gender"], json!("male"));

        let mut versions = backend
            .list_versions(&tenant, "Patient", "repeated")
            .await
            .unwrap();
        versions.sort();
        assert_eq!(
            versions,
            vec!["1".to_string(), "2".to_string(), "3".to_string()],
            "every entry contributes its own history version"
        );

        let changes = backend.list_changes(&tenant, &id, 100, 0).await.unwrap();
        assert_eq!(
            changes.len(),
            3,
            "the rollback log records one change per entry, got {changes:?}"
        );
        assert_eq!(
            changes
                .iter()
                .filter(|c| c.change_type == ChangeType::Create)
                .count(),
            1
        );

        // The index reflects the final version only, not one row set per entry.
        let indexed = search_index_entry_count(&backend, &tenant, "Patient", "repeated").await;
        backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    4,
                    "Patient",
                    json!({"resourceType": "Patient", "id": "single", "gender": "male"}),
                )],
                &BulkProcessingOptions::new().with_file_url("second.ndjson"),
            )
            .await
            .unwrap();
        assert_eq!(
            indexed,
            search_index_entry_count(&backend, &tenant, "Patient", "single").await,
            "three entries for one id leave the same index rows as one entry would"
        );
    }

    /// One bad entry must not take the rest of its batch down with it, and every
    /// entry — success, validation error or skip — still gets a receipt at its
    /// own line number.
    #[tokio::test]
    async fn test_a_mixed_batch_keeps_results_aligned_to_lines() {
        let Some(backend) = create_backend("submit_mixed_batch").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![
                    NdjsonEntry::new(
                        1,
                        "Patient",
                        json!({"resourceType": "Patient", "id": "ok-1"}),
                    ),
                    // Payload disagrees with the file's declared type.
                    NdjsonEntry::new(
                        2,
                        "Patient",
                        json!({"resourceType": "Observation", "id": "wrong"}),
                    ),
                    NdjsonEntry::new(
                        3,
                        "Patient",
                        json!({"resourceType": "Patient", "id": "ok-2"}),
                    ),
                ],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        assert_eq!(results.len(), 3);
        assert_eq!(
            results.iter().map(|r| r.line_number).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(results[0].is_success() && results[2].is_success());
        assert!(results[1].is_error(), "line 2 is a validation error");
        assert!(
            backend
                .read(&tenant, "Patient", "ok-2")
                .await
                .unwrap()
                .is_some(),
            "an entry after the bad one still lands"
        );

        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 3);
        assert_eq!(counts.success, 2);
        assert_eq!(counts.validation_error, 1);
    }

    /// With `allow_updates` off, an id that already exists is skipped rather
    /// than versioned — and the pre-existing row keeps its content.
    #[tokio::test]
    async fn test_create_only_skips_existing_ids() {
        let Some(backend) = create_backend("submit_create_only").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "existing", "gender": "female"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![
                    NdjsonEntry::new(
                        1,
                        "Patient",
                        json!({"resourceType": "Patient", "id": "existing", "gender": "male"}),
                    ),
                    NdjsonEntry::new(
                        2,
                        "Patient",
                        json!({"resourceType": "Patient", "id": "fresh"}),
                    ),
                ],
                &BulkProcessingOptions::create_only(),
            )
            .await
            .unwrap();

        assert!(
            !results[0].is_success() && !results[0].is_error(),
            "skipped"
        );
        assert!(results[1].is_success() && results[1].created);
        let stored = backend
            .read(&tenant, "Patient", "existing")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.version_id(), "1");
        assert_eq!(stored.content()["gender"], json!("female"));
    }

    /// A tombstoned id is not an update target, and `create` refuses it too —
    /// its existence probe does not filter `is_deleted`, so it reports
    /// `AlreadyExists`. That is a pre-existing defect in the resource layer, not
    /// in the ingest; this pins the behaviour so the batched path is known to
    /// reproduce it rather than to have quietly changed it.
    #[tokio::test]
    async fn test_reimporting_a_deleted_resource_reports_already_exists() {
        let Some(backend) = create_backend("submit_deleted_reimport").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let created = backend
            .seed_create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "tombstoned"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .seed_delete(&tenant, "Patient", created.id())
            .await
            .unwrap();

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType": "Patient", "id": "tombstoned"}),
                )],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        assert!(results[0].is_error());
        let diagnostics = results[0].operation_outcome.as_ref().unwrap()["issue"][0]["diagnostics"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            diagnostics.contains("already exists"),
            "expected an already-exists diagnostic, got {diagnostics}"
        );
    }

    /// A tenant that may not write the type gets a per-entry processing error,
    /// not a failed batch — the permission check is per entry, as it was when
    /// each entry called `create`/`update` for itself.
    #[tokio::test]
    async fn test_entries_the_tenant_may_not_write_fail_individually() {
        let Some(backend) = create_backend("submit_permission_denied").await else {
            return;
        };
        let writer = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &writer).await;
        let reader = TenantContext::new(writer.tenant_id().clone(), TenantPermissions::read_only());

        let results = backend
            .process_entries(
                &reader,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType": "Patient", "id": "forbidden"}),
                )],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        assert!(results[0].is_error(), "a read-only tenant cannot create");
        assert!(
            backend
                .read(&writer, "Patient", "forbidden")
                .await
                .unwrap()
                .is_none(),
            "and nothing was written"
        );
    }

    /// `max_errors` with `continue_on_error` off aborts the batch — but the
    /// entries processed before the abort keep their receipts, which is what the
    /// per-entry path left behind and what a re-fetch relies on.
    #[tokio::test]
    async fn test_max_errors_aborts_the_batch_but_keeps_earlier_receipts() {
        let Some(backend) = create_backend("submit_max_errors_abort").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let outcome = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![
                    NdjsonEntry::new(
                        1,
                        "Patient",
                        json!({"resourceType": "Observation", "id": "wrong"}),
                    ),
                    NdjsonEntry::new(
                        2,
                        "Patient",
                        json!({"resourceType": "Patient", "id": "never-reached"}),
                    ),
                ],
                &BulkProcessingOptions::strict(),
            )
            .await;
        assert!(
            matches!(
                outcome,
                Err(StorageError::BulkSubmit(
                    helios_persistence::error::BulkSubmitError::MaxErrorsExceeded { .. }
                ))
            ),
            "expected MaxErrorsExceeded, got {outcome:?}"
        );

        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 1, "only the entry that ran has a receipt");
        assert_eq!(counts.validation_error, 1);
        assert!(
            backend
                .read(&tenant, "Patient", "never-reached")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// With `continue_on_error` on, everything past `max_errors` is recorded as
    /// skipped rather than attempted.
    #[tokio::test]
    async fn test_max_errors_with_continue_on_error_skips_the_rest() {
        let Some(backend) = create_backend("submit_max_errors_skip").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![
                    NdjsonEntry::new(
                        1,
                        "Patient",
                        json!({"resourceType": "Observation", "id": "wrong"}),
                    ),
                    NdjsonEntry::new(2, "Patient", json!({"resourceType": "Patient", "id": "a"})),
                    NdjsonEntry::new(3, "Patient", json!({"resourceType": "Patient", "id": "b"})),
                ],
                &BulkProcessingOptions::new()
                    .with_max_errors(1)
                    .with_continue_on_error(true),
            )
            .await
            .unwrap();

        assert_eq!(results.len(), 3);
        assert!(results[0].is_error());
        assert!(
            results[1..]
                .iter()
                .all(|r| !r.is_success() && !r.is_error()),
            "entries past max_errors are skipped, got {results:?}"
        );
        assert!(
            backend
                .read(&tenant, "Patient", "a")
                .await
                .unwrap()
                .is_none()
        );

        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.skipped, 2);
    }

    /// Two batches ingesting the same ids at once — the shape
    /// `HFS_BULK_SUBMIT_FILE_CONCURRENCY > 1` produces when two of a manifest's
    /// files carry the same resource. Whichever loses the race must lose it
    /// cleanly: no failed call, no duplicated row, no receipt lost.
    ///
    /// Half the ids exist beforehand and half do not, so both collision paths
    /// are in play: two concurrent inserts of a new id (one loses on the unique
    /// index) and two concurrent updates of an existing one (one loses the
    /// version guard, which the batch resolves by re-reading).
    ///
    /// The assertions are invariants rather than an expected winner, so the test
    /// does not depend on how the two interleave.
    #[tokio::test]
    async fn test_two_batches_racing_for_the_same_ids_stay_consistent() {
        let Some(backend) = create_backend("submit_concurrent_same_ids").await else {
            return;
        };
        let backend = std::sync::Arc::new(backend);
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(backend.as_ref(), &tenant).await;

        const IDS: usize = 60;
        for n in (0..IDS).step_by(2) {
            backend
                .seed_create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("racer-{n}")}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }

        let entries = || {
            (0..IDS)
                .map(|n| {
                    NdjsonEntry::new(
                        n as u64 + 1,
                        "Patient",
                        json!({"resourceType": "Patient", "id": format!("racer-{n}")}),
                    )
                })
                .collect::<Vec<_>>()
        };

        let mut handles = Vec::new();
        for file in ["race-a.ndjson", "race-b.ndjson"] {
            let backend = backend.clone();
            let tenant = tenant.clone();
            let id = id.clone();
            let manifest_id = manifest_id.clone();
            let entries = entries();
            handles.push(tokio::spawn(async move {
                backend
                    .process_entries(
                        &tenant,
                        &id,
                        &manifest_id,
                        entries,
                        &BulkProcessingOptions::new().with_file_url(file),
                    )
                    .await
            }));
        }
        for handle in handles {
            let results = handle.await.unwrap().expect("a losing batch still returns");
            assert_eq!(results.len(), IDS);
        }

        for n in 0..IDS {
            let stored = backend
                .read(&tenant, "Patient", &format!("racer-{n}"))
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("racer-{n} must exist exactly once"));
            // Pre-existing ids start at 1 and can be bumped once or twice
            // depending on how the two batches interleaved; new ids start at 1.
            assert!(
                ["1", "2", "3"].contains(&stored.version_id()),
                "racer-{n} landed at version {}",
                stored.version_id()
            );
        }

        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(
            counts.total,
            (IDS * 2) as u64,
            "every line of both files keeps its own receipt"
        );
    }

    /// #1007: `mark_entries_unindexed` flips only the named `(type, id)`
    /// entry results to `processing-error`, leaving the rest untouched, and
    /// is a no-op on an empty entry list.
    #[tokio::test]
    async fn mark_entries_unindexed_flips_only_the_named_resources() {
        use helios_persistence::core::{BulkEntryOutcome, UnindexedEntry};

        let Some(backend) = create_backend("submit_mark_unindexed").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let entries = vec![
            NdjsonEntry::new(
                1,
                "Patient",
                json!({"resourceType": "Patient", "id": "mongo-unidx-1"}),
            ),
            NdjsonEntry::new(
                2,
                "Patient",
                json!({"resourceType": "Patient", "id": "mongo-unidx-2"}),
            ),
            NdjsonEntry::new(
                3,
                "Patient",
                json!({"resourceType": "Patient", "id": "mongo-unidx-3"}),
            ),
        ];
        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                entries,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        assert!(results.iter().all(|r| r.is_success()));

        assert_eq!(
            backend
                .mark_entries_unindexed(&tenant, &id, &manifest_id, &[])
                .await
                .unwrap(),
            0,
            "an empty entry list is a no-op"
        );

        let oo = json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": "incomplete",
                "diagnostics": "Patient/mongo-unidx-2 was stored but could not be indexed for \
                                search on es: timeout. Run POST /Patient/$reindex to repair."
            }]
        });
        let changed = backend
            .mark_entries_unindexed(
                &tenant,
                &id,
                &manifest_id,
                &[UnindexedEntry {
                    resource_type: "Patient".to_string(),
                    resource_id: "mongo-unidx-2".to_string(),
                    operation_outcome: oo.clone(),
                }],
            )
            .await
            .unwrap();
        assert_eq!(changed, 1);

        let page = backend
            .get_entry_results_page(&tenant, &id, &manifest_id, None, 10, None)
            .await
            .unwrap();
        for paged in &page.entries {
            let result = &paged.result;
            if result.resource_id.as_deref() == Some("mongo-unidx-2") {
                assert_eq!(result.outcome, BulkEntryOutcome::ProcessingError);
                assert_eq!(result.operation_outcome.as_ref(), Some(&oo));
            } else {
                assert_eq!(result.outcome, BulkEntryOutcome::Success);
            }
        }
    }

    /// Makes `collection` reject the documents the server writes, through a
    /// validator requiring a `_never` field they do not have. Creates the
    /// collection with that validator when it does not exist yet.
    async fn reject_every_write(backend: &MongoBackend, collection: &str) {
        let client = raw_test_client(&backend.config().connection_string)
            .await
            .unwrap();
        let db = client.database(&backend.config().database_name);
        let validator = doc! { "_never": { "$exists": true } };
        let modified = db
            .run_command(doc! {
                "collMod": collection,
                "validator": validator.clone(),
                "validationAction": "error",
                "validationLevel": "strict",
            })
            .await;
        let missing = match &modified {
            Ok(_) => false,
            Err(e) => matches!(
                &*e.kind,
                mongodb::error::ErrorKind::Command(command) if command.code_name == "NamespaceNotFound"
            ),
        };
        if missing {
            db.run_command(doc! {
                "create": collection,
                "validator": validator,
                "validationAction": "error",
                "validationLevel": "strict",
            })
            .await
            .unwrap_or_else(|e| panic!("could not create {collection} with a validator: {e}"));
        } else {
            modified.unwrap_or_else(|e| panic!("could not add a validator to {collection}: {e}"));
        }
    }

    fn search_parameter_entry(code: &str) -> NdjsonEntry {
        NdjsonEntry::new(
            1,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": code,
                "url": format!("http://example.org/fhir/SearchParameter/{code}"),
                "name": code,
                "status": "active",
                "code": code,
                "base": ["Patient"],
                "type": "token",
                "expression": "Patient.gender"
            }),
        )
    }

    fn registers(backend: &MongoBackend, tenant: &TenantContext, code: &str) -> bool {
        backend
            .search_param_registry(tenant)
            .read()
            .get_param("Patient", code)
            .is_some()
    }

    /// A batch whose `resources` stage committed a SearchParameter before the
    /// history stage failed still refreshes the tenant's SearchParameter cache:
    /// the row is stored, so search must resolve it without waiting for the
    /// periodic refresh.
    #[tokio::test]
    async fn a_batch_whose_history_write_fails_still_reloads_its_search_parameters() {
        let Some(backend) = create_backend("submit_sp_reload_history_failure").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        reject_every_write(&backend, "resource_history").await;

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![search_parameter_entry("bulk-history-failed")],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome, BulkEntryOutcome::ProcessingError);
        let diagnostics = results[0]
            .operation_outcome
            .as_ref()
            .and_then(|oo| oo["issue"][0]["diagnostics"].as_str())
            .unwrap_or_default();
        // The history-stage error is logged; the receipt carries the fixed text.
        assert!(
            diagnostics.starts_with(helios_persistence::error::INTERNAL_STORAGE_TEXT),
            "the batch failed with a storage fault: {diagnostics}"
        );
        assert!(
            !diagnostics.contains("resource_history"),
            "the receipt names no collection: {diagnostics}"
        );

        assert!(
            backend
                .read(&tenant, "SearchParameter", "bulk-history-failed")
                .await
                .unwrap()
                .is_some(),
            "the resources stage committed before the history stage failed"
        );
        assert!(
            registers(&backend, &tenant, "bulk-history-failed"),
            "a stored SearchParameter must be registered after its batch fails"
        );
    }

    /// The reload runs before the receipts are written, so a receipt-write
    /// failure, which still fails the ingest, cannot skip it.
    #[tokio::test]
    async fn a_batch_whose_receipt_write_fails_still_reloads_its_search_parameters() {
        let Some(backend) = create_backend("submit_sp_reload_receipt_failure").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        reject_every_write(&backend, "bulk_entry_results").await;

        let outcome = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![search_parameter_entry("bulk-receipt-failed")],
                &BulkProcessingOptions::new(),
            )
            .await;
        let error = outcome
            .expect_err("a failed receipt write still fails the ingest")
            .to_string();
        assert!(
            error.contains("store batch entry results"),
            "the ingest failed at the receipt write: {error}"
        );

        assert!(
            registers(&backend, &tenant, "bulk-receipt-failed"),
            "the SearchParameter written before the receipt failure must be registered"
        );
    }

    /// Line numbers restart in every manifest output file, so the file is part
    /// of an entry result's identity (#457). Without it the second file's line 1
    /// overwrites the first file's.
    #[tokio::test]
    async fn test_entry_results_from_two_files_do_not_collide() {
        let Some(backend) = create_backend("submit_file_discriminator").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        for (file, patient) in [("a.ndjson", "pa"), ("b.ndjson", "pb")] {
            backend
                .process_entries(
                    &tenant,
                    &id,
                    &manifest_id,
                    vec![NdjsonEntry::new(
                        1,
                        "Patient",
                        json!({"resourceType": "Patient", "id": patient}),
                    )],
                    &BulkProcessingOptions::new().with_file_url(file),
                )
                .await
                .unwrap();
        }

        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(
            counts.total, 2,
            "both files' line 1 must survive as separate results"
        );
        let line_one = |file: &str| helios_persistence::core::EntryResultCursor {
            file_url: file.to_string(),
            line_number: 1,
        };
        let mut next = None;
        let mut ids = Vec::new();
        for expected_file in [Some("a.ndjson"), Some("b.ndjson"), None] {
            let page = backend
                .get_entry_results_page(&tenant, &id, &manifest_id, None, 1, next.as_ref())
                .await
                .unwrap();
            assert_eq!(
                page.entries
                    .iter()
                    .map(|entry| entry.stored_identity.clone())
                    .collect::<Vec<_>>(),
                expected_file
                    .map(|file| Some(line_one(file)))
                    .into_iter()
                    .collect::<Vec<_>>(),
                "each receipt carries its stored identity"
            );
            ids.extend(
                page.entries
                    .into_iter()
                    .map(|entry| entry.result.resource_id.unwrap()),
            );
            next = page.next;
            match expected_file {
                Some(file) => assert_eq!(
                    next,
                    Some(helios_persistence::core::EntryResultContinuation::Keyset(
                        line_one(file)
                    ))
                ),
                None => assert!(next.is_none(), "exact multiple must terminate"),
            }
        }
        assert_eq!(ids, ["pa", "pb"]);
        assert!(
            backend
                .get_entry_results_page(&tenant, &id, &manifest_id, None, 0, None)
                .await
                .is_err()
        );
        assert!(
            backend
                .get_entry_results_page(
                    &tenant,
                    &id,
                    &manifest_id,
                    None,
                    1,
                    Some(&helios_persistence::core::EntryResultContinuation::Offset(
                        0
                    ))
                )
                .await
                .is_err()
        );
        let primary = Arc::new(backend);
        let config = helios_persistence::composite::config::CompositeConfig::builder()
            .primary("mongo", BackendKind::MongoDB)
            .build()
            .unwrap();
        let storage = Arc::new(
            helios_persistence::composite::storage::CompositeStorage::new(
                config,
                std::collections::HashMap::from([(
                    "mongo".to_string(),
                    primary.clone() as helios_persistence::composite::storage::DynStorage,
                )]),
            )
            .unwrap(),
        );
        let jobs =
            helios_persistence::composite::bulk_submit::CompositeSubmitJobs::new(primary, storage);
        let delegated = jobs
            .get_entry_results_page(&tenant, &id, &manifest_id, None, 1, None)
            .await
            .unwrap();
        assert_eq!(
            delegated.entries[0].stored_identity,
            Some(line_one("a.ndjson"))
        );
        assert_eq!(
            delegated.next,
            Some(helios_persistence::core::EntryResultContinuation::Keyset(
                line_one("a.ndjson")
            ))
        );
        eprintln!("Verified MongoDB bulk-submit receipt pagination and Composite delegation");
    }

    mod receipt_paging_contract {
        use helios_persistence as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/paging_contract.rs"
        ));
    }

    mod release_contract {
        use helios_persistence as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/release_contract.rs"
        ));
    }

    /// See `release_contract::release_requeues_and_fences_out_a_zombie` (#1531).
    #[tokio::test]
    async fn test_submit_release_requeues_and_fences_out_a_zombie() {
        let Some(backend) = create_backend("submit_release").await else {
            return;
        };
        release_contract::release_requeues_and_fences_out_a_zombie(
            &backend,
            &create_tenant("submit-release"),
        )
        .await;
    }

    /// See `release_contract::release_after_abort_is_a_no_op` (#1531).
    #[tokio::test]
    async fn test_submit_release_after_abort_is_a_no_op() {
        let Some(backend) = create_backend("submit_release_abort").await else {
            return;
        };
        release_contract::release_after_abort_is_a_no_op(
            &backend,
            &create_tenant("submit-release-abort"),
        )
        .await;
    }

    mod empty_elements_contract {
        use helios_persistence as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/empty_elements_contract.rs"
        ));
    }

    /// See `empty_elements_contract` (#2554).
    #[tokio::test]
    async fn test_submit_merge_applies_the_mode_before_dropping_empty_elements() {
        let Some(backend) = create_backend("submit_empty_merge").await else {
            return;
        };
        empty_elements_contract::merge_import_applies_the_mode_before_dropping_empty_elements(
            &backend,
            &create_tenant("submit-empty-merge"),
        )
        .await;
    }

    /// See `empty_elements_contract` (#2554).
    #[tokio::test]
    async fn test_submit_replace_drops_empty_elements() {
        let Some(backend) = create_backend("submit_empty_replace").await else {
            return;
        };
        empty_elements_contract::replace_import_drops_empty_elements(
            &backend,
            &create_tenant("submit-empty-replace"),
        )
        .await;
    }

    /// #2554: a second line for a resource staged earlier in the same batch
    /// merges onto the staged, already clean content (the `Seen::Staged`
    /// branch of the MongoDB bulk writer).
    #[tokio::test]
    async fn test_submit_merge_onto_a_staged_resource_drops_empty_elements() {
        let Some(backend) = create_backend("submit_empty_staged").await else {
            return;
        };
        let tenant = create_tenant("submit-empty-staged");
        let (submission, manifest) = seed(&backend, &tenant).await;
        let results = backend
            .process_entries(
                &tenant,
                &submission,
                &manifest,
                vec![
                    NdjsonEntry::new(
                        1,
                        "Patient",
                        json!({
                            "resourceType": "Patient", "id": "ee-staged",
                            "gender": "male", "name": [{"family": "Doe"}], "telecom": []
                        }),
                    ),
                    NdjsonEntry::new(
                        2,
                        "Patient",
                        json!({
                            "resourceType": "Patient", "id": "ee-staged",
                            "gender": null, "name": [], "photo": [{}], "active": true
                        }),
                    ),
                ],
                &BulkProcessingOptions::new()
                    .with_import_mode(helios_persistence::core::ImportMode::Merge),
            )
            .await
            .unwrap();
        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        let mut content = backend
            .read(&tenant, "Patient", "ee-staged")
            .await
            .unwrap()
            .expect("Patient/ee-staged is stored")
            .content()
            .clone();
        content.as_object_mut().unwrap().remove("meta");
        assert_eq!(
            content,
            json!({"resourceType": "Patient", "id": "ee-staged", "active": true})
        );
    }

    mod index_pending_contract {
        use helios_persistence as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/index_pending_contract.rs"
        ));
    }

    /// See `index_pending_contract::marked_manifest_is_listed_until_cleared` (#1283).
    #[tokio::test]
    async fn test_submit_marked_manifest_is_listed_until_cleared() {
        let Some(backend) = create_backend("submit_index_pending").await else {
            return;
        };
        index_pending_contract::marked_manifest_is_listed_until_cleared(
            &backend,
            &create_tenant("submit-index-pending"),
            true,
        )
        .await;
    }

    /// See `index_pending_contract::finished_rebuild_clears_the_marker` (#3271).
    #[tokio::test]
    async fn test_submit_finished_rebuild_clears_the_marker() {
        let Some(backend) = create_backend("submit_index_pending_ledger").await else {
            return;
        };
        let backend = Arc::new(backend);
        let registries = backend.tenant_registries().clone();
        index_pending_contract::finished_rebuild_clears_the_marker(
            backend,
            registries,
            &create_tenant("submit-index-pending-ledger"),
        )
        .await;
    }

    mod claim_contract {
        use helios_persistence as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/claim_contract.rs"
        ));
    }

    /// See `claim_contract::unleased_processing_is_not_claimable` (#1530).
    #[tokio::test]
    async fn test_unleased_processing_manifest_is_not_claimable() {
        let Some(backend) = create_backend("submit_unleased_processing").await else {
            return;
        };
        claim_contract::unleased_processing_is_not_claimable(
            &backend,
            &create_tenant("submit-tenant"),
        )
        .await;
    }

    /// See `claim_contract::a_tenant_with_work_in_flight_waits_behind_the_others`
    /// (#2760). The database is this test's own, so its claim queue is empty.
    #[tokio::test]
    async fn test_a_tenant_with_work_in_flight_waits_behind_the_others() {
        let Some(backend) = create_backend("submit_claim_fairness").await else {
            return;
        };
        claim_contract::a_tenant_with_work_in_flight_waits_behind_the_others(
            &backend,
            &create_tenant("claim-fairness-busy"),
            &create_tenant("claim-fairness-other"),
        )
        .await;
    }

    /// Simultaneous claims from two separate `MongoBackend` instances sharing a
    /// database (modeling two server pods) must still land on different tenants
    /// rather than letting a second worker's stale `distinct` scan past the
    /// first worker's claimed manifest.
    #[tokio::test]
    async fn test_simultaneous_claims_across_separate_backends_land_on_different_tenants() {
        use helios_persistence::core::bulk_submit_worker::SubmitClaimStrategy;

        let Some(uri) = shared_mongo::connection_string().await else {
            return;
        };
        let db_name = build_test_database_name("submit_claim_cross_instance");
        let make = || MongoBackendConfig {
            connection_string: uri.clone(),
            database_name: db_name.clone(),
            data_dir: Some(repo_data_dir()),
            ..Default::default()
        };
        let Some(backend_a) = build_backend(make()).await else {
            return;
        };
        let Some(backend_b) = build_backend(make()).await else {
            return;
        };
        let busy = create_tenant("claim-cross-busy");
        let other = create_tenant("claim-cross-other");
        let backlog = SubmissionId::generate("claim-cross-backlog");
        backend_a
            .create_submission(&busy, &backlog, None)
            .await
            .unwrap();
        for i in 0..20 {
            backend_a
                .add_manifest(
                    &busy,
                    &backlog,
                    Some(&format!("http://provider/{i}.json")),
                    None,
                )
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let single = SubmissionId::generate("claim-cross-single");
        backend_a
            .create_submission(&other, &single, None)
            .await
            .unwrap();
        backend_a
            .add_manifest(&other, &single, Some("http://provider/other.json"), None)
            .await
            .unwrap();

        let lease = std::time::Duration::from_secs(300);
        let w1 = WorkerId::new("cross-worker-1");
        let w2 = WorkerId::new("cross-worker-2");
        for round in 0..20 {
            let (a, b) = tokio::join!(
                backend_a.claim_next_manifest(&w1, lease),
                backend_b.claim_next_manifest(&w2, lease),
            );
            let a = a.unwrap().expect("two manifests are claimable");
            let b = b.unwrap().expect("two manifests are claimable");
            let mut claimed = [a.submission_id.clone(), b.submission_id.clone()];
            claimed.sort_by_key(|id| *id != backlog);
            assert_eq!(
                claimed,
                [backlog.clone(), single.clone()],
                "round {round}: cross-instance simultaneous claims land on different tenants"
            );
            assert!(SubmitClaimStrategy::release(&backend_a, a).await.unwrap());
            assert!(SubmitClaimStrategy::release(&backend_b, b).await.unwrap());
        }
    }

    /// Two tenants each carrying a multi-manifest backlog must still split
    /// across separate backend instances on simultaneous claims (a case where
    /// symmetric optimistic claim-and-revert can drop both into arrival-order
    /// fallback and double-assign one tenant).
    #[tokio::test]
    async fn test_simultaneous_claims_across_two_multi_manifest_tenants() {
        use helios_persistence::core::bulk_submit_worker::SubmitClaimStrategy;

        let Some(uri) = shared_mongo::connection_string().await else {
            return;
        };
        let db_name = build_test_database_name("submit_claim_two_backlogs");
        let make = || MongoBackendConfig {
            connection_string: uri.clone(),
            database_name: db_name.clone(),
            data_dir: Some(repo_data_dir()),
            ..Default::default()
        };
        let Some(backend_a) = build_backend(make()).await else {
            return;
        };
        let Some(backend_b) = build_backend(make()).await else {
            return;
        };
        let tenant_a = create_tenant("claim-backlog-a");
        let tenant_b = create_tenant("claim-backlog-b");
        let sub_a = SubmissionId::generate("claim-sub-a");
        let sub_b = SubmissionId::generate("claim-sub-b");
        backend_a
            .create_submission(&tenant_a, &sub_a, None)
            .await
            .unwrap();
        for i in 0..20 {
            backend_a
                .add_manifest(
                    &tenant_a,
                    &sub_a,
                    Some(&format!("http://provider/a-{i}.json")),
                    None,
                )
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        backend_a
            .create_submission(&tenant_b, &sub_b, None)
            .await
            .unwrap();
        for i in 0..20 {
            backend_a
                .add_manifest(
                    &tenant_b,
                    &sub_b,
                    Some(&format!("http://provider/b-{i}.json")),
                    None,
                )
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }

        let lease = std::time::Duration::from_secs(300);
        let w1 = WorkerId::new("multi-worker-1");
        let w2 = WorkerId::new("multi-worker-2");
        for round in 0..20 {
            let (a, b) = tokio::join!(
                backend_a.claim_next_manifest(&w1, lease),
                backend_b.claim_next_manifest(&w2, lease),
            );
            let a = a.unwrap().expect("two tenants have claimable manifests");
            let b = b.unwrap().expect("two tenants have claimable manifests");
            assert_ne!(
                a.tenant.tenant_id(),
                b.tenant.tenant_id(),
                "round {round}: two multi-manifest tenants must not double-assign one tenant"
            );
            assert!(SubmitClaimStrategy::release(&backend_a, a).await.unwrap());
            assert!(SubmitClaimStrategy::release(&backend_b, b).await.unwrap());
        }
    }

    /// Covers the distributed claim lock's lifecycle invariants:
    /// 1. A live lock held beyond the wait budget causes `claim_next_manifest`
    ///    to return `Ok(None)` rather than claiming unlocked.
    /// 2. A stale owner token cannot release a lock owned by another holder.
    /// 3. An expired lock (simulating a crashed holder) is stolen cleanly.
    #[tokio::test]
    async fn test_claim_lock_takeover_fencing_and_timeout() {
        use helios_persistence::core::bulk_submit_worker::SubmitClaimStrategy;
        use mongodb::bson::{DateTime as BsonDateTime, doc};

        let Some(backend) = create_backend("submit_claim_lock_lifecycle").await else {
            return;
        };
        let tenant = create_tenant("claim-lock-tenant");
        let sub = SubmissionId::generate("claim-lock-sub");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/0.json"), None)
            .await
            .unwrap();

        let db = purge_raw_db(&backend).await;
        let locks = db.collection::<mongodb::bson::Document>("bulk_submit_locks");
        let future_ms = (chrono::Utc::now() + chrono::Duration::seconds(60)).timestamp_millis();
        locks
            .insert_one(doc! {
                "_id": "claim_queue",
                "owner": "live-holder",
                "lease_expiry": BsonDateTime::from_millis(future_ms),
            })
            .await
            .unwrap();

        let lease = std::time::Duration::from_secs(300);
        let worker = WorkerId::new("lock-test-worker");

        // 1. Wait-budget expiry defers to the next poll instead of claiming unlocked.
        let deferred = backend.claim_next_manifest(&worker, lease).await.unwrap();
        assert!(
            deferred.is_none(),
            "live claim lock must not be bypassed after wait budget expires"
        );

        // 2. A stale owner token cannot clear the live holder's lock.
        locks
            .update_one(
                doc! { "_id": "claim_queue", "owner": "stale-holder" },
                doc! { "$set": { "lease_expiry": BsonDateTime::from_millis(0) } },
            )
            .await
            .unwrap();
        let still_held = locks
            .find_one(doc! { "_id": "claim_queue" })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still_held.get_str("owner").unwrap(), "live-holder");
        assert_eq!(
            still_held
                .get_datetime("lease_expiry")
                .unwrap()
                .timestamp_millis(),
            future_ms
        );

        // 3. Once the crashed holder's lease expires, the worker steals the lock and claims.
        let expired_ms = (chrono::Utc::now() - chrono::Duration::seconds(10)).timestamp_millis();
        locks
            .update_one(
                doc! { "_id": "claim_queue", "owner": "live-holder" },
                doc! { "$set": { "lease_expiry": BsonDateTime::from_millis(expired_ms) } },
            )
            .await
            .unwrap();
        let claimed = backend
            .claim_next_manifest(&worker, lease)
            .await
            .unwrap()
            .expect("expired claim lock should be stolen and manifest claimed");
        assert_eq!(claimed.submission_id, sub);
        assert!(
            SubmitClaimStrategy::release(&backend, claimed)
                .await
                .unwrap()
        );
    }

    #[async_trait::async_trait]
    impl receipt_paging_contract::ReceiptFixture for MongoBackend {
        async fn seed_receipts(
            &self,
            tenant: &TenantContext,
            submission: &SubmissionId,
            manifest: &str,
            rows: &[receipt_paging_contract::ReceiptRow],
        ) {
            // The fields `entry_result_statement` writes, minus `created`: an
            // absent flag must keep meaning "not created".
            let documents: Vec<Document> = rows
                .iter()
                .map(|row| {
                    doc! {
                        "tenant_id": tenant.tenant_id().as_str(),
                        "submitter": &submission.submitter,
                        "submission_id": &submission.submission_id,
                        "manifest_id": manifest,
                        "file_url": &row.file,
                        "line_number": row.line,
                        "resource_type": "Patient",
                        "resource_id": &row.id,
                        "outcome": row.outcome,
                    }
                })
                .collect();
            self.get_database()
                .await
                .unwrap()
                .collection::<Document>("bulk_entry_results")
                .insert_many(documents)
                .await
                .unwrap();
        }
    }

    /// The receipt paging contract SQLite and PostgreSQL already run: exact
    /// keyset traversal in `(file_url, line_number)` order under every outcome
    /// filter and page size, scope isolation, and range errors. Before #1046
    /// MongoDB paged with `skip` in `{line_number, file_url}` order, which no
    /// index could serve.
    #[tokio::test]
    async fn test_receipt_paging_contract() {
        let Some(backend) = create_backend("submit_receipt_paging").await else {
            return;
        };
        receipt_paging_contract::exact_keyset_pages(
            &backend,
            &create_tenant("receipt-paging"),
            i64::MAX,
        )
        .await;
        eprintln!("Verified MongoDB receipt keyset paging contract");
    }

    /// #1046's acceptance criterion as a plan guard: the composite sync's
    /// outcome-filtered receipt pages — the first, and one past a keyset
    /// cursor — are index walks with no blocking in-memory sort and no `skip`.
    /// The old `{line_number, file_url}` order could not use any index, so
    /// every page sorted the whole manifest in memory.
    #[tokio::test]
    async fn test_receipt_pages_are_index_walks_without_a_blocking_sort() {
        use receipt_paging_contract::{ReceiptFixture, ReceiptRow};

        let Some(backend) = create_backend("submit_receipt_plan").await else {
            eprintln!(
                "Skipping test_receipt_pages_are_index_walks_without_a_blocking_sort (requires Docker or HFS_TEST_MONGODB_URL)"
            );
            return;
        };
        let tenant = create_tenant("receipt-plan");
        let submission = SubmissionId::generate("receipt-plan");
        let rows: Vec<_> = ["a.ndjson", "b.ndjson"]
            .into_iter()
            .flat_map(|file| {
                (0..50).map(move |line| ReceiptRow {
                    file: file.to_string(),
                    line,
                    id: format!("{file}-{line}"),
                    outcome: if line % 10 == 0 {
                        "validation-error"
                    } else {
                        "success"
                    },
                })
            })
            .collect();
        backend
            .seed_receipts(&tenant, &submission, "manifest", &rows)
            .await;

        let database = backend.get_database().await.unwrap();
        if let Err(e) = database.run_command(doc! { "profile": 2_i32 }).await {
            eprintln!(
                "Skipping test_receipt_pages_are_index_walks_without_a_blocking_sort plan assertions: \
                 {{profile: 2}} was refused ({e})"
            );
            return;
        }
        let first = backend
            .get_entry_results_page(
                &tenant,
                &submission,
                "manifest",
                Some(BulkEntryOutcome::Success),
                10,
                None,
            )
            .await
            .unwrap();
        assert!(first.next.is_some(), "the first page must continue");
        backend
            .get_entry_results_page(
                &tenant,
                &submission,
                "manifest",
                Some(BulkEntryOutcome::Success),
                10,
                first.next.as_ref(),
            )
            .await
            .unwrap();
        let _ = database.run_command(doc! { "profile": 0_i32 }).await;

        let options = mongodb::options::FindOptions::builder()
            .sort(doc! { "ts": 1_i32 })
            .build();
        let mut cursor = database
            .collection::<Document>("system.profile")
            .find(doc! {
                "ns": format!("{}.bulk_entry_results", backend.config().database_name),
                "op": "query",
                "command.find": "bulk_entry_results",
            })
            .with_options(options)
            .await
            .expect("failed to query system.profile");
        let mut entries = Vec::new();
        while cursor
            .advance()
            .await
            .expect("failed to advance profile cursor")
        {
            entries.push(
                cursor
                    .deserialize_current()
                    .expect("failed to deserialize profile entry"),
            );
        }
        assert_eq!(
            entries.len(),
            2,
            "expected both receipt pages to be profiled"
        );
        for entry in &entries {
            // Absent, not false, when there is no sort stage.
            assert!(
                !entry.get_bool("hasSortStage").unwrap_or(false),
                "receipt page must not sort in memory: {entry}"
            );
            let plan = entry.get_str("planSummary").unwrap_or_default();
            assert!(
                plan.contains("IXSCAN"),
                "expected an index walk, got {plan}"
            );
            let command = entry
                .get_document("command")
                .expect("profile entry missing command");
            assert!(
                command.get("skip").is_none(),
                "receipt pages must not skip: {command}"
            );
            assert_eq!(
                command.get_document("sort").ok(),
                Some(&doc! { "file_url": 1_i32, "line_number": 1_i32 })
            );
        }
        eprintln!("Verified MongoDB receipt pages walk an index without a blocking sort");
    }

    /// The manifest counters are cumulative across every run of a manifest, so
    /// both writers into them — the worker's `add_manifest_progress` and the
    /// ingestion engine's per-batch bookkeeping — must add rather than assign.
    /// Assigning would stomp the other writer and walk the status endpoint's
    /// numbers backwards on resume (#969). The SQLite backend pins the same
    /// invariant in `test_progress_counters_only_move_forward`; this is its
    /// MongoDB twin, guarding the `$inc` documents.
    #[tokio::test]
    async fn test_progress_counters_only_move_forward() {
        let Some(backend) = create_backend("submit_progress_accumulates").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .unwrap()
            .expect("the seeded manifest is claimable");

        // The worker's own contributions accumulate across calls...
        backend
            .add_manifest_progress(&lease, 5, 1, 6)
            .await
            .unwrap();
        backend
            .add_manifest_progress(&lease, 2, 0, 2)
            .await
            .unwrap();
        assert_eq!(
            backend
                .get_manifest_for_worker(&lease)
                .await
                .unwrap()
                .last_processed_line,
            8
        );

        // ...and the ingestion engine's per-batch bookkeeping adds on top of
        // them instead of replacing them.
        backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![
                    NdjsonEntry::new(1, "Patient", json!({"resourceType": "Patient"})),
                    NdjsonEntry::new(2, "Patient", json!({"resourceType": "Patient"})),
                ],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        let manifests = backend.list_manifests(&tenant, &id).await.unwrap();
        assert_eq!(manifests[0].processed_entries, 9);
        assert_eq!(manifests[0].failed_entries, 1);
        // `add_manifest_progress` never touches `total_entries`, so only the two
        // batched entries are counted here.
        assert_eq!(manifests[0].total_entries, 2);
        assert_eq!(
            backend
                .get_manifest_for_worker(&lease)
                .await
                .unwrap()
                .last_processed_line,
            10
        );
    }

    /// Batches of one file written concurrently by the stream driver charge
    /// the file watermark in file order: a later batch whose writes finished
    /// first waits for the earlier batch's charge; and when the earlier batch
    /// fails before charging, the later one is refused its charge — written
    /// but uncharged, as a crash between its writes and `charge_batch` leaves
    /// it — so the watermark never moves past lines that were not ingested
    /// and a reclaimed manifest re-walks them.
    #[tokio::test]
    async fn test_sequenced_batches_charge_the_file_watermark_in_order() {
        use helios_persistence::core::{BatchSequencer, BatchTicket};

        let Some(backend) = create_backend("submit_sequenced_charge").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .unwrap()
            .expect("the seeded manifest is claimable");
        let patient = |line: u64, rid: &str| {
            NdjsonEntry::new(
                line,
                "Patient",
                json!({"resourceType": "Patient", "id": rid}),
            )
        };
        let resume_line = |lines: &[(String, u64)], url: &str| {
            lines.iter().find(|(u, _)| u == url).map(|(_, line)| *line)
        };
        let spawn_batch = |entries: Vec<NdjsonEntry>,
                           options: BulkProcessingOptions,
                           ticket: BatchTicket| {
            let (backend, tenant, id, manifest_id) = (
                backend.clone(),
                tenant.clone(),
                id.clone(),
                manifest_id.clone(),
            );
            tokio::spawn(async move {
                backend
                    .process_entries_ticketed(&tenant, &id, &manifest_id, entries, &options, ticket)
                    .await
            })
        };
        let wait_written = |rid: &'static str| {
            let (backend, tenant) = (backend.clone(), tenant.clone());
            async move {
                for _ in 0..100 {
                    if backend
                        .read(&tenant, "Patient", rid)
                        .await
                        .unwrap()
                        .is_some()
                    {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                panic!("{rid} was never written");
            }
        };

        // Batch 1 finishes its writes first and waits for batch 0's charge.
        let url = "https://provider.example/ordered.ndjson";
        let options = BulkProcessingOptions::new().with_file_url(url);
        let sequencer = BatchSequencer::new();
        let (t0, t1) = (sequencer.ticket(0), sequencer.ticket(1));
        let later = spawn_batch(
            vec![patient(3, "seq-c"), patient(4, "seq-d")],
            options.clone(),
            t1,
        );
        wait_written("seq-d").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!later.is_finished(), "batch 1 waits for batch 0's charge");
        let view = backend.get_manifest_for_worker(&lease).await.unwrap();
        assert_eq!(resume_line(&view.file_resume_lines, url), None);
        backend
            .process_entries_ticketed(
                &tenant,
                &id,
                &manifest_id,
                vec![patient(1, "seq-a"), patient(2, "seq-b")],
                &options,
                t0,
            )
            .await
            .unwrap();
        later.await.unwrap().unwrap();
        let view = backend.get_manifest_for_worker(&lease).await.unwrap();
        assert_eq!(resume_line(&view.file_resume_lines, url), Some(4));

        // Batch 0 fails before charging: batch 1 is written but refused.
        let url = "https://provider.example/poisoned.ndjson";
        let options = BulkProcessingOptions::new().with_file_url(url);
        let sequencer = BatchSequencer::new();
        let (t0, t1) = (sequencer.ticket(0), sequencer.ticket(1));
        let later = spawn_batch(
            vec![patient(3, "seq-g"), patient(4, "seq-h")],
            options.clone(),
            t1,
        );
        wait_written("seq-h").await;
        drop(t0);
        assert!(
            later.await.unwrap().is_err(),
            "a batch after a failed one must not charge"
        );
        let view = backend.get_manifest_for_worker(&lease).await.unwrap();
        assert_eq!(
            resume_line(&view.file_resume_lines, url),
            None,
            "the watermark stays below the uncharged batch, so a resume re-walks it"
        );
        let manifests = backend.list_manifests(&tenant, &id).await.unwrap();
        assert_eq!(
            manifests[0].processed_entries, 4,
            "only the charged batches are counted"
        );
    }

    /// A file the worker walked to its end is recorded on the manifest
    /// document and read back by the run that reclaims it, which skips it
    /// (#1610). Recording is fenced and idempotent, and works both for a file
    /// that already has a progress entry and for one that has none. The
    /// MongoDB half of `test_worker_skips_output_files_an_earlier_run_completed`.
    #[tokio::test]
    async fn test_completed_output_files_survive_a_reclaim() {
        let Some(backend) = create_backend("submit_completed_files").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .unwrap()
            .expect("the seeded manifest is claimable");

        // File b already has a progress entry from a charged batch; file a
        // has none.
        backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType": "Patient"}),
                )],
                &BulkProcessingOptions::new().with_file_url("https://provider.example/b.ndjson"),
            )
            .await
            .unwrap();
        assert_eq!(
            backend
                .get_manifest_for_worker(&lease)
                .await
                .unwrap()
                .file_resume_lines,
            vec![("https://provider.example/b.ndjson".to_string(), 1)],
            "an unfinished file resumes after its last charged line"
        );
        for url in [
            "https://provider.example/b.ndjson",
            "https://provider.example/a.ndjson",
            "https://provider.example/a.ndjson",
        ] {
            backend.record_output_file_done(&lease, url).await.unwrap();
        }
        let mut stale = lease.clone();
        stale.fencing_token += 1;
        assert!(matches!(
            backend
                .record_output_file_done(&stale, "https://provider.example/c.ndjson")
                .await,
            Err(LeaseError::LeaseLost { .. })
        ));

        let expected = vec![
            "https://provider.example/a.ndjson".to_string(),
            "https://provider.example/b.ndjson".to_string(),
        ];
        let view = backend.get_manifest_for_worker(&lease).await.unwrap();
        assert_eq!(view.completed_output_files, expected);
        assert!(
            view.file_resume_lines.is_empty(),
            "a completed file is skipped whole, not resumed"
        );

        assert!(SubmitClaimStrategy::release(&backend, lease).await.unwrap());
        let reclaimed = backend
            .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
            .await
            .unwrap()
            .expect("a released manifest is claimable at once");
        assert_eq!(
            backend
                .get_manifest_for_worker(&reclaimed)
                .await
                .unwrap()
                .completed_output_files,
            expected
        );
    }

    #[tokio::test]
    async fn test_claim_heartbeat_and_finish() {
        let Some(backend) = create_backend("submit_claim_lifecycle").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let worker = WorkerId::new("worker-1");
        let lease = backend
            .claim_next_manifest(&worker, lease_duration())
            .await
            .unwrap()
            .expect("the seeded manifest is claimable");
        assert_eq!(lease.manifest_id, manifest_id);
        assert_eq!(lease.fencing_token, 1, "the first claim bumps 0 -> 1");

        // A second worker cannot take a manifest that is still leased.
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
                .await
                .unwrap()
                .is_none(),
            "a live lease must not be claimable by another worker"
        );

        backend.heartbeat(&lease).await.unwrap();
        backend.finish_manifest(&lease).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        assert!(
            backend
                .claim_next_manifest(&worker, lease_duration())
                .await
                .unwrap()
                .is_none(),
            "a completed manifest must leave the queue"
        );
    }

    #[tokio::test]
    async fn test_fencing_blocks_a_zombie_worker() {
        let Some(backend) = create_backend("submit_fencing").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let _ = seed(&backend, &tenant).await;

        let stale = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .unwrap()
            .unwrap();
        // Release puts it back; the next claim bumps the token past the stale one.
        // Disambiguated because `Backend::release` (connection pooling) shares
        // the name with the lease release.
        SubmitClaimStrategy::release(&backend, stale.clone())
            .await
            .unwrap();
        let fresh = backend
            .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
            .await
            .unwrap()
            .unwrap();
        assert!(fresh.fencing_token > stale.fencing_token);

        for outcome in [
            backend
                .heartbeat(&stale)
                .await
                .err()
                .map(|e| format!("{e:?}")),
            backend
                .add_manifest_progress(&stale, 1, 0, 1)
                .await
                .err()
                .map(|e| format!("{e:?}")),
            backend
                .finish_manifest(&stale)
                .await
                .err()
                .map(|e| format!("{e:?}")),
        ] {
            let message = outcome.expect("a zombie worker's fenced write must fail");
            assert!(
                message.contains("LeaseLost"),
                "expected LeaseLost, got {message}"
            );
        }
    }

    #[tokio::test]
    async fn test_poll_token_and_kickoff_metadata() {
        let Some(backend) = create_backend("submit_poll_token").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, _manifest_id) = seed(&backend, &tenant).await;

        backend
            .set_submission_kickoff_meta(
                &tenant,
                &id,
                Some("client-subject"),
                "https://hfs.example/$bulk-submit",
                true,
            )
            .await
            .unwrap();

        let token = backend.ensure_poll_token(&tenant, &id).await.unwrap();
        assert_eq!(
            backend.ensure_poll_token(&tenant, &id).await.unwrap(),
            token,
            "ensure_poll_token must be idempotent"
        );

        let target = backend
            .resolve_poll_token(&token)
            .await
            .unwrap()
            .expect("the token resolves to its submission");
        assert_eq!(target.submission_id, id);
        assert_eq!(target.tenant.tenant_id().as_str(), "submit-tenant");
        assert_eq!(target.owner_subject.as_deref(), Some("client-subject"));

        // A transaction time is minted once and then stable.
        let first = backend.ensure_transaction_time(&tenant, &id).await.unwrap();
        assert_eq!(
            backend.ensure_transaction_time(&tenant, &id).await.unwrap(),
            first
        );

        backend.clear_poll_token(&tenant, &id).await.unwrap();
        assert!(
            backend.resolve_poll_token(&token).await.unwrap().is_none(),
            "a cleared token must stop resolving, so a deleted submission 404s"
        );
    }

    #[tokio::test]
    async fn test_submit_files_are_recorded_and_deletable() {
        let Some(backend) = create_backend("submit_files").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, _manifest_id) = seed(&backend, &tenant).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .unwrap()
            .unwrap();
        let record = SubmitFileRecord {
            manifest_url: Some("https://provider.example/manifest.json".to_string()),
            file_type: "output".to_string(),
            resource_type: Some("Patient".to_string()),
            part_index: 0,
            file_path: "tenant/job/output/Patient-0.ndjson".to_string(),
            line_count: 3,
            byte_count: 120,
            count_severity: None,
        };
        backend.record_submit_file(&lease, &record).await.unwrap();
        // Re-recording the same artifact must not double it in the manifest.
        backend.record_submit_file(&lease, &record).await.unwrap();

        let rows = backend.list_submit_files(&tenant, &id).await.unwrap();
        assert_eq!(rows.len(), 1, "record_submit_file must be idempotent");
        assert_eq!(rows[0].line_count, 3);
        assert_eq!(rows[0].fencing_token, lease.fencing_token);

        backend
            .delete_submission_artifacts(&tenant, &id)
            .await
            .unwrap();
        assert!(
            backend
                .list_submit_files(&tenant, &id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// #998: the status-only read is a point read of the submission document.
    /// The trait default routes through `get_submission`, whose summary counts
    /// every receipt of the submission four times over (`count_outcomes`) —
    /// measured at ~26s against 11M receipts — and that default was behind the
    /// `$bulk-submit-status` poll, the status-only kick-off *Mark completed*
    /// sends, and the lease keeper's 3s abort watch. The profiler pins that
    /// neither the receipt nor the manifest collection is touched.
    #[tokio::test]
    async fn test_get_submission_status_is_a_point_read() {
        let Some(backend) = create_backend("submit_status_point_read").await else {
            return;
        };
        let tenant = create_tenant("submit-status");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        // A receipt, so that a count would have something to find.
        backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType": "Patient"}),
                )],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        let db = raw_test_client(&backend.config().connection_string)
            .await
            .unwrap()
            .database(&backend.config().database_name);
        if db.run_command(doc! { "profile": 2_i32 }).await.is_err() {
            eprintln!("Skipping (the profiler is unavailable on this server)");
            return;
        }
        let present = backend.get_submission_status(&tenant, &id).await.unwrap();
        let missing = backend
            .get_submission_status(&tenant, &SubmissionId::new("data-provider", "missing"))
            .await
            .unwrap();
        let _ = db.run_command(doc! { "profile": 0_i32 }).await;
        assert_eq!(present, Some(SubmissionStatus::InProgress));
        assert_eq!(missing, None);

        let profile = db.collection::<Document>("system.profile");
        for untouched in ["bulk_entry_results", "bulk_manifests"] {
            let reads = profile
                .count_documents(doc! { "ns": format!("{}.{untouched}", db.name()) })
                .await
                .unwrap();
            assert_eq!(
                reads, 0,
                "a status read must never touch {untouched}: that is the receipt \
                 aggregation the trait default pays for"
            );
        }
        let submission_reads = profile
            .count_documents(doc! {
                "ns": format!("{}.bulk_submissions", db.name()),
                "op": "query",
            })
            .await
            .unwrap();
        assert_eq!(submission_reads, 2, "one point read per call");

        // The terminal statuses and a corrupt row read back the way the full
        // getter reports them.
        let submissions = db.collection::<Document>("bulk_submissions");
        let selector = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "submitter": &id.submitter,
            "submission_id": &id.submission_id,
        };
        for (raw, expected) in [
            ("aborted", SubmissionStatus::Aborted),
            ("complete", SubmissionStatus::Complete),
        ] {
            submissions
                .update_one(selector.clone(), doc! { "$set": { "status": raw } })
                .await
                .unwrap();
            assert_eq!(
                backend.get_submission_status(&tenant, &id).await.unwrap(),
                Some(expected)
            );
        }
        submissions
            .update_one(
                selector.clone(),
                doc! { "$set": { "status": "invalid-status" } },
            )
            .await
            .unwrap();
        let error = backend
            .get_submission_status(&tenant, &id)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("unknown submission status"),
            "a corrupt status is an error, not a default: {error}"
        );

        // The full getter is untouched: it still aggregates the receipt.
        submissions
            .update_one(selector, doc! { "$set": { "status": "in-progress" } })
            .await
            .unwrap();
        let summary = backend.get_submission(&tenant, &id).await.unwrap().unwrap();
        assert_eq!(summary.total_entries, 1);
        assert_eq!(summary.manifest_count, 1);
    }

    #[tokio::test]
    async fn test_active_submission_count_and_expiry_scan() {
        let Some(backend) = create_backend("submit_counts").await else {
            return;
        };
        let tenant = create_tenant("submit-counts");
        let (id, _manifest_id) = seed(&backend, &tenant).await;

        assert_eq!(
            backend.count_active_submissions(&tenant).await.unwrap(),
            1,
            "an in-progress submission counts toward the per-tenant cap"
        );
        backend.complete_submission(&tenant, &id).await.unwrap();
        assert_eq!(
            backend.count_active_submissions(&tenant).await.unwrap(),
            1,
            "a completed submission keeps its slot while its manifest is still queued"
        );
        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .unwrap()
            .expect("the seeded manifest is claimable");
        backend
            .fail_manifest(&lease, "worker gave up")
            .await
            .unwrap();
        assert_eq!(
            backend.count_active_submissions(&tenant).await.unwrap(),
            0,
            "a completed submission with no manifest left to run must free its slot"
        );

        // A zero TTL expires every submission older than the scan instant; a
        // long one, none. `updated_at` is stored at millisecond precision and
        // the scan selects strictly older rows, so scanning at `Utc::now()` in
        // the same millisecond as the completion write would (correctly) miss
        // it. That only stopped hiding once #1194 removed the summary re-read
        // from `complete_submission`; scan from a second later instead.
        let after_write = chrono::Utc::now() + chrono::Duration::seconds(1);
        let expired = backend
            .list_expired_submissions(after_write, Duration::from_secs(0), 10)
            .await
            .unwrap();
        assert!(expired.iter().any(|e| e.id == id));
        let fresh = backend
            .list_expired_submissions(chrono::Utc::now(), Duration::from_secs(86_400), 10)
            .await
            .unwrap();
        assert!(!fresh.iter().any(|e| e.id == id));
    }

    /// #2280: repeated list-then-purge passes (batch of 100) clean 250 expired
    /// submissions, and leave no child documents behind.
    #[tokio::test]
    async fn test_expired_sweep_purges_250_submissions() {
        let Some(backend) = create_backend("submit_purge_250").await else {
            return;
        };
        let tenant = create_tenant("submit-purge");
        let mut ids = Vec::new();
        for _ in 0..250 {
            let (id, _m) = seed(&backend, &tenant).await;
            backend.complete_submission(&tenant, &id).await.unwrap();
            ids.push(id);
        }
        let now = chrono::Utc::now() + chrono::Duration::seconds(1);
        let ttl = Duration::from_secs(0);
        let mut purged = 0;
        for _ in 0..5 {
            let batch = backend
                .list_expired_submissions(now, ttl, 100)
                .await
                .unwrap();
            if batch.is_empty() {
                break;
            }
            for e in batch {
                assert!(
                    backend
                        .purge_submission(&e.tenant, &e.id, now)
                        .await
                        .unwrap()
                );
                purged += 1;
            }
        }
        assert_eq!(purged, 250);
        assert!(
            backend
                .list_expired_submissions(now, ttl, 100)
                .await
                .unwrap()
                .is_empty()
        );
        for id in &ids {
            assert!(backend.get_submission(&tenant, id).await.unwrap().is_none());
            assert!(
                backend
                    .list_manifests(&tenant, id)
                    .await
                    .unwrap_or_default()
                    .is_empty()
            );
        }
        // Idempotent: purging a gone submission reports false.
        assert!(
            !backend
                .purge_submission(&tenant, &ids[0], now)
                .await
                .unwrap()
        );
    }

    /// #2280: live work is never listed; an abandoned submission is listed as
    /// in-progress (the sweep aborts it first); a recent one is untouched.
    #[tokio::test]
    async fn test_expired_listing_skips_active_and_recent() {
        let Some(backend) = create_backend("submit_purge_active").await else {
            return;
        };
        let tenant = create_tenant("submit-purge-active");
        // Pending manifest: live work.
        let (active, _m) = seed(&backend, &tenant).await;
        // No manifests: abandoned once old enough.
        let abandoned = SubmissionId::generate("data-provider");
        backend
            .create_submission(&tenant, &abandoned, None)
            .await
            .unwrap();
        let now = chrono::Utc::now() + chrono::Duration::seconds(1);

        let listed = backend
            .list_expired_submissions(now, Duration::from_secs(0), 100)
            .await
            .unwrap();
        assert!(!listed.iter().any(|e| e.id == active));
        let ab = listed
            .iter()
            .find(|e| e.id == abandoned)
            .expect("abandoned listed");
        assert_eq!(ab.status, SubmissionStatus::InProgress);

        // An in-progress submission is never purged directly.
        assert!(
            !backend
                .purge_submission(&tenant, &abandoned, now)
                .await
                .unwrap()
        );

        // Recent terminal submission: not listed, not purged.
        backend
            .abort_submission(&tenant, &abandoned, "expired")
            .await
            .unwrap();
        let fresh = backend
            .list_expired_submissions(chrono::Utc::now(), Duration::from_secs(86_400), 100)
            .await
            .unwrap();
        assert!(fresh.is_empty());
        assert!(
            !backend
                .purge_submission(
                    &tenant,
                    &abandoned,
                    chrono::Utc::now() - chrono::Duration::hours(24)
                )
                .await
                .unwrap()
        );
        // A TTL later it is purged. The cutoff is taken after the abort: `now`
        // was taken before the listing and the abort, and on a loaded host the
        // abort's `updated_at` can land more than a second past it.
        assert!(
            backend
                .purge_submission(
                    &tenant,
                    &abandoned,
                    chrono::Utc::now() + chrono::Duration::seconds(1)
                )
                .await
                .unwrap()
        );
    }

    /// #2280: a purge cut short after the children were deleted (submission
    /// document still present) is listed again and completes.
    #[tokio::test]
    async fn test_interrupted_purge_resumes() {
        let Some(backend) = create_backend("submit_purge_resume").await else {
            return;
        };
        let tenant = create_tenant("submit-purge-resume");
        let (id, _m) = seed(&backend, &tenant).await;
        backend.complete_submission(&tenant, &id).await.unwrap();
        let now = chrono::Utc::now() + chrono::Duration::seconds(1);
        // Simulate the interruption: only the artifacts are gone.
        backend
            .delete_submission_artifacts(&tenant, &id)
            .await
            .unwrap();
        let listed = backend
            .list_expired_submissions(now, Duration::from_secs(0), 100)
            .await
            .unwrap();
        assert!(listed.iter().any(|e| e.id == id));
        assert!(backend.purge_submission(&tenant, &id, now).await.unwrap());
        assert!(
            backend
                .get_submission(&tenant, &id)
                .await
                .unwrap()
                .is_none()
        );
        // Idempotent: a second purge of the gone submission is a clean `false`,
        // and the listing no longer returns it.
        assert!(!backend.purge_submission(&tenant, &id, now).await.unwrap());
        assert!(
            !backend
                .list_expired_submissions(now, Duration::from_secs(0), 100)
                .await
                .unwrap()
                .iter()
                .any(|e| e.id == id)
        );
    }

    #[tokio::test]
    async fn test_aborted_submission_is_not_claimable() {
        let Some(backend) = create_backend("submit_abort").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, _manifest_id) = seed(&backend, &tenant).await;

        backend
            .abort_submission(&tenant, &id, "provider cancelled")
            .await
            .unwrap();
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .unwrap()
                .is_none(),
            "an aborted submission's manifests must not be picked up"
        );

        let summary = backend.get_submission(&tenant, &id).await.unwrap().unwrap();
        assert_eq!(summary.status, SubmissionStatus::Aborted);
    }

    /// End-to-end through the shared worker: claim → fetch → ingest → artifacts.
    #[tokio::test]
    async fn test_worker_ingests_a_manifest_end_to_end() {
        let Some(backend) = create_backend("submit_worker_e2e").await else {
            return;
        };
        let backend = Arc::new(backend);
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        backend
            .set_manifest_fetch_params(
                &tenant,
                &id,
                &manifest_id,
                ManifestFetchParams {
                    import_directives: &[(
                        IMPORT_MODE_PARAMETER_URL.to_string(),
                        "replace".to_string(),
                    )],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let ndjson = concat!(
            "{\"resourceType\":\"Patient\",\"id\":\"w1\",\"gender\":\"female\"}\n",
            "not-json\n"
        );
        let mut files = HashMap::new();
        files.insert(
            "https://provider.example/patient.ndjson".to_string(),
            ndjson.as_bytes().to_vec(),
        );
        let fetcher = Arc::new(MockFetcher {
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![RemoteFile {
                    resource_type: Some("Patient".to_string()),
                    url: "https://provider.example/patient.ndjson".to_string(),
                    count: Some(2),
                }],
                deleted: vec![],
            },
            files,
        });

        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(
            helios_persistence::backends::local_fs::LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost:8080",
            ),
        );
        let worker_id = WorkerId::new("e2e-worker");
        let worker = DefaultSubmitWorker::new(backend.clone(), fetcher, output, worker_id.clone());

        let lease = backend
            .claim_next_manifest(&worker_id, lease_duration())
            .await
            .unwrap()
            .unwrap();
        worker.run_job(lease).await.unwrap();

        // Partial success: the good line ingested, the malformed one counted.
        let stored = backend.read(&tenant, "Patient", "w1").await.unwrap();
        assert!(stored.is_some(), "the valid NDJSON line must be ingested");
        let manifests = backend.list_manifests(&tenant, &id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        assert!(manifests[0].failed_entries >= 1);

        let files = backend.list_submit_files(&tenant, &id).await.unwrap();
        assert!(
            files
                .iter()
                .any(|f| f.file_type == "output" && f.resource_type.as_deref() == Some("Patient")),
            "an output receipt must be recorded, got {files:?}"
        );
        assert!(
            files.iter().any(|f| f.file_type == "error"),
            "the malformed line must surface in the error artifact, got {files:?}"
        );
    }

    /// A status-only kickoff registers no fetchable manifest, so the worker has
    /// nothing to claim — the same predicate the SQL job stores encode in their
    /// claim query's `WHERE manifest_url IS NOT NULL`.
    #[tokio::test]
    async fn test_manifest_without_url_is_never_claimed() {
        let Some(backend) = create_backend("submit_status_only").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let id = SubmissionId::generate("data-provider");
        backend.create_submission(&tenant, &id, None).await.unwrap();
        backend
            .add_manifest(&tenant, &id, None, None)
            .await
            .unwrap();

        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_replaces_manifest_url_supersedes_and_dequeues() {
        let Some(backend) = create_backend("submit_replaces").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let superseded = backend
            .replace_manifest_by_url(&tenant, &id, "https://provider.example/manifest.json")
            .await
            .unwrap();
        assert_eq!(superseded, vec![manifest_id]);

        let manifests = backend.list_manifests(&tenant, &id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Replaced);
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .unwrap()
                .is_none(),
            "a replaced manifest is no longer work"
        );
    }

    /// The streaming engine is what the worker actually drives, so cover it
    /// directly too: wrong-typed lines are counted, not ingested.
    #[tokio::test]
    async fn test_stream_rejects_lines_of_the_wrong_type() {
        let Some(backend) = create_backend("submit_stream_types").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;

        let ndjson = concat!(
            "{\"resourceType\":\"Patient\",\"id\":\"ok\"}\n",
            "{\"resourceType\":\"Observation\",\"id\":\"wrong\"}\n"
        );
        let reader = Box::new(tokio::io::BufReader::new(std::io::Cursor::new(
            ndjson.as_bytes().to_vec(),
        )));
        let result = backend
            .process_ndjson_stream(
                &tenant,
                &id,
                &manifest_id,
                "Patient",
                reader,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        assert_eq!(result.counts.success, 1);
        assert_eq!(result.counts.validation_error, 1);
        assert!(
            backend
                .read(&tenant, "Observation", "wrong")
                .await
                .unwrap()
                .is_none(),
            "a line of the wrong type must not be stored"
        );
    }

    /// Wraps a reader so that `token` is tripped the first time the ingest
    /// actually reads from the stream.
    struct CancelOnFirstRead<R> {
        inner: R,
        token: CancelToken,
        tripped: bool,
    }

    impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for CancelOnFirstRead<R> {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            if !this.tripped {
                this.tripped = true;
                this.token.cancel();
            }
            std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
        }
    }

    /// Six one-per-line Patients, enough for three batches of two.
    fn six_patient_lines() -> Vec<u8> {
        (1..=6)
            .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"cancel-{i}\"}}\n"))
            .collect::<String>()
            .into_bytes()
    }

    /// #968, MongoDB: cancelling mid-manifest stops at the next batch boundary,
    /// keeping the batches already committed and skipping the rest. Mongo has no
    /// enclosing transaction around the manifest, so "durable partial progress"
    /// is a property of the backend, not of a rollback that never happened.
    #[tokio::test]
    async fn cancelled_mid_stream_keeps_committed_batches_and_stops() {
        let Some(backend) = create_backend("submit_cancel_mid_stream").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (sub_id, manifest_id) = seed(&backend, &tenant).await;

        let cancel = CancelToken::new();
        let options = BulkProcessingOptions::new()
            .with_batch_size(2)
            .with_cancel(cancel.clone());

        let reader = Box::new(tokio::io::BufReader::new(CancelOnFirstRead {
            inner: std::io::Cursor::new(six_patient_lines()),
            token: cancel,
            tripped: false,
        }));
        let result = backend
            .process_ndjson_stream(&tenant, &sub_id, &manifest_id, "Patient", reader, &options)
            .await
            .unwrap();

        assert!(result.aborted);
        assert_eq!(result.abort_reason.as_deref(), Some(CANCELLED_ABORT_REASON));
        assert_eq!(
            result.counts.success, 2,
            "the batch already committed when the token tripped is kept"
        );
        assert_eq!(
            result.lines_processed, 2,
            "the remaining four lines were never read"
        );

        let counts = backend
            .get_entry_counts(&tenant, &sub_id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 2, "the partial counts are durable");
        assert!(
            backend
                .read(&tenant, "Patient", "cancel-2")
                .await
                .unwrap()
                .is_some(),
            "the first batch really landed"
        );
        assert!(
            backend
                .read(&tenant, "Patient", "cancel-3")
                .await
                .unwrap()
                .is_none(),
            "nothing after the cancellation point was ingested"
        );
    }

    /// #968, MongoDB: `abort_submission` fails in-flight manifests without
    /// clearing the lease, so the worker's late verdict must lose rather than
    /// resurrect the manifest as `completed`. Mongo enforces this with a
    /// `status: processing` clause added to the fenced-write filter, so this
    /// also pins that the status is spelled the way the filter expects.
    #[tokio::test]
    async fn abort_beats_a_late_finish_manifest() {
        let Some(backend) = create_backend("submit_abort_beats_finish").await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (sub_id, _manifest_id) = seed(&backend, &tenant).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), lease_duration())
            .await
            .unwrap()
            .expect("a manifest should be claimable");
        backend.mark_manifest_processing(&lease).await.unwrap();

        // The submitter aborts while the worker still holds a valid lease.
        backend
            .abort_submission(&tenant, &sub_id, "user cancelled")
            .await
            .unwrap();

        // The worker's verdicts arrive too late and change nothing.
        assert!(
            matches!(
                backend.finish_manifest(&lease).await,
                Err(LeaseError::LeaseLost { .. })
            ),
            "a finish after an abort must not win"
        );
        let stored = backend
            .get_manifest(&tenant, &sub_id, &lease.manifest_id)
            .await
            .unwrap()
            .expect("manifest");
        assert_eq!(
            stored.status,
            ManifestStatus::Failed,
            "the abort's verdict stands"
        );

        assert!(
            matches!(
                backend.fail_manifest(&lease, "worker gave up").await,
                Err(LeaseError::LeaseLost { .. })
            ),
            "a late failure verdict is equally a no-op"
        );
        let stored = backend
            .get_manifest(&tenant, &sub_id, &lease.manifest_id)
            .await
            .unwrap()
            .expect("manifest");
        assert_eq!(stored.status, ManifestStatus::Failed);
    }

    /// Reconstructs the pre-v8 Mongo artifact shape, migrates it through the
    /// public backend migration, and verifies manifest-aware v8 identity for
    /// two generations under one submission. The same migration also carries
    /// the v7 receipt outcome index to its v10 replacement (#1046).
    #[tokio::test]
    async fn test_v7_to_v8_manifest_aware_submit_file_identity() {
        use futures::TryStreamExt;

        let Some(backend) = create_backend("submit_v7_to_v8_manifest_identity").await else {
            eprintln!("skipping: no MongoDB container available");
            return;
        };
        let tenant = create_tenant("submit-v7");
        let submission_id = SubmissionId::new("v7-provider", "legacy-generation");
        let db = backend.get_database().await.unwrap();
        let files = db.collection::<Document>("bulk_submit_files");

        files
            .drop_index("idx_bulk_submit_files_manifest")
            .await
            .unwrap();
        files
            .create_index(
                mongodb::IndexModel::builder()
                    .keys(doc! {
                        "tenant_id": 1_i32,
                        "submitter": 1_i32,
                        "submission_id": 1_i32,
                        "file_type": 1_i32,
                        "resource_type": 1_i32,
                        "part_index": 1_i32,
                        "fencing_token": 1_i32,
                    })
                    .options(
                        mongodb::options::IndexOptions::builder()
                            .name(Some("idx_bulk_submit_files_part".to_string()))
                            .unique(Some(true))
                            .build(),
                    )
                    .build(),
            )
            .await
            .unwrap();
        // Before v10, outcome-filtered receipt pages had only this index, which
        // cannot serve their `(file_url, line_number)` order.
        let entry_results = db.collection::<Document>("bulk_entry_results");
        entry_results
            .drop_index("idx_bulk_entry_results_outcome_line")
            .await
            .unwrap();
        entry_results
            .create_index(
                mongodb::IndexModel::builder()
                    .keys(doc! {
                        "tenant_id": 1_i32,
                        "submitter": 1_i32,
                        "submission_id": 1_i32,
                        "manifest_id": 1_i32,
                        "outcome": 1_i32,
                    })
                    .options(
                        mongodb::options::IndexOptions::builder()
                            .name(Some("idx_bulk_entry_results_outcome".to_string()))
                            .build(),
                    )
                    .build(),
            )
            .await
            .unwrap();
        db.collection::<Document>("schema_version")
            .update_one(
                doc! { "_id": "schema_version" },
                doc! { "$set": { "version": 7_i32 } },
            )
            .await
            .unwrap();
        files
            .insert_one(doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "submitter": &submission_id.submitter,
                "submission_id": &submission_id.submission_id,
                "manifest_url": "https://provider.example/legacy.json",
                "file_type": "output",
                "resource_type": "Patient",
                "part_index": 0_i64,
                "fencing_token": 1_i64,
                "file_path": "legacy/output/Patient-0.ndjson",
                "line_count": 2_i64,
                "byte_count": 19_i64,
                "created_at": mongodb::bson::DateTime::from_millis(
                    chrono::Utc::now().timestamp_millis(),
                ),
            })
            .await
            .unwrap();

        backend.migrate().await.unwrap();
        let schema_version = db
            .collection::<Document>("schema_version")
            .find_one(doc! { "_id": "schema_version" })
            .await
            .unwrap()
            .expect("schema version document");
        assert_eq!(
            schema_version.get_i32("version").unwrap(),
            helios_persistence::backends::mongodb::SCHEMA_VERSION
        );

        let receipt_indexes: Vec<_> = entry_results
            .list_indexes()
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|index| Some((index.options?.name?, index.keys)))
            .collect();
        assert!(
            receipt_indexes
                .iter()
                .all(|(name, _)| name != "idx_bulk_entry_results_outcome"),
            "the v7 receipt outcome index must be dropped, got {receipt_indexes:?}"
        );
        assert!(
            receipt_indexes.contains(&(
                "idx_bulk_entry_results_outcome_line".to_string(),
                doc! {
                    "tenant_id": 1_i32,
                    "submitter": 1_i32,
                    "submission_id": 1_i32,
                    "manifest_id": 1_i32,
                    "outcome": 1_i32,
                    "file_url": 1_i32,
                    "line_number": 1_i32,
                }
            )),
            "v10 receipt outcome index must exist, got {receipt_indexes:?}"
        );

        let indexes = files
            .list_indexes()
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let manifest_index = indexes
            .iter()
            .find(|index| {
                index
                    .options
                    .as_ref()
                    .and_then(|options| options.name.as_deref())
                    == Some("idx_bulk_submit_files_manifest")
            })
            .expect("v8 submit-file identity index");
        assert_eq!(
            manifest_index.keys,
            doc! {
                "tenant_id": 1_i32,
                "submitter": 1_i32,
                "submission_id": 1_i32,
                "manifest_id": 1_i32,
                "file_type": 1_i32,
                "resource_type": 1_i32,
                "part_index": 1_i32,
                "fencing_token": 1_i32,
            }
        );
        assert_eq!(manifest_index.options.as_ref().unwrap().unique, Some(true));
        assert!(
            indexes.iter().all(|index| index
                .options
                .as_ref()
                .and_then(|options| options.name.as_deref())
                != Some("idx_bulk_submit_files_part")),
            "legacy submit-file index must be dropped, got {indexes:?}"
        );

        // A second pass on the already-migrated database is a no-op.
        backend.migrate().await.unwrap();
        let legacy_rows = backend
            .list_submit_files(&tenant, &submission_id)
            .await
            .unwrap();
        assert_eq!(legacy_rows.len(), 1);
        assert!(legacy_rows[0].manifest_id.is_none());
        assert!(legacy_rows[0].legacy_locator);
        assert_eq!(legacy_rows[0].line_count, 2);
        assert_eq!(legacy_rows[0].byte_count, 19);

        let new_submission_id = SubmissionId::new("v8-provider", "manifest-aware-generation");
        backend
            .create_submission(&tenant, &new_submission_id, None)
            .await
            .unwrap();
        let first = backend
            .add_manifest(
                &tenant,
                &new_submission_id,
                Some("https://provider.example/first.json"),
                None,
            )
            .await
            .unwrap();
        let second = backend
            .add_manifest(
                &tenant,
                &new_submission_id,
                Some("https://provider.example/second.json"),
                None,
            )
            .await
            .unwrap();
        assert_ne!(first.manifest_id, second.manifest_id);

        let worker_id = WorkerId::new("v8-identity-worker");
        let first_lease = backend
            .claim_next_manifest(&worker_id, lease_duration())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_lease.submission_id, new_submission_id);
        assert_eq!(first_lease.manifest_id, first.manifest_id);
        assert_eq!(first_lease.fencing_token, 1);
        let record = SubmitFileRecord {
            manifest_url: Some("https://provider.example/first.json".to_string()),
            file_type: "output".to_string(),
            resource_type: Some("Patient".to_string()),
            part_index: 0,
            file_path: "legacy/output/Patient-0.ndjson".to_string(),
            line_count: 2,
            byte_count: 19,
            count_severity: None,
        };
        backend
            .record_submit_file(&first_lease, &record)
            .await
            .unwrap();
        backend
            .record_submit_file(&first_lease, &record)
            .await
            .unwrap();
        backend
            .publish_manifest_artifacts(
                &first_lease,
                std::slice::from_ref(&record),
                ManifestPublicationStatus::Completed,
            )
            .await
            .unwrap();

        let second_lease = backend
            .claim_next_manifest(&worker_id, lease_duration())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second_lease.submission_id, new_submission_id);
        assert_eq!(second_lease.manifest_id, second.manifest_id);
        assert_eq!(second_lease.fencing_token, 1);
        let second_record = SubmitFileRecord {
            manifest_url: Some("https://provider.example/second.json".to_string()),
            ..record.clone()
        };
        backend
            .record_submit_file(&second_lease, &second_record)
            .await
            .unwrap();
        backend
            .publish_manifest_artifacts(
                &second_lease,
                &[second_record],
                ManifestPublicationStatus::Completed,
            )
            .await
            .unwrap();

        let rows = backend
            .list_submit_files(&tenant, &new_submission_id)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| !row.legacy_locator));
        let mut actual_manifest_ids: Vec<_> = rows
            .iter()
            .map(|row| row.manifest_id.as_deref().unwrap())
            .collect();
        actual_manifest_ids.sort_unstable();
        let mut expected_manifest_ids =
            vec![first.manifest_id.as_str(), second.manifest_id.as_str()];
        expected_manifest_ids.sort_unstable();
        assert_eq!(actual_manifest_ids, expected_manifest_ids);
        assert!(rows.iter().all(|row| row.file_type == "output"));
        assert!(
            rows.iter()
                .all(|row| row.resource_type.as_deref() == Some("Patient"))
        );
        assert!(rows.iter().all(|row| row.part_index == 0));
        assert!(rows.iter().all(|row| row.line_count == 2));
        assert!(rows.iter().all(|row| row.byte_count == 19));
        assert!(
            rows.iter()
                .all(|row| row.file_path == "legacy/output/Patient-0.ndjson")
        );
        let manifests = backend
            .list_manifests(&tenant, &new_submission_id)
            .await
            .unwrap();
        assert_eq!(manifests.len(), 2);
        assert_ne!(manifests[0].manifest_id, manifests[1].manifest_id);
        assert!(manifests.iter().all(|manifest| {
            manifest.manifest_id == first.manifest_id || manifest.manifest_id == second.manifest_id
        }));

        let preserved_legacy_rows = backend
            .list_submit_files(&tenant, &submission_id)
            .await
            .unwrap();
        assert_eq!(preserved_legacy_rows.len(), 1);
        assert!(preserved_legacy_rows[0].manifest_id.is_none());
        assert!(preserved_legacy_rows[0].legacy_locator);
    }

    fn three_patients(prefix: &str) -> Vec<NdjsonEntry> {
        (1..=3)
            .map(|i| {
                NdjsonEntry::new(
                    i,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("{prefix}-{i}")}),
                )
            })
            .collect()
    }

    /// The manifest bookkeeping around a batch — the `processing` promotion,
    /// the counters and `touch_submission` — is retried like the batch itself.
    /// On a standalone server the driver adds no retry, so two dropped
    /// `update`s are exactly two of ours.
    #[tokio::test]
    async fn bookkeeping_updates_survive_dropped_connections() {
        let app = "fp-bookkeeping-update";
        let Some(backend) = create_backend_with_app_name("submit_fp_bookkeeping_update", app).await
        else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! { "failCommands": ["update"], "closeConnection": true },
            doc! { "times": 2 },
        )
        .await
        else {
            return;
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("bk"),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()));
        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 3);
        assert_eq!(counts.success, 3);
    }

    /// The manifest existence check before a batch is a `find`; the driver may
    /// retry a read once on its own, so this asserts recovery, not attempts.
    #[tokio::test]
    async fn manifest_check_survives_dropped_connections() {
        let app = "fp-bookkeeping-find";
        let Some(backend) = create_backend_with_app_name("submit_fp_bookkeeping_find", app).await
        else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! { "failCommands": ["find"], "closeConnection": true },
            doc! { "times": 3 },
        )
        .await
        else {
            return;
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("bkf"),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()));
    }

    /// Asserts each id has exactly one resource, history and rollback row.
    async fn assert_one_row_each(backend: &MongoBackend, tenant: &TenantContext, ids: &[&str]) {
        let tenant_id = tenant.tenant_id().as_str();
        for id in ids {
            let by_id = doc! { "tenant_id": tenant_id, "resource_type": "Patient", "id": *id };
            assert_eq!(
                count_docs(backend, "resources", by_id.clone()).await,
                1,
                "resources {id}"
            );
            assert_eq!(
                count_docs(backend, "resource_history", by_id).await,
                1,
                "history {id}"
            );
            let change =
                doc! { "tenant_id": tenant_id, "resource_type": "Patient", "resource_id": *id };
            assert_eq!(
                count_docs(backend, "bulk_submission_changes", change).await,
                1,
                "changes {id}"
            );
        }
    }

    /// Spec §5.2 case 1: a dropped `insert` is retried and every entry lands once.
    #[tokio::test]
    async fn dropped_insert_is_retried_and_lands_once() {
        let test = "submit_fp_dropped_insert";
        let app = "fp-dropped-insert";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! { "failCommands": ["insert"], "closeConnection": true },
            doc! { "times": 2 },
        )
        .await
        else {
            return;
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("drop"),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        assert_one_row_each(&backend, &tenant, &["drop-1", "drop-2", "drop-3"]).await;
    }

    /// Spec §5.2 case 2: the server executes the insert, then reports a
    /// retryable write-concern error. The retry finds its own rows (dup-key)
    /// and `confirm_landed` recognises them by version, timestamp and content.
    /// `times: 2` = the first insert (landed + error) and the retry (dup-key +
    /// error, which is attributed, not retried).
    #[tokio::test]
    async fn unacknowledged_insert_is_confirmed_not_duplicated() {
        let test = "submit_fp_unacked_insert";
        let app = "fp-unacked-insert";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! {
                "failCommands": ["insert"],
                "writeConcernError": {
                    "code": 91,
                    "errmsg": "Replication is being shut down",
                    "errorLabels": ["RetryableWriteError"],
                },
            },
            doc! { "times": 2 },
        )
        .await
        else {
            return;
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("unack"),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        assert_one_row_each(&backend, &tenant, &["unack-1", "unack-2", "unack-3"]).await;
    }

    /// The update path: one `update_one` per existing id, each its own retry unit.
    /// Scoped to the `resources` namespace so the manifest's own
    /// processing-promotion `update` (a different collection) never spends the
    /// failpoint budget; `times: 1` drops exactly one of the three concurrent
    /// `update_one` calls, forcing its retry.
    #[tokio::test]
    async fn dropped_update_is_retried_and_versions_once() {
        let test = "submit_fp_dropped_update";
        let app = "fp-dropped-update";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("upd"),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        let Some(fail_point) = FailPoint::enable(
            app,
            doc! {
                "failCommands": ["update"],
                "closeConnection": true,
                "namespace": format!("{}.resources", backend.config().database_name),
            },
            doc! { "times": 1 },
        )
        .await
        else {
            return;
        };
        let updates: Vec<NdjsonEntry> = (1..=3)
            .map(|i| {
                NdjsonEntry::new(
                    i,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("upd-{i}"), "active": true}),
                )
            })
            .collect();
        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                updates,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        for i in 1..=3 {
            let versions = backend
                .list_versions(&tenant, "Patient", &format!("upd-{i}"))
                .await
                .unwrap();
            assert_eq!(versions.len(), 2, "upd-{i} has exactly versions 1 and 2");
        }
    }

    /// Spec §3.2: history and rollback-log inserts whose acknowledgement was
    /// lost find their own rows on retry (both collections have a unique key)
    /// and treat the duplicates as landed. `times: 4` = resources (landed +
    /// error, then dup-key) and history (landed + error, then dup-key).
    #[tokio::test]
    async fn unacknowledged_history_insert_is_not_duplicated() {
        let test = "submit_fp_unacked_history";
        let app = "fp-unacked-history";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! {
                "failCommands": ["insert"],
                "writeConcernError": {
                    "code": 91,
                    "errmsg": "Replication is being shut down",
                    "errorLabels": ["RetryableWriteError"],
                },
            },
            doc! { "times": 4 },
        )
        .await
        else {
            return;
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("hist"),
                &BulkProcessingOptions::new().with_defer_indexing(true),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        assert_one_row_each(&backend, &tenant, &["hist-1", "hist-2", "hist-3"]).await;
    }

    /// Same for the rollback log: `times: 6` reaches the third insert stage
    /// (resources, history, changes — indexing deferred so no search insert).
    #[tokio::test]
    async fn unacknowledged_rollback_log_insert_is_not_duplicated() {
        let test = "submit_fp_unacked_changes";
        let app = "fp-unacked-changes";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! {
                "failCommands": ["insert"],
                "writeConcernError": {
                    "code": 91,
                    "errmsg": "Replication is being shut down",
                    "errorLabels": ["RetryableWriteError"],
                },
            },
            doc! { "times": 6 },
        )
        .await
        else {
            return;
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("chg"),
                &BulkProcessingOptions::new().with_defer_indexing(true),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        assert_one_row_each(&backend, &tenant, &["chg-1", "chg-2", "chg-3"]).await;
    }

    /// The pre-read is a `find` against `resources`; recovery only (the driver
    /// may retry reads). Scoped to that namespace so the manifest-existence
    /// check (a different collection) is unaffected; `times: 2` survives the
    /// driver's own possible single retry and still forces this module's
    /// bounded retry to recover the connection drop.
    #[tokio::test]
    async fn dropped_pre_read_is_retried() {
        let test = "submit_fp_dropped_find";
        let app = "fp-dropped-find";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! {
                "failCommands": ["find"],
                "closeConnection": true,
                "namespace": format!("{}.resources", backend.config().database_name),
            },
            doc! { "times": 2 },
        )
        .await
        else {
            return;
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("find"),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
    }

    /// Spec §5.2 case 5: the receipt upsert is a raw `update` command with no
    /// driver retry at all, sent as one command for the whole batch. Scoped to
    /// the `bulk_entry_results` namespace so the manifest's own
    /// processing-promotion `update` never spends the failpoint budget;
    /// `times: 1` drops that single command once, forcing its retry.
    #[tokio::test]
    async fn dropped_receipt_write_is_retried() {
        let test = "submit_fp_dropped_receipts";
        let app = "fp-dropped-receipts";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! {
                "failCommands": ["update"],
                "closeConnection": true,
                "namespace": format!("{}.bulk_entry_results", backend.config().database_name),
            },
            doc! { "times": 1 },
        )
        .await
        else {
            return;
        };

        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("rcpt"),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 3, "every receipt landed");
        assert_eq!(counts.success, 3);
    }

    /// The search-index delete is a multi-document `delete`, which the driver
    /// never retries. Updates with inline indexing issue it; `times: 2`.
    #[tokio::test]
    async fn dropped_search_index_delete_is_retried() {
        let test = "submit_fp_dropped_delete";
        let app = "fp-dropped-delete";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                three_patients("del"),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        let Some(fail_point) = FailPoint::enable(
            app,
            doc! { "failCommands": ["delete"], "closeConnection": true },
            doc! { "times": 2 },
        )
        .await
        else {
            return;
        };
        let updates: Vec<NdjsonEntry> = (1..=3)
            .map(|i| {
                NdjsonEntry::new(
                    i,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("del-{i}"), "name": [{"family": "Retried"}]}),
                )
            })
            .collect();
        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                updates,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        let expected = search_index_entry_count(&backend, &tenant, "Patient", "del-1").await;
        assert!(expected > 0);
        for i in 2..=3 {
            assert_eq!(
                search_index_entry_count(&backend, &tenant, "Patient", &format!("del-{i}")).await,
                expected,
                "del-{i} indexed exactly once"
            );
        }
    }

    /// Spec §3.2 search index: `search_index` has no unique key, so a replayed
    /// insert would duplicate rows. The retry deletes every batch id's rows
    /// first. `times: 6` with inline indexing = resources (2), history (2),
    /// then the search-index insert lands + errors twice before succeeding.
    #[tokio::test]
    async fn unacknowledged_search_index_insert_is_not_duplicated() {
        let test = "submit_fp_unacked_search";
        let app = "fp-unacked-search";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        // Control: the same shape ingested without a failpoint.
        backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType": "Patient", "id": "control", "name": [{"family": "Indexed"}]}),
                )],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        let expected = search_index_entry_count(&backend, &tenant, "Patient", "control").await;
        assert!(expected > 0);

        let Some(fail_point) = FailPoint::enable(
            app,
            doc! {
                "failCommands": ["insert"],
                "writeConcernError": {
                    "code": 91,
                    "errmsg": "Replication is being shut down",
                    "errorLabels": ["RetryableWriteError"],
                },
            },
            doc! { "times": 6 },
        )
        .await
        else {
            return;
        };
        let entries: Vec<NdjsonEntry> = (1..=3)
            .map(|i| {
                NdjsonEntry::new(
                    i,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("sidx-{i}"), "name": [{"family": "Indexed"}]}),
                )
            })
            .collect();
        let results = backend
            .process_entries(
                &tenant,
                &id,
                &manifest_id,
                entries,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(results.iter().all(|r| r.is_success()), "{results:?}");
        for i in 1..=3 {
            assert_eq!(
                search_index_entry_count(&backend, &tenant, "Patient", &format!("sidx-{i}")).await,
                expected,
                "sidx-{i} indexed exactly once"
            );
        }
        assert_one_row_each(&backend, &tenant, &["sidx-1", "sidx-2", "sidx-3"]).await;
    }

    fn six_lines(prefix: &str) -> Vec<u8> {
        (1..=6)
            .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"{prefix}-{i}\"}}\n"))
            .collect::<String>()
            .into_bytes()
    }

    fn cursor_reader(bytes: Vec<u8>) -> Box<dyn tokio::io::AsyncBufRead + Send + Unpin> {
        Box::new(tokio::io::BufReader::new(std::io::Cursor::new(bytes)))
    }

    /// Spec §5.2 case 3. `times: 6` is exact: batch 1 is one chunk, so its
    /// resources insert is one `insert` per attempt; the policy allows six;
    /// the standalone server adds no driver retry; and the exhausted error
    /// short-circuits `write_batch` before history or the rollback log issue
    /// any further `insert`. The failpoint is spent exactly when batch 1
    /// gives up, and batch 2's first insert succeeds.
    #[tokio::test]
    async fn exhausted_retries_contain_to_the_batch() {
        let test = "submit_fp_exhausted";
        let app = "fp-exhausted";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! { "failCommands": ["insert"], "closeConnection": true },
            doc! { "times": 6 },
        )
        .await
        else {
            return;
        };

        let options = BulkProcessingOptions::new().with_batch_size(3);
        let result = backend
            .process_ndjson_stream(
                &tenant,
                &id,
                &manifest_id,
                "Patient",
                cursor_reader(six_lines("ex")),
                &options,
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(!result.aborted, "{result:?}");
        assert_eq!(result.counts.processing_error, 3);
        assert_eq!(result.counts.success, 3);
        assert_eq!(result.lines_processed, 6, "the file was read to the end");

        let page = backend
            .get_entry_results_page(&tenant, &id, &manifest_id, None, 10, None)
            .await
            .unwrap();
        let mut by_line: Vec<_> = page.entries.iter().map(|e| &e.result).collect();
        by_line.sort_by_key(|r| r.line_number);
        for r in &by_line[..3] {
            assert_eq!(r.outcome, BulkEntryOutcome::ProcessingError, "{r:?}");
            let issue = &r.operation_outcome.as_ref().unwrap()["issue"][0];
            assert_eq!(issue["code"], "transient");
            let diagnostics = issue["diagnostics"].as_str().unwrap();
            assert!(diagnostics.contains("(after 6 attempts)"), "{diagnostics}");
            // #2324: the receipt carries the driver-free text, not the driver
            // error (whose text starts "Kind:" and can name the server).
            assert!(
                diagnostics.contains("the database is temporarily unavailable"),
                "{diagnostics}"
            );
            assert!(!diagnostics.contains("Kind:"), "{diagnostics}");
            assert!(
                diagnostics.contains("re-ingesting this file"),
                "{diagnostics}"
            );
        }
        for r in &by_line[3..] {
            assert_eq!(r.outcome, BulkEntryOutcome::Success, "{r:?}");
        }
        assert!(
            backend
                .read(&tenant, "Patient", "ex-1")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            backend
                .read(&tenant, "Patient", "ex-6")
                .await
                .unwrap()
                .is_some()
        );

        let manifest = backend
            .get_manifest(&tenant, &id, &manifest_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manifest.total_entries, 6);
        assert_eq!(manifest.failed_entries, 3);
        assert_eq!(manifest.processed_entries, 3);
    }

    /// Spec §5.2 case 4: with strict options the stream aborts on the failed
    /// batch and never attempts the next one.
    #[tokio::test]
    async fn max_errors_now_sees_backend_failures() {
        let test = "submit_fp_max_errors";
        let app = "fp-max-errors";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! { "failCommands": ["insert"], "closeConnection": true },
            doc! { "times": 6 },
        )
        .await
        else {
            return;
        };

        let options = BulkProcessingOptions {
            continue_on_error: false,
            max_errors: 3,
            ..BulkProcessingOptions::new().with_batch_size(3)
        };
        let result = backend
            .process_ndjson_stream(
                &tenant,
                &id,
                &manifest_id,
                "Patient",
                cursor_reader(six_lines("me")),
                &options,
            )
            .await
            .unwrap();
        fail_point.off().await;

        assert!(result.aborted);
        assert_eq!(result.abort_reason.as_deref(), Some("max errors exceeded"));
        assert_eq!(result.counts.processing_error, 3);
        assert!(
            backend
                .read(&tenant, "Patient", "me-4")
                .await
                .unwrap()
                .is_none(),
            "batch 2 never ran"
        );
    }

    /// Spec §5.2 case 6. Proves cancellation ends the retry loop before its
    /// 6-attempt budget. The failpoint's entry count synchronizes cancellation
    /// with the first insert instead of assuming it reaches the server within a
    /// fixed delay. Wall-clock elapsed is not asserted beyond a loose hang guard
    /// — a `closeConnection` failpoint costs a real reconnect, and how long that
    /// takes is environment-dependent, not something cancellation controls.
    #[tokio::test]
    async fn cancel_during_backoff_returns_promptly() {
        let test = "submit_fp_cancel_backoff";
        let app = "fp-cancel-backoff";
        let Some(backend) = create_backend_with_app_name(test, app).await else {
            return;
        };
        let backend = std::sync::Arc::new(backend);
        let tenant = create_tenant("submit-tenant");
        let (id, manifest_id) = seed(&backend, &tenant).await;
        let Some(fail_point) = FailPoint::enable(
            app,
            doc! { "failCommands": ["insert"], "closeConnection": true },
            doc! { "times": 100 },
        )
        .await
        else {
            return;
        };

        let cancel = CancelToken::new();
        let options = BulkProcessingOptions::new()
            .with_batch_size(3)
            .with_cancel(cancel.clone());
        let run = {
            let backend = backend.clone();
            let tenant = tenant.clone();
            let id = id.clone();
            let manifest_id = manifest_id.clone();
            tokio::spawn(async move {
                backend
                    .process_ndjson_stream(
                        &tenant,
                        &id,
                        &manifest_id,
                        "Patient",
                        cursor_reader(six_lines("cb")),
                        &options,
                    )
                    .await
            })
        };
        fail_point.wait_until_entered(1).await;
        let started = std::time::Instant::now();
        cancel.cancel();
        let result = run.await.unwrap().unwrap();
        let elapsed = started.elapsed();
        fail_point.off().await;

        assert!(elapsed < Duration::from_secs(10), "hung: took {elapsed:?}");
        assert!(result.aborted);
        assert_eq!(result.abort_reason.as_deref(), Some(CANCELLED_ABORT_REASON));
        assert_eq!(
            result.counts.processing_error, 3,
            "the batch in flight was recorded before the cancel check"
        );
        let counts = backend
            .get_entry_counts(&tenant, &id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.processing_error, 3);

        let page = backend
            .get_entry_results_page(&tenant, &id, &manifest_id, None, 10, None)
            .await
            .unwrap();
        assert_eq!(page.entries.len(), 3);
        for entry in &page.entries {
            let r = &entry.result;
            assert_eq!(r.outcome, BulkEntryOutcome::ProcessingError, "{r:?}");
            let issue = &r.operation_outcome.as_ref().unwrap()["issue"][0];
            assert_eq!(issue["code"], "transient", "{issue:?}");
            let diagnostics = issue["diagnostics"].as_str().unwrap();
            // The formatter deliberately omits "after 1 attempts". If the
            // client observes cancellation immediately after the first failed
            // insert, the absent suffix therefore means one attempt.
            let attempts: u32 = diagnostics
                .split("(after ")
                .nth(1)
                .map(|suffix| {
                    suffix
                        .split(' ')
                        .next()
                        .and_then(|count| count.parse().ok())
                        .unwrap_or_else(|| panic!("invalid attempt count in {diagnostics}"))
                })
                .unwrap_or(1);
            assert!(
                attempts < 6,
                "cancellation should stop the retry loop short of its budget: {diagnostics}"
            );
        }
    }
}

// ============================================================================
// Bulk Export — the `_since` / `_until` window (#657).
// ============================================================================

/// Pins a stored resource's `last_updated` so a window test does not depend on
/// wall-clock timing.
async fn pin_last_updated(backend: &MongoBackend, id: &str, at: chrono::DateTime<chrono::Utc>) {
    use mongodb::bson::{DateTime as BsonDateTime, Document, doc};
    let db = backend.get_database().await.unwrap();
    let resources = db.collection::<Document>("resources");
    resources
        .update_one(
            doc! { "id": id },
            doc! { "$set": { "last_updated": BsonDateTime::from_millis(at.timestamp_millis()) } },
        )
        .await
        .unwrap();
}

async fn seed_patient_at(
    backend: &MongoBackend,
    tenant: &TenantContext,
    at: chrono::DateTime<chrono::Utc>,
) -> String {
    let stored = backend
        .seed_create(
            tenant,
            "Patient",
            serde_json::json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let id = stored.id().to_string();
    pin_last_updated(backend, &id, at).await;
    id
}

fn instant(s: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(s)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

/// `_until` excludes a resource modified after the bound, and the count agrees
/// with what the fetch emits.
#[tokio::test]
async fn mongodb_integration_export_until_bounds_count_and_fetch() {
    use helios_persistence::core::bulk_export::{ExportDataProvider, ExportRequest};

    let Some(backend) = create_backend("export_until").await else {
        eprintln!(
            "Skipping mongodb_integration_export_until_bounds_count_and_fetch (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("export-until");

    let early = seed_patient_at(&backend, &tenant, instant("2026-01-01T00:00:00Z")).await;
    let _late = seed_patient_at(&backend, &tenant, instant("2026-03-01T00:00:00Z")).await;

    let request = ExportRequest::system().with_until(instant("2026-02-01T00:00:00Z"));

    let count = backend
        .count_export_resources(&tenant, &request, "Patient")
        .await
        .unwrap();
    let batch = backend
        .fetch_export_batch(&tenant, &request, "Patient", None, 10)
        .await
        .unwrap();

    assert_eq!(count, 1, "count must apply the upper bound");
    assert_eq!(batch.lines.len(), 1, "fetch must apply the upper bound");
    assert_eq!(
        count as usize,
        batch.lines.len(),
        "count and fetch must agree about the window"
    );
    assert!(batch.lines[0].contains(&early));
}

/// `_since` and `_until` together bound the window at both ends.
///
/// This is the case that catches the document-shape trap: `last_updated` is one
/// key, so writing the two bounds as two `insert`s would keep only the second.
#[tokio::test]
async fn mongodb_integration_export_since_and_until_bound_the_window() {
    use helios_persistence::core::bulk_export::{ExportDataProvider, ExportRequest};

    let Some(backend) = create_backend("export_window").await else {
        eprintln!(
            "Skipping mongodb_integration_export_since_and_until_bound_the_window (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("export-window");

    let _before = seed_patient_at(&backend, &tenant, instant("2025-12-01T00:00:00Z")).await;
    let inside = seed_patient_at(&backend, &tenant, instant("2026-01-15T00:00:00Z")).await;
    let _after = seed_patient_at(&backend, &tenant, instant("2026-03-01T00:00:00Z")).await;

    let request = ExportRequest::system()
        .with_since(instant("2026-01-01T00:00:00Z"))
        .with_until(instant("2026-02-01T00:00:00Z"));

    let count = backend
        .count_export_resources(&tenant, &request, "Patient")
        .await
        .unwrap();
    let batch = backend
        .fetch_export_batch(&tenant, &request, "Patient", None, 10)
        .await
        .unwrap();

    assert_eq!(count, 1, "both bounds must survive into one range document");
    assert_eq!(batch.lines.len(), 1);
    assert!(batch.lines[0].contains(&inside));
}

/// The bound is inclusive, matching S3.
#[tokio::test]
async fn mongodb_integration_export_until_is_inclusive() {
    use helios_persistence::core::bulk_export::{ExportDataProvider, ExportRequest};

    let Some(backend) = create_backend("export_until_incl").await else {
        eprintln!(
            "Skipping mongodb_integration_export_until_is_inclusive (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("export-until-incl");

    seed_patient_at(&backend, &tenant, instant("2026-02-01T00:00:00Z")).await;

    let request = ExportRequest::system().with_until(instant("2026-02-01T00:00:00Z"));
    let batch = backend
        .fetch_export_batch(&tenant, &request, "Patient", None, 10)
        .await
        .unwrap();

    assert_eq!(
        batch.lines.len(),
        1,
        "a resource exactly on the bound is included"
    );
}

// ============================================================================
// Issue #859 — `PUT/DELETE [type]?[criteria]` inside a transaction
// ============================================================================

/// Runs one shared #859 scenario on its own database and tenant, skipping when
/// Docker is unavailable or the topology cannot run transactions (probed with an
/// empty bundle, the way `mongodb_integration_transaction_bundle_topology_behavior`
/// does, since the scenarios call `process_transaction` directly).
macro_rules! mongodb_conditional_url_test {
    ($test_name:ident, $scenario:ident) => {
        #[tokio::test]
        async fn $test_name() {
            let Some(backend) = create_backend(stringify!($scenario)).await else {
                eprintln!(
                    "Skipping {} (requires Docker or HFS_TEST_MONGODB_URL)",
                    stringify!($test_name)
                );
                return;
            };
            let tenant = create_tenant(concat!("tenant-cond-url-", stringify!($scenario)));
            if process_transaction_or_skip(&backend, &tenant, vec![], stringify!($test_name))
                .await
                .is_none()
            {
                return;
            }
            conditional_url_suite::$scenario(&backend, &tenant).await;
        }
    };
}

mongodb_conditional_url_test!(
    mongodb_integration_conditional_put_updates_the_single_match,
    conditional_put_updates_the_single_match
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_put_creates_when_nothing_matches,
    conditional_put_creates_when_nothing_matches
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_put_with_several_matches_rolls_back,
    conditional_put_with_several_matches_rolls_back
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_delete_removes_the_single_match,
    conditional_delete_removes_the_single_match
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_delete_with_no_match_is_204,
    conditional_delete_with_no_match_is_204
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_delete_with_several_matches_rolls_back,
    conditional_delete_with_several_matches_rolls_back
);
mongodb_conditional_url_test!(
    mongodb_integration_overlap_with_an_instance_entry_fails_the_bundle,
    overlap_with_an_instance_entry_fails_the_bundle
);
mongodb_conditional_url_test!(
    mongodb_integration_two_conditional_entries_resolving_to_one_resource_fail,
    two_conditional_entries_resolving_to_one_resource_fail
);
mongodb_conditional_url_test!(
    mongodb_integration_matched_conditional_put_resolves_urn_references,
    matched_conditional_put_resolves_urn_references
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_put_honours_if_match,
    conditional_put_honours_if_match
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_patch_updates_the_single_match,
    conditional_patch_updates_the_single_match
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_patch_with_no_match_fails_the_bundle,
    conditional_patch_with_no_match_fails_the_bundle
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_patch_with_several_matches_rolls_back,
    conditional_patch_with_several_matches_rolls_back
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_patch_honours_if_match,
    conditional_patch_honours_if_match
);
mongodb_conditional_url_test!(
    mongodb_integration_conditional_patch_overlapping_an_instance_entry_fails,
    conditional_patch_overlapping_an_instance_entry_fails
);

/// A modifier is evaluated, not refused: the session-scoped matcher builds the
/// same index filter direct search does, so `family:exact` finds the seeded
/// patient and the entry updates it rather than creating a duplicate.
#[tokio::test]
async fn mongodb_integration_conditional_url_with_a_modifier_is_evaluated() {
    let Some(backend) = create_backend("conditional_url_modifier").await else {
        eprintln!(
            "Skipping mongodb_integration_conditional_url_with_a_modifier_is_evaluated (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-cond-url-modifier");
    if process_transaction_or_skip(
        &backend,
        &tenant,
        vec![],
        "mongodb_integration_conditional_url_with_a_modifier_is_evaluated",
    )
    .await
    .is_none()
    {
        return;
    }
    conditional_url_suite::seed_identified_patient(&backend, &tenant, "p1", "Nguyen").await;

    let mut entry = conditional_url_suite::conditional_put("Updated", None);
    entry.url = "Patient?family:exact=Nguyen".to_string();
    entry.criteria = Some(vec![helios_persistence::types::SearchParameter {
        name: "family".to_string(),
        param_type: helios_persistence::types::SearchParamType::String,
        modifier: Some(helios_persistence::types::SearchModifier::Exact),
        values: vec![helios_persistence::types::SearchValue::eq("Nguyen")],
        ..Default::default()
    }]);

    let result = backend
        .process_transaction(&tenant, vec![entry], FhirVersion::default())
        .await
        .expect("a modifier is evaluated inside the transaction");
    assert_eq!(result.entries[0].status, 200, "{:?}", result.entries[0]);
    assert_eq!(
        result.entries[0].location.as_deref(),
        Some("Patient/p1/_history/2")
    );
    assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 1);
}

/// Exported lines carry `meta.versionId` / `meta.lastUpdated` from the stored
/// document (#1273) on all three export queries, and client-supplied `meta`
/// members survive the merge.
#[tokio::test]
async fn mongodb_integration_export_lines_carry_server_meta() {
    use helios_persistence::core::bulk_export::{
        ExportDataProvider, ExportRequest, PatientExportProvider,
    };

    let Some(backend) = create_backend("export_meta").await else {
        eprintln!(
            "Skipping mongodb_integration_export_lines_carry_server_meta (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("export-meta");

    let tag = serde_json::json!([{"system": "http://example.org/tags", "code": "keep"}]);
    let v1 = backend
        .seed_create(
            &tenant,
            "Patient",
            serde_json::json!({"resourceType": "Patient", "meta": {"tag": tag.clone()}}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let patient_id = v1.id().to_string();
    backend
        .seed_update(
            &tenant,
            &v1,
            serde_json::json!({
                "resourceType": "Patient",
                "id": patient_id,
                "meta": {"tag": tag.clone()}
            }),
        )
        .await
        .unwrap();
    pin_last_updated(&backend, &patient_id, instant("2026-02-01T12:00:00Z")).await;

    let obs = backend
        .seed_create(
            &tenant,
            "Observation",
            serde_json::json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"text": "x"},
                "subject": {"reference": format!("Patient/{patient_id}")}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let obs_id = obs.id().to_string();
    pin_last_updated(&backend, &obs_id, instant("2026-02-02T08:30:00Z")).await;

    fn meta_of(line: &str) -> serde_json::Value {
        let resource: serde_json::Value = serde_json::from_str(line).unwrap();
        resource["meta"].clone()
    }

    let system = backend
        .fetch_export_batch(&tenant, &ExportRequest::system(), "Patient", None, 10)
        .await
        .unwrap();
    assert_eq!(system.lines.len(), 1);
    let meta = meta_of(&system.lines[0]);
    assert_eq!(meta["versionId"], "2", "system export carries versionId");
    assert_eq!(meta["lastUpdated"], "2026-02-01T12:00:00.000Z");
    assert_eq!(meta["tag"], tag, "client meta.tag is preserved");

    let ids = vec![patient_id.clone()];
    let patient_branch = backend
        .fetch_patient_compartment_batch(
            &tenant,
            &ExportRequest::patient(),
            "Patient",
            &ids,
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(patient_branch.lines.len(), 1);
    let meta = meta_of(&patient_branch.lines[0]);
    assert_eq!(meta["versionId"], "2", "Patient branch carries versionId");
    assert_eq!(meta["lastUpdated"], "2026-02-01T12:00:00.000Z");
    assert_eq!(meta["tag"], tag);

    let compartment = backend
        .fetch_patient_compartment_batch(
            &tenant,
            &ExportRequest::patient(),
            "Observation",
            &ids,
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(compartment.lines.len(), 1);
    let meta = meta_of(&compartment.lines[0]);
    assert_eq!(
        meta["versionId"], "1",
        "compartment branch carries versionId"
    );
    assert_eq!(meta["lastUpdated"], "2026-02-02T08:30:00.000Z");
}

#[tokio::test]
async fn mongodb_integration_if_none_exist_multi_param_and_semantics() {
    let Some(backend) = create_backend_with_full_registry("if_none_exist_multi_param").await else {
        eprintln!(
            "Skipping mongodb_integration_if_none_exist_multi_param_and_semantics (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-if-none-exist-multi");

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://example.org/mrn", "value": "MRN-MULTI-1"}],
                "active": true
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://example.org/mrn", "value": "MRN-MULTI-1"}],
                "active": false
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let active_entry = BundleEntry {
        method: BundleMethod::Post,
        url: "Patient".to_string(),
        resource: Some(json!({
            "resourceType": "Patient",
            "identifier": [{"system": "http://example.org/mrn", "value": "MRN-MULTI-1"}],
            "active": true
        })),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some(
            "identifier=http://example.org/mrn|MRN-MULTI-1&active=true".to_string(),
        ),
        full_url: Some("urn:uuid:active-patient".to_string()),
        criteria: None,
    };

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![active_entry],
        "mongodb_integration_if_none_exist_multi_param_and_semantics",
    )
    .await
    else {
        return;
    };

    assert_eq!(
        result.entries[0].status, 200,
        "both params match the active patient — should not create a duplicate"
    );
    assert_eq!(result.entries[0].effect, BundleEntryEffect::NoOp);

    let count = backend.count(&tenant, Some("Patient")).await.unwrap();
    assert_eq!(count, 2, "no third patient should have been created");
}

#[tokio::test]
async fn mongodb_integration_if_none_exist_same_transaction_read_your_writes() {
    let Some(backend) = create_backend_with_full_registry("if_none_exist_ryw").await else {
        eprintln!(
            "Skipping mongodb_integration_if_none_exist_same_transaction_read_your_writes (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-if-none-exist-ryw");

    let entry = |full_url: &str| BundleEntry {
        method: BundleMethod::Post,
        url: "Patient".to_string(),
        resource: Some(json!({
            "resourceType": "Patient",
            "identifier": [{"system": "http://example.org/mrn", "value": "MRN-RYW-1"}]
        })),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some("identifier=http://example.org/mrn|MRN-RYW-1".to_string()),
        full_url: Some(full_url.to_string()),
        criteria: None,
    };

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![entry("urn:uuid:first"), entry("urn:uuid:second")],
        "mongodb_integration_if_none_exist_same_transaction_read_your_writes",
    )
    .await
    else {
        return;
    };

    assert_eq!(
        result.entries[0].status, 201,
        "first entry creates the patient"
    );
    assert_eq!(
        result.entries[1].status, 200,
        "second entry must see the first entry's write via session"
    );
    assert_eq!(result.entries[1].effect, BundleEntryEffect::NoOp);
    assert_eq!(
        result.entries[1].location, result.entries[0].location,
        "second entry must resolve to the same resource as the first"
    );
    assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 1);
}

#[tokio::test]
async fn mongodb_integration_if_none_exist_multiple_matches_rolls_back() {
    let Some(backend) = create_backend_with_full_registry("if_none_exist_multi_match").await else {
        eprintln!(
            "Skipping mongodb_integration_if_none_exist_multiple_matches_rolls_back (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-if-none-exist-ambiguous");

    for family in ["One", "Two"] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "identifier": [{"system": "http://example.org/mrn", "value": "MRN-AMB-1"}],
                    "name": [{"family": family}]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let entries = vec![
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(
                json!({ "resourceType": "Patient", "name": [{"family": "ShouldRollBack"}] }),
            ),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: None,
            criteria: None,
        },
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://example.org/mrn", "value": "MRN-AMB-1"}]
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: Some("identifier=http://example.org/mrn|MRN-AMB-1".to_string()),
            full_url: Some("urn:uuid:ambiguous".to_string()),
            criteria: None,
        },
    ];

    match backend
        .process_transaction(&tenant, entries, FhirVersion::default())
        .await
    {
        Err(helios_persistence::error::TransactionError::UnsupportedIsolationLevel { .. })
            if transactions_required() =>
        {
            panic!(
                "mongodb_integration_if_none_exist_multiple_matches_rolls_back: the harness's \
                 own Mongo container is a replica set and must support transactions; \
                 UnsupportedIsolationLevel here means the harness itself is broken"
            );
        }
        Err(helios_persistence::error::TransactionError::UnsupportedIsolationLevel { .. }) => {
            eprintln!("Skipping multiple_matches_rolls_back (replica-set required)");
            return;
        }
        Err(helios_persistence::error::TransactionError::BundleError { index, message }) => {
            assert_eq!(index, 1);
            assert!(
                message.contains("412"),
                "expected 412 in message, got: {message}"
            );
        }
        Err(other) => panic!("unexpected error: {other:?}"),
        Ok(_) => panic!("ambiguous ifNoneExist must fail the bundle"),
    }

    assert_eq!(
        backend.count(&tenant, Some("Patient")).await.unwrap(),
        2,
        "the plain create in entry 0 must have been rolled back"
    );
}

#[tokio::test]
async fn mongodb_integration_if_none_exist_offloaded_search_uses_resource_scan() {
    let Some(mut backend) = create_backend_with_full_registry("if_none_exist_offloaded").await
    else {
        eprintln!(
            "Skipping mongodb_integration_if_none_exist_offloaded_search_uses_resource_scan (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-if-none-exist-offloaded");

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://example.org/mrn", "value": "MRN-OFFL-1"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend.set_search_offloaded(true);

    let entry = BundleEntry {
        method: BundleMethod::Post,
        url: "Patient".to_string(),
        resource: Some(json!({
            "resourceType": "Patient",
            "identifier": [{"system": "http://example.org/mrn", "value": "MRN-OFFL-1"}]
        })),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some("identifier=http://example.org/mrn|MRN-OFFL-1".to_string()),
        full_url: Some("urn:uuid:offloaded".to_string()),
        criteria: None,
    };

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![entry],
        "mongodb_integration_if_none_exist_offloaded_search_uses_resource_scan",
    )
    .await
    else {
        return;
    };

    assert_eq!(
        result.entries[0].status, 200,
        "offloaded-search fallback must find the existing resource and suppress the create"
    );
    assert_eq!(
        backend.count(&tenant, Some("Patient")).await.unwrap(),
        1,
        "no duplicate should have been created"
    );
}

/// #1542: `ifNoneExist` criteria made only of result parameters (`_count`,
/// `_sort`, …) leave nothing to match on. Typed to nothing and read as "no
/// match", the entry used to create unconditionally; it is refused, the
/// bundle rolls back, and nothing is written — with search local and with it
/// offloaded, whose resource scan is a separate resolver.
#[tokio::test]
async fn mongodb_integration_if_none_exist_of_only_result_parameters_is_refused() {
    let Some(mut backend) =
        create_backend_with_full_registry("if_none_exist_only_result_params").await
    else {
        eprintln!(
            "Skipping mongodb_integration_if_none_exist_of_only_result_parameters_is_refused \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-if-none-exist-only-result-params");
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": "Existing"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    for offloaded in [false, true] {
        backend.set_search_offloaded(offloaded);
        for criteria in ["_count=1", "_sort=name&_format=json"] {
            let entries = vec![
                BundleEntry {
                    method: BundleMethod::Post,
                    url: "Patient".to_string(),
                    resource: Some(json!({"resourceType": "Patient"})),
                    if_match: None,
                    if_none_match: None,
                    if_none_exist: None,
                    full_url: None,
                    criteria: None,
                },
                BundleEntry {
                    method: BundleMethod::Post,
                    url: "Patient".to_string(),
                    resource: Some(json!({"resourceType": "Patient"})),
                    if_match: None,
                    if_none_match: None,
                    if_none_exist: Some(criteria.to_string()),
                    full_url: None,
                    criteria: None,
                },
            ];
            let context = format!("offloaded={offloaded} ifNoneExist={criteria}");
            match backend
                .process_transaction(&tenant, entries, FhirVersion::default())
                .await
            {
                Err(TransactionError::UnsupportedIsolationLevel { .. })
                    if !transactions_required() =>
                {
                    eprintln!(
                        "Skipping {context} (MongoDB topology does not support transactions)"
                    );
                    return;
                }
                Err(error) => assert!(
                    error.to_string().contains("nothing to match on"),
                    "{context}: {error}"
                ),
                Ok(result) => panic!("{context}: expected a refusal, got {result:?}"),
            }
            assert_eq!(
                backend.count(&tenant, Some("Patient")).await.unwrap(),
                1,
                "{context}: nothing was written, the plain create included"
            );
        }
    }
}

#[tokio::test]
async fn mongodb_integration_if_none_exist_broad_param_beyond_probe_limit() {
    let Some(backend) = create_backend_with_full_registry("if_none_exist_broad_param").await else {
        eprintln!(
            "Skipping mongodb_integration_if_none_exist_broad_param_beyond_probe_limit \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-a");

    const NOISE_COUNT: usize = 200;

    for chunk_start in (0..NOISE_COUNT).step_by(50) {
        let entries: Vec<BundleEntry> = (chunk_start..chunk_start + 50)
            .map(|i| BundleEntry {
                method: BundleMethod::Post,
                url: "Patient".to_string(),
                resource: Some(serde_json::json!({
                    "resourceType": "Patient",
                    "active": true,
                    "identifier": [{"system": "http://example.org/noise", "value": format!("NOISE-{i}")}]
                })),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: Some(format!("urn:uuid:noise-{i}")),
                criteria: None,
            })
            .collect();
        let Some(result) = process_transaction_or_skip(
            &backend,
            &tenant,
            entries,
            "mongodb_integration_if_none_exist_broad_param_beyond_probe_limit (setup)",
        )
        .await
        else {
            return;
        };
        assert!(
            result.entries.iter().all(|e| e.status == 201),
            "all noise patients must be created"
        );
    }

    let target_entry = BundleEntry {
        method: BundleMethod::Post,
        url: "Patient".to_string(),
        resource: Some(serde_json::json!({
            "resourceType": "Patient",
            "active": true,
            "identifier": [{"system": "http://example.org/mrn", "value": "TARGET-BROAD-1"}]
        })),
        if_match: None,
        if_none_match: None,
        if_none_exist: None,
        full_url: Some("urn:uuid:target-broad".to_string()),
        criteria: None,
    };
    let Some(target_result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![target_entry],
        "mongodb_integration_if_none_exist_broad_param_beyond_probe_limit (target create)",
    )
    .await
    else {
        return;
    };
    assert_eq!(
        target_result.entries[0].status, 201,
        "target patient must be created"
    );

    let total = backend.count(&tenant, Some("Patient")).await.unwrap();
    assert_eq!(total, (NOISE_COUNT + 1) as u64, "all patients present");

    let if_none_exist_entry = BundleEntry {
        method: BundleMethod::Post,
        url: "Patient".to_string(),
        resource: Some(serde_json::json!({
            "resourceType": "Patient",
            "active": true,
            "identifier": [{"system": "http://example.org/mrn", "value": "TARGET-BROAD-1"}]
        })),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some("identifier=http://example.org/mrn|TARGET-BROAD-1".to_string()),
        full_url: Some("urn:uuid:ine-broad".to_string()),
        criteria: None,
    };
    let Some(ine_result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![if_none_exist_entry],
        "mongodb_integration_if_none_exist_broad_param_beyond_probe_limit",
    )
    .await
    else {
        return;
    };

    assert_eq!(
        ine_result.entries[0].status, 200,
        "ifNoneExist must find the existing target patient and suppress the create"
    );
    assert_eq!(
        backend.count(&tenant, Some("Patient")).await.unwrap(),
        (NOISE_COUNT + 1) as u64,
        "no duplicate should have been created"
    );
}

#[tokio::test]
async fn mongodb_integration_search_paged_intersection_correctness() {
    // 550 male + 50 female = 600 active patients.
    // Both active=true (600) and gender=male (550) exceed CANDIDATE_BATCH_SIZE
    // (512), so the paging loop must run at least 2 iterations to exhaust the
    // driver. This is the shape that triggered the distinct-too-big 500 at
    // real corpus scale (issue #999): one broad param whose full distinct
    // result would blow the 16 MB BSON cap, intersected with a second param
    // that narrows the result to a small set.
    const MALE_ACTIVE: usize = 550;
    const FEMALE_ACTIVE: usize = 50;

    let Some(backend) =
        create_backend_with_full_registry("search_paged_intersection_correctness").await
    else {
        eprintln!(
            "Skipping mongodb_integration_search_paged_intersection_correctness \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-a");

    for chunk_start in (0..MALE_ACTIVE).step_by(50) {
        let end = (chunk_start + 50).min(MALE_ACTIVE);
        let entries: Vec<BundleEntry> = (chunk_start..end)
            .map(|i| BundleEntry {
                criteria: None,
                method: BundleMethod::Post,
                url: "Patient".to_string(),
                resource: Some(serde_json::json!({
                    "resourceType": "Patient",
                    "active": true,
                    "gender": "male",
                    "identifier": [{"system": "http://example.org/batch", "value": format!("M-{i}")}]
                })),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: Some(format!("urn:uuid:male-{i}")),
            })
            .collect();
        let Some(r) = process_transaction_or_skip(
            &backend,
            &tenant,
            entries,
            "mongodb_integration_search_paged_intersection_correctness (male setup)",
        )
        .await
        else {
            return;
        };
        assert!(
            r.entries.iter().all(|e| e.status == 201),
            "male batch create failed"
        );
    }

    for chunk_start in (0..FEMALE_ACTIVE).step_by(50) {
        let end = (chunk_start + 50).min(FEMALE_ACTIVE);
        let entries: Vec<BundleEntry> = (chunk_start..end)
            .map(|i| BundleEntry {
                criteria: None,
                method: BundleMethod::Post,
                url: "Patient".to_string(),
                resource: Some(serde_json::json!({
                    "resourceType": "Patient",
                    "active": true,
                    "gender": "female",
                    "identifier": [{"system": "http://example.org/batch", "value": format!("F-{i}")}]
                })),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: Some(format!("urn:uuid:female-{i}")),
            })
            .collect();
        let Some(r) = process_transaction_or_skip(
            &backend,
            &tenant,
            entries,
            "mongodb_integration_search_paged_intersection_correctness (female setup)",
        )
        .await
        else {
            return;
        };
        assert!(
            r.entries.iter().all(|e| e.status == 201),
            "female batch create failed"
        );
    }

    assert_eq!(
        backend.count(&tenant, Some("Patient")).await.unwrap(),
        (MALE_ACTIVE + FEMALE_ACTIVE) as u64,
        "all patients must be stored before searching"
    );

    let query = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "active".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("true")],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "gender".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("male")],
            chain: vec![],
            components: vec![],
        })
        .with_count(1000);

    let result = backend.search(&tenant, &query).await.unwrap();

    assert_eq!(
        result.resources.items.len(),
        MALE_ACTIVE,
        "active=true&gender=male must return exactly the {MALE_ACTIVE} male patients, \
         not all active patients or wrong count"
    );
    assert!(
        result
            .resources
            .items
            .iter()
            .all(|r| r.content()["gender"] == "male"),
        "every returned patient must be male"
    );

    let female_query = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "active".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("true")],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "gender".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("female")],
            chain: vec![],
            components: vec![],
        })
        .with_count(1000);

    let female_result = backend.search(&tenant, &female_query).await.unwrap();
    assert_eq!(
        female_result.resources.items.len(),
        FEMALE_ACTIVE,
        "active=true&gender=female must return exactly the {FEMALE_ACTIVE} female patients"
    );
}

/// Task 3 of the generation-2 plan: boot creates only the inline
/// `search_index` specs, and the schema-version document survives a second
/// boot with its `search_indexes` record intact.
#[tokio::test]
async fn mongodb_integration_boot_creates_only_inline_search_indexes_and_keeps_generation_record() {
    let Some(connection_string) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let config = MongoBackendConfig {
        connection_string: connection_string.clone(),
        database_name: build_test_database_name("inline_specs_only"),
        // `off` so this test sees exactly what initialize_schema_async does.
        index_build: IndexBuildMode::Off,
        ..Default::default()
    };
    let backend = MongoBackend::new(config.clone()).unwrap();
    backend.initialize().await.expect("first boot");

    let client = raw_test_client(&connection_string).await.unwrap();
    let db = client.database(&config.database_name);
    let names = search_index_names(&db).await;
    assert_eq!(names, expected_inline_names());

    // Generation 3: the contained collection gets its three indexes inline too.
    let contained_names = index_names(&db, "search_index_contained").await;
    assert_eq!(contained_names, expected_contained_names());

    // A record written by the builder must survive the next boot.
    db.collection::<Document>("schema_version")
        .update_one(
            doc! { "_id": "schema_version" },
            doc! { "$set": { "search_indexes": { "generation": 4_i32 } } },
        )
        .await
        .unwrap();
    let backend2 = MongoBackend::new(config.clone()).unwrap();
    backend2.initialize().await.expect("second boot");
    let doc = db
        .collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .expect("schema_version document");
    assert!(doc.get_i32("version").unwrap() >= 10);
    assert_eq!(
        doc.get_document("search_indexes")
            .unwrap()
            .get_i32("generation"),
        Ok(4)
    );
}

/// Sorted index names on `collection`. Empty for a missing collection
/// (`list_index_names` errors rather than returning an empty list there).
async fn index_names(db: &mongodb::Database, collection: &str) -> Vec<String> {
    let mut names = db
        .collection::<Document>(collection)
        .list_index_names()
        .await
        .unwrap_or_default();
    names.sort();
    names
}

/// Sorted index names on `search_index`.
async fn search_index_names(db: &mongodb::Database) -> Vec<String> {
    index_names(db, "search_index").await
}

/// The nine generation-1 value indexes, created the way pre-generation-2
/// binaries created them, so a test can stage an "upgraded from v1" database.
async fn seed_generation1_indexes(db: &mongodb::Database) {
    let v1 = [
        (
            "idx_search_string",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_string": 1 },
        ),
        (
            "idx_search_token",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_token_system": 1, "value_token_code": 1 },
        ),
        (
            "idx_search_date",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_date": 1 },
        ),
        (
            "idx_search_number",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_number": 1 },
        ),
        (
            "idx_search_quantity",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_quantity_value": 1, "value_quantity_unit": 1 },
        ),
        (
            "idx_search_reference",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_reference": 1 },
        ),
        (
            "idx_search_uri",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_uri": 1 },
        ),
        (
            "idx_search_token_display",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_token_display": 1 },
        ),
        (
            "idx_search_identifier_type",
            doc! { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_identifier_type_system": 1, "value_identifier_type_code": 1 },
        ),
    ];
    let indexes: Vec<Document> = v1
        .iter()
        .map(|(name, key)| doc! { "key": key.clone(), "name": *name })
        .collect();
    db.run_command(doc! { "createIndexes": "search_index", "indexes": indexes })
        .await
        .expect("seed v1 indexes");
}

/// Generation 3: `idx_search_contained` is no longer a `search_index`
/// background spec (#1160) — it now lives inline on `search_index_contained`
/// (see [`index_names`] calls against that collection instead).
/// Generation 4: `idx_search_date_v3` replaces `idx_search_date_v2` (#1391).
/// Generation 5: `idx_search_reference_target_v2` is added (#2394).
/// Generation 6: `idx_search_composite_tuple_qty` (token+quantity composites).
/// Generation 7: `idx_search_date_end` (descending date sorts, #2588).
/// Generation 8: `idx_search_quantity_high` and `idx_search_quantity_range`
/// (quantity `Range` intervals, #2602).
/// Generation 9: `idx_search_composite_tuple_qty_v2` replaces generation 6's
/// tuple index, partial on the composite quantity rows (#3438).
const CURRENT_BACKGROUND_NAMES: [&str; 14] = [
    "idx_search_composite_tuple_qty_v2",
    "idx_search_date_end",
    "idx_search_date_v3",
    "idx_search_identifier_type_v2",
    "idx_search_number_v2",
    "idx_search_quantity_high",
    "idx_search_quantity_range",
    "idx_search_quantity_v2",
    "idx_search_reference_target_v2",
    "idx_search_reference_v2",
    "idx_search_string_v2",
    "idx_search_token_display_v2",
    "idx_search_token_v2",
    "idx_search_uri_v2",
];

const CURRENT_INLINE_NAMES: [&str; 3] = [
    "idx_search_composite",
    "idx_search_composite_slot_probe",
    "idx_search_resource",
];

const CURRENT_CONTAINED_NAMES: [&str; 3] = [
    "idx_search_contained",
    "idx_search_contained_composite_slot_probe",
    "idx_search_contained_resource",
];

fn expected_inline_names() -> Vec<String> {
    let mut names = vec!["_id_".to_string()];
    names.extend(CURRENT_INLINE_NAMES.map(String::from));
    names.sort();
    names
}

fn expected_contained_names() -> Vec<String> {
    let mut names = vec!["_id_".to_string()];
    names.extend(CURRENT_CONTAINED_NAMES.map(String::from));
    names.sort();
    names
}

fn expected_current_names() -> Vec<String> {
    let mut all: Vec<String> = CURRENT_BACKGROUND_NAMES
        .iter()
        .map(|s| s.to_string())
        .collect();
    all.extend(expected_inline_names());
    all.sort();
    all
}

/// An `IndexModel` for the generation-2 partial index over contained rows on
/// `search_index` (`idx_search_contained`, superseded by #1160), built the
/// way pre-generation-3 binaries built it — mirrors [`seed_generation1_indexes`]
/// but for the single contained-rows index rather than the nine value
/// indexes. Used to stage a generation-2 database for the migration test.
fn superseded_contained_spec_model() -> mongodb::IndexModel {
    let keys = doc! {
        "tenant_id": 1_i32,
        "contained_type": 1_i32,
        "is_contained": 1_i32,
        "param_name": 1_i32,
        "resource_type": 1_i32,
        "resource_id": 1_i32,
        "contained_local_id": 1_i32,
    };
    let options = mongodb::options::IndexOptions::builder()
        .name(Some("idx_search_contained".to_string()))
        .partial_filter_expression(Some(doc! { "is_contained": true }))
        .build();
    mongodb::IndexModel::builder()
        .keys(keys)
        .options(Some(options))
        .build()
}

async fn boot_with_mode(
    connection_string: &str,
    database_name: &str,
    mode: IndexBuildMode,
) -> MongoBackend {
    // Full registry (not just the minimal embedded fallback), so ordinary
    // resource-level search parameters like `Patient.gender` are active for
    // the builder tests that search after boot.
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"));
    let backend = MongoBackend::new(MongoBackendConfig {
        connection_string: connection_string.to_string(),
        database_name: database_name.to_string(),
        index_build: mode,
        max_connections: Some(TEST_BACKEND_MAX_POOL),
        data_dir,
        ..Default::default()
    })
    .unwrap();
    backend.initialize().await.expect("boot");
    backend
}

#[tokio::test]
async fn mongodb_integration_builder_fresh_database_ends_with_generation2_set() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_fresh");
    let backend = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    let outcome = backend
        .wait_for_search_index_build()
        .await
        .expect("builder ran");
    match outcome {
        BuildOutcome::Built { created, dropped } => {
            let mut created = created;
            created.sort();
            assert_eq!(created, CURRENT_BACKGROUND_NAMES.map(String::from).to_vec());
            assert!(
                dropped.is_empty(),
                "nothing to drop on a fresh database: {dropped:?}"
            );
        }
        other => panic!("expected Built, got {other:?}"),
    }
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    assert_eq!(search_index_names(&db).await, expected_current_names());
    // The contained collection's three inline indexes, built by
    // `initialize_schema_async` (Task 3), independent of the builder.
    assert_eq!(
        index_names(&db, "search_index_contained").await,
        expected_contained_names()
    );
    let record = db
        .collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record
            .get_document("search_indexes")
            .unwrap()
            .get_i32("generation"),
        Ok(9)
    );
}

#[tokio::test]
async fn mongodb_integration_builder_upgrades_a_generation1_database_and_drops_v1() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_upgrade");
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    seed_generation1_indexes(&db).await;
    // Some data, so the build has rows to index.
    let staged = boot_with_mode(&cs, &db_name, IndexBuildMode::Off).await;
    let tenant = create_tenant("tenant-builder");
    for i in 0..5 {
        staged
            .seed_create(
                &tenant,
                "Patient",
                json!({ "resourceType": "Patient", "id": format!("p{i}"), "gender": "female" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let backend = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    let outcome = backend
        .wait_for_search_index_build()
        .await
        .expect("builder ran");
    let BuildOutcome::Built { dropped, .. } = outcome else {
        panic!("expected Built, got {outcome:?}")
    };
    let mut dropped = dropped;
    dropped.sort();
    assert_eq!(
        dropped,
        vec![
            "idx_search_date",
            "idx_search_identifier_type",
            "idx_search_number",
            "idx_search_quantity",
            "idx_search_reference",
            "idx_search_string",
            "idx_search_token",
            "idx_search_token_display",
            "idx_search_uri",
        ]
    );
    assert_eq!(search_index_names(&db).await, expected_current_names());
    // Data still searchable on the new indexes.
    let q = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "gender".into(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("female")],
        chain: vec![],
        components: vec![],
    });
    assert_eq!(
        backend
            .search(&tenant, &q)
            .await
            .unwrap()
            .resources
            .items
            .len(),
        5
    );
}

/// #1391: a generation-3 database carries `idx_search_date_v2`, keyed on
/// `value_date` alone. The builder must build `idx_search_date_v3` (and only
/// that), then drop `idx_search_date_v2`, and record the current generation (5).
#[tokio::test]
async fn mongodb_integration_builder_upgrades_a_generation3_database_and_drops_date_v2() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_upgrade_g3");
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    // Generation 4 fully built, then staged back to generation 3: drop the
    // date index and put back the generation-2 one, exactly as it was.
    let first = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    assert!(matches!(
        first.wait_for_search_index_build().await,
        Some(BuildOutcome::Built { .. })
    ));
    let search_index = db.collection::<Document>("search_index");
    search_index.drop_index("idx_search_date_v3").await.unwrap();
    db.run_command(doc! { "createIndexes": "search_index", "indexes": [{
        "key": { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_date": 1, "resource_id": 1 },
        "name": "idx_search_date_v2",
        "partialFilterExpression": { "value_date": { "$exists": true } },
    }]})
    .await
    .unwrap();

    let backend = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    let outcome = backend
        .wait_for_search_index_build()
        .await
        .expect("builder ran");
    assert_eq!(
        outcome,
        BuildOutcome::Built {
            created: vec!["idx_search_date_v3".to_string()],
            dropped: vec!["idx_search_date_v2".to_string()],
        }
    );
    assert_eq!(search_index_names(&db).await, expected_current_names());
    let record = db
        .collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record
            .get_document("search_indexes")
            .unwrap()
            .get_i32("generation"),
        Ok(9)
    );
}

/// #1160: a generation-2 database with contained rows still sitting in
/// `search_index` (`is_contained: true`) must have them moved to
/// `search_index_contained` and the old partial index dropped, whichever
/// mode the builder runs in — this boots `inline`. The own (non-contained)
/// row for the same holder resource must stay in `search_index` untouched.
#[tokio::test]
async fn mongodb_integration_builder_moves_contained_rows_and_drops_the_old_partial_index() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_contained_move");
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    // A generation-2 database: the old partial index and two contained rows
    // written the old way, plus one own row that must stay put.
    let old = superseded_contained_spec_model();
    db.collection::<Document>("search_index")
        .create_index(old)
        .await
        .unwrap();
    db.collection::<Document>("search_index")
        .insert_many(vec![
            doc! { "tenant_id": "t", "resource_type": "Observation", "resource_id": "holder", "param_name": "code", "param_type": "token", "value_token_code": "OUTER" },
            doc! { "tenant_id": "t", "resource_type": "Observation", "resource_id": "holder", "param_name": "name", "param_type": "string", "value_string": "smith", "is_contained": true, "contained_type": "Patient", "contained_local_id": "p" },
            doc! { "tenant_id": "t", "resource_type": "Observation", "resource_id": "holder", "param_name": "gender", "param_type": "token", "value_token_code": "female", "is_contained": true, "contained_type": "Patient", "contained_local_id": "p" },
        ])
        .await
        .unwrap();
    let backend = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    let outcome = backend
        .wait_for_search_index_build()
        .await
        .expect("builder ran");
    let BuildOutcome::Built { dropped, .. } = outcome else {
        panic!("expected Built, got {outcome:?}")
    };
    assert!(
        dropped.contains(&"idx_search_contained".to_string()),
        "{dropped:?}"
    );
    let own = db.collection::<Document>("search_index");
    let contained = db.collection::<Document>("search_index_contained");
    assert_eq!(
        own.count_documents(doc! { "is_contained": true })
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        own.count_documents(doc! { "resource_id": "holder" })
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        contained
            .count_documents(doc! { "resource_id": "holder" })
            .await
            .unwrap(),
        2
    );
    let moved = contained
        .find_one(doc! { "param_name": "name" })
        .await
        .unwrap()
        .unwrap();
    assert!(!moved.contains_key("is_contained"));
    assert_eq!(moved.get_str("contained_local_id"), Ok("p"));
    assert!(
        !search_index_names(&db)
            .await
            .contains(&"idx_search_contained".to_string())
    );
    assert_eq!(
        index_names(&db, "search_index_contained").await,
        expected_contained_names()
    );
    let sv = db
        .collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .unwrap();
    let si = sv.get_document("search_indexes").unwrap();
    assert_eq!(si.get_i32("generation"), Ok(9));
    assert_eq!(si.get_bool("contained_rows_moved"), Ok(true));

    // Second boot: nothing to move, nothing to build.
    let backend = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    assert_eq!(
        backend.wait_for_search_index_build().await,
        Some(BuildOutcome::UpToDate)
    );
    assert_eq!(
        contained
            .count_documents(doc! { "resource_id": "holder" })
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn mongodb_integration_builder_refuses_to_touch_a_conflicting_v2_name() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_conflict");
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    seed_generation1_indexes(&db).await;
    // A person built something under our name with different keys.
    db.run_command(doc! { "createIndexes": "search_index", "indexes": [
        { "key": { "tenant_id": 1, "value_date": 1 }, "name": "idx_search_date_v3" }
    ]})
    .await
    .unwrap();
    // In `inline` mode a failed build fails boot, so the conflict surfaces as
    // the initialize() error rather than through wait_for_search_index_build.
    let backend = MongoBackend::new(MongoBackendConfig {
        connection_string: cs.clone(),
        database_name: db_name.clone(),
        index_build: IndexBuildMode::Inline,
        max_connections: Some(TEST_BACKEND_MAX_POOL),
        ..Default::default()
    })
    .unwrap();
    let err = backend
        .initialize()
        .await
        .expect_err("a conflicting v2 index must fail inline boot");
    let message = format!("{err}");
    assert!(message.contains("idx_search_date_v3"), "{message}");
    let names = search_index_names(&db).await;
    assert!(
        names.contains(&"idx_search_string".to_string()),
        "v1 must be untouched: {names:?}"
    );
    assert!(
        !names.contains(&"idx_search_string_v2".to_string()),
        "nothing must be built: {names:?}"
    );
}

#[tokio::test]
async fn mongodb_integration_builder_off_mode_warns_and_changes_nothing() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_off");
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    seed_generation1_indexes(&db).await;
    let before = search_index_names(&db).await;
    let backend = boot_with_mode(&cs, &db_name, IndexBuildMode::Off).await;
    let outcome = backend
        .wait_for_search_index_build()
        .await
        .expect("builder ran");
    let BuildOutcome::Skipped { missing } = outcome else {
        panic!("expected Skipped, got {outcome:?}")
    };
    let mut missing = missing;
    missing.sort();
    assert_eq!(missing, CURRENT_BACKGROUND_NAMES.map(String::from).to_vec());
    // `off` mode changes nothing about the background (generation-2/v1)
    // indexes the builder is responsible for; the three inline specs are still created by
    // `initialize_schema_async` on every boot regardless of build mode (Task 3).
    let mut expected = before;
    expected.extend(CURRENT_INLINE_NAMES.map(String::from));
    expected.sort();
    assert_eq!(search_index_names(&db).await, expected);
}

/// #1160: `move_contained_rows` runs before the `IndexBuildMode::Off` early
/// return (it is a correctness fix, not an index build — see
/// `mongodb_integration_builder_moves_contained_rows_and_drops_the_old_partial_index`
/// above for the `inline`-mode version), so off mode must still move existing
/// contained rows out of `search_index` into `search_index_contained` — but,
/// matching "off mode changes nothing about indexes; warn only", it must
/// leave the superseded `idx_search_contained` partial index in place.
#[tokio::test]
async fn mongodb_integration_builder_off_mode_moves_contained_rows_but_keeps_the_old_index() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_off_contained");
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    // A generation-2 database: the old partial index and two contained rows
    // written the old way.
    let old = superseded_contained_spec_model();
    db.collection::<Document>("search_index")
        .create_index(old)
        .await
        .unwrap();
    db.collection::<Document>("search_index")
        .insert_many(vec![
            doc! { "tenant_id": "t", "resource_type": "Observation", "resource_id": "holder", "param_name": "name", "param_type": "string", "value_string": "smith", "is_contained": true, "contained_type": "Patient", "contained_local_id": "p" },
            doc! { "tenant_id": "t", "resource_type": "Observation", "resource_id": "holder", "param_name": "gender", "param_type": "token", "value_token_code": "female", "is_contained": true, "contained_type": "Patient", "contained_local_id": "p" },
        ])
        .await
        .unwrap();

    let backend = boot_with_mode(&cs, &db_name, IndexBuildMode::Off).await;
    backend
        .wait_for_search_index_build()
        .await
        .expect("builder ran");

    let own = db.collection::<Document>("search_index");
    let contained = db.collection::<Document>("search_index_contained");
    assert_eq!(
        own.count_documents(doc! { "is_contained": true })
            .await
            .unwrap(),
        0,
        "off mode still runs the contained-row move"
    );
    assert_eq!(
        contained
            .count_documents(doc! { "resource_id": "holder" })
            .await
            .unwrap(),
        2
    );
    let sv = db
        .collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .unwrap();
    let si = sv.get_document("search_indexes").unwrap();
    assert_eq!(si.get_bool("contained_rows_moved"), Ok(true));
    assert!(
        search_index_names(&db)
            .await
            .contains(&"idx_search_contained".to_string()),
        "off mode must not drop the superseded contained index; only warn"
    );
}

/// Off mode inspects and warns; it must never drop a leftover v1 index even
/// though generation 2 is already complete — the exact state after an
/// operator runs the pre-build script by hand and a superseded index happens
/// to survive (or is rebuilt by mistake).
#[tokio::test]
async fn mongodb_integration_builder_off_mode_leaves_leftover_v1_in_place() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_off_leftover");
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    seed_generation1_indexes(&db).await;
    // Generation 2 fully built and v1 dropped.
    let first = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    assert!(matches!(
        first.wait_for_search_index_build().await,
        Some(BuildOutcome::Built { .. })
    ));
    // Re-create exactly one v1 index by hand, with its v1 keys.
    db.run_command(doc! { "createIndexes": "search_index", "indexes": [
        { "key": { "tenant_id": 1, "resource_type": 1, "param_name": 1, "value_string": 1 }, "name": "idx_search_string" }
    ]})
    .await
    .unwrap();
    let backend = boot_with_mode(&cs, &db_name, IndexBuildMode::Off).await;
    let outcome = backend
        .wait_for_search_index_build()
        .await
        .expect("builder ran");
    assert_eq!(outcome, BuildOutcome::Skipped { missing: vec![] });
    let names = search_index_names(&db).await;
    assert!(
        names.contains(&"idx_search_string".to_string()),
        "off mode must not drop a leftover v1 index; only warn: {names:?}"
    );
}

#[tokio::test]
async fn mongodb_integration_builder_second_boot_issues_no_create_indexes() {
    let Some(cs) = shared_mongo::connection_string().await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db_name = build_test_database_name("builder_second_boot");
    let first = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    assert!(matches!(
        first.wait_for_search_index_build().await,
        Some(BuildOutcome::Built { .. })
    ));
    let db = raw_test_client(&cs).await.unwrap().database(&db_name);
    // Profile every command, boot again, then look for createIndexes.
    if db.run_command(doc! { "profile": 2_i32 }).await.is_err() {
        eprintln!("Skipping second-boot assertion: profiling not permitted");
        return;
    }
    let second = boot_with_mode(&cs, &db_name, IndexBuildMode::Inline).await;
    let outcome = second
        .wait_for_search_index_build()
        .await
        .expect("builder ran");
    let _ = db.run_command(doc! { "profile": 0_i32 }).await;
    assert_eq!(outcome, BuildOutcome::UpToDate);

    // Sanity check first, that profiling captured *something* for this boot,
    // before trusting a 0 count below.
    //
    // It cannot be "a createIndexes for one of the always-recreated inline
    // specs" (`idx_search_composite`/`idx_search_resource`): MongoDB elides
    // `createIndexes` from `system.profile` entirely when the requested index
    // already exists with an identical spec — verified directly against this
    // server by issuing the same `createIndexes` twice and observing only the
    // first call profiled. Since those inline specs are themselves unchanged
    // on the second boot, they are no-ops too and would *never* produce a
    // profiler entry, making that check trivially fail under correct
    // behavior. Use the builder's own `listIndexes` (with
    // `includeBuildUUIDs`) instead: `inspect()` always runs at least once per
    // `SearchIndexBuilder::run()`, so it reliably fires every boot regardless
    // of outcome.
    let profiling_worked = db
        .collection::<Document>("system.profile")
        .count_documents(doc! { "command.listIndexes": "search_index" })
        .await
        .unwrap();
    assert!(
        profiling_worked >= 1,
        "profiling captured nothing for the second boot (no listIndexes entry on \
         search_index); this assertion cannot be trusted until profiling is confirmed working"
    );

    let background_created = db
        .collection::<Document>("system.profile")
        .count_documents(doc! {
            "command.createIndexes": "search_index",
            "command.indexes.name": { "$regex": "_v2$|_v3$|^idx_search_contained$" },
        })
        .await
        .unwrap();
    assert_eq!(
        background_created, 0,
        "second boot must not issue createIndexes for any generation-2/-4 search_index index"
    );
}

/// Every `search_index` operation a value-filtered search issues must be a
/// covered index scan on a generation-2 index: `docsExamined == 0`.
async fn assert_search_index_ops_are_covered(
    db: &mongodb::Database,
    search: impl std::future::Future<Output = ()>,
    expected_indexes: &[&str],
) {
    use futures::stream::TryStreamExt;

    if db.run_command(doc! { "profile": 2_i32 }).await.is_err() {
        eprintln!("Skipping covered-plan assertion: profiling not permitted");
        search.await;
        return;
    }
    search.await;
    let _ = db.run_command(doc! { "profile": 0_i32 }).await;
    let ns = format!("{}.search_index", db.name());
    let ops: Vec<Document> = db
        .collection::<Document>("system.profile")
        .find(doc! { "ns": &ns, "op": { "$in": ["query", "command"] } })
        .await
        .unwrap()
        .try_collect::<Vec<Document>>()
        .await
        .unwrap();
    assert!(
        !ops.is_empty(),
        "expected at least one profiled operation on {ns}"
    );
    for op in &ops {
        // Aggregate profiler entries omit execStats on some MongoDB versions.
        // Explain the actual command to inspect the winning source plan. A
        // resource join may legitimately fetch resources; the search-index
        // source itself must still be covered by the expected value index.
        let command = op
            .get_document("command")
            .expect("profile must include command");
        let inner = command_for_explain(command);
        let explain = db
            .run_command(doc! {
                "explain": inner, "verbosity": "executionStats",
            })
            .await
            .expect("explain captured search-index command");
        let source = explain
            .get_array("stages")
            .ok()
            .and_then(|stages| {
                stages
                    .iter()
                    .find_map(|stage| stage.as_document()?.get_document("$cursor").ok())
            })
            .unwrap_or(&explain);
        let stats = source
            .get_document("executionStats")
            .expect("source execution statistics");
        let docs_examined = stats
            .get_i64("totalDocsExamined")
            .or_else(|_| stats.get_i32("totalDocsExamined").map(i64::from))
            .unwrap();
        assert_eq!(
            docs_examined, 0,
            "search-index source is not covered: {source:?}"
        );
        let winning_plan = source
            .get_document("queryPlanner")
            .unwrap()
            .get_document("winningPlan")
            .unwrap();
        let mut indexes = Vec::new();
        collect_index_names(winning_plan, &mut indexes);
        assert!(
            indexes
                .iter()
                .any(|name| expected_indexes.contains(&name.as_str())),
            "wrong winning index: expected one of {expected_indexes:?}, got {indexes:?}"
        );
    }
}

/// #1391: date rows are ranges `[value_date, value_date_end)`, so a date
/// search bounds `value_date`, `value_date_end`, or both. Every prefix shape
/// (`ge`, `le` and `ne` included) and a comma list must still be a covered
/// scan. #2601: a search bounded only on the range end (`gt`, and one arm of
/// `ge`/`ne`) is served by `idx_search_date_end`; the others by
/// `idx_search_date_v3`. Both carry `value_date`, `value_date_end` and the id.
#[tokio::test]
async fn mongodb_integration_date_range_search_is_a_covered_date_scan() {
    let Some(backend) = create_backend_with_stable_probes("covered_date").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-covered-date");
    for i in 0..20 {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": format!("o{i}"), "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "8302-2" }] },
                    "effectiveDateTime": format!("2016-01-{:02}", i + 1)
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    // `gt` bounds only the end, `eq` and `eb` both ends, and `ge`, `le`, `ne`
    // have two alternatives, which are sent as an `$or` at the top of the
    // filter so that each arm is a covered scan too. Comma lists ride the
    // same top-level `$or`.
    const DATE_INDEXES: [&str; 2] = ["idx_search_date_v3", "idx_search_date_end"];
    for (value, expected, expected_indexes) in [
        ("gt2016-01-10", 10, &["idx_search_date_end"][..]),
        ("2016-01-10", 1, &["idx_search_date_v3"][..]),
        ("eb2016-01-10", 9, &["idx_search_date_v3"][..]),
        // `le` is start-bounded: its root `$or` stays hinted to the v3 index.
        ("le2016-01-10", 10, &["idx_search_date_v3"][..]),
        // `ge` and `ne` (and a comma list holding one) run unhinted: the
        // planner picks either date index for each arm.
        ("ge2016-01-10", 11, &DATE_INDEXES[..]),
        ("ne2016-01-10", 19, &DATE_INDEXES[..]),
        ("ge2016-01-19,lt2016-01-03", 4, &DATE_INDEXES[..]),
    ] {
        let values: Vec<SearchValue> = value.split(',').map(SearchValue::parse).collect();
        let q = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "date".into(),
            param_type: SearchParamType::Date,
            modifier: None,
            values,
            chain: vec![],
            components: vec![],
        });
        // Each search is profiled on its own: the helper reads every
        // `search_index` op in `system.profile`, so clear it between runs.
        let _ = db.run_command(doc! { "profile": 0_i32 }).await;
        let _ = db.collection::<Document>("system.profile").drop().await;
        assert_search_index_ops_are_covered(
            &db,
            async {
                let r = backend.search(&tenant, &q).await.unwrap();
                assert_eq!(r.resources.items.len(), expected, "date={value}");
            },
            expected_indexes,
        )
        .await;
    }
}

/// #2730: both value-led quantity indexes are partial on
/// `value_quantity_value` existing, so a group that bounds only the high end
/// (`gt`, `ge`, `eb`) carries a non-null guard on it; `eq` states both bounds
/// on both ends. On a selective fixture, every unhinted quantity command a
/// search sends must win with an index scan on a quantity index (either one),
/// and for `eq` that scan bounds one quantity field on both sides. Only the
/// winning plans are read, never the rejected ones.
#[tokio::test]
async fn mongodb_integration_quantity_search_keeps_quantity_index_access() {
    use futures::stream::TryStreamExt;

    let Some(backend) = create_backend_with_stable_probes("quantity_index_access").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-quantity-index-access");
    for (id, value) in [("obs-q-0", 0.0), ("obs-q-500", 500.0), ("obs-q-999", 999.0)] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": id, "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7" }] },
                    "valueQuantity": {
                        "value": value, "unit": "kg",
                        "system": "http://unitsofmeasure.org", "code": "kg"
                    }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    // 20,000 point rows over 1,000 distinct values, 20 per value, so each
    // search below matches about 0.1% of the parameter's rows. The synthetic
    // ids are not live resources: they drop out at the resource fetch.
    let synthetic: Vec<Document> = (0..20_000_i32)
        .map(|n| {
            let value = f64::from(n % 1000);
            doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": "Observation",
                "resource_id": format!("syn-q-{n}"),
                "param_name": "value-quantity",
                "param_url": "http://hl7.org/fhir/SearchParameter/Observation-value-quantity",
                "value_quantity_value": value,
                "value_quantity_high": value,
                "value_quantity_unit": "kg",
                "value_quantity_system": "http://unitsofmeasure.org",
            }
        })
        .collect();
    db.collection::<Document>("search_index")
        .insert_many(synthetic)
        .await
        .expect("failed to insert synthetic search_index quantity rows");
    let build_info = db.run_command(doc! { "buildInfo": 1_i32 }).await.unwrap();
    let version = build_info.get_str("version").unwrap_or("unknown");
    eprintln!("quantity index access: MongoDB {version}");

    for (value, expected, two_sided) in [
        ("gt998", "obs-q-999", false),
        ("ge999", "obs-q-999", false),
        ("eb1", "obs-q-0", false),
        ("eq500", "obs-q-500", true),
    ] {
        let q = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "value-quantity".into(),
            param_type: SearchParamType::Quantity,
            modifier: None,
            values: vec![SearchValue::parse(value)],
            chain: vec![],
            components: vec![],
        });
        // Results first, so a server that refuses profiling still checks them.
        let ids: Vec<String> = backend
            .search(&tenant, &q)
            .await
            .unwrap()
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        assert_eq!(ids, vec![expected.to_string()], "value-quantity={value}");

        let _ = db.run_command(doc! { "profile": 0_i32 }).await;
        let _ = db.collection::<Document>("system.profile").drop().await;
        if db.run_command(doc! { "profile": 2_i32 }).await.is_err() {
            eprintln!("Skipping quantity winning-plan assertions: profiling not permitted");
            return;
        }
        backend.search(&tenant, &q).await.unwrap();
        let _ = db.run_command(doc! { "profile": 0_i32 }).await;
        let ns = format!("{}.search_index", db.name());
        let ops: Vec<Document> = db
            .collection::<Document>("system.profile")
            .find(doc! { "ns": &ns, "op": { "$in": ["query", "command"] } })
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let mut checked = 0;
        for op in &ops {
            let command = op
                .get_document("command")
                .expect("profile must include command");
            let explainable = ["find", "aggregate", "distinct"]
                .into_iter()
                .any(|name| command.contains_key(name));
            if !explainable
                || command.contains_key("hint")
                || !command.to_string().contains("value_quantity_")
            {
                continue;
            }
            let explain = db
                .run_command(doc! {
                    "explain": command_for_explain(command), "verbosity": "queryPlanner",
                })
                .await
                .expect("explain captured quantity command");
            for plan in winning_plans(&explain) {
                let mut scans = Vec::new();
                plan_ixscans(plan, &mut scans);
                scans.retain(|scan| {
                    matches!(
                        scan.get_str("indexName"),
                        Ok("idx_search_quantity_v2" | "idx_search_quantity_high")
                    )
                });
                assert!(
                    !scans.is_empty(),
                    "{value} (MongoDB {version}): winning plan has no quantity IXSCAN: {plan:?}"
                );
                if two_sided {
                    assert!(
                        scans.iter().any(|scan| bounds_both_sides(scan)),
                        "{value} (MongoDB {version}): no quantity field is bounded on both \
                         sides: {plan:?}"
                    );
                }
            }
            checked += 1;
        }
        assert!(
            checked > 0,
            "{value}: no unhinted quantity command on {ns} was profiled: {ops:?}"
        );
    }
}

/// The winning plans of one explain reply: `queryPlanner.winningPlan` of the
/// command's source (an aggregate's `$cursor` stage, or the reply itself), or
/// each shard's winning plan on a sharded cluster. Rejected plans are never
/// read. The slot-based engine nests the plan tree under `queryPlan`.
fn winning_plans(explain: &Document) -> Vec<&Document> {
    if let Ok(shards) = explain.get_document("shards") {
        return shards
            .values()
            .filter_map(Bson::as_document)
            .flat_map(winning_plans)
            .collect();
    }
    let source = explain
        .get_array("stages")
        .ok()
        .and_then(|stages| {
            stages
                .iter()
                .find_map(|stage| stage.as_document()?.get_document("$cursor").ok())
        })
        .unwrap_or(explain);
    let winning = source
        .get_document("queryPlanner")
        .and_then(|planner| planner.get_document("winningPlan"))
        .unwrap_or_else(|e| panic!("explain has no winningPlan: {e}: {explain:?}"));
    let plans: Vec<&Document> = match winning.get_array("shards") {
        Ok(shards) => shards
            .iter()
            .filter_map(|shard| shard.as_document()?.get_document("winningPlan").ok())
            .collect(),
        Err(_) => vec![winning],
    };
    plans
        .into_iter()
        .map(|plan| plan.get_document("queryPlan").unwrap_or(plan))
        .collect()
}

/// The `IXSCAN` stages of one winning plan tree, following only its
/// `inputStage`/`inputStages` children.
fn plan_ixscans<'a>(plan: &'a Document, out: &mut Vec<&'a Document>) {
    if plan.get_str("stage") == Ok("IXSCAN") {
        out.push(plan);
    }
    if let Ok(input) = plan.get_document("inputStage") {
        plan_ixscans(input, out);
    }
    if let Ok(inputs) = plan.get_array("inputStages") {
        for input in inputs.iter().filter_map(Bson::as_document) {
            plan_ixscans(input, out);
        }
    }
}

/// Whether an `IXSCAN` bounds a quantity field by one interval with two finite
/// ends, such as `[499.5, 500.5)`.
fn bounds_both_sides(scan: &Document) -> bool {
    let Ok(bounds) = scan.get_document("indexBounds") else {
        return false;
    };
    ["value_quantity_value", "value_quantity_high"]
        .into_iter()
        .any(|field| {
            matches!(
                bounds.get_array(field).map(Vec::as_slice),
                Ok([Bson::String(interval)])
                    if !["inf", "MinKey", "MaxKey"].iter().any(|open| interval.contains(open))
            )
        })
}

/// The ids a `date` search returns, sorted; each inner list is one occurrence
/// of the parameter (`date=a,b&date=c` is `[[a, b], [c]]`).
async fn date_search_ids(
    backend: &MongoBackend,
    tenant: &TenantContext,
    occurrences: &[&str],
) -> Vec<String> {
    let mut q = SearchQuery::new("Observation");
    for occurrence in occurrences {
        q = q.with_parameter(SearchParameter {
            name: "date".into(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: occurrence.split(',').map(SearchValue::parse).collect(),
            chain: vec![],
            components: vec![],
        });
    }
    let mut ids: Vec<String> = backend
        .search(tenant, &q)
        .await
        .unwrap()
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect();
    ids.sort();
    ids
}

/// #1391: `ge`, `le` and `ne` moved their `$or` to the top of the filter to
/// be covered scans. That must not change what a comma list (OR) or a
/// repeated parameter (AND) return, nor how a Period is read.
#[tokio::test]
async fn mongodb_integration_date_or_and_semantics_survive_top_level_or() {
    let Some(backend) = create_backend_with_full_registry("date_or_and").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-date-or-and");
    for year in 2015..=2022 {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": format!("y{year}"), "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "8302-2" }] },
                    "effectiveDateTime": year.to_string()
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    // A Period from mid-2019 to March 2020: in neither year, over both.
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "period", "status": "final",
                "code": { "coding": [{ "system": "http://loinc.org", "code": "8302-2" }] },
                "effectivePeriod": { "start": "2019-06", "end": "2020-03" }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let ids = |list: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = list.iter().map(|s| s.to_string()).collect();
        v.sort();
        v
    };
    let ge2020_or_lt2019 = ids(&[
        "y2015", "y2016", "y2017", "y2018", "y2020", "y2021", "y2022",
    ]);
    // A comma list is an OR, in either order.
    assert_eq!(
        date_search_ids(&backend, &tenant, &["ge2020,lt2019"]).await,
        ge2020_or_lt2019
    );
    assert_eq!(
        date_search_ids(&backend, &tenant, &["lt2019,ge2020"]).await,
        ge2020_or_lt2019
    );
    // Every value of the list is one of the alternatives: `ne2019` or `eq2019`
    // is everything.
    assert_eq!(
        date_search_ids(&backend, &tenant, &["ne2019,2019"])
            .await
            .len(),
        9
    );
    // Repeated parameters are an AND: `ge2018` and `lt2021`.
    assert_eq!(
        date_search_ids(&backend, &tenant, &["ge2018", "lt2021"]).await,
        ids(&["period", "y2018", "y2019", "y2020"])
    );
    // A comma list ANDed with another occurrence.
    assert_eq!(
        date_search_ids(&backend, &tenant, &["ge2020,lt2019", "ne2016"]).await,
        ids(&["y2015", "y2017", "y2018", "y2020", "y2021", "y2022"])
    );
    // The Period alone, per prefix: it is over 2019 and 2020 but neither
    // starts after nor ends before them.
    assert!(
        date_search_ids(&backend, &tenant, &["ge2019"])
            .await
            .contains(&"period".to_string())
    );
    assert!(
        !date_search_ids(&backend, &tenant, &["ge2020"])
            .await
            .contains(&"period".to_string())
    );
    assert!(
        date_search_ids(&backend, &tenant, &["ne2019"])
            .await
            .contains(&"period".to_string())
    );
    assert!(
        !date_search_ids(&backend, &tenant, &["le2019"])
            .await
            .contains(&"period".to_string())
    );
}

/// #1391: a `Period` with an `end` that is not a valid date is dropped whole
/// (the shared extractor's one rule for every backend), never indexed as open
/// above; a readable one keeps the range it names.
#[tokio::test]
async fn mongodb_integration_period_with_unreadable_end_is_dropped_not_open() {
    let Some(backend) = create_backend_with_full_registry("date_unreadable_end").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-date-unreadable-end");
    for (id, end) in [
        ("readable", "2020-06-01T10:00:00Z"),
        ("garbage", "not-a-date"),
    ] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": id, "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "8302-2" }] },
                    "effectivePeriod": { "start": "2020-01-01", "end": end }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    // The readable one ends where its text says: inside 2020, after 09:00 that
    // day, not after the next day.
    let eq2020 = date_search_ids(&backend, &tenant, &["2020"]).await;
    assert!(eq2020.contains(&"readable".to_string()), "{eq2020:?}");
    assert!(!eq2020.contains(&"garbage".to_string()), "{eq2020:?}");
    assert_eq!(
        date_search_ids(&backend, &tenant, &["gt2020-06-01T09:00:00Z"])
            .await
            .into_iter()
            .filter(|id| id == "readable")
            .count(),
        1
    );
    assert!(
        !date_search_ids(&backend, &tenant, &["gt2020-06-02"])
            .await
            .contains(&"readable".to_string())
    );
    // The unreadable end is not open above, and its Period is not found by
    // its start either.
    assert!(
        date_search_ids(&backend, &tenant, &["gt2030"])
            .await
            .is_empty()
    );
    let lt2021 = date_search_ids(&backend, &tenant, &["lt2021"]).await;
    assert!(lt2021.contains(&"readable".to_string()), "{lt2021:?}");
    assert!(!lt2021.contains(&"garbage".to_string()), "{lt2021:?}");
}

#[tokio::test]
async fn mongodb_integration_bare_token_search_is_a_covered_v2_scan() {
    let Some(backend) = create_backend_with_stable_probes("covered_token").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-covered-token");
    for i in 0..20 {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": format!("o{i}"),
                    "status": if i % 2 == 0 { "final" } else { "preliminary" },
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "8302-2" }] }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    let q = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "status".into(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("final")],
        chain: vec![],
        components: vec![],
    });
    assert_search_index_ops_are_covered(
        &db,
        async {
            let r = backend.search(&tenant, &q).await.unwrap();
            assert_eq!(r.resources.items.len(), 10);
        },
        &["idx_search_token_v2"],
    )
    .await;
}

/// Controller finding: `?gender:missing=false` used to be served by
/// `matching_resource_ids_complement_only`'s envelope-only presence filter
/// (`{tenant_id, resource_type, param_name}`), which no generation-2
/// partial index has a prefix for (every partial index also requires its
/// value field to exist), so the planner fell back to a full scan of the
/// whole `(tenant, type)` slice on `idx_search_composite`. Adding the
/// `value_token_code: {"$ne": null}` conjunct (`missing_presence_filter`)
/// lets it use `idx_search_token_v2`'s partial filter instead, and since
/// `distinct_resource_ids` reads only `resource_id` — the index's trailing
/// key — the scan is fully covered.
#[tokio::test]
async fn mongodb_integration_missing_false_search_is_a_covered_v2_scan() {
    let Some(backend) = create_backend_with_stable_probes("missing_false").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-missing-false");
    for i in 0..20 {
        let mut resource = json!({
            "resourceType": "Patient", "id": format!("p{i}"),
        });
        if i % 2 == 0 {
            resource["gender"] = json!("male");
        }
        backend
            .seed_create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
    }
    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    let q = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "gender".into(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Missing),
        values: vec![SearchValue::eq("false")],
        chain: vec![],
        components: vec![],
    });
    assert_search_index_ops_are_covered(
        &db,
        async {
            let r = backend.search(&tenant, &q).await.unwrap();
            assert_eq!(r.resources.items.len(), 10);
        },
        &["idx_search_token_v2"],
    )
    .await;
}

// ============================================================================
// Composite Search Parameter Tests (#1206)
// ============================================================================
//
// Composite rows are stored one `search_index` document per component value,
// sharing `param_name` = the composite's own code plus a `composite_group`
// (the base-instance index) -- the same layout SQLite queries
// (`sqlite_tests.rs`'s `code_value_quantity_query`/`test_composite_search_basic`
// are the reference). These tests build the `SearchParameter` directly with
// explicit `components`, mirroring the REST layer's registry-driven wiring,
// so they need `create_backend_with_full_registry` only to make sure the
// *extractor* decomposes composites into per-component rows the same way the
// real R4 registry does on write.

/// Both index collections retain the token component position for a registered
/// token + token composite. Ordinary token rows have no composite slot.
#[tokio::test]
async fn mongodb_integration_composite_slots_written_to_both_index_collections() {
    let Some(backend) = create_backend_with_full_registry("composite_slots").await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-composite-slots");
    let observation = json!({
        "resourceType": "Observation",
        "id": "own",
        "status": "final",
        "code": {"coding": [{"system": "http://example.org/code", "code": "A"}]},
        "valueCodeableConcept": {
            "coding": [{"system": "http://example.org/value", "code": "B"}]
        }
    });
    backend
        .create(
            &tenant,
            "Observation",
            observation.clone(),
            FhirVersion::default(),
        )
        .await
        .expect("seed top-level Observation");
    let mut contained_observation = observation;
    contained_observation["id"] = json!("inside");
    backend
        .create(
            &tenant,
            "DiagnosticReport",
            json!({
                "resourceType": "DiagnosticReport",
                "id": "holder",
                "status": "final",
                "code": {"text": "panel"},
                "contained": [contained_observation]
            }),
            FhirVersion::default(),
        )
        .await
        .expect("seed contained Observation");

    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    for (collection, resource_type, resource_id) in [
        ("search_index", "Observation", "own"),
        ("search_index_contained", "DiagnosticReport", "holder"),
    ] {
        let index = db.collection::<Document>(collection);
        let mut filter = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
            "resource_id": resource_id,
            "param_name": "code-value-concept",
        };
        if collection == "search_index_contained" {
            filter.insert("contained_type", "Observation");
            filter.insert("contained_local_id", "inside");
        }
        assert_eq!(
            index.count_documents(filter.clone()).await.unwrap(),
            2,
            "{collection} must have exactly two code-value-concept rows"
        );
        for (code, slot) in [("A", 1), ("B", 2)] {
            let mut component_filter = filter.clone();
            component_filter.insert("value_token_code", code);
            let row = index
                .find_one(component_filter)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("missing {code} row in {collection}"));
            assert_eq!(row.get_i32("composite_group"), Ok(0));
            assert_eq!(row.get_i32("composite_slot"), Ok(slot));
        }

        filter.insert("param_name", "code");
        let ordinary = index
            .find_one(filter)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("missing ordinary code row in {collection}"));
        assert!(!ordinary.contains_key("composite_slot"));
    }
}

/// Builds a `code-value-quantity` composite query with the component types
/// the registry supplies for `Observation` (Token code, Quantity value).
fn code_value_quantity_query(value: &str) -> SearchQuery {
    code_value_quantity_query_values(&[value])
}

/// Same as [`code_value_quantity_query`] but with multiple OR'd composite
/// values — the REST layer (`search_query_builder.rs`'s
/// `split_unescaped_commas`) splits a comma-separated composite query into
/// separate `SearchValue` entries *before* it reaches storage, so a
/// persistence-layer comma-OR test must build `values` the same way rather
/// than pass one string containing a literal `,` (which would instead be
/// mistaken for an extra `$`-separated component here).
fn code_value_quantity_query_values(values: &[&str]) -> SearchQuery {
    SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code-value-quantity".to_string(),
        param_type: SearchParamType::Composite,
        modifier: None,
        values: values.iter().map(|v| SearchValue::eq(*v)).collect(),
        chain: vec![],
        components: vec![
            CompositeSearchComponent {
                param_type: SearchParamType::Token,
                param_name: "code".to_string(),
            },
            CompositeSearchComponent {
                param_type: SearchParamType::Quantity,
                param_name: "value-quantity".to_string(),
            },
        ],
    })
}

/// Builds a `component-code-value-quantity` composite query (blood-pressure
/// style panels, where each vital sign lives in its own `component` entry
/// and hence its own `composite_group`).
fn component_code_value_quantity_query(value: &str) -> SearchQuery {
    SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "component-code-value-quantity".to_string(),
        param_type: SearchParamType::Composite,
        modifier: None,
        values: vec![SearchValue::eq(value)],
        chain: vec![],
        components: vec![
            CompositeSearchComponent {
                param_type: SearchParamType::Token,
                param_name: "component-code".to_string(),
            },
            CompositeSearchComponent {
                param_type: SearchParamType::Quantity,
                param_name: "component-value-quantity".to_string(),
            },
        ],
    })
}

async fn seed_height_weight_observations(backend: &MongoBackend, tenant: &TenantContext) {
    for (id, code, value) in [
        ("height-150", "8302-2", 150.0_f64),
        ("height-170", "8302-2", 170.0_f64),
        ("weight-180", "29463-7", 180.0_f64),
    ] {
        backend
            .seed_create(
                tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": code}]},
                    "valueQuantity": {
                        "value": value,
                        "unit": "cm",
                        "system": "http://unitsofmeasure.org"
                    }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
}

/// Body Height observations at two values plus an unrelated Body Weight:
/// `code-value-quantity` must match only the composite instance where BOTH
/// the code and the quantity threshold are satisfied together, with or
/// without the `system|` qualifier on the token component.
#[tokio::test]
async fn mongodb_integration_composite_quantity_search() {
    let Some(backend) = create_backend_with_full_registry("composite_quantity").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_quantity_search (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-quantity");
    seed_height_weight_observations(&backend, &tenant).await;

    let with_system = backend
        .search(
            &tenant,
            &code_value_quantity_query("http://loinc.org|8302-2$gt160"),
        )
        .await
        .expect("composite search with system|code");
    assert_eq!(
        with_system.resources.items.len(),
        1,
        "only the 170cm height satisfies code=8302-2 AND value>160"
    );
    assert_eq!(with_system.resources.items[0].id(), "height-170");

    let bare_code = backend
        .search(&tenant, &code_value_quantity_query("8302-2$gt160"))
        .await
        .expect("composite search with bare code");
    assert_eq!(
        bare_code.resources.items.len(),
        1,
        "the bare-code form must match the same resource as system|code"
    );
    assert_eq!(bare_code.resources.items[0].id(), "height-170");

    let above_all = backend
        .search(
            &tenant,
            &code_value_quantity_query("http://loinc.org|8302-2$gt200"),
        )
        .await
        .expect("composite search above every height");
    assert!(
        above_all.resources.items.is_empty(),
        "no Body Height exceeds 200"
    );
}

/// A blood-pressure panel where `component[0]` is systolic (8480-6 = 120)
/// and `component[1]` is diastolic (8462-4 = 80): each lives in its own
/// `composite_group`, so a query pairing one component's code with the
/// *other* component's value must not match even though both values exist
/// somewhere on the resource -- this is the regression a non-grouped (plain
/// AND) implementation would get wrong.
#[tokio::test]
async fn mongodb_integration_composite_component_code_value_quantity_respects_group() {
    let Some(backend) = create_backend_with_full_registry("composite_component_bp").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_component_code_value_quantity_respects_group (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-bp");

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "bp-1",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}]},
                "component": [
                    {
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
                        "valueQuantity": {
                            "value": 120,
                            "unit": "mmHg",
                            "system": "http://unitsofmeasure.org"
                        }
                    },
                    {
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}]},
                        "valueQuantity": {
                            "value": 80,
                            "unit": "mmHg",
                            "system": "http://unitsofmeasure.org"
                        }
                    }
                ]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let systolic_match = backend
        .search(
            &tenant,
            &component_code_value_quantity_query("8480-6$gt100"),
        )
        .await
        .expect("systolic composite search");
    assert_eq!(
        systolic_match.resources.items.len(),
        1,
        "systolic 120 > 100 must match code=8480-6"
    );

    let cross_group = backend
        .search(
            &tenant,
            &component_code_value_quantity_query("8462-4$gt100"),
        )
        .await
        .expect("diastolic composite search");
    assert!(
        cross_group.resources.items.is_empty(),
        "8462-4 (diastolic, value 80) must not match value>100 just because the \
         *other* component (systolic, 120) happens to satisfy it -- they are in \
         different composite_group instances"
    );
}

/// Comma-separated composite values are OR'd, same as any other parameter
/// (#1062's semantics, extended to composites).
#[tokio::test]
async fn mongodb_integration_composite_comma_or() {
    let Some(backend) = create_backend_with_full_registry("composite_comma_or").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_comma_or (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-comma-or");
    seed_height_weight_observations(&backend, &tenant).await;

    let query = code_value_quantity_query_values(&[
        "http://loinc.org|8302-2$gt160",
        "http://loinc.org|29463-7$gt170",
    ]);
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("comma-OR composite search");
    assert_eq!(
        result.resources.items.len(),
        2,
        "both the 170cm height and the 180 weight must match the OR'd values"
    );
    let ids: std::collections::HashSet<&str> =
        result.resources.items.iter().map(|r| r.id()).collect();
    assert!(ids.contains("height-170"));
    assert!(ids.contains("weight-180"));
}

/// A composite parameter combined with a plain token parameter, in both
/// directions: intersecting with a matching value keeps the composite's
/// result, intersecting with a non-matching value empties it. Also checks
/// that `search_count` agrees with `search()` on the same query.
#[tokio::test]
async fn mongodb_integration_composite_combined_with_plain_param() {
    let Some(backend) = create_backend_with_full_registry("composite_plus_plain").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_combined_with_plain_param (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-plus-plain");
    seed_height_weight_observations(&backend, &tenant).await;

    let matching_status = SearchParameter {
        name: "status".to_string(),
        param_type: SearchParamType::Token,
        values: vec![SearchValue::eq("final")],
        ..Default::default()
    };
    let query =
        code_value_quantity_query("http://loinc.org|8302-2$gt160").with_parameter(matching_status);
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("composite + matching plain param");
    assert_eq!(result.resources.items.len(), 1);

    let count = backend
        .search_count(&tenant, &query)
        .await
        .expect("search_count for composite + plain param");
    assert_eq!(
        count as usize,
        result.resources.items.len(),
        "search_count must agree with search() on the same query"
    );

    let non_matching_status = SearchParameter {
        name: "status".to_string(),
        param_type: SearchParamType::Token,
        values: vec![SearchValue::eq("cancelled")],
        ..Default::default()
    };
    let empty_query = code_value_quantity_query("http://loinc.org|8302-2$gt160")
        .with_parameter(non_matching_status);
    let empty = backend
        .search(&tenant, &empty_query)
        .await
        .expect("composite + non-matching plain param");
    assert!(
        empty.resources.items.is_empty(),
        "no observation has status=cancelled, so intersecting with it must empty the result"
    );
}

/// A composite value whose `$`-separated part count does not match the
/// parameter's declared component count is a structural error
/// (`SearchError::InvalidComposite`), not a silent empty result or a panic.
#[tokio::test]
async fn mongodb_integration_composite_arity_mismatch_errors() {
    let Some(backend) = create_backend_with_full_registry("composite_arity").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_arity_mismatch_errors (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-arity");

    // "8302-2" has no "$"-separated second part, but the parameter declares
    // two components (code, value-quantity).
    let query = code_value_quantity_query("8302-2");
    let err = backend
        .search(&tenant, &query)
        .await
        .expect_err("arity mismatch must error, not silently empty");
    assert!(
        matches!(
            err,
            StorageError::Search(SearchError::InvalidComposite { .. })
        ),
        "expected InvalidComposite, got {err:?}"
    );
}

// ============================================================================
// #1206 review fixes
// ============================================================================

/// Fix 1 (blocking): a composite quantity component's `ne` must not be
/// satisfied by a *sibling* component's row sharing the same
/// `param_name`/envelope. height-150's own quantity row (value=150) must
/// fail `ne150`; before the fix, height-150's *token* row (which has no
/// `value_quantity_value` field at all) would satisfy an unguarded `$not`
/// and let height-150 through anyway.
#[tokio::test]
async fn mongodb_integration_composite_quantity_ne_excludes_matching_value() {
    let Some(backend) = create_backend_with_full_registry("composite_quantity_ne").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_quantity_ne_excludes_matching_value (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-quantity-ne");
    seed_height_weight_observations(&backend, &tenant).await;

    let result = backend
        .search(
            &tenant,
            &code_value_quantity_query("http://loinc.org|8302-2$ne150"),
        )
        .await
        .expect("composite ne search");
    assert_eq!(
        result.resources.items.len(),
        1,
        "height-150 (value=150) must be excluded by ne150; only height-170 remains"
    );
    assert_eq!(result.resources.items[0].id(), "height-170");
}

/// #1206 follow-up: when every component of a composite value uses the
/// `ne` prefix, MongoDB has no component filter left that is bounded by
/// anything other than "field exists" -- there is no candidate to drive
/// from, and probing an unbounded `ne` arm is itself the hazard this guard
/// exists to avoid (measured: 18.7 minutes over 5.9M keys/docs unbounded on
/// a 228M-row corpus, vs 11ms once bounded to a batch). This must be caught
/// in planning (`composite_driver_probe`) before any row is read, so no
/// seed data is needed. `code-value-quantity`'s components are hand-declared
/// here as two Quantity components (rather than the registry's real
/// Token+Quantity shape) purely to get two `ne`-eligible parts; this
/// backend's only registry lookup for a composite component is for
/// reference-typed components, which neither of these is.
#[tokio::test]
async fn mongodb_integration_composite_all_ne_components_errors() {
    let Some(backend) = create_backend_with_full_registry("composite_all_ne").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_all_ne_components_errors (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-all-ne");

    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code-value-quantity".to_string(),
        param_type: SearchParamType::Composite,
        modifier: None,
        values: vec![SearchValue::eq("ne1$ne2")],
        chain: vec![],
        components: vec![
            CompositeSearchComponent {
                param_type: SearchParamType::Quantity,
                param_name: "value-quantity".to_string(),
            },
            CompositeSearchComponent {
                param_type: SearchParamType::Quantity,
                param_name: "value-quantity-2".to_string(),
            },
        ],
    });

    let err = backend
        .search(&tenant, &query)
        .await
        .expect_err("a composite value with every component 'ne' must error, not silently scan");
    assert!(
        matches!(
            err,
            StorageError::Search(SearchError::InvalidComposite { .. })
        ),
        "expected InvalidComposite, got {err:?}"
    );
}

/// Fix 2 (blocking): `build_search_parameters` (used by `If-None-Exist` and
/// the non-transactional conditional operations) must populate a
/// composite's `components` from the registry, the same way
/// `search_query_builder.rs` does for a REST-originated query -- otherwise
/// `split_composite_value` sees no declared components and 400s with "has
/// no declared components" instead of ever reaching the match/create
/// decision.
#[tokio::test]
async fn mongodb_integration_composite_if_none_exist_resolves_or_creates() {
    let Some(backend) = create_backend_with_full_registry("composite_if_none_exist").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_if_none_exist_resolves_or_creates (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-if-none-exist");
    seed_height_weight_observations(&backend, &tenant).await;

    // $gt160 matches the existing height-170: the conditional create must
    // resolve to it and create nothing.
    let match_entries = vec![BundleEntry {
        criteria: None,
        method: BundleMethod::Post,
        url: "Observation".to_string(),
        resource: Some(json!({
            "resourceType": "Observation",
            "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
            "valueQuantity": {
                "value": 165.0,
                "unit": "cm",
                "system": "http://unitsofmeasure.org"
            }
        })),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some("code-value-quantity=http://loinc.org|8302-2$gt160".to_string()),
        full_url: Some("urn:uuid:should-not-be-created".to_string()),
    }];
    let Some(match_result) = process_transaction_or_skip(
        &backend,
        &tenant,
        match_entries,
        "mongodb_integration_composite_if_none_exist_resolves_or_creates/match",
    )
    .await
    else {
        return;
    };
    assert_eq!(
        match_result.entries[0].status, 200,
        "the composite ifNoneExist match must be answered, not duplicated"
    );
    assert_eq!(match_result.entries[0].effect, BundleEntryEffect::NoOp);
    let matched = match_result.entries[0]
        .resource
        .as_ref()
        .expect("matched resource is echoed");
    assert_eq!(matched["id"], json!("height-170"));

    // $gt300 matches nothing: the conditional create must actually create.
    let create_entries = vec![BundleEntry {
        criteria: None,
        method: BundleMethod::Post,
        url: "Observation".to_string(),
        resource: Some(json!({
            "resourceType": "Observation",
            "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
            "valueQuantity": {
                "value": 310.0,
                "unit": "cm",
                "system": "http://unitsofmeasure.org"
            }
        })),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some("code-value-quantity=http://loinc.org|8302-2$gt300".to_string()),
        full_url: Some("urn:uuid:should-be-created".to_string()),
    }];
    let Some(create_result) = process_transaction_or_skip(
        &backend,
        &tenant,
        create_entries,
        "mongodb_integration_composite_if_none_exist_resolves_or_creates/create",
    )
    .await
    else {
        return;
    };
    assert_eq!(create_result.entries[0].status, 201);
    assert_eq!(create_result.entries[0].effect, BundleEntryEffect::Created);
}

/// Fix 2, non-transactional path: `conditional_create` routes through
/// `find_matching_resources` -> `build_search_parameters`, the same
/// function the transactional ifNoneExist matcher (`storage.rs`) calls, so
/// this exercises the same fix outside a transaction/session.
#[tokio::test]
async fn mongodb_integration_composite_conditional_create_matches_existing() {
    let Some(backend) = create_backend_with_full_registry("composite_conditional_create").await
    else {
        eprintln!(
            "Skipping mongodb_integration_composite_conditional_create_matches_existing (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-conditional-create");
    seed_height_weight_observations(&backend, &tenant).await;

    let result = backend
        .conditional_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                "valueQuantity": {
                    "value": 165.0,
                    "unit": "cm",
                    "system": "http://unitsofmeasure.org"
                }
            }),
            "code-value-quantity=http://loinc.org|8302-2$gt160",
            FhirVersion::default(),
        )
        .await
        .expect("conditional_create with a composite search_params string must not 400");

    match result {
        ConditionalCreateResult::Exists(existing) => {
            assert_eq!(existing.id(), "height-170");
        }
        other => panic!("expected Exists(height-170), got {other:?}"),
    }
}

/// A supported token + quantity composite applies to contained resources
/// under `_contained=both`, including the count path.
#[tokio::test]
async fn mongodb_integration_contained_matches_composite_parameter() {
    use helios_persistence::types::ContainedMode;

    let Some(backend) = create_backend_with_full_registry("contained_composite").await else {
        eprintln!(
            "Skipping mongodb_integration_contained_matches_composite_parameter (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-contained-composite");
    backend
        .seed_create(
            &tenant,
            "DiagnosticReport",
            json!({
                "resourceType": "DiagnosticReport",
                "id": "container",
                "status": "final",
                "code": {"text": "panel"},
                "contained": [{
                    "resourceType": "Observation",
                    "id": "height",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                    "valueQuantity": {"value": 170, "system": "http://unitsofmeasure.org", "code": "cm"}
                }]
            }),
            FhirVersion::default(),
        )
        .await
        .expect("seed contained height");

    let mut query = code_value_quantity_query("http://loinc.org|8302-2$gt150");
    query.contained = ContainedMode::Both;

    let found = backend
        .search(&tenant, &query)
        .await
        .expect("supported composite under _contained=both");
    assert_eq!(found.resources.items.len(), 1);
    assert_eq!(found.resources.items[0].id(), "container");

    let count = backend
        .search_count(&tenant, &query)
        .await
        .expect("count supported composite under _contained=both");
    assert_eq!(count, 1);
}

/// Fix 5 test gap: `:not` on a composite parameter must be rejected by
/// `validate_query_support`, not reach the composite builder (there is no
/// defined composite semantics for "no value of the parameter matches").
#[tokio::test]
async fn mongodb_integration_composite_not_modifier_rejected() {
    let Some(backend) = create_backend_with_full_registry("composite_not_modifier").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_not_modifier_rejected (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-not");

    let mut query = code_value_quantity_query("http://loinc.org|8302-2$gt150");
    query.parameters[0].modifier = Some(SearchModifier::Not);

    let err = backend
        .search(&tenant, &query)
        .await
        .expect_err(":not on a composite must be rejected");
    assert!(
        matches!(
            err,
            StorageError::Search(SearchError::UnsupportedModifier { .. })
        ),
        "expected UnsupportedModifier, got {err:?}"
    );
}

/// Fix 5 test gap: tenant isolation. Composite rows are scoped by
/// `tenant_id` exactly like every other `search_index` row, but this pins
/// it explicitly for the composite path specifically.
#[tokio::test]
async fn mongodb_integration_composite_tenant_isolation() {
    let Some(backend) = create_backend_with_full_registry("composite_tenant_isolation").await
    else {
        eprintln!(
            "Skipping mongodb_integration_composite_tenant_isolation (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant_a = create_tenant("tenant-composite-iso-a");
    let tenant_b = create_tenant("tenant-composite-iso-b");
    seed_height_weight_observations(&backend, &tenant_a).await;

    let result = backend
        .search(
            &tenant_b,
            &code_value_quantity_query("http://loinc.org|8302-2$gt150"),
        )
        .await
        .expect("composite search must not error across tenants");
    assert!(
        result.resources.items.is_empty(),
        "tenant B must not see tenant A's composite rows"
    );
}

/// Fix 5 test gap: the composite always won the driver probe in
/// `mongodb_integration_composite_combined_with_plain_param` (2 rows vs 3).
/// This second phase adds a `status=amended` observation held by exactly
/// one resource -- fewer rows than either composite component arm -- so the
/// *plain* parameter wins the driver probe this time, and the composite
/// (checked via the grouped pair check regardless of which param drives)
/// must still filter the smaller candidate set correctly. Since #1896 the
/// filter planner makes this choice (`resource_filter_plan` probes every
/// predicate, the composite's chosen arm among them, and drives from the
/// smallest); the collector keeps it for `:missing`/`:not` siblings.
#[tokio::test]
async fn mongodb_integration_composite_combined_with_plain_param_plain_wins_driver() {
    let Some(backend) = create_backend_with_full_registry("composite_plus_plain_driver").await
    else {
        eprintln!(
            "Skipping mongodb_integration_composite_combined_with_plain_param_plain_wins_driver (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-plus-plain-driver");
    seed_height_weight_observations(&backend, &tenant).await;

    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "height-190-amended",
                "status": "amended",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                "valueQuantity": {
                    "value": 190.0,
                    "unit": "cm",
                    "system": "http://unitsofmeasure.org"
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Token arm (code=8302-2): height-150, height-170, height-190-amended = 3.
    // Quantity arm (value>160, shared param_name across every Observation's
    // code-value-quantity rows): height-170, height-190-amended, weight-180
    // = 3. status=amended: exactly 1 -- fewer than either composite arm.
    let amended_status = SearchParameter {
        name: "status".to_string(),
        param_type: SearchParamType::Token,
        values: vec![SearchValue::eq("amended")],
        ..Default::default()
    };
    let query =
        code_value_quantity_query("http://loinc.org|8302-2$gt160").with_parameter(amended_status);
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("composite + plain param where the plain param wins the driver probe");
    assert_eq!(
        result.resources.items.len(),
        1,
        "only height-190-amended has status=amended AND satisfies the composite"
    );
    assert_eq!(result.resources.items[0].id(), "height-190-amended");
}

/// Fix 5 test gap: the quantity component arm must be able to win the
/// driver probe over the token arm (not merely tie or lose), and the result
/// must still be correct when it does. Five observations share
/// code=8302-2 (token arm count 5); only one exceeds the quantity
/// threshold (quantity arm count 1). Since #1896 the planner's bounded arm
/// probe (`composite_predicate`) decides which arm discovers the candidates;
/// the collector's `composite_driver_probe` makes the same choice for
/// `:missing`/`:not` siblings.
#[tokio::test]
async fn mongodb_integration_composite_quantity_arm_wins_driver_probe() {
    let Some(backend) = create_backend_with_full_registry("composite_quantity_arm_driver").await
    else {
        eprintln!(
            "Skipping mongodb_integration_composite_quantity_arm_wins_driver_probe (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-quantity-arm-driver");

    for (id, value) in [
        ("h1", 100.0_f64),
        ("h2", 110.0),
        ("h3", 120.0),
        ("h4", 130.0),
        ("h5", 170.0),
    ] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                    "valueQuantity": {
                        "value": value,
                        "unit": "cm",
                        "system": "http://unitsofmeasure.org"
                    }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let result = backend
        .search(
            &tenant,
            &code_value_quantity_query("http://loinc.org|8302-2$gt160"),
        )
        .await
        .expect("composite search where the quantity arm wins the driver probe");
    assert_eq!(result.resources.items.len(), 1);
    assert_eq!(result.resources.items[0].id(), "h5");
}

/// Fix 5 test gap (multi-batch): the composite's *winning* (driver) arm
/// itself has more than `CANDIDATE_BATCH_SIZE` (512) rows, so the per-batch
/// pair check in `matching_resource_ids` must run more than once to exhaust
/// the driver cursor and accumulate `confirmed` across batches. 600
/// Observations satisfy `$gt160` (the quantity arm, 600 rows) and only 10 do
/// not (the token arm — all 610 share code=8302-2 — therefore loses the
/// driver-probe comparison to the quantity arm's 600, but the quantity arm
/// still exceeds one batch on its own). Seeded via batched transaction
/// Bundles (50 entries per batch, the same shape
/// `mongodb_integration_search_paged_intersection_correctness` uses for its
/// 600-row setup) rather than 610 sequential single creates.
///
/// Since #1896 the plain composite query is served by the filter planner
/// (`CandidateIds`: the quantity arm's 600 rows are within the 10,000-row
/// bound). A `status:not` sibling keeps the candidate collector, which is
/// what accumulates `confirmed` across 512-id batches, so the second query
/// below keeps that path covered.
#[tokio::test]
async fn mongodb_integration_composite_multi_batch_driver_paging() {
    const MATCHING: usize = 600; // 8302-2 @ 170 (satisfies $gt160; exceeds CANDIDATE_BATCH_SIZE)
    const NON_MATCHING: usize = 10; // 8302-2 @ 150 (does not satisfy $gt160)

    let Some(backend) = create_backend_with_full_registry("composite_multi_batch").await else {
        eprintln!(
            "Skipping mongodb_integration_composite_multi_batch_driver_paging (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-composite-multi-batch");

    for chunk_start in (0..MATCHING).step_by(50) {
        let end = (chunk_start + 50).min(MATCHING);
        let entries: Vec<BundleEntry> = (chunk_start..end)
            .map(|i| BundleEntry {
                criteria: None,
                method: BundleMethod::Post,
                url: "Observation".to_string(),
                resource: Some(json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                    "valueQuantity": {
                        "value": 170.0,
                        "unit": "cm",
                        "system": "http://unitsofmeasure.org"
                    }
                })),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: Some(format!("urn:uuid:matching-{i}")),
            })
            .collect();
        let Some(r) = process_transaction_or_skip(
            &backend,
            &tenant,
            entries,
            "mongodb_integration_composite_multi_batch_driver_paging (matching setup)",
        )
        .await
        else {
            return;
        };
        assert!(
            r.entries.iter().all(|e| e.status == 201),
            "matching batch create failed"
        );
    }

    for chunk_start in (0..NON_MATCHING).step_by(10) {
        let end = (chunk_start + 10).min(NON_MATCHING);
        let entries: Vec<BundleEntry> = (chunk_start..end)
            .map(|i| BundleEntry {
                criteria: None,
                method: BundleMethod::Post,
                url: "Observation".to_string(),
                resource: Some(json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                    "valueQuantity": {
                        "value": 150.0,
                        "unit": "cm",
                        "system": "http://unitsofmeasure.org"
                    }
                })),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: Some(format!("urn:uuid:non-matching-{i}")),
            })
            .collect();
        let Some(r) = process_transaction_or_skip(
            &backend,
            &tenant,
            entries,
            "mongodb_integration_composite_multi_batch_driver_paging (non-matching setup)",
        )
        .await
        else {
            return;
        };
        assert!(
            r.entries.iter().all(|e| e.status == 201),
            "non-matching batch create failed"
        );
    }

    let query = code_value_quantity_query("http://loinc.org|8302-2$gt160").with_count(1000);
    let result = backend
        .search(&tenant, &query)
        .await
        .expect("composite search across a driver larger than CANDIDATE_BATCH_SIZE");
    assert_eq!(result.resources.items.len(), MATCHING);

    let count = backend
        .search_count(&tenant, &query)
        .await
        .expect("search_count must agree with search on the same multi-batch query");
    assert_eq!(count as usize, MATCHING);

    // `:not` is a complement the planner leaves to the collector, whose driver
    // cursor reads 600 candidates in two 512-id batches.
    let mut not_cancelled = SearchParameter {
        name: "status".to_string(),
        param_type: SearchParamType::Token,
        values: vec![SearchValue::eq("cancelled")],
        ..Default::default()
    };
    not_cancelled.modifier = Some(SearchModifier::Not);
    let collector_query = query.with_parameter(not_cancelled);
    let result = backend
        .search(&tenant, &collector_query)
        .await
        .expect("collector search across a driver larger than CANDIDATE_BATCH_SIZE");
    assert_eq!(result.resources.items.len(), MATCHING);
    let count = backend
        .search_count(&tenant, &collector_query)
        .await
        .expect("search_count must agree with search on the collector's multi-batch query");
    assert_eq!(count as usize, MATCHING);
}

/// #1394: `ifNoneExist` inside a MongoDB transaction with search offloaded
/// goes through the shared conditional builder, exactly like `If-None-Exist`
/// on the resource endpoint. The scan only evaluates `_id`, `_lastUpdated`
/// and plain `identifier` values against the raw `resources` documents; every
/// other shape is rejected, never silently ignored or silently unmatched.
///
/// All tests below run on an offloaded backend against the harness's own
/// single-node replica-set container, so multi-document transactions really
/// execute (see [`process_transaction_or_skip`]).
/// Builds an offloaded backend: no `search_index` rows, so the in-transaction
/// resolver takes the raw-document scan.
async fn i1394r1_offloaded_backend(test_name: &str) -> Option<MongoBackend> {
    create_backend_with_search_offloaded(test_name, true).await
}

fn i1394r1_tenant(label: &str) -> TenantContext {
    create_tenant(&format!("i1394r1-{label}"))
}

fn i1394r1_patient(family: &str, identifier_value: &str) -> serde_json::Value {
    json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://example.org/mrn", "value": identifier_value}],
        "name": [{"family": family}]
    })
}

fn i1394r1_create_entry(family: &str, identifier_value: &str, criteria: &str) -> BundleEntry {
    BundleEntry {
        criteria: None,
        method: BundleMethod::Post,
        url: "Patient".to_string(),
        resource: Some(i1394r1_patient(family, identifier_value)),
        if_match: None,
        if_none_match: None,
        if_none_exist: Some(criteria.to_string()),
        full_url: Some(format!("urn:uuid:i1394r1-{family}")),
    }
}

async fn i1394r1_seed(
    backend: &MongoBackend,
    tenant: &TenantContext,
    family: &str,
    identifier_value: &str,
) {
    backend
        .seed_create(
            tenant,
            "Patient",
            i1394r1_patient(family, identifier_value),
            FhirVersion::default(),
        )
        .await
        .expect("seed patient");
}

async fn i1394r1_patient_count(backend: &MongoBackend, tenant: &TenantContext) -> u64 {
    // `count` reads the raw `resources` documents; `search` would consult the
    // local `search_index`, which stays empty when search is offloaded.
    backend
        .count(tenant, Some("Patient"))
        .await
        .expect("count patients")
}

/// A `_lastUpdated` criterion with a future prefix matches nothing, so the
/// entry is created. Before the fix the scan silently ignored `_lastUpdated`,
/// matched the whole type and answered 200 without creating.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_prefixed_last_updated_creates() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_last_updated").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_prefixed_last_updated_creates (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("last-updated");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![i1394r1_create_entry(
            "New",
            "MRN-NEW-1",
            "_lastUpdated=ge9999-01-01",
        )],
        "i1394r1_offloaded_if_none_exist_prefixed_last_updated_creates",
    )
    .await
    else {
        return;
    };
    assert_eq!(result.entries[0].status, 201);
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 2);
}

/// An OR-list over `identifier` matches when any alternative does, so the
/// entry is answered from the match. Before the fix the raw comma string
/// matched nothing and the entry was duplicated.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_identifier_or_list_matches() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_or_list").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_identifier_or_list_matches (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("or-list");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![i1394r1_create_entry(
            "Duplicate",
            "MRN-OTHER",
            "identifier=MRN-BASE-1,OTHER",
        )],
        "i1394r1_offloaded_if_none_exist_identifier_or_list_matches",
    )
    .await
    else {
        return;
    };
    assert_eq!(result.entries[0].status, 200);
    assert_eq!(result.entries[0].effect, BundleEntryEffect::NoOp);
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// A system-less `|code` criterion matches an identifier carrying any system,
/// so the entry is answered from the seeded match instead of being created.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_identifier_any_system_matches() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_any_system").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_identifier_any_system_matches (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("any-system");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![i1394r1_create_entry(
            "Duplicate",
            "MRN-OTHER",
            "identifier=|MRN-BASE-1",
        )],
        "i1394r1_offloaded_if_none_exist_identifier_any_system_matches",
    )
    .await
    else {
        return;
    };
    assert_eq!(result.entries[0].status, 200);
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// An unknown parameter rolls the bundle back instead of being ignored.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_unknown_parameter_fails() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_unknown").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_unknown_parameter_fails (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("unknown");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let err = backend
        .process_transaction(
            &tenant,
            vec![i1394r1_create_entry("New", "MRN-NEW-1", "nickname=Seeded")],
            FhirVersion::default(),
        )
        .await
        .expect_err("an unknown ifNoneExist parameter must fail the bundle");
    assert!(
        matches!(err, TransactionError::BundleError { index: 0, .. }),
        "the failure must surface as a BundleError at entry 0, got: {err}"
    );
    assert!(
        err.to_string().contains("'nickname'"),
        "the error must name the parameter, got: {err}"
    );
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// A modifier the raw scan cannot evaluate rolls the bundle back. A bare
/// modifier on `identifier` is rejected by the shared builder with the same
/// rule direct search applies.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_modifier_fails() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_modifier").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_modifier_fails (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("modifier");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let err = backend
        .process_transaction(
            &tenant,
            vec![i1394r1_create_entry(
                "New",
                "MRN-NEW-1",
                "identifier:missing=true",
            )],
            FhirVersion::default(),
        )
        .await
        .expect_err("an unscoped :missing modifier must fail the bundle");
    assert!(
        matches!(err, TransactionError::BundleError { index: 0, .. }),
        "the failure must surface as a BundleError at entry 0, got: {err}"
    );
    assert!(
        err.to_string()
            .contains("unsupported modifier 'missing' for parameter type 'token'"),
        "the error must name the modifier and parameter type, got: {err}"
    );
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// An empty criterion value rolls the bundle back instead of widening the
/// match to the whole type.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_empty_value_fails() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_empty").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_empty_value_fails (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("empty");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let err = backend
        .process_transaction(
            &tenant,
            vec![i1394r1_create_entry("New", "MRN-NEW-1", "identifier=")],
            FhirVersion::default(),
        )
        .await
        .expect_err("an empty ifNoneExist value must fail the bundle");
    assert!(
        matches!(err, TransactionError::BundleError { index: 0, .. }),
        "the failure must surface as a BundleError at entry 0, got: {err}"
    );
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// Result-shaping parameters are not criteria: with nothing else left there
/// is nothing to match on, and the entry is refused rather than created — as
/// on the endpoint path (#1542).
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_result_only_fails() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_result_only").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_result_only_fails (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("result-only");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let err = backend
        .process_transaction(
            &tenant,
            vec![i1394r1_create_entry("New", "MRN-NEW-1", "_format=json")],
            FhirVersion::default(),
        )
        .await
        .expect_err("an ifNoneExist of only result parameters must fail the bundle");
    assert!(
        matches!(err, TransactionError::BundleError { index: 0, .. }),
        "the failure must surface as a BundleError at entry 0, got: {err}"
    );
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// Repeated parameters AND: both must hold for a match, so a half-matching
/// entry is created.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_repeated_params_and() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_and").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_repeated_params_and (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("and");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![i1394r1_create_entry(
            "New",
            "MRN-NEW-1",
            "identifier=MRN-BASE-1&identifier=MRN-ABSENT",
        )],
        "i1394r1_offloaded_if_none_exist_repeated_params_and",
    )
    .await
    else {
        return;
    };
    assert_eq!(result.entries[0].status, 201);
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 2);
}

/// Positive control: a supported `system|code` identifier criterion matches
/// and the entry is answered from the existing resource.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_identifier_matches() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_identifier").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_identifier_matches (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("identifier");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![i1394r1_create_entry(
            "Duplicate",
            "MRN-OTHER",
            "identifier=http://example.org/mrn|MRN-BASE-1",
        )],
        "i1394r1_offloaded_if_none_exist_identifier_matches",
    )
    .await
    else {
        return;
    };
    assert_eq!(result.entries[0].status, 200);
    assert_eq!(result.entries[0].effect, BundleEntryEffect::NoOp);
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// An invalid `_lastUpdated` value rolls the bundle back with a
/// `BundleError` instead of matching or creating: the date parses nowhere,
/// so nothing is written.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_invalid_last_updated_fails() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_bad_date").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_invalid_last_updated_fails (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("bad-date");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let err = backend
        .process_transaction(
            &tenant,
            vec![i1394r1_create_entry(
                "New",
                "MRN-NEW-1",
                "_lastUpdated=not-a-date",
            )],
            FhirVersion::default(),
        )
        .await
        .expect_err("an invalid _lastUpdated value must fail the bundle");
    assert!(
        matches!(err, TransactionError::BundleError { index: 0, .. }),
        "the failure must surface as a BundleError at entry 0, got: {err}"
    );
    assert!(
        err.to_string().contains("_lastUpdated"),
        "the error must name the parameter, got: {err}"
    );
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// A registered but unevaluatable parameter rolls the bundle back instead of
/// being ignored: `family` never widens into a whole-type match.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_registered_string_fails() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_family").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_registered_string_fails (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("family");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let err = backend
        .process_transaction(
            &tenant,
            vec![i1394r1_create_entry("New", "MRN-NEW-1", "family=Seeded")],
            FhirVersion::default(),
        )
        .await
        .expect_err("a registered but unevaluatable parameter must fail the bundle");
    assert!(
        matches!(err, TransactionError::BundleError { index: 0, .. }),
        "the failure must surface as a BundleError at entry 0, got: {err}"
    );
    assert!(
        err.to_string().contains("'family'"),
        "the error must name the parameter, got: {err}"
    );
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// A `system|` value with an empty code is not a usable identifier criterion,
/// so the bundle rolls back instead of matching or creating.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_identifier_empty_code_fails() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_empty_code").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_identifier_empty_code_fails (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("empty-code");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let err = backend
        .process_transaction(
            &tenant,
            vec![i1394r1_create_entry(
                "New",
                "MRN-NEW-1",
                "identifier=http://example.org/mrn|",
            )],
            FhirVersion::default(),
        )
        .await
        .expect_err("an identifier with an empty code must fail the bundle");
    assert!(
        matches!(err, TransactionError::BundleError { index: 0, .. }),
        "the failure must surface as a BundleError at entry 0, got: {err}"
    );
    assert!(
        err.to_string().contains("'identifier'"),
        "the error must name the parameter, got: {err}"
    );
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// A value with more than one pipe is not a `system|code` pair the raw scan
/// can evaluate, so the bundle rolls back.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_identifier_multi_pipe_fails() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_multi_pipe").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_identifier_multi_pipe_fails (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("multi-pipe");
    i1394r1_seed(&backend, &tenant, "Seeded", "MRN-BASE-1").await;

    let err = backend
        .process_transaction(
            &tenant,
            vec![i1394r1_create_entry("New", "MRN-NEW-1", "identifier=a|b|c")],
            FhirVersion::default(),
        )
        .await
        .expect_err("an identifier with more than one pipe must fail the bundle");
    assert!(
        matches!(err, TransactionError::BundleError { index: 0, .. }),
        "the failure must surface as a BundleError at entry 0, got: {err}"
    );
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// Tenant isolation: an identifier living in another tenant must not
/// suppress a create. The scan filters on `tenant_id`, so the entry in
/// tenant B is created even though tenant A holds the same identifier.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_tenant_isolation_creates() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_tenant_iso").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_tenant_isolation_creates (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant_a = i1394r1_tenant("iso-a");
    let tenant_b = i1394r1_tenant("iso-b");
    i1394r1_seed(&backend, &tenant_a, "Seeded", "MRN-BASE-1").await;

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant_b,
        vec![i1394r1_create_entry(
            "New",
            "MRN-NEW-1",
            "identifier=MRN-BASE-1",
        )],
        "i1394r1_offloaded_if_none_exist_tenant_isolation_creates",
    )
    .await
    else {
        return;
    };
    assert_eq!(result.entries[0].status, 201);
    assert_eq!(i1394r1_patient_count(&backend, &tenant_b).await, 1);
    assert_eq!(i1394r1_patient_count(&backend, &tenant_a).await, 1);
}

/// Read-your-writes: two entries in one bundle, where the second entry's
/// `ifNoneExist` matches the resource the first entry created. The scan
/// runs inside the transaction session, so it sees the pending write and
/// answers the second entry from it instead of creating a duplicate.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_read_your_writes_matches() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_ryw").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_read_your_writes_matches (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("ryw");

    let create = BundleEntry {
        criteria: None,
        method: BundleMethod::Post,
        url: "Patient".to_string(),
        resource: Some(i1394r1_patient("First", "MRN-NEW-1")),
        if_match: None,
        if_none_match: None,
        if_none_exist: None,
        full_url: Some("urn:uuid:i1394r1-ryw-first".to_string()),
    };
    let conditional = i1394r1_create_entry("Second", "MRN-OTHER", "identifier=MRN-NEW-1");

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![create, conditional],
        "i1394r1_offloaded_if_none_exist_read_your_writes_matches",
    )
    .await
    else {
        return;
    };
    assert_eq!(result.entries[0].status, 201);
    assert_eq!(result.entries[1].status, 200);
    assert_eq!(result.entries[1].effect, BundleEntryEffect::NoOp);
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// A comma-separated `_id` list matches when any alternative does: the
/// seeded id is present, so the entry is answered from the match instead
/// of creating a duplicate. `_id` reuses the resource-level predicate
/// direct search builds (`$in`), evaluated against the raw documents.
#[tokio::test]
async fn i1394r1_offloaded_if_none_exist_id_or_list_matches() {
    let Some(backend) = i1394r1_offloaded_backend("i1394r1_id_list").await else {
        eprintln!(
            "Skipping i1394r1_offloaded_if_none_exist_id_or_list_matches (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = i1394r1_tenant("id-list");
    let seeded = backend
        .seed_create(
            &tenant,
            "Patient",
            i1394r1_patient("Seeded", "MRN-BASE-1"),
            FhirVersion::default(),
        )
        .await
        .expect("seed patient");
    let real_id = seeded.id().to_string();

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        vec![i1394r1_create_entry(
            "Duplicate",
            "MRN-OTHER",
            &format!("_id=absent,{real_id}"),
        )],
        "i1394r1_offloaded_if_none_exist_id_or_list_matches",
    )
    .await
    else {
        return;
    };
    assert_eq!(result.entries[0].status, 200);
    assert_eq!(result.entries[0].effect, BundleEntryEffect::NoOp);
    assert_eq!(i1394r1_patient_count(&backend, &tenant).await, 1);
}

/// The backend-agnostic contract of the secondary sync failure ledger
/// (#1334). Same `#[path]` arrangement as the search suites.
#[path = "common/sync_failure_ledger_suite.rs"]
mod sync_failure_ledger_suite;

/// #1334: the "needs reindex" ledger a composite keeps in this primary.
#[tokio::test]
async fn mongodb_sync_failure_ledger_contract() {
    let Some(backend) = create_backend("sync_failure_ledger_1334").await else {
        eprintln!("skipping: no MongoDB container available");
        return;
    };
    sync_failure_ledger_suite::ledger_folds_orders_clears_and_counts(
        &backend,
        &format!("ledger-1334-{}", uuid::Uuid::new_v4()),
    )
    .await;
}

/// `Patient/$export` decides membership with the compartment's own parameter
/// set (#1122): a resource that joins through `recorder`, `performer` or
/// `link` is exported, one that merely mentions the patient elsewhere is not.
#[tokio::test]
async fn mongodb_integration_export_compartment_membership_follows_the_compartment_definition() {
    use helios_persistence::core::bulk_export::{ExportRequest, PatientExportProvider};

    let Some(backend) = create_backend("export_compartment_params").await else {
        eprintln!(
            "Skipping mongodb_integration_export_compartment_membership_follows_the_compartment_definition (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("export-compartment-params");

    for resource in [
        serde_json::json!({"resourceType": "Patient", "id": "p1"}),
        serde_json::json!({"resourceType": "Patient", "id": "other"}),
        serde_json::json!({"resourceType": "Patient", "id": "linked",
            "link": [{"other": {"reference": "Patient/p1"}, "type": "seealso"}]}),
        serde_json::json!({"resourceType": "AllergyIntolerance", "id": "recorded",
            "patient": {"reference": "Patient/other"},
            "recorder": {"reference": "Patient/p1"}}),
        serde_json::json!({"resourceType": "AllergyIntolerance", "id": "someone-elses",
            "patient": {"reference": "Patient/other"}}),
        serde_json::json!({"resourceType": "Observation", "id": "performed", "status": "final",
            "code": {"text": "x"}, "subject": {"reference": "Patient/other"},
            "performer": [{"reference": "Patient/p1/_history/2"}]}),
        serde_json::json!({"resourceType": "Observation", "id": "about", "status": "final",
            "code": {"text": "x"}, "subject": {"reference": "Patient/p1"}}),
        serde_json::json!({"resourceType": "Observation", "id": "mentions-only", "status": "final",
            "code": {"text": "x"}, "subject": {"reference": "Patient/other"},
            "focus": [{"reference": "Patient/p1"}]}),
    ] {
        let resource_type = resource["resourceType"].as_str().unwrap().to_string();
        backend
            .seed_create(&tenant, &resource_type, resource, FhirVersion::default())
            .await
            .unwrap();
    }

    let request = ExportRequest::patient();
    let ids = ["p1".to_string()];
    let exported = |resource_type: &'static str| {
        let backend = &backend;
        let tenant = &tenant;
        let request = &request;
        let ids = &ids;
        async move {
            let batch = backend
                .fetch_patient_compartment_batch(tenant, request, resource_type, ids, None, 100)
                .await
                .unwrap();
            let mut out: Vec<String> = batch
                .lines
                .iter()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line).unwrap()["id"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect();
            out.sort();
            out
        }
    };

    assert_eq!(exported("AllergyIntolerance").await, ["recorded"]);
    assert_eq!(exported("Observation").await, ["about", "performed"]);
    assert_eq!(exported("Patient").await, ["linked", "p1"]);
    assert!(exported("Organization").await.is_empty());
}

#[tokio::test]
async fn mongodb_reindex_scoped_clear_preserves_other_types_and_tenants() {
    let Some(backend) = create_backend("scoped_clear").await else {
        eprintln!(
            "Skipping mongodb_reindex_scoped_clear_preserves_other_types_and_tenants \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    scoped_clear::assert_scoped_clear(&backend).await;
}

#[tokio::test]
async fn mongodb_reindex_updated_since_view_bounds_counts_and_pages() {
    let Some(backend) = create_backend("updated_since_view").await else {
        eprintln!(
            "Skipping mongodb_reindex_updated_since_view_bounds_counts_and_pages \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    updated_since::assert_since_view_bounds_counts_and_pages(Arc::new(backend)).await;
}

#[tokio::test]
async fn mongodb_reindex_clear_interrupted_cancel_keeps_the_index() {
    let Some(backend) = create_backend("clear_interrupted_cancel_keeps_the_index").await else {
        eprintln!(
            "Skipping mongodb_reindex_clear_interrupted_cancel_keeps_the_index \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let backend = Arc::new(backend);
    let registries = backend.tenant_registries().clone();
    clear_interrupted::assert_cancelled_clear_existing_keeps_the_index(backend, registries).await;
}

#[tokio::test]
async fn mongodb_reindex_clear_interrupted_failed_read_keeps_the_index() {
    let Some(backend) = create_backend("clear_interrupted_failed_read_keeps_the_index").await
    else {
        eprintln!(
            "Skipping mongodb_reindex_clear_interrupted_failed_read_keeps_the_index \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let backend = Arc::new(backend);
    let registries = backend.tenant_registries().clone();
    clear_interrupted::assert_failed_read_keeps_the_index(backend, registries).await;
}

#[tokio::test]
async fn mongodb_reindex_clear_interrupted_completed_run_sweeps_orphans() {
    let Some(backend) = create_backend("clear_interrupted_completed_run_sweeps_orphans").await
    else {
        eprintln!(
            "Skipping mongodb_reindex_clear_interrupted_completed_run_sweeps_orphans \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let backend = Arc::new(backend);
    let registries = backend.tenant_registries().clone();
    clear_interrupted::assert_completed_clear_existing_sweeps_orphans(backend, registries).await;
}

#[tokio::test]
async fn mongodb_reindex_resource_scoped_clear_preserves_other_resources() {
    let Some(backend) = create_backend("resource_scoped_clear").await else {
        eprintln!(
            "Skipping mongodb_reindex_resource_scoped_clear_preserves_other_resources \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let backend = Arc::new(backend);
    let registries = backend.tenant_registries().clone();
    resource_scoped_clear::assert_resource_scoped_clear(backend, registries).await;
}

/// Seeds each tenant with a Patient plus an active, a retired and a deleted
/// SearchParameter, so a stored-parameter load has something to skip in every
/// tenant (#1764).
async fn seed_stored_search_parameters(backend: &MongoBackend, tenants: &[TenantContext]) {
    fn search_parameter(id: String, status: &str) -> serde_json::Value {
        json!({
            "resourceType": "SearchParameter",
            "id": id,
            "url": format!("http://example.org/fhir/SearchParameter/{id}"),
            "name": id,
            "status": status,
            "code": id,
            "base": ["Patient"],
            "type": "string",
            "expression": "Patient.name.family"
        })
    }

    for (i, tenant) in tenants.iter().enumerate() {
        backend
            .seed_create(
                tenant,
                "Patient",
                json!({"resourceType":"Patient","id":format!("stored-sp-patient-{i}")}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        for (id, status) in [
            (format!("storedactive{i}"), "active"),
            (format!("storedretired{i}"), "retired"),
            (format!("storeddeleted{i}"), "active"),
        ] {
            backend
                .seed_create(
                    tenant,
                    "SearchParameter",
                    search_parameter(id, status),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        backend
            .seed_delete(tenant, "SearchParameter", &format!("storeddeleted{i}"))
            .await
            .unwrap();
    }
}

/// Start-up loads every tenant's stored SearchParameters, and each tenant's
/// registry holds only its own active parameter — not its retired or deleted
/// ones, and none of another tenant's (#1764).
#[tokio::test]
async fn mongodb_startup_loads_each_tenants_stored_search_parameters() {
    let Some(seed_backend) = create_backend("startup_stored_sp").await else {
        eprintln!(
            "Skipping mongodb_startup_loads_each_tenants_stored_search_parameters \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenants = [
        create_tenant("startup-sp-a"),
        create_tenant("startup-sp-b"),
        create_tenant("startup-sp-c"),
    ];
    seed_stored_search_parameters(&seed_backend, &tenants).await;
    let config = seed_backend.config().clone();
    drop(seed_backend);

    // A fresh process over the same database: only `init_schema`'s load can
    // have populated the stored-parameter cache.
    let Some(backend) = build_backend(config).await else {
        return;
    };
    for (i, tenant) in tenants.iter().enumerate() {
        let registry = backend.search_param_registry(tenant);
        let registry = registry.read();
        for (j, _) in tenants.iter().enumerate() {
            let active = registry.get_param("Patient", &format!("storedactive{j}"));
            assert_eq!(
                active.is_some(),
                i == j,
                "tenant {i} sees tenant {j}'s active parameter: {}",
                active.is_some()
            );
            assert!(
                registry
                    .get_param("Patient", &format!("storedretired{j}"))
                    .is_none(),
                "tenant {i} must not see a retired parameter"
            );
            assert!(
                registry
                    .get_param("Patient", &format!("storeddeleted{j}"))
                    .is_none(),
                "tenant {i} must not see a deleted parameter"
            );
        }
    }
}

/// Every read of `resources` the stored-SearchParameter load makes seeks on
/// `tenant_id`: the tenant listing is a `DISTINCT_SCAN`, and each tenant's
/// query is an index scan bounded on that tenant — never a `COLLSCAN` (#1764).
#[tokio::test]
async fn mongodb_stored_search_parameter_load_plan_seeks_by_tenant() {
    let Some(backend) = create_backend("stored_sp_plan").await else {
        eprintln!(
            "Skipping mongodb_stored_search_parameter_load_plan_seeks_by_tenant \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenants = [
        create_tenant("stored-sp-plan-a"),
        create_tenant("stored-sp-plan-b"),
        create_tenant("stored-sp-plan-c"),
    ];
    seed_stored_search_parameters(&backend, &tenants).await;
    let database = backend.get_database().await.unwrap();

    let winning_plan = |explain: &Document| {
        explain
            .get_document("queryPlanner")
            .expect("explain missing queryPlanner")
            .get_document("winningPlan")
            .expect("explain missing winningPlan")
            .clone()
    };

    let explain = database
        .run_command(doc! {
            "explain": { "distinct": "resources", "key": "tenant_id", "query": {} },
            "verbosity": "queryPlanner",
        })
        .await
        .expect("explain of the tenant distinct failed");
    let plan = winning_plan(&explain);
    assert!(
        !contains_stage_named(&plan, "COLLSCAN"),
        "listing tenants must not scan resources: {plan}"
    );
    assert!(
        contains_stage_named(&plan, "DISTINCT_SCAN"),
        "listing tenants must walk a tenant_id-leading index: {plan}"
    );

    for tenant in &tenants {
        let tenant_id = tenant.tenant_id().as_str();
        let explain = database
            .run_command(doc! {
                "explain": {
                    "find": "resources",
                    "filter": MongoBackend::stored_search_parameters_filter(tenant_id),
                },
                "verbosity": "queryPlanner",
            })
            .await
            .expect("explain of the per-tenant SearchParameter find failed");
        let plan = winning_plan(&explain);
        assert!(
            !contains_stage_named(&plan, "COLLSCAN"),
            "{tenant_id}: the SearchParameter load must not scan resources: {plan}"
        );
        let mut index_names = Vec::new();
        collect_index_names(&plan, &mut index_names);
        assert!(
            !index_names.is_empty(),
            "{tenant_id}: the SearchParameter load must use an index: {plan}"
        );
        // The scan's `tenant_id` bounds are the single tenant, not [MinKey, MaxKey].
        let mut bounds = Vec::new();
        collect_tenant_id_bounds(&plan, &mut bounds);
        let expected = format!("[\"{tenant_id}\", \"{tenant_id}\"]");
        assert!(
            !bounds.is_empty() && bounds.iter().all(|b| b == &expected),
            "{tenant_id}: the index scan must be bounded on tenant_id, got {bounds:?}: {plan}"
        );
    }
}

/// Collects every `indexBounds.tenant_id` interval in an explain plan.
fn collect_tenant_id_bounds(doc: &Document, out: &mut Vec<String>) {
    if let Ok(bounds) = doc.get_document("indexBounds")
        && let Ok(intervals) = bounds.get_array("tenant_id")
    {
        out.extend(
            intervals
                .iter()
                .filter_map(|b| b.as_str().map(str::to_string)),
        );
    }
    for (_, v) in doc.iter() {
        match v {
            Bson::Document(d) => collect_tenant_id_bounds(d, out),
            Bson::Array(arr) => {
                for item in arr {
                    if let Bson::Document(d) = item {
                        collect_tenant_id_bounds(d, out);
                    }
                }
            }
            _ => {}
        }
    }
}

/// A SearchParameter write reloads only the writing tenant: another tenant's
/// cached registry is left in place, not invalidated and rebuilt (#1764).
#[tokio::test]
async fn mongodb_search_parameter_write_reloads_only_its_tenant() {
    let Some(backend) = create_backend("stored_sp_write_scope").await else {
        eprintln!(
            "Skipping mongodb_search_parameter_write_reloads_only_its_tenant \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let writer = create_tenant("stored-sp-scope-a");
    let bystander = create_tenant("stored-sp-scope-b");
    let registries = backend.tenant_registries().clone();

    let bystander_before = registries.for_tenant(bystander.tenant_id().as_str());
    let writer_before = registries.for_tenant(writer.tenant_id().as_str());

    backend
        .create(
            &writer,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": "scopedwrite",
                "url": "http://example.org/fhir/SearchParameter/scopedwrite",
                "name": "scopedwrite",
                "status": "active",
                "code": "scopedwrite",
                "base": ["Patient"],
                "type": "string",
                "expression": "Patient.name.family"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(
        Arc::ptr_eq(
            &bystander_before,
            &registries.for_tenant(bystander.tenant_id().as_str())
        ),
        "a write in another tenant must not invalidate this tenant's registry"
    );
    let writer_after = registries.for_tenant(writer.tenant_id().as_str());
    assert!(
        !Arc::ptr_eq(&writer_before, &writer_after),
        "the writing tenant's registry must be rebuilt"
    );
    assert!(
        writer_after
            .read()
            .get_param("Patient", "scopedwrite")
            .is_some()
    );
    assert!(
        backend
            .search_param_registry(&bystander)
            .read()
            .get_param("Patient", "scopedwrite")
            .is_none()
    );

    // Deleting it reloads the writer only, and the parameter leaves resolution.
    let bystander_before = registries.for_tenant(bystander.tenant_id().as_str());
    backend
        .delete(&writer, "SearchParameter", "scopedwrite")
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        &bystander_before,
        &registries.for_tenant(bystander.tenant_id().as_str())
    ));
    assert!(
        backend
            .search_param_registry(&writer)
            .read()
            .get_param("Patient", "scopedwrite")
            .is_none()
    );
}

/// Setting `HFS_TEST_REQUIRE_MONGODB` turns "no MongoDB available" from a skip into
/// a failure, so CI can insist on this tier running.
fn mongodb_required() -> bool {
    std::env::var("HFS_TEST_REQUIRE_MONGODB").is_ok_and(|value| !value.is_empty())
}

/// Reports a MongoDB-unavailable skip, or fails when [`mongodb_required`].
fn skip_or_fail_unavailable(reason: &str) {
    if mongodb_required() {
        panic!("{reason}; HFS_TEST_REQUIRE_MONGODB forbids skipping");
    }
    eprintln!("Skipping mongodb integration tests: {reason}");
}

#[tokio::test]
async fn mongodb_integration_readiness_rejects_missing_hinted_index() {
    let Some(backend) = create_backend("readiness_missing_index").await else {
        eprintln!(
            "Skipping mongodb_integration_readiness_rejects_missing_hinted_index \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };

    let tenant = create_tenant("tenant-readiness");
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "readiness-patient",
                "birthDate": "1980-01-01",
            }),
            FhirVersion::default(),
        )
        .await
        .expect("create patient for the hinted search");

    // Filtering by id makes the parameter sort use idx_search_composite.
    let query = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("readiness-patient")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)));
    let baseline = backend
        .search(&tenant, &query)
        .await
        .expect("hinted search must work before the index is removed");
    assert_eq!(baseline.resources.items.len(), 1);
    assert_eq!(baseline.resources.items[0].id(), "readiness-patient");
    ResourceStorage::readiness_check(&backend)
        .await
        .expect("backend must be ready before the index is removed");

    // create_backend uses a unique database and waits for all index builds.
    // Remove the index after startup to reproduce drift, not an initialization race.
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("connect to the isolated test database");
    client
        .database(&backend.config().database_name)
        .collection::<Document>("search_index")
        .drop_index("idx_search_composite")
        .await
        .expect("remove the required index from the isolated test database");

    let search_error = backend
        .search(&tenant, &query)
        .await
        .expect_err("hinted search must fail without its required index")
        .to_string();
    assert!(
        search_error.contains("Failed to sort by search parameter")
            && search_error.contains("hint"),
        "expected a missing-index hint failure, got: {search_error}"
    );
    let readiness = ResourceStorage::readiness_check(&backend).await;
    assert!(
        readiness.is_err(),
        "backend must not report ready when a required hinted index is missing"
    );
}

#[tokio::test]
async fn mongodb_integration_readiness_tracks_required_indexes_and_recovery() {
    use futures::TryStreamExt;

    let Some(backend) = create_backend("readiness_index_recovery").await else {
        eprintln!(
            "Skipping mongodb_integration_readiness_tracks_required_indexes_and_recovery \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("connect to the isolated test database");
    let database = client.database(&backend.config().database_name);
    ResourceStorage::readiness_check(&backend)
        .await
        .expect("backend must initially be ready");

    // Keep the expected requirements independent of the production list.
    // The helper waits for background builds, so the optional index exists too.
    let cases = [
        ("resources", "idx_resources_identity", true),
        ("resources", "idx_resources_type_scan", true),
        ("search_index", "idx_search_composite", true),
        ("search_index", "idx_search_composite_slot_probe", true),
        (
            "search_index_contained",
            "idx_search_contained_composite_slot_probe",
            true,
        ),
        ("search_index", "idx_search_date_v3", false),
    ];
    for (collection_name, index_name, required) in cases {
        let collection = database.collection::<Document>(collection_name);
        let index = collection
            .list_indexes()
            .await
            .expect("list indexes before removal")
            .try_collect::<Vec<_>>()
            .await
            .expect("read index definitions")
            .into_iter()
            .find(|index| {
                index
                    .options
                    .as_ref()
                    .and_then(|options| options.name.as_deref())
                    == Some(index_name)
            })
            .unwrap_or_else(|| panic!("missing baseline index: {collection_name}.{index_name}"));
        collection
            .drop_index(index_name)
            .await
            .unwrap_or_else(|error| panic!("drop {collection_name}.{index_name}: {error}"));

        let readiness = ResourceStorage::readiness_check(&backend).await;
        if required {
            match readiness {
                Err(BackendError::Unavailable {
                    backend_name,
                    message,
                }) => {
                    assert_eq!(backend_name, "mongodb");
                    assert!(
                        message.contains(&format!("{collection_name}.{index_name}")),
                        "readiness must identify the missing index: {message}"
                    );
                }
                other => panic!(
                    "missing {collection_name}.{index_name} must make the backend unavailable: {other:?}"
                ),
            }
        } else {
            assert!(
                readiness.is_ok(),
                "optional index {collection_name}.{index_name} must not gate readiness: {readiness:?}"
            );
        }

        // Restore the exact definition, including unique and partial options.
        collection
            .create_index(index)
            .await
            .unwrap_or_else(|error| panic!("restore {collection_name}.{index_name}: {error}"));
        ResourceStorage::readiness_check(&backend)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "readiness must recover after restoring {collection_name}.{index_name}: {error}"
                )
            });
    }
}

/// Rebuilds a profiled command without session/routing metadata. BSON field
/// order matters: MongoDB interprets the first key as the command name, so
/// options such as `hint` must follow `find`, `aggregate`, or `distinct`.
fn command_for_explain(command: &Document) -> Document {
    let name = ["find", "aggregate", "distinct"]
        .into_iter()
        .find(|name| command.contains_key(*name))
        .expect("profile must contain a supported search command");
    let mut inner = Document::new();
    inner.insert(name, command.get(name).unwrap().clone());
    for key in [
        "pipeline",
        "cursor",
        "allowDiskUse",
        "hint",
        "filter",
        "projection",
        "sort",
        "skip",
        "limit",
        "key",
        "query",
    ] {
        if let Some(value) = command.get(key) {
            inner.insert(key, value.clone());
        }
    }
    inner
}

#[test]
fn test_explain_command_keeps_command_name_first() {
    for (name, command, expected) in [
        (
            "find",
            doc! {
                "hint": "date_index", "find": "search_index",
                "filter": { "param_name": "date" }, "projection": { "resource_id": 1 },
                "sort": { "resource_id": 1 }, "skip": 2, "limit": 20,
                "$db": "test", "lsid": { "id": "session" },
                "$readPreference": { "mode": "primary" },
            },
            doc! {
                "find": "search_index", "hint": "date_index",
                "filter": { "param_name": "date" }, "projection": { "resource_id": 1 },
                "sort": { "resource_id": 1 }, "skip": 2, "limit": 20,
            },
        ),
        (
            "aggregate",
            doc! {
                "hint": "date_index", "aggregate": "search_index",
                "pipeline": [{ "$match": { "param_name": "date" } }],
                "cursor": {}, "allowDiskUse": true, "$db": "test",
            },
            doc! {
                "aggregate": "search_index",
                "pipeline": [{ "$match": { "param_name": "date" } }],
                "cursor": {}, "allowDiskUse": true, "hint": "date_index",
            },
        ),
        (
            "distinct",
            doc! {
                "query": { "param_name": "date" }, "distinct": "search_index",
                "key": "resource_id", "$db": "test",
            },
            doc! {
                "distinct": "search_index", "key": "resource_id",
                "query": { "param_name": "date" },
            },
        ),
    ] {
        let inner = command_for_explain(&command);
        assert_eq!(inner.keys().next().map(String::as_str), Some(name));
        assert_eq!(inner, expected);
    }
}

/// A small complement-only page must not enumerate the resource universe
/// through `distinct`, whose single BSON reply can exceed MongoDB's size limit.
#[tokio::test]
async fn mongodb_missing_value_page_avoids_unbounded_distinct() {
    let Some(backend) = create_backend_with_full_registry("missing_page_no_distinct").await else {
        eprintln!(
            "Skipping mongodb_missing_value_page_avoids_unbounded_distinct \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-missing-page");
    for (id, birthdate) in [
        ("patient-a", None),
        ("patient-b", Some("1980-01-01")),
        ("patient-c", None),
        ("patient-d", None),
    ] {
        let mut patient = json!({ "resourceType": "Patient", "id": id });
        if let Some(birthdate) = birthdate {
            patient["birthDate"] = json!(birthdate);
        }
        backend
            .seed_create(&tenant, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }
    let mut query = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "birthdate".to_string(),
            param_type: SearchParamType::Date,
            modifier: Some(SearchModifier::Missing),
            values: vec![SearchValue::eq("true")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("_id"))
        .with_count(2);
    query.total = Some(TotalMode::None);

    // Profile only this search, in its isolated database, after setup finishes.
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap();
    let database = client.database(&backend.config().database_name);
    database
        .run_command(doc! { "profile": 2_i32 })
        .await
        .expect("this regression requires database profiling to inspect search commands");
    let result = backend.search(&tenant, &query).await;
    database
        .run_command(doc! { "profile": 0_i32 })
        .await
        .expect("disable profiling before checking the search result");
    let result = result.expect("the missing-value search must succeed");
    let ids: Vec<&str> = result.resources.items.iter().map(|row| row.id()).collect();
    assert_eq!(ids, vec!["patient-a", "patient-c"]);
    assert!(result.resources.page_info.has_next);
    assert_eq!(result.total, None);
    assert_eq!(result.resources.page_info.total, None);

    let profile = database.collection::<Document>("system.profile");
    let resource_reads = profile
        .count_documents(doc! {
            "$or": [
                { "command.find": "resources" },
                { "command.aggregate": "resources" },
            ],
        })
        .await
        .expect("read profiled resource queries");
    assert!(
        resource_reads > 0,
        "profiling must capture the search, not pass vacuously"
    );
    let unbounded_distincts = profile
        .count_documents(doc! {
            "$or": [
                {
                    "command.distinct": "resources",
                    "command.key": "id",
                    "command.query.id": { "$exists": false },
                },
                {
                    "command.distinct": "search_index",
                    "command.key": "resource_id",
                    "command.query.resource_id": { "$exists": false },
                },
            ],
        })
        .await
        .expect("count unbounded ID distinct commands");
    assert_eq!(
        unbounded_distincts, 0,
        "a two-result page without totals must not fetch all resource or parameter-presence IDs via distinct"
    );
}

/// Small pages must transfer bounded candidate batches rather than every match.
/// Profile first, next and previous pages, including every getMore reply.
#[tokio::test]
async fn mongodb_filtered_page_avoids_materializing_all_matching_ids() {
    use futures::TryStreamExt;

    async fn profiled_page(
        backend: &MongoBackend,
        tenant: &TenantContext,
        query: &SearchQuery,
        database: &mongodb::Database,
    ) -> helios_persistence::core::SearchResult {
        database
            .run_command(doc! { "profile": 2_i32 })
            .await
            .expect("this regression requires database profiling");
        let result = backend.search(tenant, query).await;
        database
            .run_command(doc! { "profile": 0_i32 })
            .await
            .expect("disable profiling before asserting search results");
        let result = result.expect("a small filtered page must succeed");
        assert_eq!(result.total, None);
        assert_eq!(result.resources.page_info.total, None);
        // Count documents returned over the wire, not documents scanned internally.
        // Include both the initial cursor response and subsequent getMore batches.
        let replies: Vec<Document> = database
            .collection::<Document>("system.profile")
            .find(doc! {
                "ns": { "$in": [
                    format!("{}.search_index", database.name()),
                    format!("{}.resources", database.name()),
                ] },
                "op": { "$in": ["query", "command", "getmore"] },
                "nreturned": { "$exists": true },
            })
            .await
            .expect("read profiled search replies")
            .try_collect()
            .await
            .expect("collect profiled search replies");
        let returned: i64 = replies
            .iter()
            .map(|reply| {
                reply
                    .get_i64("nreturned")
                    .or_else(|_| reply.get_i32("nreturned").map(i64::from))
                    .expect("profiled reply must contain an integer nreturned")
            })
            .sum();
        assert!(
            returned >= 2,
            "profiling must capture actual result transfer"
        );
        // An ordered probe, replay seed and live check each transfer at most one
        // 256-ID batch; fetching the page adds at most three resources.
        assert!(
            returned <= 3 * 256 + 3,
            "a two-result page must stay within candidate batches, below the 1200-row corpus; \
             MongoDB returned {returned} documents across the search replies"
        );
        database
            .collection::<Document>("system.profile")
            .drop()
            .await
            .unwrap();
        result
    }

    let Some(backend) = create_backend_with_full_registry("filtered_page_bounded_ids").await else {
        eprintln!(
            "Skipping mongodb_filtered_page_avoids_materializing_all_matching_ids \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-filtered-page");
    for number in (0..1200).rev() {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("patient-{number:04}"),
                    "gender": "female",
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let mut query = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "gender".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("female")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("_id"))
        .with_count(2);
    query.total = Some(TotalMode::None);

    let client = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap();
    let database = client.database(&backend.config().database_name);
    let result = profiled_page(&backend, &tenant, &query, &database).await;
    let ids: Vec<_> = result.resources.items.iter().map(|row| row.id()).collect();
    assert_eq!(ids, ["patient-0000", "patient-0001"]);
    assert!(result.resources.page_info.has_next);
    assert_eq!(result.total, None);
    assert_eq!(result.resources.page_info.total, None);
    // The broad server-side path must retain keyset and offset semantics too.
    let second = profiled_page(
        &backend,
        &tenant,
        &query
            .clone()
            .with_cursor(result.resources.page_info.next_cursor.clone().unwrap()),
        &database,
    )
    .await;
    let ids: Vec<_> = second.resources.items.iter().map(|row| row.id()).collect();
    assert_eq!(ids, ["patient-0002", "patient-0003"]);
    assert!(second.resources.page_info.has_next);
    let back = profiled_page(
        &backend,
        &tenant,
        &query
            .clone()
            .with_cursor(second.resources.page_info.previous_cursor.clone().unwrap()),
        &database,
    )
    .await;
    let ids: Vec<_> = back.resources.items.iter().map(|row| row.id()).collect();
    assert_eq!(ids, ["patient-0000", "patient-0001"]);
    assert!(back.resources.page_info.has_next);
    query.offset = Some(1198);
    query.total = Some(TotalMode::Accurate);
    let last = backend.search(&tenant, &query).await.unwrap();
    let ids: Vec<_> = last.resources.items.iter().map(|row| row.id()).collect();
    assert_eq!(ids, ["patient-1198", "patient-1199"]);
    assert_eq!(last.total, Some(1200));
    assert!(!last.resources.page_info.has_next);
}

/// Required selective execution must stay bounded. Optional ordered probes have
/// separate time/row budgets; record their actual work without exhausting them.
#[tokio::test]
async fn mongodb_filtered_page_selectivity_preserves_bounded_database_work() {
    use futures::TryStreamExt;

    fn counter(document: &Document, name: &str) -> Option<i64> {
        document
            .get_i64(name)
            .or_else(|_| document.get_i32(name).map(i64::from))
            .ok()
    }

    let Some(backend) = create_backend_with_full_registry("filtered_selectivity").await else {
        eprintln!(
            "Skipping filtered selectivity comparison (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-filtered-selectivity");
    for number in 0..1000 {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("patient-{number:04}"),
                    "gender": if number == 999 { "male" } else { "female" },
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap();
    let db = client.database(&backend.config().database_name);
    let profile = db.collection::<Document>("system.profile");
    let mut regressions = Vec::new();
    for (gender, expected) in [
        ("female", vec!["patient-0000", "patient-0001"]),
        ("male", vec!["patient-0999"]),
        ("unknown", vec![]),
    ] {
        let mut query = SearchQuery::new("Patient")
            .with_parameter(SearchParameter {
                name: "gender".to_string(),
                param_type: SearchParamType::Token,
                modifier: None,
                values: vec![SearchValue::eq(gender)],
                chain: vec![],
                components: vec![],
            })
            .with_sort(SortDirective::parse("_id"))
            .with_count(2);
        query.total = Some(TotalMode::None);
        db.run_command(doc! { "profile": 2_i32 })
            .await
            .expect("selectivity comparison requires profiling");
        let result = backend.search(&tenant, &query).await;
        db.run_command(doc! { "profile": 0_i32 })
            .await
            .expect("disable profiling before inspecting results");
        let result = result.unwrap();
        let actual: Vec<_> = result.resources.items.iter().map(|row| row.id()).collect();
        assert_eq!(actual, expected);
        assert_eq!(result.resources.page_info.has_next, gender == "female");
        assert_eq!(result.total, None);

        let operations: Vec<Document> = profile
            .find(doc! {
                "ns": { "$in": [format!("{}.resources", db.name()), format!("{}.search_index", db.name())] },
                "op": { "$in": ["query", "command", "getmore"] },
            })
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert!(
            !operations.is_empty(),
            "profiling must capture search commands"
        );
        let mut required = (0, 0);
        let mut optional = (0, 0);
        let mut probes_without_counters = 0;
        for operation in operations {
            let command = if operation.get_str("op") == Ok("getmore") {
                operation.get_document("originatingCommand")
            } else {
                operation.get_document("command")
            }
            .expect("profile entry must identify its originating command");
            let ordered_probe = command.get_str("find") == Ok("search_index")
                && command.get_str("hint") == Ok("idx_search_composite")
                && command
                    .get_document("sort")
                    .is_ok_and(|sort| sort.contains_key("resource_id"));
            let work = (
                counter(&operation, "keysExamined"),
                counter(&operation, "docsExamined"),
            );
            if ordered_probe {
                let budget = counter(command, "maxTimeMS")
                    .expect("optional probe needs a finite time budget");
                assert!(budget > 0 && budget <= backend.config().probe_timeout_ms as i64);
                let limit =
                    counter(command, "limit").expect("optional probe needs a finite row limit");
                assert!(limit > 0 && limit <= 256);
                if work.0.is_none() || work.1.is_none() {
                    assert!(
                        matches!(counter(&operation, "errCode"), Some(50 | 262)),
                        "only timed-out probes may omit work counters: {operation:?}"
                    );
                    probes_without_counters += 1;
                }
                optional.0 += work.0.unwrap_or(0);
                optional.1 += work.1.unwrap_or(0);
            } else {
                required.0 += work
                    .0
                    .expect("required operation must report examined keys");
                required.1 += work
                    .1
                    .expect("required operation must report examined documents");
            }
        }
        let total = (required.0 + optional.0, required.1 + optional.1);
        eprintln!(
            "gender={gender}: observed total keys/docs={total:?}, required={required:?}, optional={optional:?}, timed-out probes without counters={probes_without_counters}"
        );
        // Dense pages may validate one candidate batch. One/zero-match queries
        // must not walk the resource type during required execution.
        let excessive = if gender == "female" {
            required.1 > 256 + 3 + 32
        } else {
            required.0 > 2 * expected.len() as i64 + 32 || required.1 > expected.len() as i64 + 32
        };
        if excessive {
            regressions.push(format!(
                "gender={gender}: required={required:?}, optional={optional:?}, total={total:?}"
            ));
        }
        profile
            .drop()
            .await
            .expect("clear profiles before the next case");
    }
    assert!(
        regressions.is_empty(),
        "selective queries perform excessive database work: {regressions:?}"
    );
}

#[tokio::test]
async fn mongodb_resource_filtered_cursor_pages_preserve_exact_totals() {
    let Some(backend) = create_backend_with_full_registry("resource_filter_cursor_totals").await
    else {
        eprintln!(
            "Skipping mongodb_resource_filtered_cursor_pages_preserve_exact_totals \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-complement-cursor");
    // Interleaved exclusions catch limiting resource candidates before filtering.
    for id in ["g", "f", "e", "d", "c", "b", "a"] {
        let mut patient = json!({
            "resourceType": "Patient",
            "id": id,
            "active": !matches!(id, "b" | "d"),
        });
        if matches!(id, "b" | "d") {
            patient["birthDate"] = json!("1980-01-01");
            patient["gender"] = json!("male");
        } else if id != "g" {
            patient["gender"] = json!("female");
        }
        backend
            .seed_create(&tenant, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }

    let assert_page =
        |result: &helios_persistence::core::SearchResult, expected: &[&str], total| {
            let ids: Vec<_> = result.resources.items.iter().map(|row| row.id()).collect();
            assert_eq!(ids, expected);
            assert_eq!(result.total, Some(total));
            assert_eq!(result.resources.page_info.total, Some(total));
        };
    for (name, param_type, modifier, value) in [
        (
            "birthdate",
            SearchParamType::Date,
            Some(SearchModifier::Missing),
            "true",
        ),
        (
            "gender",
            SearchParamType::Token,
            Some(SearchModifier::Not),
            "male",
        ),
        ("active", SearchParamType::Token, None, "true"),
    ] {
        for (sort, expected) in [
            ("_id", ["a", "c", "e", "f", "g"]),
            ("-_id", ["g", "f", "e", "c", "a"]),
        ] {
            let mut query = SearchQuery::new("Patient")
                .with_parameter(SearchParameter {
                    name: name.to_string(),
                    param_type,
                    modifier: modifier.clone(),
                    values: vec![SearchValue::eq(value)],
                    chain: vec![],
                    components: vec![],
                })
                .with_sort(SortDirective::parse(sort))
                .with_count(2);
            query.total = Some(TotalMode::Accurate);

            let first = backend.search(&tenant, &query).await.unwrap();
            assert_page(&first, &expected[..2], 5);
            assert!(!first.resources.page_info.has_previous);
            assert!(first.resources.page_info.previous_cursor.is_none());
            assert!(first.resources.page_info.has_next);

            let second_query = query.clone().with_cursor(
                first
                    .resources
                    .page_info
                    .next_cursor
                    .clone()
                    .expect("first page has a next cursor"),
            );
            let second = backend.search(&tenant, &second_query).await.unwrap();
            assert_page(&second, &expected[2..4], 5);
            assert!(second.resources.page_info.has_previous);
            assert!(second.resources.page_info.has_next);

            let last_query = query.clone().with_cursor(
                second
                    .resources
                    .page_info
                    .next_cursor
                    .clone()
                    .expect("second page has a next cursor"),
            );
            let last = backend.search(&tenant, &last_query).await.unwrap();
            assert_page(&last, &expected[4..], 5);
            assert!(last.resources.page_info.has_previous);
            assert!(!last.resources.page_info.has_next);
            assert!(last.resources.page_info.next_cursor.is_none());

            // Walk back from the short final page, then back to the first page.
            let back_second = backend
                .search(
                    &tenant,
                    &query.clone().with_cursor(
                        last.resources
                            .page_info
                            .previous_cursor
                            .clone()
                            .expect("last page has a previous cursor"),
                    ),
                )
                .await
                .unwrap();
            assert_page(&back_second, &expected[2..4], 5);
            let back_first = backend
                .search(
                    &tenant,
                    &query.clone().with_cursor(
                        back_second
                            .resources
                            .page_info
                            .previous_cursor
                            .clone()
                            .expect("second page has a previous cursor"),
                    ),
                )
                .await
                .unwrap();
            assert_page(&back_first, &expected[..2], 5);
            assert!(!back_first.resources.page_info.has_previous);

            let mut offset_query = query.clone();
            offset_query.offset = Some(2);
            let offset_page = backend.search(&tenant, &offset_query).await.unwrap();
            assert_page(&offset_page, &expected[2..4], 5);
            offset_query.offset = Some(5);
            let empty_page = backend.search(&tenant, &offset_query).await.unwrap();
            assert_page(&empty_page, &[], 5);
            assert!(!empty_page.resources.page_info.has_next);
        }
    }

    // Both predicates match individually, but their intersection is empty.
    let mut empty_query = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "birthdate".to_string(),
            param_type: SearchParamType::Date,
            modifier: Some(SearchModifier::Missing),
            values: vec![SearchValue::eq("false")],
            chain: vec![],
            components: vec![],
        })
        .with_parameter(SearchParameter {
            name: "gender".to_string(),
            param_type: SearchParamType::Token,
            modifier: Some(SearchModifier::Not),
            values: vec![SearchValue::eq("male")],
            chain: vec![],
            components: vec![],
        })
        .with_count(2);
    empty_query.total = Some(TotalMode::Accurate);
    let empty = backend.search(&tenant, &empty_query).await.unwrap();
    assert_page(&empty, &[], 0);
    assert!(!empty.resources.page_info.has_next);
}

#[tokio::test]
async fn mongodb_date_sort_honors_all_explicit_date_and_id_directions() {
    let Some(backend) = create_backend_with_full_registry("date_sort_directions").await else {
        eprintln!(
            "Skipping mongodb_date_sort_honors_all_explicit_date_and_id_directions \
             (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-date-sort-directions");
    for (id, birth_date, gender) in [
        ("patient-a", "2000-01-01", "female"),
        ("patient-b", "2000-01-01", "female"),
        ("patient-c", "1990-01-01", "female"),
        ("patient-d", "2010-01-01", "male"),
    ] {
        backend
            .seed_create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": id,
                    "birthDate": birth_date,
                    "gender": gender,
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    for (date_sort, id_sort, expected) in [
        (
            "birthdate",
            "_id",
            vec!["patient-c", "patient-a", "patient-b", "patient-d"],
        ),
        (
            "birthdate",
            "-_id",
            vec!["patient-c", "patient-b", "patient-a", "patient-d"],
        ),
        (
            "-birthdate",
            "_id",
            vec!["patient-d", "patient-a", "patient-b", "patient-c"],
        ),
        (
            "-birthdate",
            "-_id",
            vec!["patient-d", "patient-b", "patient-a", "patient-c"],
        ),
    ] {
        let query = SearchQuery::new("Patient")
            .with_sort(SortDirective::parse(date_sort).with_param_type(Some(SearchParamType::Date)))
            .with_sort(SortDirective::parse(id_sort))
            .with_count(4);
        let result = backend.search(&tenant, &query).await.unwrap();
        let actual: Vec<&str> = result.resources.items.iter().map(|row| row.id()).collect();
        assert_eq!(actual, expected, "sort={date_sort},{id_sort}");
    }

    // The filtered path must preserve the requested tie-break direction and
    // count only patients matching both gender and the date range.
    for (id_sort, expected) in [
        ("_id", vec!["patient-a", "patient-b"]),
        ("-_id", vec!["patient-b", "patient-a"]),
    ] {
        let mut query = SearchQuery::new("Patient")
            .with_parameter(SearchParameter {
                name: "gender".to_string(),
                param_type: SearchParamType::Token,
                modifier: None,
                values: vec![SearchValue::eq("female")],
                chain: vec![],
                components: vec![],
            })
            .with_parameter(SearchParameter {
                name: "birthdate".to_string(),
                param_type: SearchParamType::Date,
                modifier: None,
                values: vec![SearchValue::parse("ge1995-01-01")],
                chain: vec![],
                components: vec![],
            })
            .with_sort(
                SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)),
            )
            .with_sort(SortDirective::parse(id_sort))
            .with_count(2);
        query.total = Some(TotalMode::Accurate);

        let result = backend.search(&tenant, &query).await.unwrap();
        let actual: Vec<&str> = result.resources.items.iter().map(|row| row.id()).collect();
        assert_eq!(actual, expected, "filtered sort=birthdate,{id_sort}");
        assert_eq!(result.total, Some(2));
    }

    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({ "resourceType": "Patient", "id": "patient-e", "gender": "female" }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let filtered_with_missing_sort_key = SearchQuery::new("Patient")
        .with_parameter(SearchParameter {
            name: "gender".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("female")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)))
        .with_sort(SortDirective::parse("_id"))
        .with_count(4);
    let result = backend
        .search(&tenant, &filtered_with_missing_sort_key)
        .await
        .unwrap();
    let actual: Vec<&str> = result.resources.items.iter().map(|row| row.id()).collect();
    assert_eq!(
        actual,
        vec!["patient-c", "patient-a", "patient-b", "patient-e"]
    );
}

#[tokio::test]
async fn mongodb_selective_reference_search_uses_existing_ordered_index() {
    let Some(backend) = create_backend_with_stable_probes("reference_plan").await else {
        return;
    };
    let tenant = create_tenant("reference-plan");
    for i in 0..20 {
        backend.seed_create(&tenant, "Observation", json!({
            "resourceType":"Observation", "id":format!("o{i}"), "status":"final", "code":{"text":"reference test"},
            "subject":{"reference":if i == 19 { "Patient/rare" } else { "Patient/common" }},
        }), FhirVersion::default()).await.unwrap();
    }
    let query = SearchQuery::new("Observation")
        .with_count(2)
        .with_parameter(SearchParameter {
            name: "subject".into(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("Patient/rare")],
            chain: vec![],
            components: vec![],
        });
    let db = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name);
    assert_search_index_ops_are_covered(
        &db,
        async {
            let result = backend.search(&tenant, &query).await.unwrap();
            assert_eq!(result.resources.items.len(), 1);
            assert_eq!(result.resources.items[0].id(), "o19");
        },
        &["idx_search_reference_v2"],
    )
    .await;
}

/// Both bounded candidates and the broad fallback must preserve repeated date
/// predicates, live-resource validation, exact totals and bidirectional paging.
/// Pages and exact totals validate live resources; index-only estimates count
/// distinct indexed IDs, including stale IDs but never duplicate index rows.
#[tokio::test]
async fn mongodb_predicate_plans_preserve_dates_live_scope_and_cursor_pages() {
    let Some(backend) = create_backend_with_full_registry("index_intersection").await else {
        eprintln!("Skipping index intersection test (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    assert!(
        matches!(
            backend.wait_for_search_index_build().await,
            Some(BuildOutcome::UpToDate | BuildOutcome::Built { .. })
        ),
        "ready indexes must enable the index-only estimate path"
    );
    let tenant = create_tenant("intersection");
    let other = create_tenant("intersection-other");
    #[derive(Clone)]
    struct FixtureRow {
        id: String,
        patient: &'static str,
        date: &'static str,
        own_tenant: bool,
        deleted: bool,
    }

    let mut fixture: Vec<_> = (0..240)
        .map(|number| FixtureRow {
            id: format!("o{number:03}"),
            patient: if number < 160 {
                "Patient/p0"
            } else {
                "Patient/p1"
            },
            date: if (80..160).contains(&number) {
                "2026-03-10T12:00:00Z"
            } else {
                "2026-01-10T12:00:00Z"
            },
            own_tenant: true,
            deleted: number == 0,
        })
        .collect();
    let source = fixture[1].clone();
    let mut foreign = source.clone();
    foreign.id = "foreign".to_string();
    foreign.own_tenant = false;
    fixture.push(foreign.clone());

    for row in &fixture {
        let code_text = if row.own_tenant {
            "trial"
        } else {
            "other tenant"
        };
        backend
            .seed_create(
                if row.own_tenant { &tenant } else { &other },
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": row.id,
                    "status": "final",
                    "code": {"text": code_text},
                    "subject": {"reference": row.patient},
                    "effectiveDateTime": row.date,
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    let db = backend.get_database().await.unwrap();
    let tenant_id = tenant.tenant_id().as_str();
    let resources = db.collection::<Document>("resources");
    resources
        .update_many(
            doc! {"tenant_id": tenant_id},
            doc! {"$set": {
                "last_updated": mongodb::bson::DateTime::from_millis(1_770_000_000_000_i64),
            }},
        )
        .await
        .unwrap();
    for row in fixture.iter().filter(|row| row.own_tenant && row.deleted) {
        resources
            .update_one(
                doc! {"tenant_id": tenant_id, "id": &row.id},
                doc! {"$set": {"is_deleted": true}},
            )
            .await
            .unwrap();
    }
    let index = db.collection::<Document>("search_index");
    let mut cursor = index
        .find(doc! {"tenant_id": tenant_id, "resource_id": &source.id})
        .await
        .unwrap();
    let mut extra = Vec::new();
    while cursor.advance().await.unwrap() {
        let mut row = cursor.deserialize_current().unwrap();
        row.remove("_id");
        extra.push(row.clone()); // Repeating index rows must not inflate the count.
        row.insert("resource_id", foreign.id.clone()); // Exists only in the other tenant.
        extra.push(row);
    }
    index.insert_many(extra).await.unwrap();

    let january = ("2026-01-01", "2026-02-01");
    let scopes = [
        (Some("Patient/p0"), None),
        (Some("Patient/p0"), Some(january)),
        (None, Some(january)),
        (Some("Patient/p0"), Some(("2026-03-01", "2026-04-01"))),
    ];

    for broad in [false, true] {
        if broad {
            let mut cursor = index
                .find(doc! {
                    "tenant_id": tenant_id, "resource_id": &source.id,
                    "param_name": { "$in": ["patient", "date"] },
                })
                .await
                .unwrap();
            let mut templates = Vec::new();
            while cursor.advance().await.unwrap() {
                let mut row = cursor.deserialize_current().unwrap();
                row.remove("_id");
                templates.push(row);
            }
            assert!(
                !templates.is_empty(),
                "missing indexed fixture rows for {}",
                source.id
            );
            // Duplicate January rows push the original scopes past the candidate budget.
            // Insert in batches to keep fixture memory bounded.
            for _ in 0..21 {
                let rows: Vec<_> = (0..500).flat_map(|_| templates.iter().cloned()).collect();
                index.insert_many(rows).await.unwrap();
            }
        }
        let mut covered_stale_estimate = false;
        let mut covered_live_only_estimate = false;
        for total_mode in [TotalMode::None, TotalMode::Estimate, TotalMode::Accurate] {
            for (scope, &(patient, dates)) in scopes.iter().enumerate() {
                for sort in ["", "_id", "-_id", "_lastUpdated", "-_lastUpdated"] {
                    let context = format!(
                        "scope={scope}, total={total_mode:?}, sort={sort:?}, broad={broad}"
                    );
                    let mut query = SearchQuery::new("Observation").with_count(17);
                    if !sort.is_empty() {
                        query = query.with_sort(SortDirective::parse(sort));
                    }
                    let mut filters = Vec::new();
                    if let Some(patient) = patient {
                        filters.push(("patient", SearchParamType::Reference, patient.to_string()));
                    }
                    if let Some((start, end)) = dates {
                        filters.extend([
                            ("date", SearchParamType::Date, format!("ge{start}")),
                            ("date", SearchParamType::Date, format!("lt{end}")),
                        ]);
                    }
                    for (name, kind, value) in filters {
                        query = query.with_parameter(SearchParameter {
                            name: name.into(),
                            param_type: kind,
                            modifier: None,
                            values: vec![SearchValue::parse(&value)],
                            chain: vec![],
                            components: vec![],
                        });
                    }
                    // Parameter order must not determine which condition drives the plan.
                    if total_mode == TotalMode::Accurate {
                        query.parameters.reverse();
                    }
                    query.total = Some(total_mode);
                    let bounds = dates.map(|(start, end)| {
                        (
                            chrono::NaiveDate::parse_from_str(start, "%Y-%m-%d").unwrap(),
                            chrono::NaiveDate::parse_from_str(end, "%Y-%m-%d").unwrap(),
                        )
                    });
                    let indexed_matches: Vec<_> = fixture
                        .iter()
                        .filter(|row| {
                            patient.is_none_or(|patient| row.patient == patient)
                                && bounds.is_none_or(|(start, end)| {
                                    let date = chrono::DateTime::parse_from_rfc3339(row.date)
                                        .unwrap()
                                        .with_timezone(&chrono::Utc)
                                        .date_naive();
                                    start <= date && date < end
                                })
                        })
                        .collect();
                    let mut expected: Vec<String> = indexed_matches
                        .iter()
                        .filter(|row| row.own_tenant && !row.deleted)
                        .map(|row| row.id.clone())
                        .collect();
                    let live_total = expected.len() as u64;
                    let expected_count = if total_mode == TotalMode::Estimate {
                        let indexed_total = indexed_matches.len() as u64;
                        covered_stale_estimate |= indexed_total > live_total;
                        covered_live_only_estimate |= indexed_total == live_total;
                        indexed_total
                    } else {
                        live_total
                    };
                    let expected_total = (total_mode != TotalMode::None).then_some(expected_count);
                    expected.sort();
                    if sort != "_id" && sort != "_lastUpdated" {
                        expected.reverse();
                    } // Timestamp ties follow the sort direction (ID ascending for `_lastUpdated`).
                    let mut request = query.clone();
                    let mut pages = Vec::new();
                    let mut previous = loop {
                        let result = backend
                            .search(&tenant, &request)
                            .await
                            .unwrap_or_else(|error| panic!("search failed: {context}: {error}"));
                        assert_eq!(result.total, expected_total, "{context}");
                        assert_eq!(
                            backend
                                .search_count(&tenant, &request)
                                .await
                                .unwrap_or_else(|error| panic!("count failed: {context}: {error}")),
                            expected_count,
                            "{context}"
                        );
                        let ids: Vec<String> = result
                            .resources
                            .items
                            .iter()
                            .map(|r| r.id().to_string())
                            .collect();
                        let offset = pages.iter().map(Vec::len).sum::<usize>();
                        assert_eq!(
                            ids,
                            expected[offset..(offset + 17).min(expected.len())],
                            "{context}"
                        );
                        pages.push(ids);
                        if let Some(cursor) = result.resources.page_info.next_cursor {
                            request = query.clone().with_cursor(cursor);
                        } else {
                            break result.resources.page_info.previous_cursor;
                        }
                    };
                    for expected_page in pages[..pages.len() - 1].iter().rev() {
                        let cursor = previous
                            .take()
                            .unwrap_or_else(|| panic!("missing previous cursor: {context}"));
                        let request = query.clone().with_cursor(cursor);
                        let result =
                            backend
                                .search(&tenant, &request)
                                .await
                                .unwrap_or_else(|error| {
                                    panic!("previous search failed: {context}: {error}")
                                });
                        let ids: Vec<String> = result
                            .resources
                            .items
                            .iter()
                            .map(|r| r.id().to_string())
                            .collect();
                        assert_eq!(&ids, expected_page, "{context}");
                        assert_eq!(result.total, expected_total, "{context}");
                        previous = result.resources.page_info.previous_cursor;
                    }
                    assert!(previous.is_none(), "{context}");
                }
            }
        }
        assert!(
            covered_stale_estimate,
            "fixture must distinguish indexed estimates from exact fallback (broad={broad})"
        );
        assert!(
            covered_live_only_estimate,
            "fixture must cover queries excluding stale indexed IDs (broad={broad})"
        );
    }
}

/// A bounded live-match sample chooses routing without changing page results or totals.
#[tokio::test]
async fn mongodb_no_total_offsets_select_bounded_work_only_for_sparse_matches() {
    use futures::TryStreamExt;
    use tracing::instrument::WithSubscriber;

    let Some(backend) = create_backend_with_full_registry("no_total_page_policy").await else {
        eprintln!("Skipping offset policy test: MongoDB unavailable");
        return;
    };
    let tenant = create_tenant("offset-policy");
    let db = backend.get_database().await.unwrap();
    let resources = db.collection::<Document>("resources");
    let index = db.collection::<Document>("search_index");
    let coding = |rare: bool| {
        let mut values = vec![json!({"system":"urn:page-policy", "code":"base"})];
        if rare {
            values.push(json!({"system":"urn:page-policy", "code":"rare"}));
        }
        json!({"coding":values})
    };
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({
                "resourceType":"Observation", "id":"r00000", "status":"final",
                "code":coding(true), "effectiveDateTime":"2026-01-10T12:00:00Z",
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let template = resources
        .find_one(doc! {"id":"r00000"})
        .await
        .unwrap()
        .unwrap();
    let mut templates = Vec::new();
    let mut cursor = index
        .find(doc! {
            "resource_id":"r00000", "param_name":{"$in":["code","date","status"]},
        })
        .await
        .unwrap();
    while let Some(mut row) = cursor.try_next().await.unwrap() {
        row.remove("_id");
        templates.push(row);
    }
    assert!(
        templates
            .iter()
            .any(|row| row.get_str("value_token_code").ok() == Some("rare"))
    );
    // The no-total decision samples the first 256 candidate IDs of an unordered
    // `$group` stream and picks bounded work when at most 16 of them match. One
    // match in 64 puts 4 in an average sample; at one in 32 the average was 8
    // and a sample past 16 was only unlikely, so the test failed now and then.
    // `RARE_STRIDE` must divide 256, the deletion boundary below.
    const ROWS: usize = 24_000;
    const RARE_STRIDE: usize = 64;
    for start in (1..ROWS).step_by(500) {
        let mut resource_rows = Vec::new();
        let mut index_rows = Vec::new();
        for number in start..(start + 500).min(ROWS) {
            let id = format!("r{number:05}");
            let rare = number % RARE_STRIDE == 0;
            let mut resource = template.clone();
            resource.remove("_id");
            resource.insert("id", id.clone());
            let data = resource.get_document_mut("data").unwrap();
            data.insert("id", id.clone());
            data.insert("code", mongodb::bson::to_bson(&coding(rare)).unwrap());
            resource_rows.push(resource);
            for row in &templates {
                if !rare && row.get_str("value_token_code").ok() == Some("rare") {
                    continue;
                }
                let mut row = row.clone();
                row.insert("resource_id", id.clone());
                index_rows.push(row);
            }
        }
        resources.insert_many(resource_rows).await.unwrap();
        index.insert_many(index_rows).await.unwrap();
    }
    let rare_template = templates
        .iter()
        .find(|row| row.get_str("value_token_code").ok() == Some("rare"))
        .unwrap();
    // Keep both individual probes inconclusive without changing distinct membership.
    for _ in 0..21 {
        index
            .insert_many(vec![rare_template.clone(); 500])
            .await
            .unwrap();
    }
    let other = create_tenant("offset-policy-other");
    backend
        .seed_create(
            &other,
            "Observation",
            json!({
                "resourceType":"Observation", "id":"foreign", "status":"final", "code":coding(true),
                "effectiveDateTime":"2026-01-10T12:00:00Z",
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({
                "resourceType":"Patient", "id":"wrongtype", "gender":"female",
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let stale_ids = ["foreign", "missing", "wrongtype"];
    for id in stale_ids {
        let rows: Vec<_> = templates
            .iter()
            .map(|template| {
                let mut row = template.clone();
                row.insert("resource_id", id);
                row
            })
            .collect();
        index.insert_many(rows).await.unwrap();
    }
    let parameter = |name: &str, kind, value: &str| SearchParameter {
        name: name.to_string(),
        param_type: kind,
        modifier: None,
        values: vec![SearchValue::parse(value)],
        chain: vec![],
        components: vec![],
    };
    let date = SearchQuery::new("Observation")
        .with_parameter(parameter("date", SearchParamType::Date, "ge2026-01-01"))
        .with_parameter(parameter("date", SearchParamType::Date, "lt2026-02-01"));
    let status_date =
        date.clone()
            .with_parameter(parameter("status", SearchParamType::Token, "final"));
    let status = SearchQuery::new("Observation").with_parameter(parameter(
        "status",
        SearchParamType::Token,
        "final",
    ));
    // Page-only planning issues no full counts. With both probes capped and
    // equal index access, the last predicate (base) drives the sparse page.
    let sparse = SearchQuery::new("Observation")
        .with_parameter(parameter(
            "code",
            SearchParamType::Token,
            "urn:page-policy|rare",
        ))
        .with_parameter(parameter(
            "code",
            SearchParamType::Token,
            "urn:page-policy|base",
        ));
    let observer = PageStrategyLog::default();
    for (label, base, stride, expected_strategy) in [
        ("date", date, 1, Some("streaming")),
        ("status-date", status_date, 1, Some("streaming")),
        ("sparse", sparse.clone(), RARE_STRIDE, Some("bounded")),
        ("status", status, 1, None),
    ] {
        for sort in ["_id", "-_id"] {
            let mut ordered: Vec<_> = (0..ROWS)
                .step_by(stride)
                .map(|number| format!("r{number:05}"))
                .collect();
            if sort == "-_id" {
                ordered.reverse();
            }
            for offset in [0, 20, 256, 257, 4097, 9979, 9980, 10000] {
                let context = format!("{label}, sort={sort}, offset={offset}");
                let mut query = base
                    .clone()
                    .with_count(20)
                    .with_sort(SortDirective::parse(sort));
                query.offset = Some(offset);
                query.total = Some(TotalMode::None);
                observer.decisions.lock().unwrap().clear();
                let result = backend
                    .search(&tenant, &query)
                    .with_subscriber(observer.clone())
                    .await
                    .unwrap_or_else(|error| panic!("{context}: {error}"));
                let expected: Vec<_> = ordered
                    .iter()
                    .skip(offset as usize)
                    .take(20)
                    .cloned()
                    .collect();
                let ids: Vec<_> = result
                    .resources
                    .items
                    .iter()
                    .map(|r| r.id().to_string())
                    .collect();
                assert_eq!(ids, expected, "{context}");
                assert_eq!(result.total, None, "{context}");
                assert_eq!(
                    result.resources.page_info.has_next,
                    (offset as usize + 20) < ordered.len(),
                    "{context}"
                );
                let decisions = observer.decisions.lock().unwrap().clone();
                if matches!(offset, 257 | 4097 | 9979)
                    && let Some(expected_strategy) = expected_strategy
                {
                    let strategies: Vec<_> = decisions
                        .iter()
                        .map(|(strategy, _, _)| strategy.as_str())
                        .collect();
                    assert_eq!(strategies, [expected_strategy], "{context}");
                } else {
                    assert!(
                        decisions.is_empty(),
                        "ineligible request: {context}, {decisions:?}"
                    );
                }
            }
            let query = base
                .clone()
                .with_count(20)
                .with_sort(SortDirective::parse(sort));
            let first = backend.search(&tenant, &query).await.unwrap();
            let cursor = first.resources.page_info.next_cursor.unwrap();
            observer.decisions.lock().unwrap().clear();
            let next = backend
                .search(&tenant, &query.clone().with_cursor(cursor))
                .with_subscriber(observer.clone())
                .await
                .unwrap();
            assert!(
                observer.decisions.lock().unwrap().is_empty(),
                "cursor must retain streaming: {label}, {sort}"
            );
            let ids: Vec<_> = next
                .resources
                .items
                .iter()
                .map(|r| r.id().to_string())
                .collect();
            assert_eq!(ids, ordered[20..40], "next page: {label}, {sort}");
            let previous = next.resources.page_info.previous_cursor.unwrap();
            let back = backend
                .search(&tenant, &query.clone().with_cursor(previous))
                .await
                .unwrap();
            let ids: Vec<_> = back
                .resources
                .items
                .iter()
                .map(|r| r.id().to_string())
                .collect();
            assert_eq!(ids, ordered[..20], "previous page: {label}, {sort}");
        }
    }
    for total in [TotalMode::Accurate, TotalMode::Estimate] {
        let mut query = sparse
            .clone()
            .with_count(20)
            .with_sort(SortDirective::parse("_id"));
        query.offset = Some(257);
        query.total = Some(total);
        observer.decisions.lock().unwrap().clear();
        let result = backend
            .search(&tenant, &query)
            .with_subscriber(observer.clone())
            .await
            .unwrap();
        let mut expected_ids: std::collections::BTreeSet<_> = (0..ROWS)
            .step_by(RARE_STRIDE)
            .map(|number| format!("r{number:05}"))
            .collect();
        if total == TotalMode::Estimate {
            expected_ids.extend(stale_ids.iter().map(|id| id.to_string()));
        }
        assert_eq!(result.total, Some(expected_ids.len() as u64), "{total:?}");
        let expected_page: Vec<_> = (0..ROWS)
            .step_by(RARE_STRIDE)
            .skip(257)
            .take(20)
            .map(|number| format!("r{number:05}"))
            .collect();
        let ids: Vec<_> = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        assert_eq!(ids, expected_page, "{total:?}");
        assert!(
            observer.decisions.lock().unwrap().is_empty(),
            "totals must not use adaptive paging: {total:?}"
        );
    }
    // A fresh backend starts with an empty decision cache, so this scenario
    // does not depend on how long the matrix above took: the first request
    // samples, the repeat after the deletion reuses that fresh decision.
    let fresh = MongoBackend::new(backend.config().clone()).unwrap();
    fresh.init_schema().await.unwrap();
    let mut query = sparse.with_count(20).with_sort(SortDirective::parse("_id"));
    query.offset = Some(257);
    observer.decisions.lock().unwrap().clear();
    fresh
        .search(&tenant, &query)
        .with_subscriber(observer.clone())
        .await
        .unwrap();
    let decisions = observer.decisions.lock().unwrap().clone();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].0, "bounded");
    assert!(
        !decisions[0].2,
        "the first request on a fresh backend must sample, not reuse"
    );
    resources
        .update_many(
            doc! {
                "tenant_id":tenant.tenant_id().as_str(), "resource_type":"Observation",
                "id":{"$lt":"r00256"},
            },
            doc! {"$set":{"is_deleted":true}},
        )
        .await
        .unwrap();
    observer.decisions.lock().unwrap().clear();
    let result = fresh
        .search(&tenant, &query)
        .with_subscriber(observer.clone())
        .await
        .unwrap();
    let decisions = observer.decisions.lock().unwrap().clone();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].0, "bounded");
    assert!(
        decisions[0].2,
        "repeat requests must reuse the cached decision"
    );
    let expected: Vec<_> = (256..ROWS)
        .step_by(RARE_STRIDE)
        .skip(257)
        .take(20)
        .map(|number| format!("r{number:05}"))
        .collect();
    let ids: Vec<_> = result
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect();
    assert_eq!(
        ids, expected,
        "a cached decision must revalidate deletion before applying the offset"
    );
    assert_eq!(result.total, None);
    let mut config = backend.config().clone();
    config.adaptive_offset_paging = false;
    let disabled = MongoBackend::new(config).unwrap();
    disabled.init_schema().await.unwrap();
    observer.decisions.lock().unwrap().clear();
    let previous_page_executions = observer
        .page_executions
        .load(std::sync::atomic::Ordering::Relaxed);
    let disabled_result = disabled
        .search(&tenant, &query)
        .with_subscriber(observer.clone())
        .await
        .unwrap();
    assert_eq!(
        disabled_result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(disabled_result.total, None);
    assert!(
        observer.decisions.lock().unwrap().is_empty(),
        "switching it off must bypass adaptive sampling"
    );
    assert_eq!(
        observer
            .page_executions
            .load(std::sync::atomic::Ordering::Relaxed),
        previous_page_executions + 1,
        "disabled offset paging must execute Page rather than direct BoundedPage"
    );
}

/// Candidate batches must count each resource once, apply offsets after all
/// predicates and liveness checks, and retain global ID order across batches.
#[tokio::test]
async fn mongodb_index_batches_preserve_counts_offsets_and_resource_filters() {
    let Some(backend) = create_backend_with_full_registry("index_batches").await else {
        eprintln!("Skipping index batches test (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("index-batches");
    let other = create_tenant("index-batches-other");
    for number in 0..1200 {
        let mut coding = vec![json!({"system": "urn:batch-test", "code": "base"})];
        if number % 3 != 0 {
            coding.push(json!({"system": "urn:batch-test", "code": "eligible"}));
        }
        backend
            .seed_create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": format!("r{number:04}"),
                    "status": "final", "code": {"coding": coding},
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    backend
        .seed_create(
            &other,
            "Observation",
            json!({"resourceType": "Observation", "id": "foreign", "status": "final", "code": {"text": "foreign"}}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let db = backend.get_database().await.unwrap();
    let tenant_id = tenant.tenant_id().as_str();
    let resources = db.collection::<Document>("resources");
    resources
        .update_one(
            doc! {"tenant_id": tenant_id, "id": "r0601"},
            doc! {"$set": {"is_deleted": true}},
        )
        .await
        .unwrap();
    let index = db.collection::<Document>("search_index");
    let mut cursor = index
        .find(doc! {"tenant_id": tenant_id, "resource_id": "r0001", "param_name": "code"})
        .await
        .unwrap();
    let mut templates = Vec::new();
    while cursor.advance().await.unwrap() {
        let mut row = cursor.deserialize_current().unwrap();
        row.remove("_id");
        templates.push(row);
    }
    assert!(!templates.is_empty());
    // Both predicates exceed the old 10,000-row cap. Duplicate values must not
    // count twice, including when the same ID occurs across cursor batches.
    for _ in 0..21 {
        let rows: Vec<_> = (0..500).flat_map(|_| templates.iter().cloned()).collect();
        index.insert_many(rows).await.unwrap();
    }
    for ghost in ["foreign", "missing"] {
        let rows: Vec<_> = templates
            .iter()
            .map(|template| {
                let mut row = template.clone();
                row.insert("resource_id", ghost);
                row
            })
            .collect();
        index.insert_many(rows).await.unwrap();
    }
    let parameter = |name: &str, kind, value: &str| SearchParameter {
        name: name.into(),
        param_type: kind,
        modifier: None,
        values: vec![SearchValue::parse(value)],
        chain: vec![],
        components: vec![],
    };
    let query = SearchQuery::new("Observation")
        .with_parameter(parameter(
            "code",
            SearchParamType::Token,
            "urn:batch-test|base",
        ))
        .with_parameter(parameter(
            "code",
            SearchParamType::Token,
            "urn:batch-test|eligible",
        ));
    let expected: Vec<_> = (0..1200)
        .filter(|number| number % 3 != 0 && *number != 601)
        .map(|number| format!("r{number:04}"))
        .collect();
    // The single-predicate count also crosses the larger count batch boundary.
    let mut single = query.clone();
    single.parameters.truncate(1);
    assert_eq!(backend.search_count(&tenant, &single).await.unwrap(), 1199);
    for direction in ["_id", "-_id"] {
        let mut ordered = expected.clone();
        if direction == "-_id" {
            ordered.reverse();
        }
        let mut query = query
            .clone()
            .with_sort(SortDirective::parse(direction))
            .with_count(301);
        query.total = Some(TotalMode::Accurate);
        if direction == "-_id" {
            query.parameters.reverse();
        }
        let ids = |result: &helios_persistence::core::SearchResult| {
            result
                .resources
                .items
                .iter()
                .map(|resource| resource.id().to_owned())
                .collect::<Vec<_>>()
        };
        let first = backend.search(&tenant, &query).await.unwrap();
        assert_eq!(first.total, Some(ordered.len() as u64));
        assert_eq!(ids(&first), ordered[..301]);
        let second = backend
            .search(
                &tenant,
                &query
                    .clone()
                    .with_cursor(first.resources.page_info.next_cursor.unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(ids(&second), ordered[301..602]);
        assert_eq!(second.total, Some(ordered.len() as u64));
        let previous = backend
            .search(
                &tenant,
                &query
                    .clone()
                    .with_cursor(second.resources.page_info.previous_cursor.unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(ids(&previous), ordered[..301]);
        for offset in [257, 700, 900] {
            let mut offset_query = query.clone().with_count(37);
            offset_query.offset = Some(offset);
            let result = backend.search(&tenant, &offset_query).await.unwrap();
            let start = (offset as usize).min(ordered.len());
            assert_eq!(
                ids(&result),
                ordered[start..(start + 37).min(ordered.len())]
            );
            assert_eq!(result.total, Some(ordered.len() as u64));
        }
    }
    // Combined first-page totals must match the unchanged page-only path for
    // one predicate too, at small and large page sizes and in both directions.
    for direction in ["_id", "-_id"] {
        for size in [1, 20, 100, 1000, 2000] {
            let mut request = single
                .clone()
                .with_sort(SortDirective::parse(direction))
                .with_count(size);
            request.total = Some(TotalMode::None);
            let page_only = backend.search(&tenant, &request).await.unwrap();
            request.total = Some(TotalMode::Accurate);
            let combined = backend.search(&tenant, &request).await.unwrap();
            let ids = |result: &helios_persistence::core::SearchResult| {
                result
                    .resources
                    .items
                    .iter()
                    .map(|r| r.id().to_owned())
                    .collect::<Vec<_>>()
            };
            assert_eq!(combined.total, Some(1199));
            assert_eq!(ids(&combined), ids(&page_only));
            assert_eq!(
                combined.resources.page_info.has_next,
                page_only.resources.page_info.has_next
            );
        }
    }
    // A resource-local condition is evaluated after index candidate matching.
    resources
        .update_many(
            doc! {"tenant_id": tenant_id},
            doc! {"$set": {"last_updated": mongodb::bson::DateTime::parse_rfc3339_str("2026-01-01T00:00:00Z").unwrap()}},
        )
        .await
        .unwrap();
    resources
        .update_many(
            doc! {"tenant_id": tenant_id, "id": {"$gte": "r0600"}},
            doc! {"$set": {"last_updated": mongodb::bson::DateTime::parse_rfc3339_str("2026-03-01T00:00:00Z").unwrap()}},
        )
        .await
        .unwrap();
    let filtered = query.clone().with_parameter(parameter(
        "_lastUpdated",
        SearchParamType::Date,
        "ge2026-02-01",
    ));
    assert_eq!(backend.search_count(&tenant, &filtered).await.unwrap(), 399);
    let empty = query.with_parameter(parameter(
        "code",
        SearchParamType::Token,
        "urn:batch-test|absent",
    ));
    assert_eq!(backend.search_count(&tenant, &empty).await.unwrap(), 0);
    for (request, total) in [(filtered, 399), (empty, 0)] {
        let mut request = request
            .with_sort(SortDirective::parse("_id"))
            .with_count(20);
        request.total = Some(TotalMode::None);
        let page_only = backend.search(&tenant, &request).await.unwrap();
        request.total = Some(TotalMode::Accurate);
        let combined = backend.search(&tenant, &request).await.unwrap();
        let ids = |result: &helios_persistence::core::SearchResult| {
            result
                .resources
                .items
                .iter()
                .map(|r| r.id().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(combined.total, Some(total));
        assert_eq!(ids(&combined), ids(&page_only));
    }
}

/// Exact counts drain multiple overlapping batches without counting duplicate,
/// stale, deleted or foreign-tenant index rows. Timestamps vary per resource,
/// rather than having the uniform timestamps typical of a bulk-loaded corpus.
#[tokio::test]
async fn mongodb_pipelined_counts_validate_every_batch() {
    let Some(backend) = create_backend_with_full_registry("pipelined_counts").await else {
        eprintln!("Skipping pipelined counts test (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("pipelined-counts");
    let tenant_id = tenant.tenant_id().as_str();
    backend
        .seed_create(
            &tenant,
            "Observation",
            json!({"resourceType": "Observation", "id": "template", "status": "final", "code": {"text": "test"}}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let db = backend.get_database().await.unwrap();
    let resources = db.collection::<Document>("resources");
    let index = db.collection::<Document>("search_index");
    let mut resource_template = resources
        .find_one(doc! {"tenant_id": tenant_id, "id": "template"})
        .await
        .unwrap()
        .unwrap();
    resource_template.remove("_id");
    let mut index_template = index
        .find_one(doc! {"tenant_id": tenant_id, "resource_id": "template", "param_name": "status"})
        .await
        .unwrap()
        .unwrap();
    index_template.remove("_id");
    resources
        .delete_one(doc! {"tenant_id": tenant_id, "id": "template"})
        .await
        .unwrap();
    index
        .delete_many(doc! {"tenant_id": tenant_id, "resource_id": "template"})
        .await
        .unwrap();

    // Four 4,096-ID batches exceed the two-batch concurrency limit and exercise
    // both replenishing the queue and draining its final partial batch.
    let count = 12_289;
    let epoch = mongodb::bson::DateTime::parse_rfc3339_str("2026-01-01T00:00:00Z")
        .unwrap()
        .timestamp_millis();
    let mut documents = Vec::new();
    let mut rows = Vec::new();
    for number in 0..count {
        let id = format!("r{number:04}");
        let mut resource = resource_template.clone();
        resource.insert("id", &id);
        resource.get_document_mut("data").unwrap().insert("id", &id);
        resource.insert(
            "last_updated",
            mongodb::bson::DateTime::from_millis(epoch + number * 1_000),
        );
        resource.insert("is_deleted", number % 7 == 0);
        documents.push(resource);
        let mut row = index_template.clone();
        row.insert("resource_id", id);
        rows.push(row.clone());
        rows.push(row);
    }
    let mut foreign = resource_template;
    foreign.insert("id", "foreign");
    foreign
        .get_document_mut("data")
        .unwrap()
        .insert("id", "foreign");
    foreign.insert("tenant_id", "other-tenant");
    documents.push(foreign);
    for id in ["foreign", "missing"] {
        let mut row = index_template.clone();
        row.insert("resource_id", id);
        rows.push(row);
    }
    resources.insert_many(documents).await.unwrap();
    index.insert_many(rows).await.unwrap();

    let parameter = |name: &str, kind, value: &str| SearchParameter {
        name: name.into(),
        param_type: kind,
        modifier: None,
        values: vec![SearchValue::parse(value)],
        chain: vec![],
        components: vec![],
    };
    let query = SearchQuery::new("Observation").with_parameter(parameter(
        "status",
        SearchParamType::Token,
        "final",
    ));
    let expected = (0..count).filter(|number| number % 7 != 0).count() as u64;
    assert_eq!(
        backend.search_count(&tenant, &query).await.unwrap(),
        expected
    );
    let filtered = query.clone().with_parameter(parameter(
        "_lastUpdated",
        SearchParamType::Date,
        "ge2026-01-01T00:30:00Z",
    ));
    let expected = (1_800..count).filter(|number| number % 7 != 0).count() as u64;
    assert_eq!(
        backend.search_count(&tenant, &filtered).await.unwrap(),
        expected
    );

    // Combined totals must retain only the extreme page IDs from every batch,
    // without truncating the total or admitting stale/foreign/deleted rows.
    for (base, first_number) in [(&query, 0), (&filtered, 1_800)] {
        let mut expected_ids: Vec<_> = (first_number..count)
            .filter(|number| number % 7 != 0)
            .map(|number| format!("r{number:04}"))
            .collect();
        expected_ids.sort();
        for direction in ["_id", "-_id"] {
            for page_size in [20, 1000] {
                let mut combined = base
                    .clone()
                    .with_sort(SortDirective::parse(direction))
                    .with_count(page_size);
                combined.total = Some(TotalMode::Accurate);
                let result = backend.search(&tenant, &combined).await.unwrap();
                let mut ordered = expected_ids.clone();
                if direction == "-_id" {
                    ordered.reverse();
                }
                assert_eq!(result.total, Some(ordered.len() as u64));
                let expected_page = ordered[..page_size as usize].to_vec();
                assert_eq!(
                    result
                        .resources
                        .items
                        .iter()
                        .map(|r| r.id().to_owned())
                        .collect::<Vec<_>>(),
                    expected_page,
                );
                let ids = |result: &helios_persistence::core::SearchResult| {
                    result
                        .resources
                        .items
                        .iter()
                        .map(|r| r.id().to_owned())
                        .collect::<Vec<_>>()
                };
                assert!(result.resources.page_info.has_next);
                let mut page_only = combined.clone();
                page_only.total = Some(TotalMode::None);
                let page = backend.search(&tenant, &page_only).await.unwrap();
                assert_eq!(ids(&page), expected_page);
                assert_eq!(page.total, None);
                assert!(page.resources.page_info.has_next);
                let next = backend
                    .search(
                        &tenant,
                        &combined
                            .clone()
                            .with_cursor(result.resources.page_info.next_cursor.unwrap()),
                    )
                    .await
                    .unwrap();
                assert_eq!(next.total, Some(ordered.len() as u64));
                assert_eq!(
                    ids(&next),
                    ordered[page_size as usize..2 * page_size as usize]
                );
                let previous = backend
                    .search(
                        &tenant,
                        &combined
                            .clone()
                            .with_cursor(next.resources.page_info.previous_cursor.unwrap()),
                    )
                    .await
                    .unwrap();
                assert_eq!(previous.total, Some(ordered.len() as u64));
                assert_eq!(ids(&previous), expected_page);

                // Includes a near-end page, an empty page and the deep-offset
                // fallback that must not allocate an offset-sized top-k buffer.
                for offset in [
                    1,
                    4_097,
                    10_001,
                    ordered.len() as u32 - 1,
                    ordered.len() as u32 + 1,
                ] {
                    let mut request = combined.clone();
                    request.offset = Some(offset);
                    let actual = backend.search(&tenant, &request).await.unwrap();
                    let start = (offset as usize).min(ordered.len());
                    let end = (start + page_size as usize).min(ordered.len());
                    assert_eq!(actual.total, Some(ordered.len() as u64));
                    assert_eq!(ids(&actual), ordered[start..end]);
                    assert_eq!(actual.resources.page_info.has_next, end < ordered.len());
                }
            }
        }
    }
    let mut empty = query
        .with_parameter(parameter(
            "_lastUpdated",
            SearchParamType::Date,
            "ge2027-01-01",
        ))
        .with_sort(SortDirective::parse("_id"))
        .with_count(20);
    empty.total = Some(TotalMode::Accurate);
    let result = backend.search(&tenant, &empty).await.unwrap();
    assert_eq!(result.total, Some(0));
    assert!(result.resources.items.is_empty());
    assert!(!result.resources.page_info.has_next);

    // The windowed page path must continue through windows in which every
    // candidate fails a resource-local predicate, and terminate when exhausted.
    empty.total = Some(TotalMode::None);
    let result = backend.search(&tenant, &empty).await.unwrap();
    assert!(result.resources.items.is_empty());
    assert!(!result.resources.page_info.has_next);
    assert_eq!(result.total, None);
}

/// Admission protects a point read while broad cursor commands occupy the pool.
/// waitForFailPoint proves the commands hold sockets before the read starts.
#[tokio::test]
async fn mongodb_broad_search_admission_protects_reads() {
    use std::sync::Arc;
    use std::time::Duration;
    let Some(connection_string) = shared_mongo::connection_string().await else {
        eprintln!(
            "Skipping mongodb_broad_search_admission_protects_reads (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    for (limit, total) in [
        (1, None),
        (2, None),
        (1, Some(TotalMode::Accurate)),
        (2, Some(TotalMode::Accurate)),
    ] {
        let app = format!("admission-{limit}-{}", uuid::Uuid::new_v4());
        let Some(backend) = build_backend(MongoBackendConfig {
            connection_string: connection_string.clone(),
            database_name: build_test_database_name(&format!("admission_{limit}")),
            app_name: Some(app.clone()),
            max_connections: Some(2),
            broad_search_concurrency: Some(limit),
            data_dir: Some(repo_data_dir()),
            ..Default::default()
        })
        .await
        else {
            eprintln!(
                "Skipping mongodb_broad_search_admission_protects_reads (MongoDB unavailable)"
            );
            return;
        };
        let backend = Arc::new(backend);
        let tenant = create_tenant("admission");
        let mut read_id = String::new();
        for _ in 0..600 {
            let patient = backend
                .seed_create(
                    &tenant,
                    "Patient",
                    json!({"resourceType":"Patient", "gender":"female"}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
            read_id = patient.id().to_string();
        }
        let mut query = SearchQuery::new("Patient");
        query.parameters.push(SearchParameter {
            name: "gender".into(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("female")],
            chain: vec![],
            components: vec![],
        });
        query.total = total;
        let failpoint = bulk_submit::FailPoint::enable(
            &app,
            doc! {"failCommands": ["getMore"], "blockConnection": true, "blockTimeMS": 3000},
            doc! {"times": limit as i32},
        )
        .await
        .expect("enableTestCommands required");
        let mut searches = Vec::new();
        for _ in 0..2 {
            let (backend, tenant, query) = (backend.clone(), tenant.clone(), query.clone());
            searches.push(tokio::spawn(async move {
                backend.search(&tenant, &query).await
            }));
        }
        failpoint.wait_until_entered(limit as i64).await;
        let read = backend.read(&tenant, "Patient", &read_id);
        tokio::pin!(read);
        if limit == 1 {
            let resource = tokio::time::timeout(Duration::from_secs(1), &mut read)
                .await
                .expect("point read should have a free connection")
                .unwrap();
            assert_eq!(resource.unwrap().id(), read_id);
            assert!(searches.iter().all(|task| !task.is_finished()));
        } else {
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut read)
                    .await
                    .is_err(),
                "both pool connections should be occupied"
            );
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), &mut read)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .id(),
                read_id
            );
        }
        failpoint.off().await;
        for search in searches {
            let result = tokio::time::timeout(Duration::from_secs(15), search)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.total, total.map(|_| 600));
        }
    }
}

/// Separate page and total work reuse each predicate observation, including a
/// repeated parameter, while retaining every predicate in actual matching.
#[tokio::test]
async fn mongodb_request_reuses_page_probes_for_separate_total() {
    use tracing::instrument::WithSubscriber;
    // The default probe timeout is short enough that a loaded host times
    // probes out and changes the plan; a generous one keeps the counts fixed.
    let Some(connection_string) = shared_mongo::connection_string().await else {
        return;
    };
    let Some(backend) = build_backend(MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name("request_probes"),
        data_dir: Some(repo_data_dir()),
        probe_timeout_ms: 10_000,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let tenant = create_tenant("request-probes");
    for number in 0..20 {
        backend.seed_create(&tenant, "Observation", json!({
            "resourceType":"Observation", "id":format!("p{number:02}"),
            "status":"final", "code":{"coding":[{"system":"urn:request-probes", "code":"base"}]},
        }), FhirVersion::default()).await.unwrap();
    }
    let token = |name: &str, value: &str| SearchParameter {
        name: name.into(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq(value)],
        chain: vec![],
        components: vec![],
    };
    let mut query = SearchQuery::new("Observation")
        .with_count(5)
        .with_sort(SortDirective::parse("_lastUpdated"))
        .with_parameter(token("code", "urn:request-probes|base"))
        .with_parameter(token("status", "final"))
        .with_parameter(token("code", "urn:request-probes|base"));
    query.total = Some(TotalMode::Accurate);
    let log = PageStrategyLog::default();
    let result = backend
        .search(&tenant, &query)
        .with_subscriber(log.clone())
        .await
        .unwrap();
    assert_eq!(result.total, Some(20));
    assert_eq!(result.resources.items.len(), 5);
    assert_eq!(
        *log.probes.lock().unwrap(),
        vec![(2, 4)],
        "two distinct probes, one repeated page predicate and three reused count predicates"
    );
}

#[derive(Clone)]
struct PageStrategyLog {
    decisions: Arc<std::sync::Mutex<Vec<(String, u64, bool)>>>,
    page_executions: Arc<std::sync::atomic::AtomicUsize>,
    probes: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
}

impl Default for PageStrategyLog {
    fn default() -> Self {
        pin_tracing_interest();
        Self {
            decisions: Default::default(),
            page_executions: Default::default(),
            probes: Default::default(),
        }
    }
}

/// `tracing-core` caches a callsite's interest when it first runs. While at
/// most one dispatcher is registered it asks only the running thread's
/// default, so another test's search can cache `never` for an event that a
/// scoped `PageStrategyLog` on this thread is waiting for (#1942). Two
/// permanent dispatchers that answer `sometimes` keep every registration on
/// the full list and leave each event to the dispatcher current when it fires.
fn pin_tracing_interest() {
    static PINS: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
    PINS.get_or_init(|| {
        [
            tracing::Dispatch::new(SometimesInterest),
            tracing::Dispatch::new(SometimesInterest),
        ]
    });
}

struct SometimesInterest;

impl tracing::Subscriber for SometimesInterest {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        false
    }
    // Leaves the global max level to the dispatchers that record events.
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::OFF)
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

#[derive(Default)]
struct PageStrategyVisitor {
    strategy: Option<String>,
    live_matches: Option<u64>,
    cached: Option<bool>,
    probe_requests: Option<u64>,
    probe_reuses: Option<u64>,
}

impl tracing::field::Visit for PageStrategyVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "page_strategy" {
            self.strategy = Some(value.to_string());
        }
    }
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        match field.name() {
            "live_matches" => self.live_matches = Some(value),
            "probe_requests" => self.probe_requests = Some(value),
            "probe_reuses" => self.probe_reuses = Some(value),
            _ => {}
        }
    }
    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        if field.name() == "cached" {
            self.cached = Some(value);
        }
    }
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

impl tracing::Subscriber for PageStrategyLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "helios_mongodb_page"
            || metadata.target() == "helios_mongodb_plan"
            || (metadata.is_span() && metadata.name() == "execute_page")
    }
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::DEBUG)
    }
    fn new_span(&self, attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        if attributes.metadata().name() == "execute_page" {
            self.page_executions
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = PageStrategyVisitor::default();
        event.record(&mut visitor);
        if let (Some(requests), Some(reuses)) = (visitor.probe_requests, visitor.probe_reuses) {
            self.probes.lock().unwrap().push((requests, reuses));
        }
        if let Some(strategy) = visitor.strategy {
            self.decisions.lock().unwrap().push((
                strategy,
                visitor.live_matches.unwrap(),
                visitor.cached.unwrap(),
            ));
        }
    }
}

/// `PUT`/`DELETE Type?criteria` entries resolve on the transaction's session:
/// no match creates, one match updates or deletes, several roll the bundle
/// back, and a `urn:uuid` reference to the conditional entry resolves either way.
#[tokio::test]
async fn mongodb_integration_transaction_bundle_conditional_url_entries() {
    const TEST: &str = "mongodb_integration_transaction_bundle_conditional_url_entries";
    let Some(backend) = create_backend_with_full_registry("bundle_conditional_url_entries").await
    else {
        eprintln!("Skipping {TEST} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-bundle-conditional-url");
    let criteria_url = "Patient?identifier=http://example.org/mrn|MRN-TX-URL-1";
    let criteria = conditional_url_suite::with_typed_criteria(
        &backend,
        &tenant,
        BundleEntry {
            url: criteria_url.to_string(),
            ..Default::default()
        },
    )
    .criteria;
    let patient = |family: &str| {
        json!({
            "resourceType": "Patient",
            "identifier": [{"system": "http://example.org/mrn", "value": "MRN-TX-URL-1"}],
            "name": [{"family": family}]
        })
    };
    let put_and_observe = |family: &str| {
        vec![
            BundleEntry {
                method: BundleMethod::Put,
                url: criteria_url.to_string(),
                criteria: criteria.clone(),
                resource: Some(patient(family)),
                full_url: Some("urn:uuid:patient".to_string()),
                ..Default::default()
            },
            BundleEntry {
                method: BundleMethod::Post,
                url: "Observation".to_string(),
                resource: Some(json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
                    "subject": {"reference": "urn:uuid:patient"}
                })),
                ..Default::default()
            },
        ]
    };

    let Some(created) =
        process_transaction_or_skip(&backend, &tenant, put_and_observe("Created"), TEST).await
    else {
        return;
    };
    assert_eq!(created.entries[0].status, 201);
    assert_eq!(created.entries[0].effect, BundleEntryEffect::Created);
    let id = created.entries[0].resource.as_ref().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        created.entries[1].resource.as_ref().unwrap()["subject"]["reference"],
        format!("Patient/{id}"),
        "a reference to a conditional PUT that created resolves to the new id"
    );

    let updated = backend
        .process_transaction(&tenant, put_and_observe("Updated"), FhirVersion::default())
        .await
        .unwrap();
    assert_eq!(updated.entries[0].status, 200);
    assert_eq!(updated.entries[0].effect, BundleEntryEffect::Updated);
    assert_eq!(updated.entries[0].resource.as_ref().unwrap()["id"], id);
    assert_eq!(
        updated.entries[0].resource.as_ref().unwrap()["meta"]["versionId"],
        "2"
    );
    assert_eq!(
        updated.entries[1].resource.as_ref().unwrap()["subject"]["reference"],
        format!("Patient/{id}"),
        "a reference to a conditional PUT that matched resolves to the match"
    );
    assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 1);
    assert_eq!(
        backend.count(&tenant, Some("Observation")).await.unwrap(),
        2
    );

    let delete = || {
        vec![BundleEntry {
            method: BundleMethod::Delete,
            url: criteria_url.to_string(),
            criteria: criteria.clone(),
            ..Default::default()
        }]
    };
    let deleted = backend
        .process_transaction(&tenant, delete(), FhirVersion::default())
        .await
        .unwrap();
    assert_eq!(deleted.entries[0].status, 204);
    assert_eq!(deleted.entries[0].effect, BundleEntryEffect::Deleted);
    // A soft delete answers `Gone` on this backend.
    assert!(
        matches!(
            backend.read(&tenant, "Patient", &id).await,
            Err(StorageError::Resource(ResourceError::Gone { .. }))
        ),
        "the matched Patient must be gone"
    );
    let deleted_again = backend
        .process_transaction(&tenant, delete(), FhirVersion::default())
        .await
        .unwrap();
    assert_eq!(deleted_again.entries[0].status, 204);
    assert_eq!(deleted_again.entries[0].effect, BundleEntryEffect::NotFound);

    for family in ["One", "Two"] {
        backend
            .seed_create(&tenant, "Patient", patient(family), FhirVersion::default())
            .await
            .unwrap();
    }
    let ambiguous = vec![
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({"resourceType": "Patient", "name": [{"family": "Plain"}]})),
            ..Default::default()
        },
        BundleEntry {
            method: BundleMethod::Put,
            url: criteria_url.to_string(),
            criteria: criteria.clone(),
            resource: Some(patient("Ambiguous")),
            ..Default::default()
        },
    ];
    let error = backend
        .process_transaction(&tenant, ambiguous, FhirVersion::default())
        .await
        .expect_err("two matches must fail the bundle");
    match error {
        TransactionError::MultipleMatches { operation, count } => {
            assert_eq!(operation, "update");
            assert_eq!(count, 2);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(
        backend.count(&tenant, Some("Patient")).await.unwrap(),
        2,
        "the ambiguous transaction must not persist the plain create"
    );
}

#[path = "mongodb/covered_membership.rs"]
mod covered_membership;

/// #1896: composites, `:identifier` and compartments on the bounded plans;
/// the pair check's hint; the ignored over-cap harness.
#[path = "mongodb/composite_plan.rs"]
mod composite_plan;

/// `tuple_code` of token+quantity composites and the one-scan search it enables.
#[path = "mongodb/composite_tuple.rs"]
mod composite_tuple;

/// #2233: the batched candidate consumer through every caller, above three
/// 4,096-id batches, on the default and on a one-connection pool.
#[path = "mongodb/batch_consumer.rs"]
mod batch_consumer;

/// #2254: searches and view runs restricted to one stored FHIR version. The
/// same type is stored under R4 and R5, so both features are needed.
#[cfg(all(feature = "R4", feature = "R5"))]
#[path = "mongodb/fhir_version_filter.rs"]
mod fhir_version_filter;

/// The backend-agnostic FHIR version filter suite (#2254), run by
/// `fhir_version_filter::mongodb_search_honors_fhir_version`.
#[cfg(all(feature = "R4", feature = "R5"))]
#[path = "search/fhir_version_filter_suite.rs"]
mod fhir_version_filter_suite;

/// The backend-agnostic SoF runner check for the FHIR version filter (#2254),
/// run by `fhir_version_filter::mongodb_sof_runner_honors_fhir_version`.
#[cfg(all(feature = "R4", feature = "R5"))]
#[path = "common/sof_fhir_version_filter.rs"]
mod sof_fhir_version_filter;

#[path = "mongodb/transaction_regressions.rs"]
mod transaction_regressions;

/// Runs one `bundle_identity_suite` scenario on a backend with the full
/// registry, skipped where transactions are unavailable.
macro_rules! mongodb_bundle_identity_test {
    ($test_name:ident, $scenario:ident) => {
        #[tokio::test]
        async fn $test_name() {
            let Some(backend) = create_backend_with_full_registry(stringify!($scenario)).await
            else {
                eprintln!(
                    "Skipping {} (requires Docker or HFS_TEST_MONGODB_URL)",
                    stringify!($test_name)
                );
                return;
            };
            let tenant = create_tenant(concat!("tenant-identity-", stringify!($scenario)));
            if process_transaction_or_skip(&backend, &tenant, vec![], stringify!($test_name))
                .await
                .is_none()
            {
                return;
            }
            bundle_identity_suite::$scenario(&backend, &tenant).await;
        }
    };
}

mongodb_bundle_identity_test!(
    mongodb_integration_post_resolves_a_later_instance_put,
    post_resolves_a_later_instance_put
);
mongodb_bundle_identity_test!(
    mongodb_integration_post_resolves_a_later_conditional_put_that_creates,
    post_resolves_a_later_conditional_put_that_creates
);
mongodb_bundle_identity_test!(
    mongodb_integration_post_resolves_a_later_post,
    post_resolves_a_later_post
);
mongodb_bundle_identity_test!(
    mongodb_integration_post_resolves_a_later_if_none_exist_match,
    post_resolves_a_later_if_none_exist_match
);
mongodb_bundle_identity_test!(
    mongodb_integration_put_then_patch_on_one_id_rolls_back,
    put_then_patch_on_one_id_rolls_back
);
mongodb_bundle_identity_test!(
    mongodb_integration_two_puts_on_one_id_roll_back,
    two_puts_on_one_id_roll_back
);
mongodb_bundle_identity_test!(
    mongodb_integration_conditional_delete_without_a_match_reports_not_found,
    conditional_delete_without_a_match_reports_not_found
);
mongodb_bundle_identity_test!(
    mongodb_integration_instance_delete_with_nothing_to_delete_reports_not_found,
    instance_delete_with_nothing_to_delete_reports_not_found
);
mongodb_bundle_identity_test!(
    mongodb_integration_changed_conditional_target_after_a_written_reference_rolls_back,
    changed_conditional_target_after_a_written_reference_rolls_back
);
mongodb_bundle_identity_test!(
    mongodb_integration_put_over_a_deleted_id_restores_it,
    put_over_a_deleted_id_restores_it
);

#[path = "mongodb/missing_index.rs"]
mod missing_index;

/// #2233: characterization net of `:missing=true` totals and pages.
#[path = "mongodb/missing_equivalence.rs"]
mod missing_equivalence;

/// #2233: `explain` of the two counts that make up a `:missing=true` total.
#[path = "mongodb/missing_split_plans.rs"]
mod missing_split_plans;

/// #2233 Stage 2: net of exact totals that mix `:missing=true` with `:not`,
/// `:missing=false`, an unsupported `:missing` and resource-level conditions.
#[path = "mongodb/missing_mixed_net.rs"]
mod missing_mixed_net;

/// #2006: write, storage and cache cost of `missing_params` metadata.
#[path = "mongodb/missing_params_cost_bench.rs"]
mod missing_params_cost_bench;

/// #2004: positive filters combined with metadata `:missing=true` at volume.
#[path = "mongodb/missing_positive_bench.rs"]
mod missing_positive_bench;

/// #2285: complement and unfiltered parameter-sort measurement harness.
#[path = "mongodb/complement_sort_bench.rs"]
mod complement_sort_bench;

/// #2285: an unfiltered `_sort` by a search parameter has no cursor, so its
/// offset is bounded: a window reaching past the 300,000-id cap answers
/// `TooManyResults` (HTTP 422) instead of ordering the whole type. Windows
/// within the cap keep the ordering, `has_next` and `total` of before.
#[tokio::test]
async fn mongodb_integration_unfiltered_param_sort_is_bounded() {
    let Some(backend) = create_backend_with_full_registry("param_sort_bounded").await else {
        eprintln!(
            "Skipping mongodb_integration_unfiltered_param_sort_is_bounded (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let tenant = create_tenant("tenant-param-sort-bounded");
    // Dates ascending by number, except 3 and 6, which have none and sort last
    // in id order.
    for number in 1..=7 {
        let mut resource = json!({
            "resourceType": "Patient",
            "id": format!("psb-{number}"),
            "name": [{"family": format!("Psb-{number}")}],
        });
        if number != 3 && number != 6 {
            resource["birthDate"] = json!(format!("19{:02}-01-01", 70 + number));
        }
        backend
            .seed_create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
    }
    let sort =
        |value: &str| SortDirective::parse(value).with_param_type(Some(SearchParamType::Date));
    let page = |sort_value: &str, count: u32, offset: u32| {
        let mut query = SearchQuery::new("Patient")
            .with_sort(sort(sort_value))
            .with_count(count);
        query.offset = Some(offset);
        query.total = Some(TotalMode::Accurate);
        query
    };
    let ids = |result: &helios_persistence::core::SearchResult| {
        result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>()
    };

    // Ascending, three pages: keyed rows first, the keyless tail in id order.
    let expected = [
        "psb-1", "psb-2", "psb-4", "psb-5", "psb-7", "psb-3", "psb-6",
    ];
    for (offset, has_next) in [(0u32, true), (3, true), (6, false)] {
        let result = backend
            .search(&tenant, &page("birthdate", 3, offset))
            .await
            .unwrap();
        let start = offset as usize;
        assert_eq!(
            ids(&result),
            expected[start..(start + 3).min(expected.len())],
            "offset {offset}"
        );
        assert_eq!(
            result.resources.page_info.has_next, has_next,
            "offset {offset}"
        );
        assert_eq!(result.resources.page_info.has_previous, offset > 0);
        assert_eq!(result.total, Some(7), "offset {offset}");
    }

    // Descending: the keyed rows reverse, the keyless ones still come last.
    let result = backend
        .search(&tenant, &page("-birthdate", 5, 0))
        .await
        .unwrap();
    assert_eq!(ids(&result), ["psb-7", "psb-5", "psb-4", "psb-2", "psb-1"]);
    assert!(result.resources.page_info.has_next);
    assert_eq!(result.total, Some(7));

    // A window ending exactly at the cap is served; one past it is refused.
    let result = backend
        .search(&tenant, &page("birthdate", 100, 299_900))
        .await
        .unwrap();
    assert!(ids(&result).is_empty());
    assert!(!result.resources.page_info.has_next);
    let err = backend
        .search(&tenant, &page("birthdate", 101, 299_900))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Search(helios_persistence::error::SearchError::TooManyResults {
                max: 300_000,
                ..
            })
        ),
        "unexpected error: {err:?}"
    );
}

#[path = "mongodb/reindex_failures.rs"]
mod reindex_failures;

#[path = "mongodb/tenant_purge_races.rs"]
mod tenant_purge_races;

// ============================================================================
// T2 cluster suite — F5 resource version-id race (restore path).
// ============================================================================
//
// Two independently constructed `MongoBackend`s on ONE database play
// "instance A" and "instance B"; `create_backend` mints a fresh database per
// call, so the second handle is built from the first's config instead. Mongo's
// restore was already a version-guarded CAS; what these rows pin is that a
// lost race is *retried* by `create_or_update` rather than surfacing a 404 on
// a PUT, and that the loser reports `VersionConflict` with the stored version.

use cluster_harness as harness;

/// Two fresh handles, one database. `None` when Mongo is unavailable (the
/// suite's usual skip convention).
async fn two_mongo_handles(test_name: &str) -> Option<(MongoBackend, MongoBackend)> {
    let connection_string = shared_mongo::connection_string().await?;
    let a = build_backend(MongoBackendConfig {
        connection_string: connection_string.clone(),
        database_name: build_test_database_name(test_name),
        max_connections: Some(1),
        ..Default::default()
    })
    .await?;
    let b = build_backend(MongoBackendConfig {
        connection_string,
        database_name: a.config().database_name.clone(),
        max_connections: Some(1),
        ..Default::default()
    })
    .await?;
    Some((a, b))
}

/// Asserts a resource's history holds every version exactly once,
/// contiguous from 1 — no duplicate version_ids, no lost history rows.
async fn assert_mongo_history_versions(
    backend: &MongoBackend,
    tenant: &TenantContext,
    resource_type: &str,
    id: &str,
    expected_len: u64,
) {
    let history = backend
        .history_instance(
            tenant,
            resource_type,
            id,
            &HistoryParams::new().include_deleted(true),
        )
        .await
        .unwrap();
    let mut versions: Vec<u64> = history
        .items
        .iter()
        .map(|e| e.resource.version_id().parse().unwrap())
        .collect();
    versions.sort_unstable();
    assert_eq!(
        versions,
        (1..=expected_len).collect::<Vec<_>>(),
        "history must hold every version exactly once"
    );
}

/// Creates a Patient and soft-deletes it, returning its id: version 1 is the
/// create, version 2 the tombstone.
async fn seed_mongo_tombstone(backend: &MongoBackend, tenant: &TenantContext) -> String {
    let created = backend
        .seed_create(
            tenant,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": "Seed"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .seed_delete(tenant, "Patient", created.id())
        .await
        .unwrap();
    created.id().to_string()
}

/// DoD rows (F5, restore path): two instances race unconditional PUTs onto
/// one soft-deleted id; both succeed (winner restores, loser converges through
/// the update arm), history is contiguous 1..=4 and the newest entry carries
/// the live body. Without the retry the loser's CAS miss surfaced as a 404.
#[tokio::test]
async fn mongodb_integration_cluster_restore_deleted_race_keeps_history_coherent() {
    let Some((a, b)) = two_mongo_handles("cluster_restore_race").await else {
        return;
    };
    let (a, b) = (Arc::new(a), Arc::new(b));
    let tenant = create_tenant("cluster-f5-restore");

    for round in 0..5 {
        let id = seed_mongo_tombstone(&a, &tenant).await;

        let (ra, rb) = (Arc::clone(&a), Arc::clone(&b));
        let (tenant_a, tenant_b) = (tenant.clone(), tenant.clone());
        let (id_a, id_b) = (id.clone(), id.clone());
        let (res_a, res_b) = harness::race2(
            async move {
                ra.create_or_update(
                    &tenant_a,
                    "Patient",
                    &id_a,
                    json!({"resourceType": "Patient", "name": [{"family": "FromA"}]}),
                    FhirVersion::default(),
                )
                .await
            },
            async move {
                rb.create_or_update(
                    &tenant_b,
                    "Patient",
                    &id_b,
                    json!({"resourceType": "Patient", "name": [{"family": "FromB"}]}),
                    FhirVersion::default(),
                )
                .await
            },
        )
        .await;

        let (stored_a, created_a) =
            res_a.unwrap_or_else(|e| panic!("round {round}: PUT via A must succeed: {e:?}"));
        let (stored_b, created_b) =
            res_b.unwrap_or_else(|e| panic!("round {round}: PUT via B must succeed: {e:?}"));

        let restored = |flag: bool| flag.then_some(());
        harness::assert_exactly_one(
            &restored(created_a),
            &restored(created_b),
            &format!("round {round}: the restore of one tombstone"),
        );
        assert_ne!(
            stored_a.version_id(),
            stored_b.version_id(),
            "round {round}: racing writers must never assign the same version"
        );

        let current = a.read(&tenant, "Patient", &id).await.unwrap().unwrap();
        assert_eq!(current.version_id(), "4", "round {round}");
        assert!(!current.is_deleted(), "round {round}");
        assert_mongo_history_versions(&b, &tenant, "Patient", &id, 4).await;

        let history = b
            .history_instance(
                &tenant,
                "Patient",
                &id,
                &HistoryParams::new().include_deleted(true),
            )
            .await
            .unwrap();
        let newest = history
            .items
            .iter()
            .max_by_key(|e| e.resource.version_id().parse::<u64>().unwrap())
            .unwrap();
        assert_eq!(
            newest.resource.content(),
            current.content(),
            "round {round}: newest history entry must carry the live body"
        );
    }
}

/// DoD row (F5, restore path): isolation — a PUT onto the same id under
/// another tenant creates a fresh version-1 resource there and leaves the
/// first tenant's tombstone untouched.
#[tokio::test]
async fn mongodb_integration_cluster_restore_deleted_wrong_tenant_creates_not_restores() {
    let Some((a, b)) = two_mongo_handles("cluster_restore_iso").await else {
        return;
    };
    let tenant = create_tenant("cluster-f5-restore-iso");
    let id = seed_mongo_tombstone(&a, &tenant).await;

    let other = create_tenant("cluster-f5-restore-other");
    let (stored, created) = b
        .create_or_update(
            &other,
            "Patient",
            &id,
            json!({"resourceType": "Patient", "name": [{"family": "Other"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert!(created, "the other tenant must get a fresh resource");
    assert_eq!(stored.version_id(), "1");
    assert_eq!(stored.tenant_id().as_str(), other.tenant_id().as_str());

    match a.read(&tenant, "Patient", &id).await {
        Err(StorageError::Resource(ResourceError::Gone { .. })) => {}
        got => panic!("first tenant's resource must still be deleted, got {got:?}"),
    }
    assert_mongo_history_versions(&a, &tenant, "Patient", &id, 2).await;
}

/// Every index the search offload leaves unused, as `(collection, name)` pairs
/// that the standalone boot builds (`IndexBuildMode::Inline` in these tests).
async fn search_side_index_names(
    backend: &MongoBackend,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .unwrap();
    let db = client.database(&backend.config().database_name);
    (
        index_names(&db, "search_index").await,
        index_names(&db, "search_index_contained").await,
        index_names(&db, "resources").await,
    )
}

/// With search offloaded to Elasticsearch (mongo-es), a fresh boot builds none
/// of the `search_index` / `search_index_contained` indexes nor
/// `idx_resources_missing_params(_fp)`, both builders report `Skipped`, and
/// readiness does not require any of them (#2289).
#[tokio::test]
async fn mongodb_integration_offloaded_boot_skips_search_side_indexes() {
    let Some(backend) =
        create_backend_with_search_offloaded("offloaded_boot_skips_search_indexes", true).await
    else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };

    let (search, contained, resources) = search_side_index_names(&backend).await;
    assert!(
        search.iter().all(|n| n == "_id_"),
        "offloaded boot must not build search_index indexes, got {search:?}"
    );
    assert!(
        contained.iter().all(|n| n == "_id_"),
        "offloaded boot must not build search_index_contained indexes, got {contained:?}"
    );
    assert!(
        !resources
            .iter()
            .any(|n| n.starts_with("idx_resources_missing_params")),
        "offloaded boot must not build the missing_params indexes, got {resources:?}"
    );
    // The CRUD indexes are still there.
    assert!(resources.contains(&"idx_resources_identity".to_string()));
    assert!(resources.contains(&"idx_resources_type_scan".to_string()));

    assert!(matches!(
        backend.wait_for_search_index_build().await,
        Some(BuildOutcome::Skipped { .. })
    ));
    assert!(matches!(
        backend.wait_for_missing_index_build().await,
        Some(BuildOutcome::Skipped { .. })
    ));

    ResourceStorage::readiness_check(&backend)
        .await
        .expect("an offloaded node is ready without the search-side indexes");

    // The CRUD indexes remain required.
    drop_test_index(&backend, "resources", "idx_resources_type_scan").await;
    assert_eq!(
        readiness_failure(&backend).await,
        "Required query index is missing: resources.idx_resources_type_scan"
    );
}

/// The standalone counterpart: the same boot builds the search-side indexes and
/// readiness still requires them, so dropping one makes the node not ready.
#[tokio::test]
async fn mongodb_integration_standalone_boot_keeps_search_side_indexes() {
    let Some(backend) =
        create_backend_with_search_offloaded("standalone_boot_keeps_search_indexes", false).await
    else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };

    let (search, contained, resources) = search_side_index_names(&backend).await;
    assert!(
        search.contains(&"idx_search_composite".to_string()),
        "{search:?}"
    );
    assert!(
        contained.contains(&"idx_search_contained_composite_slot_probe".to_string()),
        "{contained:?}"
    );
    assert!(
        resources.contains(&"idx_resources_missing_params".to_string()),
        "{resources:?}"
    );
    assert!(matches!(
        backend.wait_for_missing_index_build().await,
        Some(BuildOutcome::Built { .. } | BuildOutcome::UpToDate)
    ));

    ResourceStorage::readiness_check(&backend)
        .await
        .expect("standalone node is ready");

    drop_test_index(&backend, "search_index", "idx_search_composite").await;
    assert_eq!(
        readiness_failure(&backend).await,
        "Required query index is missing: search_index.idx_search_composite"
    );
    backend.init_schema().await.expect("recreate");
    drop_test_index(&backend, "resources", "idx_resources_missing_params").await;
    assert_eq!(
        readiness_failure(&backend).await,
        "Required query index is missing: resources.idx_resources_missing_params"
    );
}

/// Switching a database from mongo-es to the standalone backend (#2289): the
/// standalone boot rebuilds the search-side indexes by itself, searches see
/// nothing until `$reindex` (the offloaded writes never wrote search rows), and
/// after `$reindex` search and `:missing` answer correctly.
#[tokio::test]
async fn mongodb_integration_offloaded_to_standalone_switch_rebuilds_and_reindexes() {
    use helios_persistence::search::{ReindexOperation, ReindexRequest, ReindexStatus};

    let Some(offloaded) =
        create_backend_with_search_offloaded("offloaded_to_standalone_switch", true).await
    else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("tenant-offloaded-switch");
    for (id, gender) in [("sw-male", Some("male")), ("sw-nogender", None)] {
        let mut patient = json!({"resourceType": "Patient", "id": id});
        if let Some(gender) = gender {
            patient["gender"] = json!(gender);
        }
        offloaded
            .create(&tenant, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }
    let (search, _, resources) = search_side_index_names(&offloaded).await;
    assert!(search.iter().all(|n| n == "_id_"), "{search:?}");
    assert!(
        !resources.contains(&"idx_resources_missing_params".to_string()),
        "{resources:?}"
    );

    // The same database, now booted as the standalone backend.
    let mut config = offloaded.config().clone();
    config.search_offloaded = false;
    drop(offloaded);
    let Some(standalone) = build_backend(config).await else {
        eprintln!("Skipping (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };

    // The boot recreated every index the standalone backend reads and requires.
    let (search, contained, resources) = search_side_index_names(&standalone).await;
    assert!(
        search.contains(&"idx_search_composite".to_string()),
        "{search:?}"
    );
    assert!(
        contained.contains(&"idx_search_contained_composite_slot_probe".to_string()),
        "{contained:?}"
    );
    assert!(matches!(
        standalone.wait_for_search_index_build().await,
        Some(BuildOutcome::Built { .. } | BuildOutcome::UpToDate)
    ));
    assert!(matches!(
        standalone.wait_for_missing_index_build().await,
        Some(BuildOutcome::Built { .. } | BuildOutcome::UpToDate)
    ));
    let (_, _, resources_after) = search_side_index_names(&standalone).await;
    assert!(
        resources_after.contains(&"idx_resources_missing_params".to_string()),
        "{resources:?} -> {resources_after:?}"
    );
    ResourceStorage::readiness_check(&standalone)
        .await
        .expect("the standalone node is ready after the switch");

    let gender = |modifier, value: &str| {
        SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "gender".to_string(),
            param_type: SearchParamType::Token,
            modifier,
            values: vec![SearchValue::eq(value)],
            chain: vec![],
            components: vec![],
        })
    };
    let ids = |result: &helios_persistence::core::SearchResult| {
        let mut ids = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    // Before `$reindex` the search rows do not exist.
    let before = standalone
        .search(&tenant, &gender(None, "male"))
        .await
        .unwrap();
    assert!(ids(&before).is_empty(), "{:?}", ids(&before));

    let registries = standalone.tenant_registries().clone();
    let standalone = Arc::new(standalone);
    let reindex = ReindexOperation::new(standalone.clone(), registries);
    let job = reindex
        .start(
            tenant.clone(),
            ReindexRequest {
                clear_existing: false,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let progress = tokio::time::timeout(tokio::time::Duration::from_secs(30), async {
        loop {
            let progress = reindex.get_progress(&job).await.unwrap();
            if !progress.status.is_running() {
                break progress;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("tenant reindex timed out");
    assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");

    let found = standalone
        .search(&tenant, &gender(None, "male"))
        .await
        .unwrap();
    assert_eq!(ids(&found), vec!["sw-male"]);
    let missing = standalone
        .search(&tenant, &gender(Some(SearchModifier::Missing), "true"))
        .await
        .unwrap();
    assert_eq!(ids(&missing), vec!["sw-nogender"]);
}

#[cfg(feature = "R4")]
#[tokio::test]
async fn mongodb_integration_sof_peek_slice_contract() {
    let Some(backend) = create_backend("sof_peek_contract").await else {
        eprintln!(
            "Skipping mongodb_integration_sof_peek_slice_contract (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let runner = backend.sof_runner().expect("MongoDB provides a SOF runner");
    let union_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": [{
            "unionAll": [
                {"column": [{"name": "id", "path": "id"}]}
            ]
        }]
    });
    assert_eq!(runner.max_slice_page(&union_view), Some(1024));

    sof_peek::run_suite(
        &backend,
        runner.clone(),
        "mongo-peek",
        sof_peek::PeekSuiteOptions::default(),
    )
    .await;
    sof_peek::run_cohort_suite(&backend, runner.clone(), "mongo-peek", true).await;
    sof_peek::run_g1_flatness_standin(&backend, runner, "mongo-peek", 2_048).await;
}

/// Runs the shared peek-by-slice contract suite against a MongoDB database
/// initialised with `search_offloaded = true` (the mongo-es index layout,
/// where `idx_resources_live_id` is absent and slice reads fall back to
/// `idx_resources_identity`).
#[cfg(feature = "R4")]
#[tokio::test]
async fn mongodb_integration_sof_peek_slice_contract_search_offloaded() {
    let Some(backend) =
        create_backend_with_search_offloaded("sof_peek_contract_offloaded", true).await
    else {
        eprintln!(
            "Skipping mongodb_integration_sof_peek_slice_contract_search_offloaded (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let runner = backend.sof_runner().expect("MongoDB provides a SOF runner");
    sof_peek::run_suite(
        &backend,
        runner.clone(),
        "mongo-peek-offloaded",
        sof_peek::PeekSuiteOptions::default(),
    )
    .await;
    sof_peek::run_cohort_suite(&backend, runner.clone(), "mongo-peek-offloaded", false).await;
    sof_peek::run_g1_flatness_standin(&backend, runner, "mongo-peek-offloaded", 2_048).await;
}

#[cfg(all(feature = "R4", feature = "R5"))]
#[tokio::test]
async fn mongodb_integration_sof_peek_slice_fhir_version_contract() {
    let Some(backend) = create_backend("sof_peek_fhir_version").await else {
        eprintln!(
            "Skipping mongodb_integration_sof_peek_slice_fhir_version_contract (requires Docker or HFS_TEST_MONGODB_URL)"
        );
        return;
    };
    let runner = backend.sof_runner().expect("MongoDB provides a SOF runner");
    sof_peek::run_fhir_version_slice_suite(&backend, runner, "mongo-peek-ver").await;
}
