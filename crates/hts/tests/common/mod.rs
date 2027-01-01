//! Shared test helpers for HTS integration tests.
#![allow(dead_code)] // items are shared across test binaries; not all are used in each

pub mod bundles;
pub mod modifier_scenarios;
pub mod translate_scenarios;

#[cfg(feature = "sqlite")]
use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};

#[cfg(feature = "postgres")]
use helios_hts::{config::HtsConfig as PgHtsConfig, state::AppState as PgAppState};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::Value;
use tower::ServiceExt;

// ── PostgreSQL shared container for HTTP tests ─────────────────────────────────

/// The PostgreSQL container(s) this harness starts are labelled with
/// `container_cleanup::with_cleanup_label`. Its exit hook removes them on a
/// normal exit and its start-of-run sweep removes them after a failed or
/// killed run (#2414). Every HTS binary that starts a container through
/// `common` gets the module from here, so such a binary must not also
/// `#[path]`-include the file: two copies in one process would sweep each
/// other's live containers.
#[cfg(feature = "postgres")]
mod container_cleanup;

#[cfg(feature = "postgres")]
static PG_HTTP_CONTAINER: std::sync::OnceLock<
    testcontainers::ContainerAsync<testcontainers_modules::postgres::Postgres>,
> = std::sync::OnceLock::new();

#[cfg(feature = "postgres")]
static PG_HTTP_URL: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();

