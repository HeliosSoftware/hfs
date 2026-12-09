//! S3 + Elasticsearch composite backend integration tests.
//!
//! These tests verify that the S3 backend (primary) and Elasticsearch backend (search)
//! work together correctly as a composite storage unit.
//!
//! Tests are opt-in via `RUN_MINIO_S3_ES_TESTS=1` and require Docker to be running.
//! MinIO is used as an S3-compatible store; Elasticsearch is the search backend.
//!
//! Run with:
//!   RUN_MINIO_S3_ES_TESTS=1 cargo test -p helios-persistence \
//!     --features s3,elasticsearch -- s3_es

#![cfg(all(feature = "s3", feature = "elasticsearch"))]

#[path = "common/elasticsearch_timeout.rs"]
mod elasticsearch_timeout;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use helios_fhir::FhirVersion;
use serde_json::json;

use helios_persistence::backends::elasticsearch::{ElasticsearchBackend, ElasticsearchConfig};
use helios_persistence::backends::s3::{S3Backend, S3BackendConfig, S3TenancyMode};
use helios_persistence::composite::{
    CompositeConfig, CompositeStorage, DynSearchProvider, DynStorage, SyncMode,
};
use helios_persistence::core::search::{SearchProvider, SearchResult};
use helios_persistence::core::{
    Backend, BackendKind, CountBasis, DiscoveryCoverage, DiscoveryRequest, PresenceBasis,
    ResourceStorage, TenantDataEvidence, TenantDiscovery,
};
use helios_persistence::error::{ResourceError, StorageError};
use helios_persistence::search::{SearchParameterLoader, TenantSearchRegistries};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_persistence::types::{
    SearchModifier, SearchParamType, SearchParameter, SearchQuery, SearchValue, SortDirective,
};

use aws_config::{BehaviorVersion, Region};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Credentials;

use testcontainers::GenericImage;
use testcontainers::ImageExt;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::elastic_search::ElasticSearch;
use tokio::sync::OnceCell;
use uuid::Uuid;

// `SHARED_MINIO` / `SHARED_ES` are statics and never dropped; containers
// labeled via `with_cleanup_label` are removed by an exit hook instead.
#[path = "common/container_cleanup.rs"]
mod container_cleanup;
use container_cleanup::with_cleanup_label;

// ============================================================================
// Container setup
// ============================================================================

const DEFAULT_MINIO_IMAGE: &str = "ghcr.io/coollabsio/minio";
const DEFAULT_MINIO_TAG: &str = "RELEASE.2025-10-15T17-29-55Z";
const DEFAULT_MINIO_ROOT_USER: &str = "minioadmin";
const DEFAULT_MINIO_ROOT_PASSWORD: &str = "minioadmin";

struct SharedMinio {
    endpoint_url: String,
    root_user: String,
    root_password: String,
    _container: testcontainers::ContainerAsync<GenericImage>,
}

struct SharedEs {
    host: String,
    port: u16,
    _container: testcontainers::ContainerAsync<ElasticSearch>,
}

static SHARED_MINIO: OnceCell<SharedMinio> = OnceCell::const_new();
static SHARED_ES: OnceCell<SharedEs> = OnceCell::const_new();
static MINIO_AWS_ENV: std::sync::Once = std::sync::Once::new();

fn run_s3_es_tests() -> bool {
    std::env::var("RUN_MINIO_S3_ES_TESTS").ok().as_deref() == Some("1")
}

fn skip_if_disabled(test_name: &str) -> bool {
    if run_s3_es_tests() {
        return false;
    }
    eprintln!("skipping S3+ES test {test_name} (set RUN_MINIO_S3_ES_TESTS=1 to enable)");
    true
}

async fn shared_minio() -> &'static SharedMinio {
    SHARED_MINIO
        .get_or_init(|| async {
            let image =
                std::env::var("MINIO_IMAGE").unwrap_or_else(|_| DEFAULT_MINIO_IMAGE.to_string());
            let tag = std::env::var("MINIO_TAG").unwrap_or_else(|_| DEFAULT_MINIO_TAG.to_string());
            let root_user = std::env::var("MINIO_ROOT_USER")
                .unwrap_or_else(|_| DEFAULT_MINIO_ROOT_USER.to_string());
            let root_password = std::env::var("MINIO_ROOT_PASSWORD")
                .unwrap_or_else(|_| DEFAULT_MINIO_ROOT_PASSWORD.to_string());

            let container = with_cleanup_label(
                GenericImage::new(image, tag)
                    .with_wait_for(WaitFor::message_on_stderr("API:"))
                    .with_exposed_port(9000.tcp())
                    .with_env_var("MINIO_ROOT_USER", root_user.clone())
                    .with_env_var("MINIO_ROOT_PASSWORD", root_password.clone())
                    .with_cmd(["server", "/data", "--console-address", ":9001"]),
            )
            .start()
            .await
            .expect("failed to start MinIO container");

            let host = container
                .get_host()
                .await
                .expect("failed to resolve MinIO host")
                .to_string();
            let port = container
                .get_host_port_ipv4(9000)
                .await
                .expect("failed to resolve MinIO port");

            SharedMinio {
                endpoint_url: format!("http://{host}:{port}"),
                root_user,
                root_password,
                _container: container,
            }
        })
        .await
}

