//! # helios-rest - FHIR RESTful API Implementation
//!
//! This crate provides a complete implementation of the [FHIR RESTful API](https://hl7.org/fhir/http.html)
//! specification for the Helios FHIR Server. It implements all standard FHIR interactions
//! including CRUD operations, search, versioning, conditional operations, and batch/transaction
//! processing.
//!
//! ## Features
//!
//! - **Full CRUD Support**: Create, Read, Update, Delete operations for all FHIR resource types
//! - **Versioning**: Full version history with vread and history interactions
//! - **Conditional Operations**: Conditional create, update, delete, and patch
//! - **Search**: Type-level search with modifiers and chaining (system-level search,
//!   `GET [base]?params` / `POST [base]/_search`, is refused with `501`)
//! - **Batch/Transaction**: Bundle processing with atomic transaction support
//! - **Content Negotiation**: JSON and XML format support with proper MIME types
//! - **Multi-Tenant**: Built-in tenant isolation for multi-tenant deployments
//!
//! ## FHIR Version Support
//!
//! This crate supports multiple FHIR versions through feature flags:
//!
//! - `R4` - FHIR R4 (4.0.1) - Default
//! - `R4B` - FHIR R4B (4.3.0)
//! - `R5` - FHIR R5 (5.0.0)
//! - `R6` - FHIR R6 (6.0.0-snapshot1)
//!
//! ## Backend Support
//!
//! Storage backends are configured through feature flags:
//!
//! - `sqlite` - SQLite backend (default, great for development)
//! - `postgres` - PostgreSQL backend (recommended for production)
//! - `mongodb` - MongoDB backend
//!
//! ## Quick Start
//!
//! ```rust,ignore
//! use helios_rest::{create_app, ServerConfig};
//! use helios_persistence::backends::sqlite::SqliteBackend;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     // Create a storage backend
//!     let backend = SqliteBackend::new("fhir.db")?;
//!     backend.init_schema()?;
//!
//!     // Configure the server
//!     let config = ServerConfig::default();
//!
//!     // Create the Axum application
//!     let app = create_app(backend, config);
//!
//!     // Start the server
//!     let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
//!     axum::serve(listener, app).await?;
//!
//!     Ok(())
//! }
//! ```
//!
//! ## API Endpoints
//!
//! The server exposes the following endpoints:
//!
//! | Interaction | HTTP Method | URL Pattern |
//! |------------|-------------|-------------|
//! | read | GET | `/[type]/[id]` |
//! | vread | GET | `/[type]/[id]/_history/[vid]` |
//! | update | PUT | `/[type]/[id]` |
//! | patch | PATCH | `/[type]/[id]` |
//! | delete | DELETE | `/[type]/[id]` |
//! | create | POST | `/[type]` |
//! | search | GET/POST | `/[type]?params` or `/[type]/_search` |
//! | capabilities | GET | `/metadata` |
//! | history (instance) | GET | `/[type]/[id]/_history` |
//! | history (type) | GET | `/[type]/_history` |
//! | history (system) | GET | `/_history` |
//! | batch/transaction | POST | `/` |
//!
//! ## HTTP Headers
//!
//! The server supports standard FHIR HTTP headers:
//!
//! - `Accept` - Content negotiation (application/fhir+json, application/fhir+xml)
//! - `Content-Type` - Request body format
//! - `ETag` / `If-Match` - Optimistic locking for updates
//! - `If-None-Match` - Conditional read
//! - `If-None-Exist` - Conditional create
//! - `If-Modified-Since` - Conditional read by date
//! - `Prefer` - Response preference (return=minimal, return=representation, return=OperationOutcome)
//! - `X-Tenant-ID` - Multi-tenant identification
//!
//! ## Error Handling
//!
//! All errors are returned as FHIR [OperationOutcome](https://hl7.org/fhir/operationoutcome.html)
//! resources with appropriate HTTP status codes:
//!
//! | HTTP Status | FHIR Issue Code | Description |
//! |-------------|-----------------|-------------|
//! | 400 | invalid | Bad request / validation error |
//! | 404 | not-found | Resource not found |
//! | 409 | conflict | Version conflict |
//! | 410 | deleted | Resource was deleted |
//! | 412 | conflict | Precondition failed |
//! | 415 | not-supported | Unsupported media type |
//! | 422 | processing | Unprocessable entity |
//! | 500 | exception | Internal server error |
//!
//! ## Configuration
//!
//! The server is configured via environment variables:
//!
//! | Variable | Default | Description |
//! |----------|---------|-------------|
//! | `HFS_SERVER_PORT` | 8080 | Server port |
//! | `HFS_SERVER_HOST` | 127.0.0.1 | Host to bind |
//! | `HFS_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to (comma-separated, `*` for any); others get 421. More than one `Host` header gets 400, whatever this is set to. Empty: loopback names and the `HFS_BASE_URL` host on a loopback bind, no check on any other bind |
//! | `HFS_LOG_LEVEL` | info | Log level (error, warn, info, debug, trace) |
//! | `HFS_MAX_BODY_SIZE` | 134217728 | Max request body size (bytes; measured after decompression for compressed requests) |
//! | `HFS_REQUEST_TIMEOUT` | 30 | Request timeout (seconds); `/ui` routes answer within it plus 5 seconds. A request that runs past it is answered `408` and logged as a warning with its method and path |
//! | `HFS_ENABLE_CORS` | true | Enable CORS |
//! | `HFS_CORS_ORIGINS` | * | Allowed CORS origins. With authentication off, a write sent by a page on another origin is refused with `403` unless that origin is listed here (`*` lists none) |
//! | `HFS_DEFAULT_TENANT` | default | Default tenant ID |
//!
//! ## HTTP Compression
//!
//! Request bodies sent with `Content-Encoding: gzip` (or `deflate`, `br`,
//! `zstd`) are decompressed transparently before parsing; unsupported
//! encodings are rejected with `415 Unsupported Media Type`. Responses are
//! compressed when the client advertises support via `Accept-Encoding`, with
//! `Content-Encoding` and `Vary: Accept-Encoding` set accordingly.
//!
//! ## Architecture
//!
//! The crate is organized into several modules:
//!
//! - [`error`] - Error types and OperationOutcome generation
//! - [`config`] - Server configuration
//! - [`state`] - Application state (storage, configuration)
//! - [`handlers`] - HTTP request handlers for each interaction
//! - [`middleware`] - Axum middleware (tenant, content negotiation, conditional headers)
//! - [`extractors`] - Axum extractors for FHIR-specific data
//! - [`responses`] - Response formatting and header generation
//! - [`routing`] - Route configuration

// Enforce documentation
#![warn(missing_docs)]
#![warn(rustdoc::missing_crate_level_docs)]

mod audit;
pub mod build_info;
pub mod bulk_export_auth;
mod bulk_submit_egress;
pub mod bulk_submit_fetcher;
pub mod bulk_submit_oauth;
pub mod bulk_submit_submitters;
pub mod chain_access;
pub mod config;
mod dashboard;
pub mod env_value;
pub mod error;
pub mod export;
pub mod extractors;
pub mod fhir_types;
pub mod handlers;
pub mod jwe;
pub mod memory_trim;
pub mod middleware;
pub mod patient_compartment;
pub(crate) mod public_url;
pub(crate) mod rate_limit;
pub(crate) mod reference_integrity;
mod response_body;
pub mod responses;
pub mod routing;
pub mod state;
pub mod tenant;
pub mod terminology;
pub mod validation;

/// Test-only support helpers shared across the crate's unit tests.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    use helios_fhir::FhirVersion;
    use helios_persistence::search::{SearchParameterLoader, SearchParameterRegistry};

    /// The workspace data directory holding `search-parameters-r4.json`.
    fn workspace_data_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")
    }

    /// Builds a `SearchParameterRegistry` populated with the full R4 spec
    /// search parameter bundle, for tests that need real parameter
    /// definitions (types, targets) rather than a hand-rolled subset.
    pub(crate) fn spec_registry_r4() -> SearchParameterRegistry {
        spec_registry(FhirVersion::R4)
    }

    /// Builds a `SearchParameterRegistry` populated with the full spec
    /// search parameter bundle for `version`, for tests that need real
    /// parameter definitions (types, targets) rather than a hand-rolled
    /// subset.
    pub(crate) fn spec_registry(version: FhirVersion) -> SearchParameterRegistry {
        let loader = SearchParameterLoader::new(version);
        let mut registry = SearchParameterRegistry::new();
        for param in loader
            .load_from_spec_file(&workspace_data_dir())
            .unwrap_or_else(|e| panic!("load {version:?} spec search parameters: {e}"))
        {
            registry
                .register(param)
                .expect("register spec search parameter");
        }
        registry
    }
}

// Re-export commonly used types
pub use audit::{record_cross_origin_refusal, record_suppressed_cross_origin_refusals};
pub use config::{MultitenancyConfig, ServerConfig, StorageBackendMode, TenantRoutingMode};
pub use error::{RestError, RestResult};
pub use middleware::auth::{
    AuthMiddlewareState, flush_failed_auth_summaries, spawn_failed_auth_summary_flush,
};
pub use state::{AppState, WriteObservability};
pub use tenant::{ResolvedTenant, TenantResolver, TenantSource};

use std::sync::Arc;

#[cfg(feature = "subscriptions")]
use crate::public_url::PublicUrl;
use axum::{Router, extract::DefaultBodyLimit};
use helios_persistence::core::{
    BundleProvider, ConditionalStorage, IncludeProvider, InstanceHistoryProvider, ResourceStorage,
    RevincludeProvider, SearchProvider, SystemHistoryProvider, TypeHistoryProvider,
};
use tower::ServiceBuilder;
use tower_http::{
    compression::CompressionLayer,
    compression::predicate::{NotForContentType, Predicate, SizeAbove},
    cors::{Any, CorsLayer},
    decompression::RequestDecompressionLayer,
    timeout::TimeoutLayer,
    trace::TraceLayer,
};
use tracing::info;
#[cfg(feature = "subscriptions")]
use tracing::warn;

/// Creates the Axum application with default configuration.
///
/// This is a convenience function that creates the app with default settings.
/// For more control, use [`create_app_with_config`].
///
/// # Arguments
///
/// * `storage` - The storage backend to use
///
/// # Example
///
/// ```rust,ignore
/// use helios_rest::create_app;
/// use helios_persistence::backends::sqlite::SqliteBackend;
///
/// let backend = SqliteBackend::in_memory()?;
/// let app = create_app(backend);
/// ```
pub fn create_app<S>(storage: S) -> Router
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + helios_persistence::core::ExportDataProvider
        + helios_persistence::core::PatientExportProvider
        + helios_persistence::core::GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    create_app_with_config(storage, ServerConfig::default())
}

