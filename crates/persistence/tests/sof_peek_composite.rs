//! Peek-by-slice contract tests through `CompositeStorage` (`sqlite-elasticsearch`).
//!
//! Proves that `CompositeStorage::sof_runner()` delegates slice peeks cleanly
//! to the primary storage runner under a real `sqlite-elasticsearch` composite
//! configuration (`search_offloaded = true` on SQLite).
//!
//! - `sof_peek_composite_sqlite_es_wiremock` runs without Docker against a
//!   `wiremock` Elasticsearch HTTP mock.
//! - `es_integration_sof_peek_composite_sqlite_es` runs against a real
//!   Elasticsearch testcontainer.
//!
//! Run all tests (requires Docker for `es_integration_*`):
//!   `cargo test -p helios-persistence --features elasticsearch --test sof_peek_composite`
//!
//! Run without Docker:
//!   `cargo test -p helios-persistence --features elasticsearch --test sof_peek_composite -- --skip es_integration`

#![cfg(all(feature = "sqlite", feature = "elasticsearch", feature = "R4"))]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use helios_fhir::FhirVersion;
use helios_persistence::backends::elasticsearch::{
    ElasticsearchBackend, ElasticsearchConfig, WriteRefreshPolicy,
};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::composite::{
    CompositeConfig, CompositeStorage, DynSearchProvider, DynStorage, SyncMode,
};
use helios_persistence::core::{Backend, BackendKind, ResourceStorage};
use helios_persistence::search::{SearchParameterLoader, TenantSearchRegistries};
use serde_json::{Value, json};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

#[path = "common/sof_peek.rs"]
mod sof_peek;

fn build_search_registry() -> Arc<TenantSearchRegistries> {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"));

    let loader = SearchParameterLoader::new(FhirVersion::default());
    let registries = Arc::new(TenantSearchRegistries::base_only());
    let mut registry = registries.base().write();
    if let Ok(params) = loader.load_embedded() {
        for param in params {
            let _ = registry.register(param);
        }
    }
    if let Ok(params) = loader.load_from_spec_file(&data_dir) {
        for param in params {
            let _ = registry.register(param);
        }
    }
    drop(registry);
    registries
}

fn build_sqlite_primary() -> Arc<SqliteBackend> {
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            search_offloaded: true,
            ..Default::default()
        },
    )
    .expect("create SQLite primary");
    backend.init_schema().expect("init SQLite schema");
    Arc::new(backend)
}

fn build_composite(sqlite: Arc<SqliteBackend>, es: Arc<ElasticsearchBackend>) -> CompositeStorage {
    let config = CompositeConfig::builder()
        .primary("sqlite", BackendKind::Sqlite)
        .search_backend("es", BackendKind::Elasticsearch)
        .sync_mode(SyncMode::Synchronous)
        .build()
        .expect("build composite config");

    let mut backends: HashMap<String, DynStorage> = HashMap::new();
    backends.insert("sqlite".to_string(), sqlite.clone() as DynStorage);
    backends.insert("es".to_string(), es.clone() as DynStorage);

    let mut search_providers: HashMap<String, DynSearchProvider> = HashMap::new();
    search_providers.insert("sqlite".to_string(), sqlite.clone() as DynSearchProvider);
    search_providers.insert("es".to_string(), es as DynSearchProvider);

    CompositeStorage::new(config, backends)
        .expect("create composite storage")
        .with_search_providers(search_providers)
        .with_full_primary(sqlite)
}