/// Startup budget for one Elasticsearch container start attempt.
///
/// ES on the shared CI Docker host boots alongside MinIO and a
/// coverage-instrumented test binary; under that load the JVM has been
/// observed to blow through a 120s budget and then come up fine on the retry
/// a minute later (run 33636603224). 300s gives one attempt room to succeed
/// on its own.
const ES_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Elasticsearch image tag for the shared test container.
///
/// `testcontainers-modules` defaults to 7.16.1, whose bundled JDK 17.0.1
/// crashes at startup on cgroup v2 hosts without a mounted controller
/// (Docker Desktop's linuxkit VM): `NullPointerException: Cannot invoke
/// "jdk.internal.platform.CgroupInfo.getMountPoint()" because "anyController"
/// is null` (JDK-8272124, fixed in 17.0.2). Every 7.16.x tag ships the broken
/// JDK, so pin the latest 7.17 release; it keeps the 7.x API surface and the
/// `[YELLOW] to [GREEN]` ready message the module waits on (8.x does not log
/// that line, so a plain tag bump to 8.15.0 would hang the startup wait).
const ES_IMAGE_TAG: &str = "7.17.29";

/// How many times to try starting the ES container before giving up.
const ES_START_ATTEMPTS: usize = 2;

/// Starts the shared Elasticsearch container, retrying once on a startup
/// failure so a slow host does not fail the whole suite.
///
/// Retrying here is explicit rather than a side effect of the initializer
/// panicking inside `OnceCell::get_or_init` (which lets the next waiter re-run
/// it): the test that observes the panic fails regardless, so the retry has to
/// happen before anything is reported.
async fn start_es_container() -> testcontainers::ContainerAsync<ElasticSearch> {
    let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
    let mut last_err = None;
    for attempt in 1..=ES_START_ATTEMPTS {
        match with_cleanup_label(
            ElasticSearch::default()
                .with_tag(ES_IMAGE_TAG)
                .with_env_var("ES_JAVA_OPTS", "-Xms256m -Xmx256m")
                .with_label("github.run_id", &run_id)
                .with_startup_timeout(ES_STARTUP_TIMEOUT),
        )
        .start()
        .await
        {
            Ok(container) => return container,
            Err(err) => {
                eprintln!(
                    "Elasticsearch container start attempt {attempt}/{ES_START_ATTEMPTS} failed: {err}"
                );
                last_err = Some(err);
            }
        }
    }
    panic!(
        "failed to start Elasticsearch container after {ES_START_ATTEMPTS} attempts: {:?}",
        last_err.expect("at least one attempt ran")
    );
}

async fn shared_es() -> &'static SharedEs {
    SHARED_ES
        .get_or_init(|| async {
            let container = start_es_container().await;

            let port = container
                .get_host_port_ipv4(9200)
                .await
                .expect("failed to get ES port");
            let host = container
                .get_host()
                .await
                .expect("failed to get ES host")
                .to_string();

            SharedEs {
                host,
                port,
                _container: container,
            }
        })
        .await
}

fn ensure_minio_env(shared: &SharedMinio) {
    MINIO_AWS_ENV.call_once(|| {
        // SAFETY: executes exactly once before any S3 backend construction.
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", &shared.root_user);
            std::env::set_var("AWS_SECRET_ACCESS_KEY", &shared.root_password);
            std::env::set_var("AWS_REGION", "us-east-1");
            std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
        }
    });
}

async fn build_sdk_client(shared: &SharedMinio) -> Client {
    let creds = Credentials::new(
        shared.root_user.clone(),
        shared.root_password.clone(),
        None,
        None,
        "s3-es-tests",
    );
    let sdk_config = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .endpoint_url(shared.endpoint_url.clone())
        .credentials_provider(creds)
        .load()
        .await;
    let s3_config = aws_sdk_s3::config::Builder::from(&sdk_config)
        .force_path_style(true)
        .build();
    Client::from_conf(s3_config)
}