/// Creates the Axum application with custom configuration.
///
/// This function sets up the complete FHIR REST API with all handlers,
/// middleware, and configuration.
///
/// # Arguments
///
/// * `storage` - The storage backend to use
/// * `config` - Server configuration
///
/// # Example
///
/// ```rust,ignore
/// use helios_rest::{create_app_with_config, ServerConfig};
/// use helios_persistence::backends::sqlite::SqliteBackend;
///
/// let backend = SqliteBackend::in_memory()?;
/// let config = ServerConfig {
///     port: 3000,
///     enable_cors: true,
///     ..Default::default()
/// };
/// let app = create_app_with_config(backend, config);
/// ```
pub fn create_app_with_config<S>(storage: S, config: ServerConfig) -> Router
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + helios_persistence::core::ExportDataProvider
        + helios_persistence::core::PatientExportProvider
        + helios_persistence::core::GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    create_app_with_auth(
        storage,
        config,
        helios_auth::AuthConfig::default(),
        None,
        None,
    )
}

/// The bulk-export job store, output store, and download authorizer, wired
/// into [`AppState`] by [`create_app_with_auth_and_bulk_export`].
pub struct BulkExportBundle {
    /// Job-state store (claim + worker storage + lifecycle).
    pub jobs: Arc<dyn helios_persistence::core::BulkExportJobStore>,
    /// Output store for NDJSON parts.
    pub output: Arc<dyn helios_persistence::core::ExportOutputStore>,
    /// Download authorizer.
    pub file_auth: Arc<dyn bulk_export_auth::ExportFileAuth>,
}

/// The persistence-layer operations (`$purge`, `$reindex`) a deployment can
/// serve, wired into [`AppState`] by [`create_app_with_auth_bulk_settings_and_ops`].
///
/// Both are `Option` because not every deployment can serve both: `s3`
/// standalone has no search index, so it has nothing to reindex. Absent
/// capabilities make the corresponding endpoint report 501 rather than
/// pretending to have done the work.
///
/// On a composite deployment, `purge` MUST be the *composite* storage rather
/// than the primary, so the purge reaches the search secondary — see
/// [`AppState::with_purge`].
#[derive(Default)]
pub struct OperationsBundle {
    /// Target for `$purge`.
    pub purge: Option<Arc<dyn helios_persistence::core::PurgableStorage>>,
    /// Driver for `$reindex`.
    pub reindex: Option<Arc<helios_persistence::search::ReindexOperation>>,
    /// Post-commit write observer and dashboard counters (#1078). Pass the set
    /// the server also hands to background writers (the `$bulk-submit`
    /// worker, conformance seeding) so their writes reach the same consumers;
    /// `None` creates a fresh one.
    pub observability: Option<WriteObservability>,
}

/// The bulk-submit job store, input fetcher, output store, and download
/// authorizer, wired into [`AppState`] by [`create_app_with_auth_and_bulk_export`].
///
/// A bundle without a fetcher is the one a server with bulk submit disabled
/// builds: only its output store is wired, so a tenant purge deletes the
/// status files left from when bulk submit was enabled (#3673).
pub struct BulkSubmitBundle {
    /// Job-state store (claim + worker storage + ingestion engine + lifecycle).
    pub jobs: Arc<dyn helios_persistence::core::BulkSubmitJobStore>,
    /// Remote input fetcher (manifest + NDJSON retrieval). `None` when bulk
    /// submit is disabled.
    pub fetcher: Option<Arc<dyn helios_persistence::core::SubmitInputFetcher>>,
    /// Output store for status-manifest artifacts.
    pub output: Arc<dyn helios_persistence::core::ExportOutputStore>,
    /// Download authorizer (reuses the export file-auth trait).
    pub file_auth: Arc<dyn bulk_export_auth::ExportFileAuth>,
}

/// Creates the Axum application with custom configuration and optional authentication.
///
/// When `auth_state` is `Some`, authentication and authorization middleware
/// are added to the middleware stack.
///
/// When `audit_state` is `Some`, audit middleware is added to record FHIR
/// operation events as `AuditEvent` resources.
pub fn create_app_with_auth<S>(
    storage: S,
    config: ServerConfig,
    auth_config: helios_auth::AuthConfig,
    auth_state: Option<Arc<middleware::auth::AuthMiddlewareState>>,
    audit_state: Option<Arc<helios_audit::AuditMiddlewareState>>,
) -> Router
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + helios_persistence::core::ExportDataProvider
        + helios_persistence::core::PatientExportProvider
        + helios_persistence::core::GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    build_app(
        Arc::new(storage),
        config,
        auth_config,
        auth_state,
        audit_state,
        None,
        None,
        None,
        OperationsBundle::default(),
    )
}

/// Like [`create_app_with_auth`], but also wires the bulk-export subsystem
/// (job store, output store, download authorizer) into the application state.
pub fn create_app_with_auth_and_bulk_export<S>(
    storage: Arc<S>,
    config: ServerConfig,
    auth_config: helios_auth::AuthConfig,
    auth_state: Option<Arc<middleware::auth::AuthMiddlewareState>>,
    audit_state: Option<Arc<helios_audit::AuditMiddlewareState>>,
    bulk_export: BulkExportBundle,
) -> Router
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + helios_persistence::core::ExportDataProvider
        + helios_persistence::core::PatientExportProvider
        + helios_persistence::core::GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    build_app(
        storage,
        config,
        auth_config,
        auth_state,
        audit_state,
        Some(bulk_export),
        None,
        None,
        OperationsBundle::default(),
    )
}

/// Like [`create_app_with_auth`], but wires **either or both** of the bulk-export
/// and bulk-submit subsystems. Either bundle may be `None` independently, so bulk
/// submit can be enabled with bulk export disabled (and vice versa).
#[allow(clippy::too_many_arguments)]
pub fn create_app_with_auth_and_bulk<S>(
    storage: Arc<S>,
    config: ServerConfig,
    auth_config: helios_auth::AuthConfig,
    auth_state: Option<Arc<middleware::auth::AuthMiddlewareState>>,
    audit_state: Option<Arc<helios_audit::AuditMiddlewareState>>,
    bulk_export: Option<BulkExportBundle>,
    bulk_submit: Option<BulkSubmitBundle>,
) -> Router
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + helios_persistence::core::ExportDataProvider
        + helios_persistence::core::PatientExportProvider
        + helios_persistence::core::GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    build_app(
        storage,
        config,
        auth_config,
        auth_state,
        audit_state,
        bulk_export,
        bulk_submit,
        None,
        OperationsBundle::default(),
    )
}

/// Like [`create_app_with_auth_and_bulk`], but also wires the per-user settings
/// store (used by the `/_user/settings` endpoints). `bulk_export` and
/// `bulk_submit` are each optional, so this single entry point covers every
/// combination for a settings-capable backend (SQLite, PostgreSQL, MongoDB, S3).
#[allow(clippy::too_many_arguments)]
pub fn create_app_with_auth_bulk_and_settings<S>(
    storage: Arc<S>,
    config: ServerConfig,
    auth_config: helios_auth::AuthConfig,
    auth_state: Option<Arc<middleware::auth::AuthMiddlewareState>>,
    audit_state: Option<Arc<helios_audit::AuditMiddlewareState>>,
    bulk_export: Option<BulkExportBundle>,
    bulk_submit: Option<BulkSubmitBundle>,
    settings_store: Option<Arc<dyn helios_persistence::core::SettingsStore>>,
) -> Router
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + helios_persistence::core::ExportDataProvider
        + helios_persistence::core::PatientExportProvider
        + helios_persistence::core::GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    build_app(
        storage,
        config,
        auth_config,
        auth_state,
        audit_state,
        bulk_export,
        bulk_submit,
        settings_store,
        OperationsBundle::default(),
    )
}

/// Like [`create_app_with_auth_bulk_and_settings`], but also wires the
/// persistence-layer operations (`$purge`, `$reindex`).
///
/// Every deployment can serve `$purge`; only deployments with a search index
/// can serve `$reindex`. See [`OperationsBundle`].
#[allow(clippy::too_many_arguments)]
pub fn create_app_with_auth_bulk_settings_and_ops<S>(
    storage: Arc<S>,
    config: ServerConfig,
    auth_config: helios_auth::AuthConfig,
    auth_state: Option<Arc<middleware::auth::AuthMiddlewareState>>,
    audit_state: Option<Arc<helios_audit::AuditMiddlewareState>>,
    bulk_export: Option<BulkExportBundle>,
    bulk_submit: Option<BulkSubmitBundle>,
    settings_store: Option<Arc<dyn helios_persistence::core::SettingsStore>>,
    ops: OperationsBundle,
) -> Router
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + helios_persistence::core::ExportDataProvider
        + helios_persistence::core::PatientExportProvider
        + helios_persistence::core::GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    build_app(
        storage,
        config,
        auth_config,
        auth_state,
        audit_state,
        bulk_export,
        bulk_submit,
        settings_store,
        ops,
    )
}