/// Proves `CompositeStorage::sof_runner()` delegates peek-by-slice to the
/// SQLite primary under `sqlite-elasticsearch` without requiring a Docker
/// container (ES write sync is served by a local wiremock HTTP server).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sof_peek_composite_sqlite_es_wiremock() {
    let server = MockServer::start().await;

    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path_regex(r"^/hfs_peek_mock[^/]+$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "acknowledged": true,
            "shards_acknowledged": true
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path_regex(r".*/_delete_by_query$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "deleted": 0,
            "failures": []
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path_regex(r"^/_bulk$"))
        .respond_with(|request: &Request| {
            let n = String::from_utf8_lossy(&request.body).lines().count() / 2;
            let items: Vec<Value> = (0..n)
                .map(|_| json!({"index": {"status": 200, "result": "updated"}}))
                .collect();
            ResponseTemplate::new(200)
                .set_body_json(json!({"took": 1, "errors": false, "items": items}))
        })
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path_regex(r".*/_doc/.*"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "_index": "hfs-test",
            "_id": "doc",
            "_version": 1,
            "result": "created"
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path_regex(r".*/_doc/.*"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "_index": "hfs-test",
            "_id": "doc",
            "_version": 1,
            "result": "updated"
        })))
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path_regex(r".*/_doc/.*"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "_index": "hfs-test",
            "_id": "doc",
            "_version": 2,
            "result": "deleted"
        })))
        .mount(&server)
        .await;

    let es = Arc::new(
        ElasticsearchBackend::new(ElasticsearchConfig {
            nodes: vec![server.uri()],
            index_prefix: "hfs_peek_mock".to_string(),
            number_of_replicas: 0,
            write_refresh: WriteRefreshPolicy::False,
            ..Default::default()
        })
        .expect("create ES backend"),
    );

    let sqlite = build_sqlite_primary();
    let composite = build_composite(sqlite, es);
    let runner = composite
        .sof_runner()
        .expect("composite delegates sof_runner to primary");

    sof_peek::run_suite(
        &composite,
        runner.clone(),
        "composite-wiremock",
        sof_peek::PeekSuiteOptions {
            tombstones_counted_in_bounds: false,
            supports_compartment_filter: false,
            can_force_timeout: true,
        },
    )
    .await;
    sof_peek::run_cohort_suite(&composite, runner.clone(), "composite-wiremock", false).await;
    sof_peek::run_g1_flatness_standin(&composite, runner, "composite-wiremock", 2_048).await;
}

/// Real Elasticsearch testcontainer composite (`sqlite-elasticsearch`) running
/// the full shared peek-by-slice contract suite through `composite.sof_runner()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn es_integration_sof_peek_composite_sqlite_es() {
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::elastic_search::ElasticSearch;

    const ES_IMAGE_TAG: &str = "7.17.29";
    const ES_STARTUP_TIMEOUT: Duration = Duration::from_secs(300);

    let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
    let container = container_cleanup::with_cleanup_label(
        ElasticSearch::default()
            .with_tag(ES_IMAGE_TAG)
            .with_env_var("ES_JAVA_OPTS", "-Xms256m -Xmx256m")
            .with_label("github.run_id", &run_id)
            .with_startup_timeout(ES_STARTUP_TIMEOUT),
    )
    .start()
    .await
    .expect("start Elasticsearch container");

    let host = container.get_host().await.expect("ES host").to_string();
    let port = container.get_host_port_ipv4(9200).await.expect("ES port");

    let es_config = ElasticsearchConfig {
        nodes: vec![format!("http://{host}:{port}")],
        request_timeout_ms: 30_000,
        index_prefix: format!("hfs_peek_{}", uuid::Uuid::new_v4().simple()),
        number_of_replicas: 0,
        refresh_interval: "5s".to_string(),
        write_refresh: WriteRefreshPolicy::False,
        ..Default::default()
    };
    let es = Arc::new(
        ElasticsearchBackend::with_shared_registry(es_config, build_search_registry())
            .expect("create ES backend"),
    );
    es.initialize().await.expect("initialize ES backend");

    let sqlite = build_sqlite_primary();
    let composite = build_composite(sqlite, es);
    let runner = composite
        .sof_runner()
        .expect("composite delegates sof_runner to primary");

    sof_peek::run_suite(
        &composite,
        runner.clone(),
        "composite-es",
        sof_peek::PeekSuiteOptions {
            tombstones_counted_in_bounds: false,
            supports_compartment_filter: false,
            can_force_timeout: true,
        },
    )
    .await;
    sof_peek::run_cohort_suite(&composite, runner.clone(), "composite-es", false).await;
    sof_peek::run_g1_flatness_standin(&composite, runner, "composite-es", 2_048).await;

    drop(container);
}