async fn ensure_bucket(client: &Client, bucket: &str) {
    if client.head_bucket().bucket(bucket).send().await.is_ok() {
        return;
    }
    client
        .create_bucket()
        .bucket(bucket)
        .send()
        .await
        .expect("failed to create test bucket");
}

fn build_search_registry() -> Arc<TenantSearchRegistries> {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"));

    let loader = SearchParameterLoader::new(FhirVersion::default());
    let registries = Arc::new(TenantSearchRegistries::base_only());
    {
        let mut registry = registries.base().write();
        if let Ok(params) = loader.load_embedded() {
            for p in params {
                let _ = registry.register(p);
            }
        }
        if let Ok(params) = loader.load_from_spec_file(&data_dir) {
            for p in params {
                let _ = registry.register(p);
            }
        }
        // Custom files (e.g. the SQL-on-FHIR `ViewDefinition` params), the
        // third tier `start_s3_elasticsearch` loads too — without it ES never
        // indexes `ViewDefinition.name` (#1070).
        if let Ok((params, _files)) = loader.load_custom_from_directory_with_files(&data_dir) {
            for p in params {
                let _ = registry.register(p);
            }
        }
    }
    registries
}

// ============================================================================
// Composite harness
// ============================================================================

struct S3EsHarness {
    composite: CompositeStorage,
    #[allow(dead_code)]
    bucket: String,
    /// The primary itself, for writes that never reach the index.
    s3: Arc<S3Backend>,
    /// The search secondary itself, for what the index holds.
    es: Arc<ElasticsearchBackend>,
}

async fn make_harness(scope: &str) -> S3EsHarness {
    let es = shared_es().await;
    make_harness_with_es(scope, format!("http://{}:{}", es.host, es.port), true).await
}

/// A composite whose Elasticsearch node refuses every connection: the outage
/// the Tenants inventory must ride out (#1849). Nothing is initialized there.
async fn make_outage_harness(scope: &str) -> S3EsHarness {
    make_harness_with_es(scope, "http://127.0.0.1:9".to_string(), false).await
}

async fn make_harness_with_es(scope: &str, es_node: String, initialize: bool) -> S3EsHarness {
    let minio = shared_minio().await;
    ensure_minio_env(minio);

    let sdk_client = build_sdk_client(minio).await;
    let bucket = format!("hfs-s3es-{}", Uuid::new_v4().simple());
    ensure_bucket(&sdk_client, &bucket).await;

    let prefix = format!("test/{}/{}", Uuid::new_v4(), scope);

    // S3 backend
    let s3_config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::PrefixPerTenant {
            bucket: bucket.clone(),
        },
        prefix: Some(prefix),
        region: Some("us-east-1".to_string()),
        endpoint_url: Some(minio.endpoint_url.clone()),
        force_path_style: true,
        allow_http: true,
        validate_buckets_on_startup: true,
        ..Default::default()
    };
    let s3 = Arc::new(S3Backend::from_env(s3_config).expect("create S3 backend"));

    // Elasticsearch backend
    let unique_prefix = format!("hfs_{}", Uuid::new_v4().simple());
    let es_config = ElasticsearchConfig {
        nodes: vec![es_node],
        index_prefix: unique_prefix,
        number_of_replicas: 0,
        refresh_interval: "1ms".to_string(),
        request_timeout_ms: if initialize {
            crate::elasticsearch_timeout::SHARED_NODE_REQUEST_TIMEOUT_MS
        } else {
            2_000
        },
        ..Default::default()
    };
    let search_registry = build_search_registry();
    let es_backend = Arc::new(
        ElasticsearchBackend::with_shared_registry(es_config, search_registry)
            .expect("create ES backend"),
    );
    if initialize {
        es_backend
            .initialize()
            .await
            .expect("initialize ES backend");
    }

    // Composite. Sync mode must be explicit: the default is Asynchronous,
    // which requires start_sync_workers() (never called here) — without it
    // every secondary sync fails with "async worker was never started", the
    // composite swallows the error (primary succeeded), and nothing ever
    // reaches ES, so every positive search assertion fails. Synchronous
    // indexing is also what these tests want: create/update/delete must be
    // searchable as soon as ES refreshes.
    let composite_config = CompositeConfig::builder()
        .primary("s3", BackendKind::S3)
        .search_backend("es", BackendKind::Elasticsearch)
        .sync_mode(SyncMode::Synchronous)
        .build()
        .expect("build composite config");

    let mut backends: HashMap<String, DynStorage> = HashMap::new();
    backends.insert("s3".to_string(), s3.clone() as DynStorage);
    backends.insert("es".to_string(), es_backend.clone() as DynStorage);

    let mut search_providers: HashMap<String, DynSearchProvider> = HashMap::new();
    search_providers.insert("s3".to_string(), s3.clone() as DynSearchProvider);
    search_providers.insert("es".to_string(), es_backend.clone() as DynSearchProvider);

    let composite = CompositeStorage::new(composite_config, backends)
        .expect("create composite storage")
        .with_search_providers(search_providers)
        .with_full_primary(s3.clone());

    S3EsHarness {
        composite,
        bucket,
        s3,
        es: es_backend,
    }
}