/// Internal app builder shared by [`create_app_with_auth`],
/// [`create_app_with_auth_and_bulk_export`], [`create_app_with_auth_and_bulk`],
/// and [`create_app_with_auth_bulk_and_settings`].
#[allow(clippy::too_many_arguments)]
fn build_app<S>(
    storage: Arc<S>,
    config: ServerConfig,
    auth_config: helios_auth::AuthConfig,
    auth_state: Option<Arc<middleware::auth::AuthMiddlewareState>>,
    audit_state: Option<Arc<helios_audit::AuditMiddlewareState>>,
    bulk_export: Option<BulkExportBundle>,
    bulk_submit: Option<BulkSubmitBundle>,
    settings_store: Option<Arc<dyn helios_persistence::core::SettingsStore>>,
    ops: OperationsBundle,
) -> Router
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + helios_persistence::core::ExportDataProvider
        + helios_persistence::core::PatientExportProvider
        + helios_persistence::core::GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    info!(
        "Creating REST API server with backend: {}",
        storage.backend_name()
    );
    if auth_state.is_some() {
        info!("Authentication is ENABLED");
    }
    match config.effective_large_bundle_concurrency() {
        0 => info!("Large-Bundle admission gate is off"),
        permits => info!(
            permits,
            threshold_bytes = memory_trim::TRIM_AFTER_BYTES,
            "Large-Bundle admission gate is on"
        ),
    }

    // Storage arrives pre-wrapped in an Arc so we can share it with the SofRunner.
    let storage_arc = storage;

    // The post-commit write observer every write path reports to, and the
    // dashboard counters it feeds (#1078). Injected, never process-global.
    let OperationsBundle {
        purge: ops_purge,
        reindex: ops_reindex,
        observability,
    } = ops;
    let observability = observability.unwrap_or_default();

    // Register the process-global dashboard data provider so the web UI can
    // render real per-type resource counts (default tenant), plus bulk-export
    // and bulk-submit job counts when those subsystems are wired, without
    // depending on the persistence layer. Storage-agnostic consumers read it
    // via `helios_observability::dashboard::snapshot()`.
    let dashboard_provider = Arc::new(
        dashboard::StorageDashboardProvider::new(Arc::clone(&storage_arc), &config)
            .with_counters(Arc::clone(&observability.counters))
            .with_job_stores(
                bulk_export
                    .as_ref()
                    .filter(|_| config.bulk_export.enabled)
                    .map(|b| Arc::clone(&b.jobs)),
                bulk_submit
                    .as_ref()
                    .filter(|b| b.fetcher.is_some())
                    .map(|b| Arc::clone(&b.jobs)),
            )
            .with_reindex(ops_reindex.clone()),
    );
    helios_observability::dashboard::set_provider(dashboard_provider.clone());
    // The provider never awaits storage on a page load (#1078): it serves
    // seeded tenants from the in-memory write counters, answers "pending" for
    // the rest, and reuses the last job counts it read. This supervised
    // background task runs every storage query instead: it seeds the default
    // tenant at startup, any tenant a page asks for, and a purged tenant's
    // reseed, refreshes job counts, and every
    // `HFS_DASHBOARD_RECONCILE_SECS` reconciles the counters with storage,
    // backing off while a bulk submit is active. The provider owns the task
    // (aborting it when dropped) and the task holds only a weak reference, so
    // it stops once a later `build_app` replaces this provider (see
    // `dashboard::spawn_reconcile_loop`). Skipped when the UI is disabled or
    // outside a Tokio runtime; registration still replaces an older provider.
    dashboard::spawn_reconcile_loop(&dashboard_provider, config.ui_enabled);
    drop(dashboard_provider);

    let (app_audit_sink, app_audit_source_observer) = audit_state
        .as_ref()
        .map(|audit| {
            (
                Some(Arc::clone(&audit.sink)),
                audit.config.source_observer.clone(),
            )
        })
        .unwrap_or((None, "Device/hfs".to_string()));

    // Build the outbound auth provider before moving auth_config into the
    // app state — the subscription engine (constructed below) consumes it.
    #[cfg(feature = "subscriptions")]
    let outbound_auth_provider = auth_config.outbound_provider();
    #[cfg(feature = "subscriptions")]
    let outbound_token_configured = auth_config
        .outbound_bearer_token
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());

    // Create application state
    let mut state = AppState::with_auth_and_audit(
        Arc::clone(&storage_arc),
        config.clone(),
        auth_config,
        auth_state.clone(),
        app_audit_sink,
        app_audit_source_observer,
    )
    .with_write_observability(observability.clone());

    // Persistence-layer operations. Absent capabilities leave the handler to
    // report 501 rather than the route to 404 — the endpoint exists on every
    // deployment, it just cannot always be served.
    if let Some(purge) = ops_purge {
        state = state.with_purge(purge);
    }
    if let Some(reindex) = ops_reindex {
        state = state.with_reindex(reindex);
    }

    // Wire SQL-on-FHIR runner and export controller. The SOF runtime path is
    // in-DB SQL only — backends without a SOF runner can't serve
    // `$sql-run` and the handler returns 501 if SOF is enabled
    // without one.
    if config.sof_enabled {
        let Some(runner) = storage_arc.sof_runner() else {
            // Hard config error — surfaced as a startup panic so misconfiguration
            // doesn't silently disable a feature the operator asked for.
            panic!(
                "HFS_SOF_ENABLED=true but storage backend '{}' does not provide an in-DB SOF \
                 runner; either disable SOF or use a backend that supports it (sqlite, postgres)",
                storage_arc.backend_name()
            );
        };
        info!(
            runner = runner.runner_name(),
            fhir_version = ?config.default_fhir_version,
            "Using in-DB SofRunner"
        );

        // Keep a clone for the export controller before moving runner into state.
        let runner_for_export = Arc::clone(&runner);
        state = state.with_sof_runner(runner);

        // Wire the export job controller.
        use crate::export::{
            CleanupConfig, ExportJobController, FilesystemSink, InMemoryController,
        };
        let controller: Arc<dyn ExportJobController> = {
            let max_concurrency = Some(config.export_max_concurrency);
            let shard_rows = Some(config.export_shard_rows);
            let max_jobs_per_tenant = config.export_max_jobs_per_tenant;
            let max_jobs_anonymous = config.export_max_jobs_anonymous;
            let max_running_per_tenant = config.effective_export_max_running_jobs_per_tenant();
            let view_timeout = config.export_view_timeout();
            // Reaper that reclaims finished jobs' output after the TTL. The
            // interval is clamped to >= 1s because `tokio::time::interval`
            // panics on a zero period.
            let cleanup = Some(CleanupConfig {
                output_ttl: std::time::Duration::from_secs(config.export_output_ttl_secs),
                interval: std::time::Duration::from_secs(
                    config.export_cleanup_interval_secs.max(1),
                ),
            });

            // `ServerConfig::validate` rejects every case below at startup;
            // these panics are a backstop for embedders that build the app
            // without calling it, so a bad sink never silently becomes `fs`.
            let export_sink = config.export_sink.trim().to_lowercase();
            match export_sink.as_str() {
                "fs" | "s3" => {}
                other => panic!("HFS_EXPORT_SINK must be 'fs' or 's3', got '{other}'"),
            }

            #[cfg(feature = "s3")]
            if export_sink == "s3" {
                use crate::export::S3Sink;
                let bucket = config
                    .export_s3_bucket
                    .as_deref()
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        panic!("HFS_EXPORT_S3_BUCKET is required when HFS_EXPORT_SINK=s3")
                    });
                let region = config.export_s3_region.clone();
                let endpoint = config.export_s3_endpoint.clone();
                let force_path_style = config.export_s3_force_path_style;
                let ttl = config.export_presign_ttl_secs;

                info!(bucket = %bucket, "Export controller: InMemory + S3Sink");

                let sink = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(S3Sink::from_config(
                        bucket.clone(),
                        region,
                        endpoint,
                        force_path_style,
                        String::new(),
                        ttl,
                    ))
                })
                .unwrap_or_else(|e| panic!("S3 export sink init failed: {e}"));
                Arc::new(
                    InMemoryController::with_options(
                        runner_for_export,
                        sink,
                        max_concurrency,
                        shard_rows,
                        cleanup,
                    )
                    .with_max_jobs_per_tenant(max_jobs_per_tenant)
                    .with_max_jobs_anonymous(max_jobs_anonymous)
                    .with_max_running_jobs_per_tenant(max_running_per_tenant)
                    .with_view_timeout(view_timeout),
                )
            } else {
                info!(dir = %config.export_dir, "Export controller: InMemory + FilesystemSink");
                let sink = FilesystemSink::new(&config.export_dir, &config.base_url);
                Arc::new(
                    InMemoryController::with_options(
                        runner_for_export,
                        sink,
                        max_concurrency,
                        shard_rows,
                        cleanup,
                    )
                    .with_max_jobs_per_tenant(max_jobs_per_tenant)
                    .with_max_jobs_anonymous(max_jobs_anonymous)
                    .with_max_running_jobs_per_tenant(max_running_per_tenant)
                    .with_view_timeout(view_timeout),
                )
            }

            #[cfg(not(feature = "s3"))]
            {
                if export_sink == "s3" {
                    panic!(
                        "HFS_EXPORT_SINK=s3 requires the 's3' feature. \
                         Build with: cargo build -p helios-hfs --features s3"
                    );
                }
                info!(dir = %config.export_dir, "Export controller: InMemory + FilesystemSink");
                let sink = FilesystemSink::new(&config.export_dir, &config.base_url);
                Arc::new(
                    InMemoryController::with_options(
                        runner_for_export,
                        sink,
                        max_concurrency,
                        shard_rows,
                        cleanup,
                    )
                    .with_max_jobs_per_tenant(max_jobs_per_tenant)
                    .with_max_jobs_anonymous(max_jobs_anonymous)
                    .with_max_running_jobs_per_tenant(max_running_per_tenant)
                    .with_view_timeout(view_timeout),
                )
            }
        };
        crate::export::register_tenant_purge_controller(&controller);
        state = state.with_export_controller(controller);
    }

    // Wire the bulk-export subsystem if provided.
    let state = match bulk_export {
        Some(b) => state.with_bulk_export(b.jobs, b.output, b.file_auth),
        None => state,
    };

    // Wire the bulk-submit subsystem if provided.
    let state = match bulk_submit {
        Some(BulkSubmitBundle {
            jobs,
            fetcher: Some(fetcher),
            output,
            file_auth,
        }) => state.with_bulk_submit(jobs, fetcher, output, file_auth),
        Some(b) => state.with_bulk_submit_purge_output(b.output),
        None => state,
    };

    // Wire the per-user settings store if provided.
    let state = match settings_store {
        Some(store) => state.with_settings_store(store),
        None => state,
    };

    // Inject subscription engine if enabled
    #[cfg(feature = "subscriptions")]
    let state = {
        let subscriptions_enabled = subscription_bool_from_env("HFS_SUBSCRIPTIONS_ENABLED", false);
        if subscriptions_enabled {
            let smtp = build_smtp_settings_from_env();
            let (messaging, resolve_default_message_source) =
                build_messaging_settings_from_env(&config.base_url)
                    .map(|(settings, is_explicit)| (Some(settings), !is_explicit))
                    .unwrap_or((None, false));
            let mut supported = vec!["rest-hook".to_string(), "websocket".to_string()];
            if let Some(settings) = &smtp {
                supported.push("email".to_string());
                info!("Email subscription channel ENABLED");
                let domains = &settings.allowed_recipient_domains;
                if domains.is_empty() {
                    warn!(
                        "HFS_SUBSCRIPTION_SMTP_ALLOWED_RECIPIENT_DOMAINS names no domain, so every email Subscription is refused; list the domains the email channel may send to"
                    );
                } else if domains
                    .iter()
                    .any(|d| d == helios_subscriptions::config::ANY_RECIPIENT_DOMAIN)
                {
                    warn!(
                        "HFS_SUBSCRIPTION_SMTP_ALLOWED_RECIPIENT_DOMAINS contains *: whoever may write a Subscription can have this server's SMTP relay mail any address"
                    );
                } else {
                    info!(
                        domains = ?domains,
                        "Email subscription recipients are limited to these domains"
                    );
                }
            }
            // A credential for messaging receivers alone, so they need not be
            // handed the one the server's own self-calls use.
            let messaging_token = std::env::var("HFS_SUBSCRIPTION_MESSAGING_BEARER_TOKEN")
                .ok()
                .filter(|t| !t.trim().is_empty());
            if let Some(settings) = &messaging {
                supported.push("message".to_string());
                info!("FHIR Messaging subscription channel ENABLED");
                match (
                    settings.credential_hosts.is_empty(),
                    messaging_token.is_some(),
                    outbound_token_configured,
                ) {
                    (true, false, false) => info!(
                        "FHIR Messaging deliveries carry no server credential; name the receivers that may get one in HFS_SUBSCRIPTION_MESSAGING_CREDENTIAL_HOSTS"
                    ),
                    // Before the receiver list existed every messaging
                    // endpoint got the bearer; say loudly that none does now.
                    (true, _, _) => warn!(
                        "A server credential is configured but HFS_SUBSCRIPTION_MESSAGING_CREDENTIAL_HOSTS names no receiver, so FHIR Messaging deliveries carry none; a receiver that expects it will reject them"
                    ),
                    (false, false, false) => warn!(
                        hosts = ?settings.credential_hosts,
                        "HFS_SUBSCRIPTION_MESSAGING_CREDENTIAL_HOSTS names receivers but no credential is configured (HFS_SUBSCRIPTION_MESSAGING_BEARER_TOKEN or HFS_OUTBOUND_BEARER_TOKEN)"
                    ),
                    (false, true, _) => info!(
                        hosts = ?settings.credential_hosts,
                        "FHIR Messaging deliveries to these receivers carry HFS_SUBSCRIPTION_MESSAGING_BEARER_TOKEN"
                    ),
                    (false, false, true) => warn!(
                        hosts = ?settings.credential_hosts,
                        "FHIR Messaging deliveries to these receivers carry HFS_OUTBOUND_BEARER_TOKEN, the credential the server's own self-calls use; set HFS_SUBSCRIPTION_MESSAGING_BEARER_TOKEN to give receivers a separate one"
                    ),
                }
            }
            let allow_private_endpoints = subscription_private_endpoints_allowed();
            if allow_private_endpoints {
                warn!(
                    "HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS is set: subscription deliveries may reach loopback and private addresses (local development and CI only)"
                );
            }
            let default_sub_config = helios_subscriptions::SubscriptionConfig::default();
            let sub_config = helios_subscriptions::SubscriptionConfig {
                supported_channel_types: supported,
                allow_private_endpoints,
                smtp,
                messaging,
                handshake_initial_delay: subscription_duration_ms_from_env(
                    "HFS_SUBSCRIPTION_HANDSHAKE_INITIAL_DELAY_MS",
                    default_sub_config.handshake_initial_delay,
                ),
                handshake_max_attempts: subscription_u32_from_env(
                    "HFS_SUBSCRIPTION_HANDSHAKE_MAX_ATTEMPTS",
                    default_sub_config.handshake_max_attempts,
                )
                .max(1),
                handshake_retry_initial_delay: subscription_duration_ms_from_env(
                    "HFS_SUBSCRIPTION_HANDSHAKE_RETRY_BASE_MS",
                    default_sub_config.handshake_retry_initial_delay,
                ),
                handshake_retry_max_delay: subscription_duration_ms_from_env(
                    "HFS_SUBSCRIPTION_HANDSHAKE_RETRY_MAX_MS",
                    default_sub_config.handshake_retry_max_delay,
                ),
                persist_status: subscription_bool_from_env(
                    "HFS_SUBSCRIPTION_PERSIST_STATUS",
                    default_sub_config.persist_status,
                ),
                status_write_timeout: subscription_duration_ms_from_env(
                    "HFS_SUBSCRIPTION_STATUS_WRITE_TIMEOUT_MS",
                    default_sub_config.status_write_timeout,
                ),
                ws_bind_timeout: subscription_duration_ms_from_env(
                    "HFS_SUBSCRIPTION_WS_BIND_TIMEOUT_MS",
                    default_sub_config.ws_bind_timeout,
                ),
                ws_send_timeout: subscription_duration_ms_from_env(
                    "HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS",
                    default_sub_config.ws_send_timeout,
                ),
                ws_delivery_timeout: subscription_duration_ms_from_env(
                    "HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS",
                    default_sub_config.ws_delivery_timeout,
                ),
                ..default_sub_config
            };
            let sub_config =
                subscription_dispatch_config(sub_config, |name| std::env::var(name).ok());
            let sub_config =
                subscription_authority_config(sub_config, |name| std::env::var(name).ok());
            let authority_policy = sub_config
                .max_authority_age
                .map(|max_age| (max_age, sub_config.unrecorded_authority));
            // The engine attaches this to messaging deliveries for listed
            // receivers only: the messaging token when one is set, else the
            // outbound provider built above (static bearer when
            // HFS_OUTBOUND_BEARER_TOKEN is set, otherwise no-op).
            let outbound_auth_provider = match messaging_token.as_deref() {
                Some(token) => helios_auth::outbound::provider_from_token(Some(token)),
                None => outbound_auth_provider,
            };
            let public_url = PublicUrl::parse(&config.base_url)
                .expect("validated ServerConfig has a valid public base URL");
            let tenant_path_routing = config.multitenancy.routing_mode.supports_url_path();
            let public_base_url_for_tenant: Arc<dyn Fn(&str) -> String + Send + Sync> =
                Arc::new(move |tenant_id| {
                    if tenant_path_routing {
                        public_url.with_segments([tenant_id])
                    } else {
                        public_url.as_str().to_string()
                    }
                });
            let engine =
                helios_subscriptions::SubscriptionEngine::with_outbound_auth_and_url_resolver(
                    sub_config,
                    public_base_url_for_tenant,
                    resolve_default_message_source,
                    outbound_auth_provider,
                );
            // Server-driven status transitions are written back into the stored
            // `Subscription` (issue #357), so the engine's own decisions survive
            // a restart and `GET /Subscription/{id}` stops contradicting
            // `$status`.
            //
            // This is the same `storage_arc` the whole app is served from — on a
            // composite deployment that is the *composite*, not the primary, so
            // the rewritten resource also reaches the Elasticsearch index and
            // `GET /Subscription?status=active` answers from current documents.
            let engine =
                engine
                    .with_status_store(Arc::clone(&storage_arc)
                        as Arc<dyn helios_persistence::core::ResourceStorage>);
            // The authority of each Subscription's last writer (#3021), kept
            // beside the resources in the primary store.
            let authority_store = storage_arc.subscription_authority_store();
            let authority_recorded = authority_store.is_some();
            let engine = match authority_store {
                Some(store) => engine.with_authority_store(store),
                None => engine,
            };
            if let Some((max_age, unrecorded)) = authority_policy {
                let max_age_secs = max_age.as_secs();
                let unrecorded = unrecorded.as_str();
                if !authority_recorded {
                    warn!(
                        max_age_secs,
                        unrecorded,
                        backend = storage_arc.backend_name(),
                        "HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS is set but this storage backend records no Subscription writer authority, so every Subscription is unrecorded"
                    );
                } else if auth_state.is_none() {
                    warn!(
                        max_age_secs,
                        unrecorded,
                        "HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS is set but authentication is disabled: no writer authority is recorded, so every Subscription written from now on is unrecorded"
                    );
                } else {
                    info!(
                        max_age_secs,
                        unrecorded,
                        "Subscriptions turn off once their writer's authority was recorded longer ago than HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS"
                    );
                }
            }
            // Reported from the engine rather than the config flag, so the line
            // reflects what is actually wired: it reads OFF if either the flag is
            // false or no store was attached.
            if engine.persists_status() {
                info!("Subscriptions engine ENABLED (status write-back ON)");
            } else {
                info!(
                    "Subscriptions engine ENABLED (status write-back OFF; \
                     transitions will not survive a restart)"
                );
            }
            let engine = Arc::new(engine);
            // Every committed write reaches the engine through the shared
            // post-commit observer (#1078), not through per-handler calls.
            observability.observers.subscribe(Arc::new(
                helios_subscriptions::SubscriptionWriteObserver::new(Arc::clone(&engine)),
            ));
            spawn_subscription_rehydration(Arc::clone(&engine), Arc::clone(&storage_arc), &config);
            // The operator page's read path (#580): a plain-data snapshot of the
            // engine's inventory, registered process-globally so the UI crate
            // reads it without depending on the engine. Registration doubles as
            // the "subscriptions advertised" signal that unhides the page.
            helios_observability::subscriptions::set_provider(Arc::new(
                EngineSubscriptionsProvider {
                    engine: Arc::clone(&engine),
                },
            ));
            state.with_subscription_engine(engine)
        } else {
            state
        }
    };

    // Handles to the state for the console-metrics routers (public + protected),
    // merged below — the public tier outside the auth layer, the protected tier
    // behind it (see further down).
    let console_public_state = state.clone();
    let console_protected_state = state.clone();
    let console_admin_state = state.clone();
    let admin_tenants_state = state.clone();

    // Build the router with all FHIR routes
    let router = routing::fhir_routes::create_routes(state);

    // A panic in a handler becomes a 500 OperationOutcome here, inside the
    // audit and auth layers, so they see it as any other failed request.
    let router = router.layer(axum::middleware::from_fn(
        middleware::panics::catch_handler_panic,
    ));

    // Apply audit middleware if enabled (inner layer = runs after auth)
    let cross_origin_audit = audit_state.clone();
    let router = if let Some(audit) = audit_state {
        router.layer(axum::middleware::from_fn_with_state(
            audit,
            helios_audit::middleware::audit_middleware,
        ))
    } else {
        router
    };

    // Apply auth middleware if enabled (outermost = runs first)
    let router = if let Some(ref auth) = auth_state {
        router
            .layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                middleware::auth::authz_middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                middleware::auth::auth_middleware,
            ))
    } else {
        router
    };

    // Public console metrics — only the server-global `uptime` endpoint — are
    // mounted OUTSIDE the auth/audit layers above (mirroring `/metrics`/`/health`)
    // so the console can show liveness without a bearer token. Still covered by
    // the shared CORS / timeout / body-limit / tracing stack applied below.
    let router = router.merge(routing::console_metrics::public_routes(
        console_public_state,
    ));

    // Tenant-scoped console metrics sit behind the same bearer-token auth as the
    // FHIR routes. The tenant is taken authoritatively from the JWT claim (see
    // TenantExtractor), so a spoofed `X-Tenant-ID` cannot widen access, and each
    // handler only ever reads the caller's own tenant. `authz_middleware` does
    // not classify these `/console/*` routes as FHIR operations (they are not
    // declared in `routing::requirements`; see `unrouted_operation`), so it
    // runs no scope check here — authentication alone is the
    // control. When auth is disabled server-wide, this tier is unprotected like
    // every other route, matching existing behaviour.
    let protected_console = routing::console_metrics::protected_routes(console_protected_state);
    // `route_layer`, not `layer`: the middleware belongs to these routes
    // only. `layer` would wrap this router's fallback too, and `merge` carries
    // that fallback into the app, so every unmatched path would answer from
    // here instead of with a 404.
    let protected_console = if let Some(ref auth) = auth_state {
        protected_console
            .route_layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                middleware::auth::authz_middleware,
            ))
            .route_layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                middleware::auth::auth_middleware,
            ))
    } else {
        protected_console
    };
    let router = router.merge(protected_console);

    // Cross-tenant console metrics (`tenants`, `traffic`) expose data spanning
    // every tenant, so they require an administrative, system-context scope on top
    // of authentication. `admin_authz_middleware` requires a `system/*` scope
    // carrying the bit the method implies (`r` to look, `c` for POST, `d` for
    // DELETE), rejecting ordinary user-/patient-context tokens (even wildcard
    // ones) with `403`. A token that carries a tenant claim is rejected `403`
    // whatever its scopes: it is bound to one tenant. As with the other tiers, when auth is disabled
    // server-wide there is no Principal and the middleware passes through,
    // keeping dev-mode behaviour. Tenant-maintenance API (`/admin/tenants`)
    // rides the same cross-tenant admin tier as `console/metrics/tenants`:
    // system-context scope + authentication, so registering a tenant needs
    // `system/*.c` and deregistering or purging one `system/*.d`.
    let admin_console = routing::console_metrics::admin_routes(console_admin_state)
        .merge(routing::admin_tenants::routes(admin_tenants_state));
    let admin_console = if let Some(ref auth) = auth_state {
        admin_console
            .route_layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                middleware::auth::admin_authz_middleware,
            ))
            .route_layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                middleware::auth::auth_middleware,
            ))
    } else {
        admin_console
    };
    let router = router.merge(admin_console);

    // With authentication off, a state-changing request a browser marks as
    // coming from another origin is refused unless `HFS_CORS_ORIGINS` lists
    // that origin. Inside the CORS layer so the refusal carries CORS headers.
    let router = if auth_state.is_none() {
        router.layer(axum::middleware::from_fn_with_state(
            middleware::cross_origin::CrossOriginState::from_config(&config)
                .with_audit(cross_origin_audit),
            middleware::cross_origin::refuse_foreign_writes,
        ))
    } else {
        router
    };

    if config.sof_enabled && config.sof_peek_enabled && config.request_timeout < 2 {
        tracing::warn!(
            request_timeout = config.request_timeout,
            "HFS_REQUEST_TIMEOUT is below 2 s; $sql-run Prefer: peek will not be applied"
        );
    }

    // Build middleware stack
    let service_builder = ServiceBuilder::new()
        // Method and path only: the default span logs the query string (#2149).
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(helios_observability::middleware::request_span),
        )
        // Just outside the timeout layer, which answers 408 without a log
        // line: a request that ran out of time is logged here (#3915).
        .layer(axum::middleware::from_fn_with_state(
            std::time::Duration::from_secs(config.request_timeout),
            middleware::request_timeout::log_request_timeout,
        ))
        .layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            std::time::Duration::from_secs(config.request_timeout),
        ));

    // Transparently decompress request bodies sent with `Content-Encoding`
    // (gzip, deflate, br, zstd) and compress responses when the client sends
    // `Accept-Encoding`. Unsupported request encodings get 415. Because the
    // decompression layer replaces the request body before any extractor or
    // handler reads it, the body-size limit below applies to the
    // *decompressed* bytes — a small highly-compressed payload cannot bypass
    // `HFS_MAX_BODY_SIZE`. Kept inside the CORS layer so 415/413 error
    // responses still carry CORS headers for browser clients.
    //
    // Never re-compress Parquet or ZIP output (SoF run/export responses) —
    // both are already compressed, so HTTP-level compression would only burn
    // CPU for no size win. Both parquet media-type identifiers are excluded:
    // `application/vnd.apache.parquet` (the spec's native media type) and
    // the legacy `application/parquet` alias, matching sof-server's
    // predicate.
    let compress_predicate = SizeAbove::new(32)
        .and(NotForContentType::const_new("application/parquet"))
        .and(NotForContentType::const_new(
            "application/vnd.apache.parquet",
        ))
        .and(NotForContentType::const_new("application/zip"));
    let router = router
        .layer(RequestDecompressionLayer::new())
        .layer(CompressionLayer::new().compress_when(compress_predicate));

    // Add CORS if enabled
    let router = if config.enable_cors {
        let cors = build_cors_layer(&config);
        router.layer(cors)
    } else {
        router
    };

    // Raise the body-size limit from axum's 2 MiB default to the configured
    // ceiling. Without this, `HFS_MAX_BODY_SIZE` / `--max-body-size` has no
    // effect on the REST router: individual batch/transaction handlers read
    // their body via `axum::body::to_bytes(..., config.max_body_size)`, but
    // axum's `DefaultBodyLimit` extractor runs first and rejects any request
    // > 2 MiB with 413 "length limit exceeded" before the handler is called.
    // Mirrors the pattern already used in `crates/sof/src/server.rs`.
    let router = router.layer(DefaultBodyLimit::max(config.max_body_size));

    // A panic outside the FHIR handlers (console and admin routes, the auth
    // and audit middleware) is answered with 500 too. Inside the trace and
    // timeout layers below, so the trace records the 500.
    let router = router.layer(axum::middleware::from_fn(
        helios_observability::panics::catch_panic,
    ));

    // Apply remaining middleware
    router.layer(service_builder)
}