/// Start a Postgres testcontainer, retrying transient failures.
///
/// Why: the testcontainers postgres image's wait-for-log strategy occasionally
/// hits `EndOfStream` before the "ready" line on hosts where initdb emits a
/// `locale: not found` warning during bootstrap. Retry a few times before
/// giving up so a single unlucky first-caller doesn't fail an otherwise green
/// suite.
#[cfg(feature = "postgres")]
async fn start_http_postgres_for_test()
-> testcontainers::ContainerAsync<testcontainers_modules::postgres::Postgres> {
    use testcontainers::{ImageExt, runners::AsyncRunner};
    use testcontainers_modules::postgres::Postgres;

    let mut last_err = None;
    for attempt in 1..=3u32 {
        // Pin the major version. testcontainers-modules defaults to
        // postgres:11, which is EOL and predates `plan_cache_mode` — a GUC
        // the backend sends as a startup option, so PG 11 rejects every
        // connection FATAL. The rest of the repo runs 16.
        //
        // The default 60 s startup timeout is too short on a loaded CI Docker
        // host: all three attempts once timed out while the MongoDB lane was
        // saturating it. 120 s matches the other testcontainer suites.
        match container_cleanup::with_cleanup_label(Postgres::default().with_tag("16-alpine"))
            .with_startup_timeout(std::time::Duration::from_secs(120))
            .start()
            .await
        {
            Ok(c) => return c,
            Err(e) => {
                eprintln!("postgres container start attempt {attempt}/3 failed: {e:?}");
                last_err = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
    panic!(
        "Failed to start Postgres container for HTTP tests after 3 attempts: {:?}",
        last_err.unwrap()
    )
}

/// Returns the PostgreSQL URL for the shared HTTP-test container, starting it
/// on the first call. Shared across all `TestAppPg` instances in a test binary.
#[cfg(feature = "postgres")]
pub async fn pg_http_url() -> &'static str {
    PG_HTTP_URL
        .get_or_init(|| async {
            // The static keeps the container alive until process exit. Statics
            // are never dropped, so the `container_cleanup` exit hook removes it
            // by its owner label instead.
            let container = start_http_postgres_for_test().await;

            let port = container
                .get_host_port_ipv4(5432)
                .await
                .expect("Failed to get postgres port");

            let host = container
                .get_host()
                .await
                .expect("Failed to get postgres host");

            let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
            let _ = PG_HTTP_CONTAINER.set(container);
            url
        })
        .await
}

/// Ensures the HTS + persistence schemas are applied exactly once per test
/// binary, avoiding concurrent `CREATE EXTENSION` race conditions.
#[cfg(feature = "postgres")]
static PG_SCHEMA_INIT: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

#[cfg(feature = "postgres")]
async fn ensure_pg_schemas(url: &str) {
    PG_SCHEMA_INIT
        .get_or_init(|| async {
            use helios_hts::backends::PostgresTerminologyBackend;
            use helios_persistence::backends::postgres::PostgresBackend;

            // Apply HTS terminology schema.
            PostgresTerminologyBackend::new(url)
                .await
                .expect("Failed to create PostgresTerminologyBackend (schema init)");

            // Apply persistence resource-store schema.
            let resource_store = PostgresBackend::from_connection_string(url)
                .await
                .expect("Failed to open PostgreSQL resource store (schema init)");
            resource_store
                .init_schema()
                .await
                .expect("Failed to initialize PostgreSQL resource store schema (schema init)");
        })
        .await;
}

/// A lightweight test application that wraps the full HTS Axum router backed
/// by an isolated in-memory SQLite database.
pub struct TestApp {
    router: Router,
    /// Holds the database file of an app made with
    /// [`TestApp::with_resource_store`].
    _directory: Option<tempfile::TempDir>,
}

impl TestApp {
    /// Create a new `TestApp` with a fresh, empty in-memory SQLite store.
    #[cfg(feature = "sqlite")]
    pub fn new() -> Self {
        Self::with_max_compose_rows(HtsConfig::default().max_compose_rows)
    }

    /// Like [`Self::new`], with the backend the server runs on.
    #[cfg(feature = "sqlite")]
    pub fn new_with_backend() -> (Self, SqliteTerminologyBackend) {
        let backend =
            SqliteTerminologyBackend::in_memory().expect("failed to create in-memory HTS backend");
        let app = Self::with_backend(backend.clone(), HtsConfig::default().max_expansion_size);
        (app, backend)
    }

    /// Like [`Self::new`], with the database in the file `path`.
    #[cfg(feature = "sqlite")]
    pub fn with_database(path: &str) -> Self {
        let config = HtsConfig::default();
        let backend = SqliteTerminologyBackend::new(path).expect("failed to create HTS backend");
        Self::with_backend(backend, config.max_expansion_size)
    }

    /// Like [`Self::new`], with `HTS_MAX_COMPOSE_ROWS` set to `rows`.
    #[cfg(feature = "sqlite")]
    pub fn with_max_compose_rows(rows: usize) -> Self {
        Self::with_limits(rows, HtsConfig::default().max_expansion_size)
    }

    /// Like [`Self::new`], with `HTS_MAX_EXPANSION_SIZE` set to `codes`.
    #[cfg(feature = "sqlite")]
    pub fn with_max_expansion_size(codes: u32) -> Self {
        Self::with_limits(HtsConfig::default().max_compose_rows, codes)
    }

    #[cfg(feature = "sqlite")]
    fn with_limits(max_compose_rows: usize, max_expansion_size: u32) -> Self {
        let backend = SqliteTerminologyBackend::in_memory()
            .expect("failed to create in-memory HTS backend")
            .with_max_compose_rows(max_compose_rows);
        Self::with_backend(backend, max_expansion_size)
    }

    #[cfg(feature = "sqlite")]
    fn with_backend(backend: SqliteTerminologyBackend, max_expansion_size: u32) -> Self {
        let state = AppState::new(backend).with_max_expansion_size(max_expansion_size);
        let config = HtsConfig::default();
        let router = helios_hts::server::create_app(&config, state);
        TestApp {
            router,
            _directory: None,
        }
    }

    /// Create a `TestApp` on a SQLite file that also holds the resource
    /// store, which `POST`, `PUT` and `DELETE` of a resource need.
    #[cfg(feature = "sqlite")]
    pub fn with_resource_store() -> Self {
        Self::with_resource_store_and(|backend| backend)
    }

    /// [`Self::with_resource_store`] for a server that allows a code system
    /// `max_closure_rows` closure rows.
    #[cfg(feature = "sqlite")]
    pub fn with_resource_store_and_closure_limit(max_closure_rows: usize) -> Self {
        Self::with_resource_store_and(|backend| backend.with_max_closure_rows(max_closure_rows))
    }

    #[cfg(feature = "sqlite")]
    fn with_resource_store_and(
        configure: impl FnOnce(SqliteTerminologyBackend) -> SqliteTerminologyBackend,
    ) -> Self {
        let directory = tempfile::tempdir().expect("temporary SQLite directory");
        let mut app = Self::with_resource_store_at(&directory.path().join("hts.db"), configure);
        app._directory = Some(directory);
        app
    }

    /// [`Self::with_resource_store`] on the file `path`, for a test that
    /// also reads the database itself.
    #[cfg(feature = "sqlite")]
    pub fn with_resource_store_at(
        path: &std::path::Path,
        configure: impl FnOnce(SqliteTerminologyBackend) -> SqliteTerminologyBackend,
    ) -> Self {
        use helios_persistence::backends::sqlite::SqliteBackend;

        let store = SqliteBackend::open(path).expect("open resource store");
        store.init_schema().expect("initialize resource store");
        let backend = configure(
            SqliteTerminologyBackend::new(path.to_str().unwrap())
                .expect("failed to open HTS backend"),
        );
        let state = AppState::new(backend).with_resource_store(store);
        let router = helios_hts::server::create_app(&HtsConfig::default(), state);
        TestApp {
            router,
            _directory: None,
        }
    }

    /// A `TestApp` around a router the test built itself, for a server on a
    /// database file the test opens more than once.
    pub fn from_router(router: Router) -> Self {
        TestApp {
            router,
            _directory: None,
        }
    }

    /// The router, for the scenarios shared with the PostgreSQL tests.
    pub fn router(&self) -> &Router {
        &self.router
    }

    /// POST a FHIR JSON body to `path`, returning `(status, response_body)`.
    pub async fn post_fhir(&self, path: &str, body: impl Into<String>) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/fhir+json")
                    .body(Body::from(body.into()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    /// GET `path`, returning `(status, response_body)`.
    pub async fn get_fhir(&self, path: &str) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    /// PUT a FHIR JSON body to `path`, returning `(status, response_body)`.
    pub async fn put_fhir(&self, path: &str, body: impl Into<String>) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(path)
                    .header("content-type", "application/fhir+json")
                    .body(Body::from(body.into()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    /// DELETE `path`, returning status code.
    pub async fn delete_fhir(&self, path: &str) -> StatusCode {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        response.status()
    }

    /// POST a FHIR JSON body to `path` requesting XML, returning `(status, body_string)`.
    pub async fn post_fhir_xml(&self, path: &str, body: impl Into<String>) -> (StatusCode, String) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/fhir+json")
                    .header("accept", "application/fhir+xml")
                    .body(Body::from(body.into()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// GET `path` requesting XML, returning `(status, body_string, content_type)`.
    pub async fn get_fhir_xml(&self, path: &str) -> (StatusCode, String, String) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(path)
                    .header("accept", "application/fhir+xml")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned(), ct)
    }

    /// Import a FHIR Bundle JSON string, returning `(status, response_body)`.
    pub async fn import_bundle(&self, bundle: &str) -> (StatusCode, Value) {
        self.post_fhir("/import", bundle).await
    }

    /// Import a FHIR Bundle and assert success (200 or 207 with no errors).
    pub async fn import_bundle_ok(&self, bundle: &str) -> Value {
        let (status, body) = self.import_bundle(bundle).await;
        assert!(
            status == StatusCode::OK || status == StatusCode::MULTI_STATUS,
            "import failed with {status}: {body}"
        );
        if status == StatusCode::MULTI_STATUS {
            let errors = &body["errors"];
            assert!(
                errors.is_null() || errors.as_array().is_none_or(|a| a.is_empty()),
                "import returned errors: {errors}"
            );
        }
        body
    }

    /// Build a FHIR Parameters JSON body from a slice of `(name, value_key, value)` triples.
    pub fn params(entries: &[(&str, &str, &str)]) -> String {
        build_params(entries)
    }
}

/// A `$batch-validate-code` request with one item for each of `codes` in
/// `system`, each naming the stored value set `url` itself.
pub fn batch_by_url(url: &str, system: &str, codes: &[String]) -> String {
    let items: Vec<Value> = codes
        .iter()
        .map(|code| {
            serde_json::json!({
                "name": "validation",
                "resource": { "resourceType": "Parameters", "parameter": [
                    { "name": "url", "valueUri": url },
                    { "name": "coding", "valueCoding": { "system": system, "code": code } }
                ] }
            })
        })
        .collect();
    serde_json::json!({ "resourceType": "Parameters", "parameter": items }).to_string()
}

// ── Shared Parameters builder ──────────────────────────────────────────────────

/// Build a FHIR Parameters JSON body from a slice of `(name, value_key, value)` triples.
pub fn build_params(entries: &[(&str, &str, &str)]) -> String {
    let params: Vec<Value> = entries
        .iter()
        .map(|(name, key, val)| {
            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), Value::String(name.to_string()));
            obj.insert(key.to_string(), Value::String(val.to_string()));
            Value::Object(obj)
        })
        .collect();
    serde_json::json!({
        "resourceType": "Parameters",
        "parameter": params
    })
    .to_string()
}

// ── TestAppPg — PostgreSQL HTTP test harness ───────────────────────────────────

/// A test application that wraps the full HTS Axum router backed by a live
/// PostgreSQL instance (via testcontainers).
///
/// Uses the same `pg_http_url()` shared container so all `TestAppPg` instances
/// within a single test binary share one Docker container.
///
/// Because each `TestAppPg` connects to the *same* database, tests that write
/// data should use unique resource URLs to avoid cross-test interference.
#[cfg(feature = "postgres")]
pub struct TestAppPg {
    router: Router,
    refused_index: std::sync::Arc<helios_hts::modifiers::RefusedIndexCache>,
}

#[cfg(feature = "postgres")]
impl TestAppPg {
    /// Create a new `TestAppPg` wired to the shared PostgreSQL container.
    ///
    /// Schema initialization (HTS + persistence) is serialized via
    /// [`ensure_pg_schemas`] so concurrent tests never race on DDL.
    pub async fn new() -> Self {
        let url = pg_http_url().await;

        // Ensure schemas are applied exactly once (no concurrent DDL races).
        ensure_pg_schemas(url).await;

        Self::connect(url).await
    }

    /// Create a `TestAppPg` backed by a fresh database of its own in the
    /// shared container.
    ///
    /// For tests that observe database-wide state. Every
    /// `PostgresTerminologyBackend::new` rebuilds any missing
    /// `concept_closure` across the whole database, so a test that leaves a
    /// closure missing on purpose would otherwise race every other test in
    /// the binary starting up concurrently.
    pub async fn new_isolated() -> Self {
        Self::connect(&Self::isolated_database_url().await).await
    }

    /// Like [`Self::new_isolated`], with the URL of the database.
    pub async fn new_isolated_with_url() -> (Self, String) {
        let url = Self::isolated_database_url().await;
        (Self::connect(&url).await, url)
    }

    /// Create a fresh database in the shared container, with the resource
    /// store schema applied, and return its URL for [`Self::connect`].
    pub async fn isolated_database_url() -> String {
        use helios_persistence::backends::postgres::PostgresBackend;

        let shared = pg_http_url().await;
        let db = format!("hts_{}", uuid::Uuid::new_v4().simple());
        let (client, conn) = tokio_postgres::connect(shared, tokio_postgres::NoTls)
            .await
            .expect("Failed to connect to PostgreSQL to create an isolated database");
        tokio::spawn(conn);
        client
            .batch_execute(&format!("CREATE DATABASE {db}"))
            .await
            .expect("Failed to create isolated test database");

        let (base, _) = shared.rsplit_once('/').expect("database URL has a path");
        let url = format!("{base}/{db}");
        // `connect` applies the HTS schema; the resource store needs its own.
        PostgresBackend::from_connection_string(&url)
            .await
            .expect("Failed to open PostgreSQL resource store (isolated)")
            .init_schema()
            .await
            .expect("Failed to initialize PostgreSQL resource store schema (isolated)");

        url
    }

    /// Open a server on the database at `url`, applying the HTS schema and
    /// its migrations as a starting server does.
    pub async fn connect(url: &str) -> Self {
        let max_expansion_size = PgHtsConfig::default().max_expansion_size;
        Self::connect_with(url, max_expansion_size, |backend| backend)
            .await
            .0
    }

    /// Like [`Self::new`], with `HTS_MAX_COMPOSE_ROWS` set to `rows`.
    pub async fn with_max_compose_rows(rows: usize) -> Self {
        let url = pg_http_url().await;
        ensure_pg_schemas(url).await;
        let max_expansion_size = PgHtsConfig::default().max_expansion_size;
        Self::connect_with(url, max_expansion_size, |backend| {
            backend.with_max_compose_rows(rows)
        })
        .await
        .0
    }

    /// Like [`Self::new`], with `HTS_MAX_EXPANSION_SIZE` set to `codes`.
    pub async fn with_max_expansion_size(codes: u32) -> Self {
        let url = pg_http_url().await;
        ensure_pg_schemas(url).await;
        Self::connect_with(url, codes, |backend| backend).await.0
    }

    /// Like [`Self::new`], with the backend the server runs on.
    pub async fn new_with_backend() -> (Self, helios_hts::backends::PostgresTerminologyBackend) {
        let url = pg_http_url().await;
        ensure_pg_schemas(url).await;
        let max_expansion_size = PgHtsConfig::default().max_expansion_size;
        Self::connect_with(url, max_expansion_size, |backend| backend).await
    }

    /// [`Self::connect`] for a server that allows a code system
    /// `max_closure_rows` closure rows once it has started, and the backend
    /// that server runs on.
    pub async fn connect_with_closure_limit(
        url: &str,
        max_closure_rows: usize,
    ) -> (Self, helios_hts::backends::PostgresTerminologyBackend) {
        let max_expansion_size = PgHtsConfig::default().max_expansion_size;
        Self::connect_with(url, max_expansion_size, |backend| {
            backend.with_max_closure_rows(max_closure_rows)
        })
        .await
    }

    async fn connect_with(
        url: &str,
        max_expansion_size: u32,
        configure: impl FnOnce(
            helios_hts::backends::PostgresTerminologyBackend,
        ) -> helios_hts::backends::PostgresTerminologyBackend,
    ) -> (Self, helios_hts::backends::PostgresTerminologyBackend) {
        use helios_hts::backends::PostgresTerminologyBackend;
        use helios_persistence::backends::postgres::PostgresBackend;

        let backend = configure(
            PostgresTerminologyBackend::new(url)
                .await
                .expect("Failed to create PostgresTerminologyBackend"),
        );
        let handle = backend.clone();

        let resource_store = PostgresBackend::from_connection_string(url)
            .await
            .expect("Failed to open PostgreSQL resource store");

        let refused_index = backend.refused_index_cache();
        let state = PgAppState::new(backend)
            .with_max_expansion_size(max_expansion_size)
            .with_resource_store_pg(resource_store);

        let config = PgHtsConfig::default();
        let router = helios_hts::server::create_app(&config, state);
        (
            TestAppPg {
                router,
                refused_index,
            },
            handle,
        )
    }

    /// The backend's `(index loads, reference statements)` of the
    /// refused-resource check, see `helios_hts::modifiers`.
    pub fn refused_index_statements(&self) -> (u64, u64) {
        self.refused_index.statement_counts()
    }

    /// `(entries, bytes)` the backend remembers about the URLs requests
    /// named, see `helios_hts::modifiers::RefusedIndex::remembered_size`.
    pub fn refused_index_memo(&self) -> (usize, usize) {
        self.refused_index
            .get()
            .map(|index| index.remembered_size())
            .unwrap_or_default()
    }

    /// The router, for scenarios shared with the SQLite tests.
    pub fn router(&self) -> &Router {
        &self.router
    }

    /// POST a FHIR JSON body to `path` with one extra request header,
    /// returning `(status, response_body)`.
    pub async fn post_fhir_with_header(
        &self,
        path: &str,
        body: impl Into<String>,
        header: (&str, &str),
    ) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/fhir+json")
                    .header(header.0, header.1)
                    .body(Body::from(body.into()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    /// POST a FHIR JSON body to `path` with one extra request header,
    /// returning only the status.
    pub async fn post_fhir_status_with_header(
        &self,
        path: &str,
        body: impl Into<String>,
        header: (&str, &str),
    ) -> StatusCode {
        self.router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/fhir+json")
                    .header(header.0, header.1)
                    .body(Body::from(body.into()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// POST a FHIR JSON body to `path`, returning `(status, response_body)`.
    pub async fn post_fhir(&self, path: &str, body: impl Into<String>) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/fhir+json")
                    .body(Body::from(body.into()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    /// GET `path`, returning `(status, response_body)`.
    pub async fn get_fhir(&self, path: &str) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    /// PUT a FHIR JSON body to `path`, with optional `If-Match` header.
    pub async fn put_fhir(
        &self,
        path: &str,
        body: impl Into<String>,
        if_match: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("PUT")
            .uri(path)
            .header("content-type", "application/fhir+json");
        if let Some(etag) = if_match {
            builder = builder.header("if-match", etag);
        }
        let response = self
            .router
            .clone()
            .oneshot(builder.body(Body::from(body.into())).unwrap())
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    /// DELETE `path`, returning status code.
    pub async fn delete_fhir(&self, path: &str) -> StatusCode {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        response.status()
    }

    /// POST a FHIR JSON body to `path` requesting XML, returning `(status, body_string)`.
    pub async fn post_fhir_xml(&self, path: &str, body: impl Into<String>) -> (StatusCode, String) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/fhir+json")
                    .header("accept", "application/fhir+xml")
                    .body(Body::from(body.into()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// GET `path` requesting XML, returning `(status, body_string, content_type)`.
    pub async fn get_fhir_xml(&self, path: &str) -> (StatusCode, String, String) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(path)
                    .header("accept", "application/fhir+xml")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned(), ct)
    }

    /// Import a FHIR Bundle JSON string, returning `(status, response_body)`.
    pub async fn import_bundle(&self, bundle: &str) -> (StatusCode, Value) {
        self.post_fhir("/import", bundle).await
    }

    /// Import a FHIR Bundle and assert success (200 or 207 with no errors).
    pub async fn import_bundle_ok(&self, bundle: &str) -> Value {
        let (status, body) = self.import_bundle(bundle).await;
        assert!(
            status == StatusCode::OK || status == StatusCode::MULTI_STATUS,
            "import failed with {status}: {body}"
        );
        if status == StatusCode::MULTI_STATUS {
            let errors = &body["errors"];
            assert!(
                errors.is_null() || errors.as_array().is_none_or(|a| a.is_empty()),
                "import returned errors: {errors}"
            );
        }
        body
    }

    /// Build a FHIR Parameters JSON body from a slice of `(name, value_key, value)` triples.
    pub fn params(entries: &[(&str, &str, &str)]) -> String {
        build_params(entries)
    }
}

/// Checks, on a server with `HTS_MAX_EXPANSION_SIZE` set to 2, that what
/// becomes of a request over a value set of five codes does not depend on
/// which requests came before it, and so not on what they left in a cache.
/// `post` sends a body to a path; `base` starts the canonical URLs used.
pub async fn assert_the_expansion_limit_ignores_earlier_requests(
    base: &str,
    post: impl AsyncFn(&str, String) -> (StatusCode, Value),
) {
    use serde_json::json;

    const EXPAND: &str = "/ValueSet/$expand";
    let parameters = |parameter: Vec<Value>| {
        json!({ "resourceType": "Parameters", "parameter": parameter }).to_string()
    };
    let too_costly = |body: &Value| body["issue"][0]["code"] == "too-costly";
    let coding = |system: &str| json!({ "name": "coding", "valueCoding": { "system": system, "code": "c0" }});

    // Whether the paged requests come first, or the unpaged ones do.
    for paged_first in [false, true] {
        for shape in ["stored", "implicit", "inline filter", "inline system"] {
            let case = format!("{shape}, paged first: {paged_first}");
            // A code system for each case, so that they share no cache entry.
            let system = format!("{base}/{}-{paged_first}", shape.replace(' ', "-"));
            let concepts: Vec<Value> = ["one", "two", "three", "four", "five"]
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    json!({ "code": format!("c{i}"), "display": format!("Concept {name}"),
                            "property": [{ "code": "kind", "valueString": "x" }] })
                })
                .collect();
            let code_system = json!({
                "resourceType": "CodeSystem", "url": system, "version": "1.0",
                "status": "active", "content": "complete",
                "property": [{ "code": "kind", "type": "string" }], "concept": concepts
            });

            let mut include = json!({ "system": system });
            if shape != "inline system" {
                include["filter"] = json!([{ "property": "kind", "op": "=", "value": "x" }]);
            }
            let vs = json!({
                "resourceType": "ValueSet", "url": format!("{system}/vs"), "status": "active",
                "compose": { "include": [include] }
            });
            let mut entry = vec![json!({ "resource": code_system })];
            let value_set = match shape {
                "stored" => {
                    entry.push(json!({ "resource": vs }));
                    json!({ "name": "url", "valueUri": vs["url"] })
                }
                "implicit" => json!({ "name": "url", "valueUri": format!("{system}?fhir_vs") }),
                _ => json!({ "name": "valueSet", "resource": vs }),
            };
            let bundle = json!({ "resourceType": "Bundle", "type": "collection", "entry": entry });
            let (status, body) = post("/import", bundle.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");

            let expand = async |extra: &[(&str, Value)], pinned: bool| {
                let mut parameter = vec![
                    value_set.clone(),
                    json!({ "name": "excludeNested", "valueBoolean": true }),
                ];
                for (name, value) in extra {
                    let key = if value.is_string() {
                        "valueString"
                    } else {
                        "valueInteger"
                    };
                    parameter.push(json!({ "name": name, key: value }));
                }
                if pinned {
                    parameter.push(json!({
                        "name": "system-version", "valueUri": format!("{system}|1.0")
                    }));
                }
                post(EXPAND, parameters(parameter)).await
            };
            let paged = async || {
                for extra in [
                    vec![("count", json!(1))],
                    vec![("count", json!(2)), ("offset", json!(2))],
                    vec![("count", json!(1)), ("filter", json!("concept"))],
                    vec![("count", json!(0))],
                ] {
                    let (status, body) = expand(&extra, false).await;
                    assert_eq!(status, StatusCode::OK, "{case}, {extra:?}: {body}");
                }
            };

            if paged_first {
                paged().await;
            }
            for round in 0..2 {
                for pinned in [false, true] {
                    let case = format!("{case}, round {round}, pinned: {pinned}");
                    let (status, body) = expand(&[], pinned).await;
                    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}: {body}");
                    assert!(too_costly(&body), "{case}: {body}");

                    // The limit applies to the codes that a text filter leaves.
                    let filter = [("filter", json!("concept"))];
                    let (status, body) = expand(&filter, pinned).await;
                    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}: {body}");
                    assert!(too_costly(&body), "{case}: {body}");

                    let filter = [("filter", json!("three"))];
                    let (status, body) = expand(&filter, pinned).await;
                    assert_eq!(status, StatusCode::OK, "{case}: {body}");
                    let contains = body["expansion"]["contains"].as_array().unwrap();
                    assert_eq!(contains.len(), 1, "{case}: {body}");
                    assert_eq!(contains[0]["code"], "c2", "{case}: {body}");
                }

                // Validating expands an inline value set, so that is limited;
                // looking a code up in a stored one is not.
                let inline = value_set["name"] == "valueSet";
                let request = parameters(vec![value_set.clone(), coding(&system)]);
                let (status, body) = post("/ValueSet/$validate-code", request).await;
                assert_eq!(status != StatusCode::OK, inline, "{case}: {body}");
                assert_eq!(too_costly(&body), inline, "{case}: {body}");

                let mut item = vec![coding(&system)];
                let mut batch = vec![];
                if inline {
                    batch.push(json!({ "name": "tx-resource", "resource": vs }));
                } else {
                    item.push(value_set.clone());
                }
                let item: Value = serde_json::from_str(&parameters(item)).unwrap();
                batch.resize(
                    batch.len() + 2,
                    json!({ "name": "validation", "resource": item }),
                );
                let (status, body) =
                    post("/ValueSet/$batch-validate-code", parameters(batch)).await;
                assert_eq!(status, StatusCode::OK, "{case}: {body}");
                let results = body["parameter"].as_array().unwrap();
                assert_eq!(results.len(), 2, "{case}: {body}");
                for result in results {
                    assert_eq!(too_costly(&result["resource"]), inline, "{case}: {body}");
                }

                paged().await;
            }
        }
    }
}

/// Checks that a tree is a tree, held to the expansion limit, whether or not
/// the request also has a `count` (which a tree ignores) and whether or not
/// the set is cached. `limited` and `unlimited` post to servers that hold
/// [`bundles::vcl_bundle`], the first with `HTS_MAX_EXPANSION_SIZE` set to 2.
pub async fn assert_a_tree_ignores_count(
    limited: impl AsyncFn(&str, String) -> (StatusCode, Value),
    unlimited: impl AsyncFn(&str, String) -> (StatusCode, Value),
) {
    use serde_json::json;

    let system = bundles::VCL_CS_URL;
    let is_a = |code: &str| {
        json!({ "system": system,
                "filter": [{ "property": "concept", "op": "is-a", "value": code }] })
    };
    // One and two hierarchy filters: `limb` holds `arm` and `leg`.
    for include in [vec![is_a("limb")], vec![is_a("limb"), is_a("arm")]] {
        let request = |extra: Value| {
            json!({ "resourceType": "Parameters", "parameter": [
                { "name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "status": "active",
                    "compose": { "include": include }
                }},
                { "name": "count", "valueInteger": 1 },
                extra
            ]})
            .to_string()
        };
        // Only the first round is cold.
        for round in 0..2 {
            for nested in [
                json!({ "name": "hierarchical", "valueBoolean": true }),
                json!({ "name": "excludeNested", "valueBoolean": false }),
            ] {
                let case = format!("{} includes, round {round}, {nested}", include.len());
                let (status, body) = limited("/ValueSet/$expand", request(nested.clone())).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}: {body}");
                assert_eq!(body["issue"][0]["code"], "too-costly", "{case}: {body}");

                let (status, body) = unlimited("/ValueSet/$expand", request(nested)).await;
                assert_eq!(status, StatusCode::OK, "{case}: {body}");
                let roots = body["expansion"]["contains"].as_array().unwrap();
                assert_eq!(roots.len(), 1, "{case}: {body}");
                assert_eq!(roots[0]["code"], "limb", "{case}: {body}");
                let children = roots[0]["contains"].as_array().map(Vec::len);
                assert_eq!(children, Some(2), "{case}: {body}");
            }
            // Leaves the set in the cache.
            let flat = request(json!({ "name": "excludeNested", "valueBoolean": true }));
            for (status, body) in [
                limited("/ValueSet/$expand", flat.clone()).await,
                unlimited("/ValueSet/$expand", flat).await,
            ] {
                assert_eq!(status, StatusCode::OK, "{body}");
                let page = body["expansion"]["contains"].as_array().unwrap();
                assert_eq!(page.len(), 1, "{body}");
            }
        }
    }
}

/// The codes of a nested `expansion.contains`, parents before children.
pub fn codes_in_tree(contains: &Value) -> Vec<String> {
    let mut codes = vec![];
    for entry in contains.as_array().into_iter().flatten() {
        codes.push(entry["code"].as_str().unwrap().to_owned());
        codes.extend(codes_in_tree(&entry["contains"]));
    }
    codes
}

/// More text matches than the SQLite backend looks up for a flat expansion.
pub const MANY_MATCHES: usize = 5_200;

/// A CodeSystem with a root `top` and `matches` codes below it that all
/// match "term"; the last 20 of them are below `late`, itself below `top`.
pub fn many_matches(system: &str, matches: usize) -> Value {
    use serde_json::json;

    let term = |i: usize| json!({ "code": format!("t{i:05}"), "display": format!("Term {i:05}") });
    let mut concepts: Vec<Value> = (20..matches).map(term).collect();
    concepts.push(json!({ "code": "late", "display": "Late",
                          "concept": (0..20).map(|i| term(matches + i)).collect::<Vec<_>>() }));
    json!({ "resourceType": "CodeSystem", "url": system, "version": "1.0", "status": "active",
            "content": "complete", "hierarchyMeaning": "is-a",
            "concept": [{ "code": "top", "display": "Top", "concept": concepts }] })
}

/// Checks that a tree with a text filter holds every match, with or without a
/// `count`, which a tree ignores. `system` is the URL of a code system to use,
/// and `matches` how many codes in it match.
pub async fn assert_a_filtered_tree_is_complete(
    system: &str,
    matches: usize,
    post: impl AsyncFn(&str, String) -> (StatusCode, Value),
) {
    use serde_json::json;

    let is_late = json!({ "system": system,
        "filter": [{ "property": "concept", "op": "is-a", "value": "late" }] });
    let shapes = [
        ("is-a", json!([is_late]), 20),
        ("whole system", json!([{ "system": system }]), matches),
        ("both", json!([is_late, { "system": system }]), matches),
    ];
    let mut entry = vec![json!({ "resource": many_matches(system, matches) })];
    for (n, (_, include, _)) in shapes.iter().enumerate() {
        entry.push(json!({ "resource": {
            "resourceType": "ValueSet", "url": format!("{system}/vs-{n}"), "status": "active",
            "compose": { "include": include }
        }}));
    }
    let bundle = json!({ "resourceType": "Bundle", "type": "collection", "entry": entry });
    let (status, body) = post("/import", bundle.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for (n, (shape, include, expected)) in shapes.iter().enumerate() {
        let inline = json!({ "name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active", "compose": { "include": include }
        }});
        let stored = json!({ "name": "url", "valueUri": format!("{system}/vs-{n}") });
        for value_set in [inline, stored] {
            for filter in ["term", "te"] {
                for count in [Some(1), None] {
                    let case = format!("{shape}, {}, {filter}, {count:?}", value_set["name"]);
                    let mut parameter = vec![
                        value_set.clone(),
                        json!({ "name": "hierarchical", "valueBoolean": true }),
                        json!({ "name": "filter", "valueString": filter }),
                    ];
                    if let Some(count) = count {
                        parameter.push(json!({ "name": "count", "valueInteger": count }));
                    }
                    let request = json!({ "resourceType": "Parameters", "parameter": parameter });
                    let (status, body) = post("/ValueSet/$expand", request.to_string()).await;
                    assert_eq!(status, StatusCode::OK, "{case}: {body}");
                    let mut codes = codes_in_tree(&body["expansion"]["contains"]);
                    codes.sort_unstable();
                    codes.dedup();
                    // "te" is also in "late".
                    let expected = expected + usize::from(filter == "te");
                    assert_eq!(codes.len(), expected, "{case}");
                }
            }
        }
    }
}

/// Checks that an implicit value set is a tree when the request asks for one,
/// whether or not it is cached and whether or not there is a `count`, and that
/// the tree is held to the expansion limit. The servers are those of
/// [`assert_a_tree_ignores_count`].
pub async fn assert_an_implicit_value_set_can_be_a_tree(
    limited: impl AsyncFn(&str, String) -> (StatusCode, Value),
    unlimited: impl AsyncFn(&str, String) -> (StatusCode, Value),
) {
    use serde_json::json;

    let system = bundles::VCL_CS_URL;
    for (url, root, tree, filtered) in [
        (
            format!("{system}?fhir_vs"),
            "body",
            vec!["arm", "body", "head", "leg", "limb"],
            vec!["arm"],
        ),
        (
            format!("{system}?fhir_vs=isa/limb"),
            "limb",
            vec!["arm", "leg", "limb"],
            vec!["arm"],
        ),
    ] {
        let request = |extra: &[Value]| {
            let mut parameter = vec![json!({ "name": "url", "valueUri": url })];
            parameter.extend_from_slice(extra);
            json!({ "resourceType": "Parameters", "parameter": parameter }).to_string()
        };
        let count = json!({ "name": "count", "valueInteger": 1 });
        // The first round starts cold; the flat page below fills the caches.
        for round in 0..2 {
            for nested in [
                json!({ "name": "hierarchical", "valueBoolean": true }),
                json!({ "name": "excludeNested", "valueBoolean": false }),
            ] {
                for extra in [vec![nested.clone(), count.clone()], vec![nested.clone()]] {
                    let case = format!("{url}, round {round}, {extra:?}");
                    let (status, body) = limited("/ValueSet/$expand", request(&extra)).await;
                    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}: {body}");
                    assert_eq!(body["issue"][0]["code"], "too-costly", "{case}: {body}");

                    let (status, body) = unlimited("/ValueSet/$expand", request(&extra)).await;
                    assert_eq!(status, StatusCode::OK, "{case}: {body}");
                    let expansion = &body["expansion"];
                    let roots = expansion["contains"].as_array().unwrap();
                    assert_eq!(roots.len(), 1, "{case}: {body}");
                    assert_eq!(roots[0]["code"], root, "{case}: {body}");
                    let mut codes = codes_in_tree(&expansion["contains"]);
                    codes.sort_unstable();
                    assert_eq!(codes, tree, "{case}: {body}");
                    assert_eq!(expansion["total"], tree.len(), "{case}: {body}");

                    // The limit applies to the codes that a filter leaves.
                    let mut extra = extra;
                    extra.push(json!({ "name": "filter", "valueString": "arm" }));
                    for (status, body) in [
                        limited("/ValueSet/$expand", request(&extra)).await,
                        unlimited("/ValueSet/$expand", request(&extra)).await,
                    ] {
                        assert_eq!(status, StatusCode::OK, "{case}, filter: {body}");
                        let codes = codes_in_tree(&body["expansion"]["contains"]);
                        assert_eq!(codes, filtered, "{case}, filter: {body}");
                    }
                }
            }
            for (status, body) in [
                limited("/ValueSet/$expand", request(std::slice::from_ref(&count))).await,
                unlimited("/ValueSet/$expand", request(std::slice::from_ref(&count))).await,
            ] {
                assert_eq!(status, StatusCode::OK, "{url}: {body}");
                let page = body["expansion"]["contains"].as_array().unwrap();
                assert_eq!(page.len(), 1, "{url}: {body}");
                assert!(page[0].get("contains").is_none(), "{url}: {body}");
            }
        }
    }
}

/// Checks that a flat expansion with a text filter is complete or refused:
/// unpaged, page by page and as a bare total. `total` may be left out of a
/// page, but is never wrong. `limited` has an expansion limit of 100 codes and
/// `unlimited` one above `matches`; the rest is as for
/// [`assert_a_filtered_tree_is_complete`].
pub async fn assert_a_filtered_list_is_complete(
    system: &str,
    matches: usize,
    limited: impl AsyncFn(&str, String) -> (StatusCode, Value),
    unlimited: impl AsyncFn(&str, String) -> (StatusCode, Value),
) {
    use serde_json::json;

    let is_late = json!({ "system": system,
        "filter": [{ "property": "concept", "op": "is-a", "value": "late" }] });
    let other = format!("{system}-other");
    let shapes = [
        ("is-a", json!([is_late]), 20),
        ("whole system", json!([{ "system": system }]), matches),
        ("both", json!([is_late, { "system": other }]), 20 + matches),
    ];
    let mut entry = vec![
        json!({ "resource": many_matches(system, matches) }),
        json!({ "resource": many_matches(&other, matches) }),
    ];
    for (n, (_, include, _)) in shapes.iter().enumerate() {
        entry.push(json!({ "resource": {
            "resourceType": "ValueSet", "url": format!("{system}/vs-{n}"), "status": "active",
            "compose": { "include": include }
        }}));
    }
    let bundle = json!({ "resourceType": "Bundle", "type": "collection", "entry": entry });
    for (status, body) in [
        limited("/import", bundle.to_string()).await,
        unlimited("/import", bundle.to_string()).await,
    ] {
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    for (n, (shape, include, expected)) in shapes.iter().enumerate() {
        let inline = json!({ "name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active", "compose": { "include": include }
        }});
        let stored = json!({ "name": "url", "valueUri": format!("{system}/vs-{n}") });
        for value_set in [inline, stored] {
            for filter in ["term", "te"] {
                let case = format!("{shape}, {}, {filter}", value_set["name"]);
                // "te" is also in "late", which each include has.
                let includes = include.as_array().unwrap().len();
                let expected = expected + if filter == "te" { includes } else { 0 };
                let request = |count: Option<usize>, offset: usize| {
                    let mut parameter = vec![
                        value_set.clone(),
                        json!({ "name": "excludeNested", "valueBoolean": true }),
                        json!({ "name": "filter", "valueString": filter }),
                    ];
                    if let Some(count) = count {
                        parameter.push(json!({ "name": "count", "valueInteger": count }));
                        parameter.push(json!({ "name": "offset", "valueInteger": offset }));
                    }
                    json!({ "resourceType": "Parameters", "parameter": parameter }).to_string()
                };
                let codes = |body: &Value| -> Vec<String> {
                    let contains = body["expansion"]["contains"].as_array();
                    let codes = contains.into_iter().flatten();
                    codes
                        .map(|c| format!("{}|{}", c["system"], c["code"]))
                        .collect()
                };
                let distinct =
                    |codes: &[String]| codes.iter().collect::<std::collections::HashSet<_>>().len();

                // Before anything unfiltered has cached the stored value set.
                let count = if expected > 1_000 { 900 } else { 7 };
                let mut paged: Vec<String> = vec![];
                loop {
                    let request = request(Some(count), paged.len());
                    let (status, body) = unlimited("/ValueSet/$expand", request).await;
                    assert_eq!(status, StatusCode::OK, "{case}: {body}");
                    let total = &body["expansion"]["total"];
                    assert!(
                        total.is_null() || *total == expected,
                        "{case}: total {total}"
                    );
                    let page = codes(&body);
                    let last = page.len() < count;
                    paged.extend(page);
                    if last {
                        break;
                    }
                }
                assert_eq!(paged.len(), expected, "{case}, paged");
                assert_eq!(distinct(&paged), expected, "{case}, paged");

                let (status, body) = unlimited("/ValueSet/$expand", request(Some(0), 0)).await;
                assert_eq!(status, StatusCode::OK, "{case}, count=0: {body}");
                assert_eq!(body["expansion"]["total"], expected, "{case}, count=0");

                let (status, body) = unlimited("/ValueSet/$expand", request(None, 0)).await;
                assert_eq!(status, StatusCode::OK, "{case}, unpaged");
                assert_eq!(body["expansion"]["total"], expected, "{case}, unpaged");
                assert_eq!(distinct(&codes(&body)), expected, "{case}, unpaged");

                let (status, body) = limited("/ValueSet/$expand", request(None, 0)).await;
                if expected > 100 {
                    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}, limited");
                    assert_eq!(body["issue"][0]["code"], "too-costly", "{case}, limited");
                } else {
                    assert_eq!(status, StatusCode::OK, "{case}, limited: {body}");
                    assert_eq!(codes(&body).len(), expected, "{case}, limited");
                }
            }
        }
    }
}

/// Checks that a code which a compose selects more than once is listed and
/// counted once, in the first answer and in later ones. No text filter is used.
pub async fn assert_an_expansion_lists_a_code_once(
    post: impl AsyncFn(&str, String) -> (StatusCode, Value),
) {
    use serde_json::json;

    let system = "http://hts.test/cs/listed-once";
    let import = async |resource: Value| {
        let bundle = json!({
            "resourceType": "Bundle", "type": "collection", "entry": [{ "resource": resource }]
        });
        let (status, body) = post("/import", bundle.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    let upper = json!([{ "code": "region", "valueCode": "upper" }]);
    import(json!({
        "resourceType": "CodeSystem", "url": system, "version": "1.0", "name": "ListedOnce",
        "status": "active", "content": "complete", "hierarchyMeaning": "is-a",
        "property": [{ "code": "region", "type": "code" }],
        "concept": [{ "code": "a", "display": "A", "property": upper, "concept": [
            { "code": "b", "display": "B", "property": upper },
            { "code": "c", "display": "C", "property": upper }
        ]}]
    }))
    .await;
    let value_set = |url: &str, compose: Value| {
        json!({
            "resourceType": "ValueSet", "url": url, "version": "1.0", "name": "ListedOnce",
            "status": "active", "compose": compose
        })
    };
    let referenced = "http://hts.test/vs/listed-once";
    let whole = json!({ "system": system });
    import(value_set(referenced, json!({ "include": [whole] }))).await;

    let filter = |property: &str, op: &str, value: &str| {
        json!({ "system": system,
            "filter": [{ "property": property, "op": op, "value": value }] })
    };
    let is_a = filter("concept", "is-a", "a");
    let region = filter("region", "=", "upper");
    let list = json!({ "system": system, "concept": [
        { "code": "c" }, { "code": "a" }, { "code": "b" }, { "code": "c" }
    ]});
    let reference = json!({ "valueSet": [referenced] });
    let selections = [&whole, &is_a, &region, &list, &reference];
    let mut composes = vec![(json!({ "include": [list] }), "abc")];
    for first in selections {
        for second in selections {
            composes.push((json!({ "include": [first, second] }), "abc"));
        }
    }
    let excluded = json!([{ "system": system, "concept": [{ "code": "b" }] }]);
    composes.push((
        json!({ "include": [whole, reference], "exclude": excluded }),
        "ac",
    ));

    for (n, (compose, expected)) in composes.iter().enumerate() {
        for (first, second) in [(None, Some(9)), (Some(9), None)] {
            // The caches are keyed by the compose, or by the stored value set.
            let mut compose = compose.clone();
            compose["id"] = json!(format!("{n}-{first:?}"));
            let url = format!("http://hts.test/vs/listed-once-{n}-{}", first.is_some());
            let body = value_set(&url, compose.clone());
            import(body.clone()).await;
            for source in [
                json!({ "name": "valueSet", "resource": body }),
                json!({ "name": "url", "valueUri": url }),
            ] {
                for count in [first, first, second, second] {
                    let mut parameter = vec![
                        source.clone(),
                        json!({ "name": "excludeNested", "valueBoolean": true }),
                    ];
                    if let Some(count) = count {
                        parameter.push(json!({ "name": "count", "valueInteger": count }));
                    }
                    let request = json!({ "resourceType": "Parameters", "parameter": parameter });
                    let (status, body) = post("/ValueSet/$expand", request.to_string()).await;
                    let case = format!("{compose}, {}, {count:?}: {body}", source["name"]);
                    assert_eq!(status, StatusCode::OK, "{case}");
                    let mut codes = codes_in_tree(&body["expansion"]["contains"]);
                    codes.sort_unstable();
                    assert_eq!(codes.concat(), *expected, "{case}");
                    let total = &body["expansion"]["total"];
                    assert!(
                        total.is_null() || *total == expected.len(),
                        "total of {case}"
                    );
                }
            }
        }
    }
}

/// Checks that every request that depends on the hierarchy is answered from all
/// of it while a deferred load leaves `concept_closure` missing or outdated, and
/// is answered the same once the load is finalized. `post` must reach a database
/// that no other test uses, in which `execute` runs an SQL statement.
pub async fn assert_a_deferred_closure_loses_no_codes(
    post: impl AsyncFn(&str, String) -> (StatusCode, Value),
    execute: impl AsyncFn(&str),
) {
    use serde_json::json;

    for closure in ["missing", "outdated"] {
        let system = &format!("http://hts.test/cs/{closure}-closure");
        let concept = |code: &str, parent: &str| {
            let mut property = vec![json!({ "code": "kind", "valueString": "x" })];
            if !parent.is_empty() {
                property.push(json!({ "code": "parent", "valueCode": parent }));
            }
            json!({ "code": code, "display": format!("Term {code}"), "property": property })
        };
        // `value_sets` belong to the first load only.
        let load = |concepts: Value, value_sets: Vec<Value>| {
            let code_system = json!({
                "resourceType": "CodeSystem", "url": system, "version": "1.0",
                "status": "active", "content": "complete", "hierarchyMeaning": "is-a",
                "property": [
                    { "code": "kind", "type": "string" },
                    { "code": "parent", "type": "code",
                      "uri": "http://hl7.org/fhir/concept-properties#parent" }
                ],
                "concept": concepts
            });
            let mut entry = vec![json!({ "resource": code_system })];
            entry.extend(value_sets.iter().map(|v| json!({ "resource": v })));
            json!({ "resourceType": "Bundle", "type": "collection", "entry": entry }).to_string()
        };
        let filter = |property: &str, op: &str, value: &str| json!({ "property": property, "op": op, "value": value });
        let include = |filters: Value| json!({ "system": system, "filter": filters });
        let is_a = |code: &str| include(json!([filter("concept", "is-a", code)]));

        // top > mid > low, top > side, and the unrelated `other`. The last load
        // brings `low` and `side`.
        let composes = [
            (json!([is_a("top")]), "low mid side top"),
            (
                json!([include(json!([filter("concept", "descendent-of", "top")]))]),
                "low mid side",
            ),
            (
                json!([include(json!([filter("concept", "generalizes", "low")]))]),
                "low mid top",
            ),
            (
                json!([include(json!([filter("concept", "is-not-a", "top")]))]),
                "other",
            ),
            (json!([is_a("mid"), is_a("side")]), "low mid side"),
            (
                json!([
                    is_a("side"),
                    include(json!([filter("concept", "generalizes", "low")]))
                ]),
                "low mid side top",
            ),
            (
                json!([include(json!([
                    filter("concept", "is-a", "top"),
                    filter("kind", "=", "x")
                ]))]),
                "low mid side top",
            ),
            (
                json!([include(json!([
                    filter("concept", "generalizes", "low"),
                    filter("kind", "=", "x")
                ]))]),
                "low mid top",
            ),
            (
                json!([include(json!([
                    filter("concept", "is-a", "top"),
                    filter("concept", "generalizes", "low")
                ]))]),
                "low mid top",
            ),
            (json!([is_a("unknown")]), ""),
        ];
        let value_set = |n: usize, include: &Value| {
            json!({ "resourceType": "ValueSet", "url": format!("{system}/vs-{n}"),
                    "status": "active", "compose": { "include": include } })
        };
        let mut cases: Vec<(Value, &str)> = vec![];
        for (n, (include, expected)) in composes.iter().enumerate() {
            let resource = json!({ "resourceType": "ValueSet", "status": "active",
                                   "compose": { "include": include } });
            cases.push((
                json!({ "name": "valueSet", "resource": resource }),
                expected,
            ));
            cases.push((
                json!({ "name": "url", "valueUri": value_set(n, include)["url"] }),
                expected,
            ));
        }
        for (root, expected) in [
            ("top", "low mid side top"),
            ("mid", "low mid"),
            ("unknown", ""),
        ] {
            let url = format!("{system}?fhir_vs=isa/{root}");
            cases.push((json!({ "name": "url", "valueUri": url }), expected));
        }

        // `expected` is only given for the answers that must be complete.
        let ask_all = async |state: &str, complete: bool| {
            for (value_set, expected) in &cases {
                let expected: Vec<&str> = expected.split_whitespace().collect();
                for (count, text) in [
                    (Some(9), None),
                    (None, None),
                    (Some(9), Some("term")),
                    (Some(9), Some("te")),
                ] {
                    let mut parameter = vec![value_set.clone()];
                    parameter.extend(count.map(|n| json!({ "name": "count", "valueInteger": n })));
                    parameter.extend(text.map(|t| json!({ "name": "filter", "valueString": t })));
                    let request = json!({ "resourceType": "Parameters", "parameter": parameter });
                    let (status, body) = post("/ValueSet/$expand", request.to_string()).await;
                    let case = format!("{closure}, {state}: {request}: {body}");
                    if complete {
                        assert_eq!(status, StatusCode::OK, "{case}");
                        let mut codes = codes_in_tree(&body["expansion"]["contains"]);
                        codes.sort();
                        assert_eq!(codes, expected, "{case}");
                        let total = &body["expansion"]["total"];
                        assert!(total.is_null() || *total == expected.len(), "{case}");
                    }
                }
                for code in ["top", "mid", "low", "side", "other", "unknown"] {
                    let request = json!({ "resourceType": "Parameters", "parameter": [
                        value_set, { "name": "code", "valueCode": code },
                        { "name": "system", "valueUri": system }
                    ]});
                    let (status, body) =
                        post("/ValueSet/$validate-code", request.to_string()).await;
                    let case = format!("{closure}, {state}: {request}: {body}");
                    if complete {
                        assert_eq!(status, StatusCode::OK, "{case}");
                        let result = body["parameter"].as_array().unwrap().iter();
                        let result = result.clone().find(|p| p["name"] == "result").unwrap();
                        assert_eq!(result["valueBoolean"], expected.contains(&code), "{case}");
                    }
                }
            }
        };

        const DEFER: &str = "/import?defer_closure=true";
        let value_sets = composes.iter().enumerate();
        let value_sets = value_sets
            .map(|(n, (include, _))| value_set(n, include))
            .collect();
        let start = json!([
            concept("top", ""),
            concept("mid", "top"),
            concept("other", "")
        ]);
        let rest = json!([concept("low", "mid"), concept("side", "top")]);
        let (status, body) = post("/import", load(start, value_sets)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Fills the caches, which must not outlive the next load.
        ask_all("before the last load", false).await;
        let (status, body) = post(DEFER, load(rest, vec![])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if closure == "missing" {
            // As between a plain import and its rebuild of the closure.
            execute("DELETE FROM concept_closure").await;
            execute("DELETE FROM concept_closure_stale").await;
        }
        ask_all("deferred", true).await;
        let (status, body) = post("/import?finalize=true", load(json!([]), vec![])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["closures_rebuilt"], 1, "{body}");
        ask_all("finalized", true).await;
    }
}