fn tenant(id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
}

/// Poll a search until `pred` holds or ~10s elapse, returning the last result.
/// The ES index is configured with a 1ms refresh interval, but on a loaded CI
/// runner refresh visibility can lag well past any fixed sleep (#390), so
/// visibility assertions poll instead of sleeping. On timeout the last result
/// is returned and the caller's assertion reports the real failure.
async fn search_until<F>(
    harness: &S3EsHarness,
    tenant: &TenantContext,
    query: &SearchQuery,
    pred: F,
) -> SearchResult
where
    F: Fn(&SearchResult) -> bool,
{
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let results = harness
            .composite
            .search(tenant, query)
            .await
            .expect("search should succeed");
        if pred(&results) || std::time::Instant::now() >= deadline {
            return results;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

// ============================================================================
// Tests
// ============================================================================

/// `ViewDefinition?_sort=name&name:contains=view` — the web UI's SQL-views rail
/// and Add-table combobox query — returns only the case-insensitive substring
/// matches, in name order (#1070). The `name` param comes from the custom
/// `sql-on-fhir-search-parameters.json` file, so this fails if the search
/// registry skips the custom tier: ES never indexes `ViewDefinition.name`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_view_definition_name_contains_sorted() {
    if skip_if_disabled("s3_es_test_view_definition_name_contains_sorted") {
        return;
    }

    let harness = make_harness("vd-name-contains").await;
    let tenant = tenant("s3-es-tenant");

    // Created out of name order so the sort is observable. Names start
    // lowercase so the expected order is the same whether the backend's
    // string sort is case-sensitive or not.
    let mut ids_by_name = HashMap::new();
    for name in ["beta_VIEW_x", "gamma", "alpha_view"] {
        let created = harness
            .composite
            .create(
                &tenant,
                "ViewDefinition",
                json!({
                    "resourceType": "ViewDefinition",
                    "url": format!("http://example.org/ViewDefinition/{name}"),
                    "name": name,
                    "status": "active",
                    "resource": "Patient",
                    "select": [{"column": [{"path": "id", "name": "id"}]}]
                }),
                FhirVersion::default(),
            )
            .await
            .expect("create ViewDefinition should succeed");
        ids_by_name.insert(name, created.id().to_string());
    }

    let query = SearchQuery::new("ViewDefinition")
        .with_parameter(SearchParameter {
            name: "name".to_string(),
            param_type: SearchParamType::String,
            modifier: Some(SearchModifier::Contains),
            values: vec![SearchValue::eq("view")],
            chain: vec![],
            components: vec![],
        })
        .with_sort(SortDirective::parse("name").with_param_type(Some(SearchParamType::String)));

    let expected = vec![
        ids_by_name["alpha_view"].clone(),
        ids_by_name["beta_VIEW_x"].clone(),
    ];
    let ids = |r: &SearchResult| -> Vec<String> {
        r.resources
            .items
            .iter()
            .map(|res| res.id().to_string())
            .collect()
    };
    let results = search_until(&harness, &tenant, &query, |r| ids(r) == expected).await;
    assert_eq!(
        ids(&results),
        expected,
        "name:contains=view must return only alpha_view and beta_VIEW_x, sorted by name"
    );
}

/// Write a Patient to S3, then verify it appears in ES search by name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_create_then_search() {
    if skip_if_disabled("s3_es_test_create_then_search") {
        return;
    }

    let harness = make_harness("create-search").await;
    let tenant = tenant("s3-es-tenant");

    let family = format!("TestFamily-{}", Uuid::new_v4().simple());
    let created = harness
        .composite
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "name": [{"family": family}]
            }),
            FhirVersion::default(),
        )
        .await
        .expect("create should succeed");

    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "family".to_string(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq(&family)],
        chain: vec![],
        components: vec![],
    });

    let results = search_until(&harness, &tenant, &query, |r| !r.resources.items.is_empty()).await;

    assert!(
        !results.resources.items.is_empty(),
        "expected at least one result for family={family}"
    );
    assert!(
        results
            .resources
            .items
            .iter()
            .any(|r| r.id() == created.id())
    );
}