/// The subscriptions operator page's read path (#580): projects the engine's
/// in-memory inventory — statuses, event counters, failure streaks, connected
/// WebSocket clients — into the plain-data snapshot
/// `helios-observability` hands the UI. Registered in `build_app` for the same
/// reason rehydration is wired there: it is the only place that holds the
/// engine.
#[cfg(feature = "subscriptions")]
struct EngineSubscriptionsProvider {
    engine: Arc<helios_subscriptions::SubscriptionEngine>,
}

#[cfg(feature = "subscriptions")]
impl helios_observability::subscriptions::SubscriptionsProvider for EngineSubscriptionsProvider {
    fn snapshot(&self, tenant: &str) -> helios_observability::subscriptions::SubscriptionsSnapshot {
        use helios_observability::subscriptions::{SubscriptionRow, SubscriptionsSnapshot};
        use helios_subscriptions::manager::ChannelType;

        let now = chrono::Utc::now().timestamp();
        let rows = self
            .engine
            .manager()
            .all_subscriptions()
            .into_iter()
            .filter(|s| s.tenant_id == tenant)
            .map(|s| {
                let ws_clients = matches!(s.channel.channel_type, ChannelType::Websocket)
                    .then(|| self.engine.ws_manager().client_count(&s.tenant_id, &s.id));
                let window = self
                    .engine
                    .delivery_stats()
                    .window(&s.tenant_id, &s.id, now);
                let series = self
                    .engine
                    .delivery_stats()
                    .series(&s.tenant_id, &s.id, now)
                    .to_vec();
                SubscriptionRow {
                    id: s.id,
                    topic_url: s.topic_url,
                    channel_type: s.channel.channel_type.as_fhir_str().to_string(),
                    endpoint: s.channel.endpoint,
                    status: s.status.as_fhir_str().to_string(),
                    events_since_start: s.events_since_start,
                    consecutive_failures: s.consecutive_failures,
                    ws_clients,
                    delivered_24h: window.delivered,
                    first_try_24h: window.first_try,
                    failed_24h: window.failed,
                    delivered_series: series,
                }
            })
            .collect();
        SubscriptionsSnapshot { rows }
    }
}

