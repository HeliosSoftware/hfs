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
        let backend =
            SqliteTerminologyBackend::in_memory().expect("failed to create in-memory HTS backend");
        let state = AppState::new(backend);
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
        use helios_persistence::backends::sqlite::SqliteBackend;

        let directory = tempfile::tempdir().expect("temporary SQLite directory");
        let path = directory.path().join("hts.db");
        let store = SqliteBackend::open(&path).expect("open resource store");
        store.init_schema().expect("initialize resource store");
        let backend = configure(
            SqliteTerminologyBackend::new(path.to_str().unwrap())
                .expect("failed to open HTS backend"),
        );
        let state = AppState::new(backend).with_resource_store(store);
        let router = helios_hts::server::create_app(&HtsConfig::default(), state);
        TestApp {
            router,
            _directory: Some(directory),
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
        Self::connect_with(url, |backend| backend).await.0
    }

    /// [`Self::connect`] for a server that allows a code system
    /// `max_closure_rows` closure rows once it has started, and the backend
    /// that server runs on.
    pub async fn connect_with_closure_limit(
        url: &str,
        max_closure_rows: usize,
    ) -> (Self, helios_hts::backends::PostgresTerminologyBackend) {
        Self::connect_with(url, |backend| {
            backend.with_max_closure_rows(max_closure_rows)
        })
        .await
    }

    async fn connect_with(
        url: &str,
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
        let state = PgAppState::new(backend).with_resource_store_pg(resource_store);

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