/// Update a Patient, then verify search returns updated fields.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_update_then_search() {
    if skip_if_disabled("s3_es_test_update_then_search") {
        return;
    }

    let harness = make_harness("update-search").await;
    let tenant = tenant("s3-es-tenant");

    let original_family = format!("OrigFamily-{}", Uuid::new_v4().simple());
    let updated_family = format!("UpdatedFamily-{}", Uuid::new_v4().simple());

    let created = harness
        .composite
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": original_family}]}),
            FhirVersion::default(),
        )
        .await
        .expect("create should succeed");

    harness
        .composite
        .update(
            &tenant,
            &created,
            json!({"resourceType": "Patient", "id": created.id(), "name": [{"family": updated_family}]}),
        )
        .await
        .expect("update should succeed");

    // Search by new family name — should find it
    let query_new = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "family".to_string(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq(&updated_family)],
        chain: vec![],
        components: vec![],
    });
    let results = search_until(&harness, &tenant, &query_new, |r| {
        r.resources.items.iter().any(|res| res.id() == created.id())
    })
    .await;
    assert!(
        results
            .resources
            .items
            .iter()
            .any(|r| r.id() == created.id()),
        "updated resource should appear in search"
    );
}

/// Delete a resource, verify it no longer appears in search results.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_delete_then_search() {
    if skip_if_disabled("s3_es_test_delete_then_search") {
        return;
    }

    let harness = make_harness("delete-search").await;
    let tenant = tenant("s3-es-tenant");

    let family = format!("DeleteMe-{}", Uuid::new_v4().simple());

    let created = harness
        .composite
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": family}]}),
            FhirVersion::default(),
        )
        .await
        .expect("create should succeed");

    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "family".to_string(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq(&family)],
        chain: vec![],
        components: vec![],
    });

    // Wait until the create is searchable so the post-delete absence check
    // can't pass vacuously against a lagging index.
    search_until(&harness, &tenant, &query, |r| !r.resources.items.is_empty()).await;

    harness
        .composite
        .delete(&tenant, "Patient", created.id())
        .await
        .expect("delete should succeed");

    let results = search_until(&harness, &tenant, &query, |r| {
        r.resources.items.iter().all(|res| res.id() != created.id())
    })
    .await;
    assert!(
        results
            .resources
            .items
            .iter()
            .all(|r| r.id() != created.id()),
        "deleted resource should not appear in search"
    );
}

/// Call `_history` on a resource after updates — versions must come from S3.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_history_from_s3() {
    if skip_if_disabled("s3_es_test_history_from_s3") {
        return;
    }

    use helios_persistence::core::history::{HistoryParams, InstanceHistoryProvider};

    let harness = make_harness("history-s3").await;
    let tenant = tenant("s3-es-tenant");

    let created = harness
        .composite
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "active": true}),
            FhirVersion::default(),
        )
        .await
        .expect("create should succeed");

    harness
        .composite
        .update(
            &tenant,
            &created,
            json!({"resourceType": "Patient", "id": created.id(), "active": false}),
        )
        .await
        .expect("update should succeed");

    let history = harness
        .composite
        .history_instance(
            &tenant,
            "Patient",
            created.id(),
            &HistoryParams::new().include_deleted(true),
        )
        .await
        .expect("history should succeed");

    assert!(
        history.items.len() >= 2,
        "expected at least 2 history versions, got {}",
        history.items.len()
    );
    let ids: Vec<&str> = history
        .items
        .iter()
        .map(|e| e.resource.version_id())
        .collect();
    assert!(ids.contains(&"1"), "version 1 should be in history");
    assert!(ids.contains(&"2"), "version 2 should be in history");
}

/// Confirm `_vread` reads from S3.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_vread_from_s3() {
    if skip_if_disabled("s3_es_test_vread_from_s3") {
        return;
    }

    use helios_persistence::core::VersionedStorage;

    let harness = make_harness("vread-s3").await;
    let tenant = tenant("s3-es-tenant");

    let created = harness
        .composite
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "active": true}),
            FhirVersion::default(),
        )
        .await
        .expect("create should succeed");

    harness
        .composite
        .update(
            &tenant,
            &created,
            json!({"resourceType": "Patient", "id": created.id(), "active": false}),
        )
        .await
        .expect("update should succeed");

    let v1 = harness
        .composite
        .vread(&tenant, "Patient", created.id(), "1")
        .await
        .expect("vread v1 should succeed")
        .expect("v1 should exist");

    assert_eq!(v1.version_id(), "1");
    assert_eq!(v1.content()["active"], true);
}