/// Spawns the startup rehydration of the subscription engine (issue #305).
///
/// The engine's registries are in-memory and were previously populated *only*
/// by live write handlers, so every restart silently stopped delivery for
/// already-stored subscriptions. This replays stored `SubscriptionTopic`,
/// R4-backport `Basic`, and `Subscription` resources back into the engine.
///
/// Wired here, in `build_app`, rather than in `crates/hfs/src/main.rs` (as the
/// issue suggested) because this is the single funnel every backend start path
/// goes through — SQLite, PostgreSQL, MongoDB, S3, and each Elasticsearch
/// composite — and it is the only place that holds both the engine and the
/// storage handle. Wiring it in `main.rs` would need eight call sites and could
/// not reach the engine, which is constructed and moved into `AppState` here.
///
/// It runs in the background rather than blocking startup: registration is
/// fast, but activating `requested` subscriptions performs handshakes with
/// retry and backoff against endpoints that may be unreachable, which could
/// otherwise delay serving by minutes. The trade-off is a brief window after
/// boot in which a just-restarted server has not yet re-registered every
/// subscription; the completion summary is logged.
#[cfg(feature = "subscriptions")]
fn spawn_subscription_rehydration<S>(
    engine: Arc<helios_subscriptions::SubscriptionEngine>,
    storage: Arc<S>,
    config: &ServerConfig,
) where
    S: ResourceStorage + helios_persistence::core::ExportDataProvider + Send + Sync + 'static,
{
    let rehydrate_config = build_rehydration_config_from_env();
    if !rehydrate_config.enabled {
        info!("Subscription rehydration is DISABLED (HFS_SUBSCRIPTION_REHYDRATE=false)");
        return;
    }

    // `build_app` is synchronous and is also called from non-async contexts
    // (embedders, doc examples). `tokio::spawn` panics outside a runtime, so
    // degrade to a warning instead of taking the process down.
    if tokio::runtime::Handle::try_current().is_err() {
        warn!(
            "No Tokio runtime available at app construction; skipping subscription \
             rehydration. Stored subscriptions will not deliver until re-written."
        );
        return;
    }

    let default_tenant = config.default_tenant.clone();
    let default_version = config.default_fhir_version;
    tokio::spawn(async move {
        engine
            .rehydrate(
                storage.as_ref(),
                &default_tenant,
                default_version,
                &rehydrate_config,
            )
            .await;
    });
}

/// Builds the rehydration tuning from `HFS_SUBSCRIPTION_REHYDRATE*`.
#[cfg(feature = "subscriptions")]
fn build_rehydration_config_from_env() -> helios_subscriptions::RehydrationConfig {
    let defaults = helios_subscriptions::RehydrationConfig::default();
    helios_subscriptions::RehydrationConfig {
        enabled: subscription_bool_from_env("HFS_SUBSCRIPTION_REHYDRATE", defaults.enabled),
        batch_size: subscription_u32_from_env(
            "HFS_SUBSCRIPTION_REHYDRATE_BATCH_SIZE",
            defaults.batch_size,
        )
        .max(1),
        handshake_requested: subscription_bool_from_env(
            "HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE",
            defaults.handshake_requested,
        ),
        max_concurrent_handshakes: subscription_u32_from_env(
            "HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE_CONCURRENCY",
            defaults.max_concurrent_handshakes as u32,
        )
        .max(1) as usize,
    }
}

/// Reads an on/off env var as [`env_value::parse_switch`] does. Unset, blank
/// or unrecognised is `default`; [`env_value::subscription_env_value_errors`]
/// reports the unrecognised values.
#[cfg(feature = "subscriptions")]
fn subscription_bool_from_env(name: &str, default: bool) -> bool {
    env_value::switch(name, std::env::var(name).ok().as_deref(), default).unwrap_or(default)
}