/// Multi-tenant isolation: resource written to tenant-a must not appear in tenant-b search.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_multi_tenant_isolation() {
    if skip_if_disabled("s3_es_test_multi_tenant_isolation") {
        return;
    }

    let harness = make_harness("tenant-isolation").await;
    let tenant_a = tenant("tenant-a");
    let tenant_b = tenant("tenant-b");

    let family = format!("IsolatedFamily-{}", Uuid::new_v4().simple());

    harness
        .composite
        .create(
            &tenant_a,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": family}]}),
            FhirVersion::default(),
        )
        .await
        .expect("create in tenant-a should succeed");

    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "family".to_string(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq(&family)],
        chain: vec![],
        components: vec![],
    });

    // tenant-a should see its own data. Waiting for this FIRST also makes the
    // tenant-b absence check below meaningful: once the document is visible to
    // tenant-a, its absence for tenant-b is isolation, not index lag.
    let results_a = search_until(&harness, &tenant_a, &query, |r| {
        !r.resources.items.is_empty()
    })
    .await;
    assert!(
        !results_a.resources.items.is_empty(),
        "tenant-a should see its own resource"
    );

    // tenant-b should NOT see tenant-a's data
    let results_b = harness
        .composite
        .search(&tenant_b, &query)
        .await
        .expect("tenant-b search should succeed");
    assert!(
        results_b.resources.items.is_empty(),
        "tenant-b should not see tenant-a's resource"
    );
}

/// Read returns the resource after it was written to S3.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_read_from_s3() {
    if skip_if_disabled("s3_es_test_read_from_s3") {
        return;
    }

    let harness = make_harness("read-s3").await;
    let tenant = tenant("s3-es-tenant");

    let id = format!("patient-{}", Uuid::new_v4());
    let created = harness
        .composite
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": id, "active": true}),
            FhirVersion::default(),
        )
        .await
        .expect("create should succeed");

    let read = harness
        .composite
        .read(&tenant, "Patient", created.id())
        .await
        .expect("read should succeed")
        .expect("resource should exist");

    assert_eq!(read.id(), created.id());
    assert_eq!(read.content()["active"], true);
}

/// Confirm read returns Not Found for missing resources.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_read_missing_returns_none() {
    if skip_if_disabled("s3_es_test_read_missing_returns_none") {
        return;
    }

    let harness = make_harness("read-missing").await;
    let tenant = tenant("s3-es-tenant");

    let result = harness
        .composite
        .read(&tenant, "Patient", "does-not-exist")
        .await
        .expect("read of missing should not error");
    assert!(result.is_none());
}

/// Verify that S3 SearchProvider returns UnsupportedCapability, confirming
/// the composite routes search to ES and not S3.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_s3_search_returns_unsupported() {
    if skip_if_disabled("s3_es_test_s3_search_returns_unsupported") {
        return;
    }

    let minio = shared_minio().await;
    ensure_minio_env(minio);

    let sdk_client = build_sdk_client(minio).await;
    let bucket = format!("hfs-s3-only-{}", Uuid::new_v4().simple());
    ensure_bucket(&sdk_client, &bucket).await;

    let s3_config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::PrefixPerTenant {
            bucket: bucket.clone(),
        },
        region: Some("us-east-1".to_string()),
        endpoint_url: Some(minio.endpoint_url.clone()),
        force_path_style: true,
        allow_http: true,
        validate_buckets_on_startup: true,
        ..Default::default()
    };
    let s3 = S3Backend::from_env(s3_config).expect("create S3 backend");
    let tenant_ctx = tenant("s3-search-test");

    let query = SearchQuery::new("Patient");
    let result = s3.search(&tenant_ctx, &query).await;

    // S3 alone must return UnsupportedCapability for search
    // S3 search returns StorageError::Backend(BackendError::UnsupportedCapability)
    assert!(
        result.is_err(),
        "S3 SearchProvider stub must return an error, got: {result:?}"
    );
}

/// After delete, reading the resource returns a Gone error (S3 marks it deleted).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_read_after_delete_returns_gone() {
    if skip_if_disabled("s3_es_test_read_after_delete_returns_gone") {
        return;
    }

    let harness = make_harness("gone").await;
    let tenant = tenant("s3-es-tenant");

    let created = harness
        .composite
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "active": true}),
            FhirVersion::default(),
        )
        .await
        .expect("create should succeed");

    harness
        .composite
        .delete(&tenant, "Patient", created.id())
        .await
        .expect("delete should succeed");

    let result = harness
        .composite
        .read(&tenant, "Patient", created.id())
        .await;

    assert!(
        matches!(
            result,
            Err(StorageError::Resource(ResourceError::Gone { .. }))
        ),
        "read after delete should return Gone, got: {result:?}"
    );
}