/// Parse an explicit value so validation tests need no process-env mutation.
#[cfg(feature = "subscriptions")]
fn subscription_dispatch_limit(name: &str, value: Option<&str>, default: usize) -> usize {
    let Some(value) = value else {
        return default;
    };
    match value.trim().parse::<usize>() {
        Ok(limit) if limit > 0 && limit <= tokio::sync::Semaphore::MAX_PERMITS => limit,
        _ => {
            warn!(
                setting = name,
                configured = value,
                effective = default,
                "Invalid subscription dispatch limit; using default"
            );
            default
        }
    }
}

#[cfg(feature = "subscriptions")]
fn subscription_dispatch_config(
    mut config: helios_subscriptions::SubscriptionConfig,
    lookup: impl Fn(&str) -> Option<String>,
) -> helios_subscriptions::SubscriptionConfig {
    for (name, field) in [
        (
            "HFS_SUBSCRIPTION_EVENT_QUEUE_CAPACITY",
            &mut config.event_queue_capacity,
        ),
        (
            "HFS_SUBSCRIPTION_MAX_PENDING_NOTIFICATIONS",
            &mut config.max_pending_notifications,
        ),
        (
            "HFS_SUBSCRIPTION_PER_SUBSCRIPTION_QUEUE_CAPACITY",
            &mut config.per_subscription_queue_capacity,
        ),
        (
            "HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY",
            &mut config.dispatch_concurrency,
        ),
        (
            "HFS_SUBSCRIPTION_HANDSHAKE_CONCURRENCY",
            &mut config.handshake_concurrency,
        ),
        (
            "HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES",
            &mut config.ws_max_queued_bytes,
        ),
        (
            "HFS_SUBSCRIPTION_WS_MAX_UNBOUND_CONNECTIONS",
            &mut config.ws_max_unbound_connections,
        ),
        (
            "HFS_SUBSCRIPTION_WS_CLIENT_QUEUE_CAPACITY",
            &mut config.ws_client_queue_capacity,
        ),
    ] {
        *field = subscription_dispatch_limit(name, lookup(name).as_deref(), *field);
    }
    // Unset keeps the engine's default, half the global budget.
    const TENANT_SHARE: &str = "HFS_SUBSCRIPTION_MAX_PENDING_NOTIFICATIONS_PER_TENANT";
    if let Some(raw) = lookup(TENANT_SHARE) {
        let fallback = config.max_pending_notifications / 2;
        config.max_pending_notifications_per_tenant = Some(subscription_dispatch_limit(
            TENANT_SHARE,
            Some(&raw),
            fallback.max(1),
        ));
    }
    // Unset keeps the engine's default, half the WebSocket byte budget.
    const WS_TENANT_BYTES: &str = "HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES_PER_TENANT";
    if let Some(raw) = lookup(WS_TENANT_BYTES) {
        let fallback = config.ws_max_queued_bytes / 2;
        config.ws_max_queued_bytes_per_tenant = Some(subscription_dispatch_limit(
            WS_TENANT_BYTES,
            Some(&raw),
            fallback.max(1),
        ));
    }
    // Unset keeps the default, no limit; zero or garbage keeps it too.
    for (name, field) in [
        (
            "HFS_SUBSCRIPTION_WS_MAX_CLIENTS",
            &mut config.ws_max_clients,
        ),
        (
            "HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT",
            &mut config.ws_max_clients_per_tenant,
        ),
    ] {
        let Some(raw) = lookup(name) else {
            continue;
        };
        match raw.trim().parse::<usize>() {
            Ok(limit) if limit > 0 => *field = Some(limit),
            _ => {
                let effective = *field;
                warn!(
                    setting = name,
                    configured = raw.as_str(),
                    effective = ?effective,
                    "Invalid WebSocket client limit; using default"
                );
            }
        }
    }
    // Unset keeps the engine's default, half the dispatch concurrency.
    const TENANT_ATTEMPTS: &str = "HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY_PER_TENANT";
    if let Some(raw) = lookup(TENANT_ATTEMPTS) {
        let fallback = config.dispatch_concurrency / 2;
        config.dispatch_concurrency_per_tenant = Some(subscription_dispatch_limit(
            TENANT_ATTEMPTS,
            Some(&raw),
            fallback.max(1),
        ));
    }
    // Unset keeps the engine's default, half the handshake concurrency.
    const TENANT_ACTIVATIONS: &str = "HFS_SUBSCRIPTION_HANDSHAKE_CONCURRENCY_PER_TENANT";
    if let Some(raw) = lookup(TENANT_ACTIVATIONS) {
        let fallback = config.handshake_concurrency / 2;
        config.handshake_concurrency_per_tenant = Some(subscription_dispatch_limit(
            TENANT_ACTIVATIONS,
            Some(&raw),
            fallback.max(1),
        ));
    }
    // Unset keeps the engine's default, half the event queue.
    const TENANT_INGRESS_SHARE: &str = "HFS_SUBSCRIPTION_EVENT_QUEUE_CAPACITY_PER_TENANT";
    if let Some(raw) = lookup(TENANT_INGRESS_SHARE) {
        let fallback = config.event_queue_capacity / 2;
        config.event_queue_capacity_per_tenant = Some(subscription_dispatch_limit(
            TENANT_INGRESS_SHARE,
            Some(&raw),
            fallback.max(1),
        ));
    }
    const TENANT_SUBSCRIPTIONS: &str = "HFS_SUBSCRIPTION_MAX_SUBSCRIPTIONS_PER_TENANT";
    config.max_subscriptions_per_tenant = subscription_dispatch_limit(
        TENANT_SUBSCRIPTIONS,
        lookup(TENANT_SUBSCRIPTIONS).as_deref(),
        config.max_subscriptions_per_tenant,
    );
    // Unset keeps the default; zero or garbage keeps it too.
    const WS_STREAM_LIFETIME: &str = "HFS_SUBSCRIPTION_WS_MAX_STREAM_LIFETIME_SECS";
    if let Some(raw) = lookup(WS_STREAM_LIFETIME) {
        match raw.trim().parse::<u64>() {
            Ok(secs) if secs > 0 => {
                config.ws_max_stream_lifetime = std::time::Duration::from_secs(secs);
            }
            _ => warn!(
                setting = WS_STREAM_LIFETIME,
                configured = raw.as_str(),
                effective_secs = config.ws_max_stream_lifetime.as_secs(),
                "Invalid WebSocket stream lifetime; using default"
            ),
        }
    }
    // Unlike the limits above, 0 is valid here: it disables the `$events` history.
    if let Some(raw) = lookup("HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE") {
        match raw.trim().parse::<usize>() {
            Ok(size) => config.event_history_size = size,
            Err(_) => warn!(
                setting = "HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE",
                configured = raw.as_str(),
                effective = config.event_history_size,
                "Invalid subscription event history size; using default"
            ),
        }
    }
    config
}

/// `HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS` and
/// `HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY` (#3021). An unset, empty or `0`
/// maximum leaves it off; invalid text is logged and leaves the default.
#[cfg(feature = "subscriptions")]
fn subscription_authority_config(
    mut config: helios_subscriptions::SubscriptionConfig,
    lookup: impl Fn(&str) -> Option<String>,
) -> helios_subscriptions::SubscriptionConfig {
    const MAX_AGE: &str = "HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS";
    const UNRECORDED: &str = "HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY";
    if let Some(raw) = lookup(MAX_AGE).filter(|raw| !raw.trim().is_empty()) {
        match raw.trim().parse::<u64>() {
            Ok(0) => config.max_authority_age = None,
            Ok(secs) => config.max_authority_age = Some(std::time::Duration::from_secs(secs)),
            Err(_) => warn!(
                setting = MAX_AGE,
                configured = raw.as_str(),
                "Invalid maximum subscription authority age; no maximum applies"
            ),
        }
    }
    if let Some(raw) = lookup(UNRECORDED).filter(|raw| !raw.trim().is_empty()) {
        match helios_subscriptions::UnrecordedAuthority::parse(&raw) {
            Some(policy) => config.unrecorded_authority = policy,
            None => warn!(
                setting = UNRECORDED,
                configured = raw.as_str(),
                effective = config.unrecorded_authority.as_str(),
                "Invalid unrecorded subscription authority setting; expected keep or stop"
            ),
        }
    }
    config
}

#[cfg(feature = "subscriptions")]
fn subscription_u32_from_env(name: &str, default: u32) -> u32 {
    subscription_number_from_env(name, env_value::EXPECTED_U32).unwrap_or(default)
}

/// A numeric env var, or `None` when it is unset, blank or not a `T`;
/// [`env_value::subscription_env_value_errors`] reports the last case.
#[cfg(feature = "subscriptions")]
fn subscription_number_from_env<T: std::str::FromStr>(name: &str, expected: &str) -> Option<T> {
    env_value::parsed(name, std::env::var(name).ok().as_deref(), expected)
        .ok()
        .flatten()
}

#[cfg(feature = "subscriptions")]
fn subscription_duration_ms_from_env(
    name: &str,
    default: std::time::Duration,
) -> std::time::Duration {
    subscription_number_from_env(name, env_value::EXPECTED_U64)
        .map(std::time::Duration::from_millis)
        .unwrap_or(default)
}

/// Build SMTP settings for the email subscription channel from `HFS_SUBSCRIPTION_SMTP_*`
/// environment variables. Returns `None` when `HOST` or `FROM` is unset — in that
/// case the email channel is not advertised and any email Subscription is rejected.
#[cfg(feature = "subscriptions")]
fn build_smtp_settings_from_env() -> Option<helios_subscriptions::config::SmtpSettings> {
    use helios_subscriptions::config::{SmtpEncryption, SmtpSettings};

    let host = std::env::var("HFS_SUBSCRIPTION_SMTP_HOST").ok()?;
    let from_address = std::env::var("HFS_SUBSCRIPTION_SMTP_FROM").ok()?;
    if host.trim().is_empty() || from_address.trim().is_empty() {
        return None;
    }

    let port = subscription_number_from_env("HFS_SUBSCRIPTION_SMTP_PORT", env_value::EXPECTED_PORT)
        .unwrap_or(25);
    let encryption = std::env::var("HFS_SUBSCRIPTION_SMTP_ENCRYPTION")
        .ok()
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
        .and_then(|v| match v {
            "none" => Some(SmtpEncryption::None),
            "starttls" => Some(SmtpEncryption::StartTls),
            "tls" => Some(SmtpEncryption::Tls),
            _ => None,
        })
        .unwrap_or(SmtpEncryption::StartTls);
    let username = std::env::var("HFS_SUBSCRIPTION_SMTP_USERNAME")
        .ok()
        .filter(|s| !s.is_empty());
    let password = std::env::var("HFS_SUBSCRIPTION_SMTP_PASSWORD")
        .ok()
        .filter(|s| !s.is_empty());
    let allow_from_override =
        subscription_bool_from_env("HFS_SUBSCRIPTION_SMTP_ALLOW_FROM_OVERRIDE", false);
    let default_subject = std::env::var("HFS_SUBSCRIPTION_SMTP_DEFAULT_SUBJECT")
        .ok()
        .filter(|s| !s.is_empty());
    let timeout_secs = subscription_number_from_env(
        "HFS_SUBSCRIPTION_SMTP_TIMEOUT_SECS",
        env_value::EXPECTED_U64,
    )
    .unwrap_or(30);
    let allowed_recipient_domains =
        std::env::var("HFS_SUBSCRIPTION_SMTP_ALLOWED_RECIPIENT_DOMAINS")
            .map(|v| {
                v.split(',')
                    .map(|domain| domain.trim().to_ascii_lowercase())
                    .filter(|domain| !domain.is_empty())
                    .collect()
            })
            .unwrap_or_default();

    Some(SmtpSettings {
        host,
        port,
        username,
        password,
        encryption,
        from_address,
        allow_from_override,
        default_subject,
        timeout_secs,
        allowed_recipient_domains,
    })
}