// ============================================================================
// Tenant discovery and provenance (#1849)
// ============================================================================
//
// On s3-elasticsearch the Tenants inventory discovers tenants on the S3
// primary (presence, never a number) while Home totals come from the index.
// The index can lag, miss a tenant or be down; none of that may hide a tenant
// that still holds purgeable S3 data, and an index zero is not an S3 zero.

fn discovered(discovery: &TenantDiscovery) -> HashMap<String, TenantDataEvidence> {
    discovery
        .tenants
        .iter()
        .map(|t| (t.id.clone(), t.evidence.clone()))
        .collect()
}

const PRESENT: TenantDataEvidence = TenantDataEvidence::Present {
    basis: PresenceBasis::ResourceObjects,
};

/// Live documents the index holds for `tenant`, across its types (`_count`
/// over the tenant's index pattern, which answers zero when it has none).
///
/// This is the index's own `_count`, kept as a check independent of the
/// aggregation reads Home uses (`count_all_types`), which the test asserts
/// separately. For a tenant with no index at all, a wildcard pattern that
/// matches nothing comes back as `200` with `_shards.total: 0` and no
/// `aggregations`; `_count` answers `count: 0` there, and since #1906 (found
/// by #1849) the aggregation reads take that answer as an empty tenant too.
async fn indexed_live(es: &ElasticsearchBackend, tenant: &TenantContext) -> u64 {
    es.count(tenant, None).await.expect("index count")
}

/// A tenant written only to S3 (the index never saw it: deferred ingest, a
/// lagging asynchronous sync, a missing index) and a tenant whose only
/// resource is deleted (a tombstone in S3, nothing live in the index) both
/// stay discoverable, as presence. The index answers zero for both. The
/// composite's Home figures come from the index and are labelled as such:
/// zero for the tombstone-only tenant, whose index exists, and zero for the
/// primary-only tenant, whose index does not (the zero-shard answer, #1906;
/// see [`indexed_live`]).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_primary_only_and_tombstone_only_tenants_stay_discoverable() {
    if skip_if_disabled("s3_es_test_primary_only_and_tombstone_only_tenants_stay_discoverable") {
        return;
    }

    let harness = make_harness("tenant-discovery").await;
    let primary_only = tenant("primary-only");
    let tombstone_only = tenant("tombstone-only");
    let indexed = tenant("indexed");

    harness
        .s3
        .create(
            &primary_only,
            "Patient",
            json!({"resourceType": "Patient", "active": true}),
            FhirVersion::default(),
        )
        .await
        .expect("S3-only create");
    let doomed = harness
        .composite
        .create(
            &tombstone_only,
            "Patient",
            json!({"resourceType": "Patient", "active": true}),
            FhirVersion::default(),
        )
        .await
        .expect("create");
    harness
        .composite
        .delete(&tombstone_only, "Patient", doomed.id())
        .await
        .expect("delete");
    harness
        .composite
        .create(
            &indexed,
            "Patient",
            json!({"resourceType": "Patient", "active": true}),
            FhirVersion::default(),
        )
        .await
        .expect("create");

    // The index: nothing live for the first two, one document for the third.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while indexed_live(&harness.es, &indexed).await == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(indexed_live(&harness.es, &indexed).await, 1);
    assert_eq!(indexed_live(&harness.es, &primary_only).await, 0);
    assert_eq!(indexed_live(&harness.es, &tombstone_only).await, 0);
    assert_eq!(
        harness.composite.type_count_basis(),
        Some(CountBasis::IndexedLiveDocuments),
        "the composite's Home figures are the index's, and say so"
    );
    // Home reads the index: for the tombstone-only tenant (whose index
    // exists) that is zero live documents, while S3 still holds its data.
    let home: u64 = harness
        .composite
        .count_all_types(&tombstone_only)
        .await
        .expect("Home counts")
        .iter()
        .map(|(_, n)| n)
        .sum();
    assert_eq!(home, 0, "the index holds nothing live for the tenant");
    // For the primary-only tenant no index exists: the cluster answers the
    // tenant glob with zero shards, which reads as an empty tenant (#1906).
    let home: u64 = harness
        .composite
        .count_all_types(&primary_only)
        .await
        .expect("Home counts for a tenant with no index")
        .iter()
        .map(|(_, n)| n)
        .sum();
    assert_eq!(home, 0, "the index holds nothing for the tenant");

    // Discovery: all three, presence only, from S3.
    let discovery = harness
        .composite
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .expect("discovery");
    assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
    let found = discovered(&discovery);
    for id in ["primary-only", "tombstone-only", "indexed"] {
        assert_eq!(found.get(id), Some(&PRESENT), "{id}: {found:?}");
    }
    // The exhaustive S3 count the admin API keeps counts the tombstone too.
    let counts: HashMap<String, u64> = harness
        .composite
        .count_by_tenant()
        .await
        .expect("count_by_tenant")
        .into_iter()
        .collect();
    assert_eq!(counts.get("primary-only"), Some(&1));
    assert_eq!(counts.get("tombstone-only"), Some(&1));
    assert_eq!(counts.get("indexed"), Some(&1));
}

/// Elasticsearch is down. Writes still commit on S3, the registry and
/// discovery still answer from S3, and only the index's own figures fail.
/// A purge clears S3 and then reports the index's failure, so the operator
/// knows to retry, instead of claiming both stores are clean.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_tenant_discovery_rides_out_an_index_outage() {
    if skip_if_disabled("s3_es_test_tenant_discovery_rides_out_an_index_outage") {
        return;
    }

    let harness = make_outage_harness("es-outage").await;
    let during = tenant("written-during-outage");

    harness
        .composite
        .register_tenant("registered-empty", None)
        .await
        .expect("register on S3");
    harness
        .composite
        .create(
            &during,
            "Patient",
            json!({"resourceType": "Patient", "active": true}),
            FhirVersion::default(),
        )
        .await
        .expect("the write commits on S3 while the index is down");

    assert!(
        harness.composite.count_all_types(&during).await.is_err(),
        "Home figures come from the index, which is down"
    );
    let discovery = harness
        .composite
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .expect("discovery never touches the index");
    assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
    let found = discovered(&discovery);
    assert_eq!(found.get("written-during-outage"), Some(&PRESENT));
    assert!(
        !found.contains_key("registered-empty"),
        "registered without data: {found:?}"
    );
    let registered: Vec<String> = harness
        .composite
        .list_tenants()
        .await
        .expect("the registry lives on S3")
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert!(registered.contains(&"registered-empty".to_string()));

    assert!(
        harness
            .composite
            .purge_tenant_data("written-during-outage")
            .await
            .is_err(),
        "the index's purge failure is surfaced"
    );
    let after = harness
        .composite
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .expect("discovery");
    assert!(
        !discovered(&after).contains_key("written-during-outage"),
        "S3 was purged before the index failed"
    );
}

/// A purge through the composite clears the tenant from S3 and from the
/// index: discovery no longer lists it and search no longer finds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_es_test_purge_clears_the_tenant_from_both_stores() {
    if skip_if_disabled("s3_es_test_purge_clears_the_tenant_from_both_stores") {
        return;
    }

    let harness = make_harness("tenant-purge").await;
    let purged = tenant("purged");
    let kept = tenant("kept");
    let family = format!("Purged-{}", Uuid::new_v4().simple());
    for t in [&purged, &kept] {
        harness
            .composite
            .create(
                t,
                "Patient",
                json!({"resourceType": "Patient", "name": [{"family": family}]}),
                FhirVersion::default(),
            )
            .await
            .expect("create");
    }
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "family".to_string(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq(&family)],
        chain: vec![],
        components: vec![],
    });
    // Searchable first, so the absence below cannot pass vacuously.
    search_until(&harness, &purged, &query, |r| !r.resources.items.is_empty()).await;

    assert!(
        harness
            .composite
            .purge_tenant_data("purged")
            .await
            .expect("purge")
            >= 1
    );

    let found = discovered(
        &harness
            .composite
            .discover_tenants(&DiscoveryRequest::default())
            .await
            .expect("discovery"),
    );
    assert!(!found.contains_key("purged"), "{found:?}");
    assert_eq!(found.get("kept"), Some(&PRESENT));
    let results = search_until(&harness, &purged, &query, |r| r.resources.items.is_empty()).await;
    assert!(
        results.resources.items.is_empty(),
        "the index was purged too"
    );
    assert_eq!(indexed_live(&harness.es, &purged).await, 0);
    let kept_results =
        search_until(&harness, &kept, &query, |r| !r.resources.items.is_empty()).await;
    assert_eq!(kept_results.resources.items.len(), 1, "only that tenant");
}