/// `HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS`: whether rest-hook and messaging
/// deliveries may reach loopback and private addresses. Off unless switched on.
#[cfg(feature = "subscriptions")]
fn subscription_private_endpoints_allowed() -> bool {
    subscription_bool_from_env("HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS", false)
}

#[cfg(feature = "subscriptions")]
fn build_messaging_settings_from_env(
    base_url: &str,
) -> Option<(helios_subscriptions::config::MessagingSettings, bool)> {
    use helios_subscriptions::config::MessagingSettings;

    if !subscription_bool_from_env("HFS_SUBSCRIPTION_MESSAGING_ENABLED", false) {
        return None;
    }

    let configured_source_endpoint = std::env::var("HFS_SUBSCRIPTION_MESSAGE_SOURCE_ENDPOINT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let source_endpoint_is_explicit = configured_source_endpoint.is_some();
    let source_endpoint = configured_source_endpoint.unwrap_or_else(|| base_url.to_string());

    let allow_private_endpoints = subscription_private_endpoints_allowed();

    let credential_hosts = std::env::var("HFS_SUBSCRIPTION_MESSAGING_CREDENTIAL_HOSTS")
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    Some((
        MessagingSettings {
            source_endpoint,
            allow_private_endpoints,
            credential_hosts,
        },
        source_endpoint_is_explicit,
    ))
}

/// Builds the CORS layer based on configuration.
fn build_cors_layer(config: &ServerConfig) -> CorsLayer {
    let mut cors = CorsLayer::new();

    // Configure origins
    if config.cors_origins == "*" {
        cors = cors.allow_origin(Any);
    } else {
        let origins: Vec<_> = config
            .cors_origins
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        cors = cors.allow_origin(origins);
    }

    // Configure methods
    if config.cors_methods == "*" {
        cors = cors.allow_methods(Any);
    } else {
        let methods: Vec<_> = config
            .cors_methods
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        cors = cors.allow_methods(methods);
    }

    // Configure headers
    if config.cors_headers == "*" {
        cors = cors.allow_headers(Any);
    } else {
        let headers: Vec<_> = config
            .cors_headers
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        cors = cors.allow_headers(headers);
    }

    cors = cors.expose_headers([
        crate::handlers::sof::peek::PREFERENCE_APPLIED_HEADER,
        crate::handlers::sof::peek::X_HFS_PEEK_HEADER,
    ]);

    cors
}

/// Initializes the tracing subscriber for logging.
///
/// This should be called once at application startup.
///
/// # Arguments
///
/// * `level` - The log level (error, warn, info, debug, trace)
pub fn init_logging(level: &str) {
    use tracing_subscriber::{EnvFilter, fmt, prelude::*};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(format!(
            "helios_hfs={},helios_rest={},helios_persistence={},helios_subscriptions={},tower_http=debug",
            level, level, level, level
        ))
    });

    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(filter)
        .init();
}

#[cfg(all(test, feature = "sqlite"))]
mod builder_tests {
    use super::*;
    use helios_persistence::backends::sqlite::SqliteBackend;

    fn backend() -> Arc<SqliteBackend> {
        let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
        backend.init_schema().expect("init schema");
        Arc::new(backend)
    }

    /// SOF is disabled so `build_app` skips the in-DB runner / export-controller
    /// path and stays a pure, side-effect-free router build.
    fn config() -> ServerConfig {
        let mut config = ServerConfig::default();
        config.sof_enabled = false;
        config
    }

    #[tokio::test]
    #[should_panic(expected = "HFS_EXPORT_SINK must be 'fs' or 's3'")]
    async fn unrecognised_export_sink_panics() {
        let mut config = ServerConfig::default();
        config.sof_enabled = true;
        config.export_sink = "aws".to_string();
        let _app: Router = create_app_with_auth_and_bulk(
            backend(),
            config,
            helios_auth::AuthConfig::default(),
            None,
            None,
            None,
            None,
        );
    }

    #[cfg(not(feature = "s3"))]
    #[tokio::test]
    #[should_panic(expected = "requires the 's3' feature")]
    async fn export_sink_s3_without_feature_panics() {
        let mut config = ServerConfig::default();
        config.sof_enabled = true;
        config.export_sink = "s3".to_string();
        config.export_s3_bucket = Some("hfs-sql-export".to_string());
        let _app: Router = create_app_with_auth_and_bulk(
            backend(),
            config,
            helios_auth::AuthConfig::default(),
            None,
            None,
            None,
            None,
        );
    }

    /// The generic bulk builder wires a router with no bundles (bulk export and
    /// bulk submit both disabled).
    #[tokio::test]
    async fn builds_app_with_bulk_builder_and_no_bundles() {
        let _app: Router = create_app_with_auth_and_bulk(
            backend(),
            config(),
            helios_auth::AuthConfig::default(),
            None,
            None,
            None,
            None,
        );
    }

    /// The settings-capable builder wires the settings store into the router.
    #[tokio::test]
    async fn builds_app_with_settings_store() {
        let backend = backend();
        let settings: Arc<dyn helios_persistence::core::SettingsStore> = backend.clone();
        let _app: Router = create_app_with_auth_bulk_and_settings(
            backend,
            config(),
            helios_auth::AuthConfig::default(),
            None,
            None,
            None,
            None,
            Some(settings),
        );
    }
}

#[cfg(all(test, feature = "subscriptions"))]
mod subscription_dispatch_config_tests {
    use super::*;

    #[test]
    fn dispatch_env_missing_preserves_defaults() {
        let defaults = helios_subscriptions::SubscriptionConfig::default();
        let config = subscription_dispatch_config(defaults.clone(), |_| None);
        let engine = helios_subscriptions::SubscriptionEngine::new(
            config,
            "https://example.org/fhir".into(),
        );
        let actual = engine.dispatch_snapshot();
        assert_eq!(actual.event_queue_capacity, defaults.event_queue_capacity);
        assert_eq!(
            actual.event_queue_capacity_per_tenant,
            defaults.event_queue_capacity / 2
        );
        assert_eq!(
            actual.max_pending_notifications,
            defaults.max_pending_notifications
        );
        assert_eq!(
            actual.per_subscription_queue_capacity,
            defaults.per_subscription_queue_capacity
        );
        assert_eq!(actual.dispatch_concurrency, defaults.dispatch_concurrency);
        assert_eq!(
            actual.dispatch_concurrency_per_tenant,
            defaults.dispatch_concurrency / 2
        );
        assert_eq!(actual.handshake_concurrency, defaults.handshake_concurrency);
        assert_eq!(
            actual.handshake_concurrency_per_tenant,
            defaults.handshake_concurrency / 2
        );
    }

    #[test]
    fn tenant_activation_share_env_is_wired_and_kept_within_the_concurrency() {
        let share = |raw: &str| {
            let config = subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| match name {
                    "HFS_SUBSCRIPTION_HANDSHAKE_CONCURRENCY" => Some("6".to_string()),
                    "HFS_SUBSCRIPTION_HANDSHAKE_CONCURRENCY_PER_TENANT" => Some(raw.to_string()),
                    _ => None,
                },
            );
            helios_subscriptions::SubscriptionEngine::new(config, "https://example.org/fhir".into())
                .dispatch_snapshot()
                .handshake_concurrency_per_tenant
        };
        assert_eq!(share(" 2 "), 2);
        assert_eq!(share("6"), 6, "one tenant may be given every slot");
        assert_eq!(share("7"), 6);
        assert_eq!(share("0"), 3);
        assert_eq!(share("many"), 3);
    }

    #[test]
    fn tenant_attempt_share_env_is_wired_and_kept_within_the_concurrency() {
        let share = |raw: &str| {
            let config = subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| match name {
                    "HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY" => Some("8".to_string()),
                    "HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY_PER_TENANT" => Some(raw.to_string()),
                    _ => None,
                },
            );
            helios_subscriptions::SubscriptionEngine::new(config, "https://example.org/fhir".into())
                .dispatch_snapshot()
                .dispatch_concurrency_per_tenant
        };
        assert_eq!(share(" 3 "), 3);
        assert_eq!(share("8"), 8, "one tenant may be given every slot");
        assert_eq!(share("9"), 8);
        assert_eq!(share("0"), 4);
        assert_eq!(share("many"), 4);
    }

    #[test]
    fn websocket_byte_budget_env_is_read_and_garbage_keeps_the_default() {
        let budget = |raw: Option<&str>| {
            subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| {
                    (name == "HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES")
                        .then(|| raw.map(str::to_string))
                        .flatten()
                },
            )
            .ws_max_queued_bytes
        };
        let default = helios_subscriptions::SubscriptionConfig::default().ws_max_queued_bytes;
        assert_eq!(budget(None), default);
        assert_eq!(budget(Some(" 1048576 ")), 1_048_576);
        assert_eq!(budget(Some("0")), default);
        assert_eq!(budget(Some("lots")), default);
    }

    #[test]
    fn websocket_tenant_share_env_is_read_and_garbage_keeps_half_the_budget() {
        let share = |raw: Option<&str>| {
            subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| match name {
                    "HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES" => Some("8192".to_string()),
                    "HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES_PER_TENANT" => raw.map(str::to_string),
                    _ => None,
                },
            )
            .ws_max_queued_bytes_per_tenant
        };
        assert_eq!(share(None), None, "unset is left to the engine: half");
        assert_eq!(share(Some(" 2048 ")), Some(2048));
        assert_eq!(
            share(Some("8192")),
            Some(8192),
            "one tenant may be given it all"
        );
        assert_eq!(share(Some("0")), Some(4096));
        assert_eq!(share(Some("half")), Some(4096));
    }

    #[test]
    fn websocket_client_limit_envs_are_read_and_garbage_keeps_no_limit() {
        let limits = |raw: Option<&str>| {
            let config = subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| {
                    matches!(
                        name,
                        "HFS_SUBSCRIPTION_WS_MAX_CLIENTS"
                            | "HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT"
                    )
                    .then(|| raw.map(str::to_string))
                    .flatten()
                },
            );
            (config.ws_max_clients, config.ws_max_clients_per_tenant)
        };
        assert_eq!(limits(None), (None, None));
        assert_eq!(limits(Some(" 300 ")), (Some(300), Some(300)));
        assert_eq!(limits(Some("0")), (None, None));
        assert_eq!(limits(Some("-1")), (None, None));
        assert_eq!(limits(Some("many")), (None, None));
    }

    #[test]
    fn websocket_stream_lifetime_env_is_read_and_garbage_keeps_the_default() {
        let lifetime = |raw: Option<&str>| {
            subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| {
                    (name == "HFS_SUBSCRIPTION_WS_MAX_STREAM_LIFETIME_SECS")
                        .then(|| raw.map(str::to_string))
                        .flatten()
                },
            )
            .ws_max_stream_lifetime
        };
        let default = std::time::Duration::from_secs(86_400);
        assert_eq!(lifetime(None), default);
        assert_eq!(
            lifetime(Some(" 3600 ")),
            std::time::Duration::from_secs(3600)
        );
        assert_eq!(lifetime(Some("0")), default);
        assert_eq!(lifetime(Some("-1")), default);
        assert_eq!(lifetime(Some("1.5")), default);
        assert_eq!(lifetime(Some("a day")), default);
    }

    #[test]
    fn event_history_size_env_accepts_zero_and_ignores_garbage() {
        let size = |raw: Option<&str>| {
            subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| {
                    (name == "HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE")
                        .then(|| raw.map(str::to_string))
                        .flatten()
                },
            )
            .event_history_size
        };
        let default = helios_subscriptions::SubscriptionConfig::default().event_history_size;
        assert_eq!(size(None), default);
        assert_eq!(size(Some("0")), 0);
        assert_eq!(size(Some(" 25 ")), 25);
        assert_eq!(size(Some("many")), default);
        assert_eq!(size(Some("-1")), default);
    }

    #[test]
    fn authority_env_is_off_by_default_and_ignores_garbage() {
        use helios_subscriptions::UnrecordedAuthority;
        use std::time::Duration;

        let config = |max_age: Option<&str>, unrecorded: Option<&str>| {
            subscription_authority_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| match name {
                    "HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS" => max_age.map(str::to_string),
                    "HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY" => unrecorded.map(str::to_string),
                    _ => None,
                },
            )
        };
        let unset = config(None, None);
        assert_eq!(unset.max_authority_age, None);
        assert_eq!(unset.unrecorded_authority, UnrecordedAuthority::Keep);

        assert_eq!(
            config(Some(" 86400 "), None).max_authority_age,
            Some(Duration::from_secs(86_400))
        );
        for off in ["0", "", "a day", "-5"] {
            assert_eq!(config(Some(off), None).max_authority_age, None, "{off:?}");
        }
        assert_eq!(
            config(None, Some(" STOP ")).unrecorded_authority,
            UnrecordedAuthority::Stop
        );
        assert_eq!(
            config(None, Some("keep")).unrecorded_authority,
            UnrecordedAuthority::Keep
        );
        assert_eq!(
            config(None, Some("drop")).unrecorded_authority,
            UnrecordedAuthority::Keep
        );
    }

    #[test]
    fn max_subscriptions_per_tenant_env_rejects_zero_and_garbage() {
        let limit = |raw: Option<&str>| {
            subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| {
                    (name == "HFS_SUBSCRIPTION_MAX_SUBSCRIPTIONS_PER_TENANT")
                        .then(|| raw.map(str::to_string))
                        .flatten()
                },
            )
            .max_subscriptions_per_tenant
        };
        let default =
            helios_subscriptions::SubscriptionConfig::default().max_subscriptions_per_tenant;
        assert_eq!(limit(None), default);
        assert_eq!(limit(Some(" 25 ")), 25);
        assert_eq!(limit(Some("0")), default);
        assert_eq!(limit(Some("many")), default);
        assert_eq!(limit(Some("-1")), default);
    }

    #[test]
    fn dispatch_env_wires_all_five_limits_and_engine_normalization() {
        let config = subscription_dispatch_config(
            helios_subscriptions::SubscriptionConfig::default(),
            |name| {
                Some(
                    match name {
                        "HFS_SUBSCRIPTION_EVENT_QUEUE_CAPACITY" => " 7 ",
                        "HFS_SUBSCRIPTION_EVENT_QUEUE_CAPACITY_PER_TENANT" => "5",
                        "HFS_SUBSCRIPTION_MAX_PENDING_NOTIFICATIONS" => "3",
                        "HFS_SUBSCRIPTION_PER_SUBSCRIPTION_QUEUE_CAPACITY" => "9",
                        "HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY" => "2",
                        "HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY_PER_TENANT" => "2",
                        "HFS_SUBSCRIPTION_HANDSHAKE_CONCURRENCY" => "1",
                        "HFS_SUBSCRIPTION_HANDSHAKE_CONCURRENCY_PER_TENANT" => "1",
                        "HFS_SUBSCRIPTION_WS_MAX_UNBOUND_CONNECTIONS" => "4",
                        "HFS_SUBSCRIPTION_WS_CLIENT_QUEUE_CAPACITY" => "5",
                        "HFS_SUBSCRIPTION_MAX_PENDING_NOTIFICATIONS_PER_TENANT" => "2",
                        "HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE" => "0",
                        "HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES" => "4096",
                        "HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES_PER_TENANT" => "1024",
                        "HFS_SUBSCRIPTION_WS_MAX_CLIENTS" => "500",
                        "HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT" => "50",
                        "HFS_SUBSCRIPTION_WS_MAX_STREAM_LIFETIME_SECS" => "900",
                        "HFS_SUBSCRIPTION_MAX_SUBSCRIPTIONS_PER_TENANT" => "5",
                        _ => panic!("unknown dispatch setting: {name}"),
                    }
                    .to_string(),
                )
            },
        );
        assert_eq!(config.ws_max_queued_bytes, 4096);
        assert_eq!(config.ws_max_queued_bytes_per_tenant, Some(1024));
        assert_eq!(config.ws_max_clients, Some(500));
        assert_eq!(config.ws_max_clients_per_tenant, Some(50));
        assert_eq!(
            config.ws_max_stream_lifetime,
            std::time::Duration::from_secs(900)
        );
        assert_eq!(config.ws_max_unbound_connections, 4);
        assert_eq!(config.ws_client_queue_capacity, 5);
        let engine = helios_subscriptions::SubscriptionEngine::new(
            config,
            "https://example.org/fhir".into(),
        );
        let actual = engine.dispatch_snapshot();
        assert_eq!(actual.event_queue_capacity, 7);
        assert_eq!(actual.event_queue_capacity_per_tenant, 5);
        assert_eq!(actual.max_pending_notifications, 3);
        assert_eq!(actual.per_subscription_queue_capacity, 3);
        assert_eq!(
            actual.max_pending_notifications_per_tenant, 3,
            "the share is kept at least one subscription's queue"
        );
        assert_eq!(actual.dispatch_concurrency, 2);
        assert_eq!(actual.dispatch_concurrency_per_tenant, 2);
        assert_eq!(actual.handshake_concurrency, 1);
        assert_eq!(actual.handshake_concurrency_per_tenant, 1);
        assert_eq!(engine.manager().max_subscriptions_per_tenant(), 5);
    }

    #[test]
    fn dispatch_env_tenant_share_clamp_is_logged() {
        use std::io::Write;
        use std::sync::{Arc, Mutex, OnceLock};
        #[derive(Clone)]
        struct Writer(Arc<Mutex<Vec<u8>>>);
        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        static PINS: OnceLock<[tracing::Dispatch; 2]> = OnceLock::new();
        PINS.get_or_init(|| {
            [
                tracing::Dispatch::new(tracing_subscriber::registry()),
                tracing::Dispatch::new(tracing_subscriber::registry()),
            ]
        });
        let output = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&output);
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || Writer(Arc::clone(&captured)))
            .finish();
        let share = tracing::subscriber::with_default(subscriber, || {
            let config = subscription_dispatch_config(
                helios_subscriptions::SubscriptionConfig::default(),
                |name| {
                    let value = match name {
                        "HFS_SUBSCRIPTION_MAX_PENDING_NOTIFICATIONS" => "3",
                        "HFS_SUBSCRIPTION_PER_SUBSCRIPTION_QUEUE_CAPACITY" => "9",
                        "HFS_SUBSCRIPTION_MAX_PENDING_NOTIFICATIONS_PER_TENANT" => "2",
                        _ => return None,
                    };
                    Some(value.to_string())
                },
            );
            helios_subscriptions::SubscriptionEngine::new(config, "https://example.org/fhir".into())
                .dispatch_snapshot()
                .max_pending_notifications_per_tenant
        });
        assert_eq!(share, 3);
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let clamped = output
            .lines()
            .find(|line| line.contains("share is outside its range; clamping"))
            .unwrap_or_else(|| panic!("no clamp warning in: {output}"));
        assert!(clamped.contains("configured=2"), "{clamped}");
        assert!(clamped.contains("effective=3"), "{clamped}");
        assert!(
            output.contains("tenants are not isolated from each other"),
            "{output}"
        );
    }

    #[test]
    fn dispatch_env_invalid_values_warn_and_use_defaults() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Writer(Arc<Mutex<Vec<u8>>>);
        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let output = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&output);
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || Writer(Arc::clone(&captured)))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for input in [
                "",
                "   ",
                "nope",
                "0",
                "-1",
                "184467440737095516160",
                &(tokio::sync::Semaphore::MAX_PERMITS + 1).to_string(),
            ] {
                assert_eq!(
                    subscription_dispatch_limit("LIMIT", Some(input), 17),
                    17,
                    "{input:?}"
                );
            }
            assert_eq!(subscription_dispatch_limit("LIMIT", Some(" 23 "), 17), 23);
            assert_eq!(
                subscription_dispatch_limit(
                    "LIMIT",
                    Some(&tokio::sync::Semaphore::MAX_PERMITS.to_string()),
                    17
                ),
                tokio::sync::Semaphore::MAX_PERMITS
            );
        });
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert_eq!(
            output
                .matches("Invalid subscription dispatch limit; using default")
                .count(),
            7,
            "{output}"
        );
        assert!(output.contains("LIMIT"));
        assert!(output.contains("effective=17"));
    }
}
