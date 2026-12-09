//! FHIR route configuration.
//!
//! Defines all routes for the FHIR RESTful API, supporting multiple
//! tenant routing modes.

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderValue, header},
    routing::{delete, get, head, patch, post, put},
};
use helios_fhir::FhirVersion;
use helios_persistence::core::{
    BundleProvider, ConditionalStorage, IncludeProvider, InstanceHistoryProvider, ResourceStorage,
    RevincludeProvider, SearchProvider, SystemHistoryProvider, TypeHistoryProvider,
};
use tower::ServiceExt;
use tower_http::set_header::SetResponseHeaderLayer;

use crate::config::TenantRoutingMode;
use crate::handlers;
use crate::middleware::resource_type::reject_unknown_resource_type;
use crate::middleware::tenant_prefix::{
    ExtractedTenantFromUrl, OriginalPath, extract_tenant_from_path,
};
use crate::state::AppState;

/// Creates all FHIR REST API routes based on tenant routing configuration.
///
/// # Routing Modes
///
/// - `HeaderOnly` (default): Standard routes, tenant from X-Tenant-ID header
/// - `UrlPath`: Routes accept `/{tenant}/...` prefix, tenant extracted from URL
/// - `Both`: Both URL prefix and header supported; URL takes precedence
///
/// # Routes
///
/// ## System-level
/// - `GET /metadata` - CapabilityStatement
/// - `GET /$versions` - Supported FHIR versions
/// - `GET /health` - Health check
/// - `GET /_history` - System history
/// - `POST /` - Batch/Transaction
/// - `GET /?params`, `GET|POST /_search` - System-level search: refused with
///   `501` + OperationOutcome; not implemented (#1338)
///
/// ## Type-level
/// - `GET /{type}` - Search
/// - `POST /{type}` - Create
/// - `PUT /{type}?criteria` - Conditional update
/// - `PATCH /{type}?criteria` - Conditional patch
/// - `DELETE /{type}?criteria` - Conditional delete
/// - `POST /{type}/_search` - Search (POST)
/// - `GET /{type}/_history` - Type history
///
/// ## Instance-level
/// - `GET /{type}/{id}` - Read
/// - `PUT /{type}/{id}` - Update
/// - `PATCH /{type}/{id}` - Patch
/// - `DELETE /{type}/{id}` - Delete
/// - `GET /{type}/{id}/_history` - Instance history
/// - `GET /{type}/{id}/_history/{vid}` - Version read
///
/// Every `{type}` route is gated by
/// [`reject_unknown_resource_type`](crate::middleware::resource_type::reject_unknown_resource_type):
/// a type segment that is not a resource type for the request's effective FHIR
/// version answers `404` + OperationOutcome before any handler runs (#989).
pub fn create_routes<S>(state: AppState<S>) -> Router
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
    state
        .validation()
        .attach_profile_source(std::sync::Arc::new(
            crate::validation::StorageProfileSource::new(state.storage_arc()),
        ));
    match state.config().multitenancy.routing_mode {
        TenantRoutingMode::HeaderOnly => create_standard_routes(state),
        TenantRoutingMode::UrlPath => create_url_tenant_routes(state),
        TenantRoutingMode::Both => create_combined_routes(state),
    }
}

/// Creates standard routes (header-only tenant identification).
fn create_standard_routes<S>(state: AppState<S>) -> Router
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
    build_fhir_router(state)
}

/// Creates routes with URL-based tenant identification.
///
/// Uses a request mapping layer to strip tenant prefix from URL paths BEFORE
/// route matching. The tenant is stored in request extensions.
fn create_url_tenant_routes<S>(state: AppState<S>) -> Router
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
    let router = build_fhir_router(state);

    // Use tower's map_request to modify the request BEFORE routing
    let service = router.map_request(strip_tenant_prefix);

    Router::new().fallback_service(service)
}

/// Creates combined routes supporting both header and URL-based tenants.
///
/// URL-based routes take precedence. Uses request mapping to optionally strip
/// tenant prefix from URL paths.
fn create_combined_routes<S>(state: AppState<S>) -> Router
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
    let router = build_fhir_router(state);

    // Use tower's map_request to modify the request BEFORE routing
    let service = router.map_request(strip_tenant_prefix);

    Router::new().fallback_service(service)
}

/// Strips tenant prefix from request URL and stores it in extensions.
fn strip_tenant_prefix(mut request: Request<Body>) -> Request<Body> {
    let path = request.uri().path().to_string();

    // Use the default FHIR version for resource type checking
    let fhir_version = FhirVersion::default_enabled();

    if let Some((tenant, remaining_path)) = extract_tenant_from_path(&path, &fhir_version) {
        // Store original path and extracted tenant in extensions
        request.extensions_mut().insert(OriginalPath(path));
        request
            .extensions_mut()
            .insert(ExtractedTenantFromUrl(tenant));

        // Build new URI with remaining path
        let new_uri = build_uri_with_new_path(request.uri(), &remaining_path);
        *request.uri_mut() = new_uri;
    }

    request
}

/// Builds a new URI with a different path but same query/fragment.
fn build_uri_with_new_path(original: &axum::http::Uri, new_path: &str) -> axum::http::Uri {
    let mut parts = original.clone().into_parts();

    // Build path-and-query
    let path_and_query = if let Some(query) = original.query() {
        format!("{}?{}", new_path, query)
    } else {
        new_path.to_string()
    };

    parts.path_and_query = Some(
        path_and_query
            .parse()
            .unwrap_or_else(|_| new_path.parse().unwrap()),
    );

    axum::http::Uri::from_parts(parts).unwrap_or_else(|_| original.clone())
}

/// Builds the core FHIR router, installs the resource-type gate, and binds
/// the state.
///
/// The gate is a router layer rather than a check in each handler so that
/// every current and future `{resource_type}` route — read, search, history,
/// write, `$operation`, compartment — refuses an unknown type identically. It
/// is installed here, on the FHIR router alone, so routes merged later (the
/// web UI, console, admin API) are never judged as resource types.
fn build_fhir_router<S>(state: AppState<S>) -> Router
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
    create_fhir_router()
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            reject_unknown_resource_type::<S>,
        ))
        .layer(no_heuristic_caching())
        .with_state(state)
}

/// `Cache-Control: no-cache` on every FHIR response that does not set its own.
///
/// Without it a response carrying `Last-Modified` and no `Cache-Control` is
/// subject to heuristic freshness (RFC 9111 §4.2.2): a browser may answer a
/// later read from its cache for a share of the time since the resource last
/// changed, so a client reads an old version back after its own update and
/// its next `If-Match` fails with 412 (#2598). `no-cache` keeps the stored
/// copy usable only after revalidation, which `If-None-Match` / `If-Modified-
/// Since` answer with 304. Handlers that already choose a stricter policy
/// (`no-store` on `/_readiness`, `private, no-store` on export downloads) keep it.
fn no_heuristic_caching() -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::if_not_present(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    )
}

/// Creates the core FHIR router with all endpoints.
fn create_fhir_router<S>() -> Router<AppState<S>>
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
    let router = Router::new()
        // System-level routes
        .route("/metadata", get(handlers::capabilities_handler::<S>))
        .route("/$versions", get(handlers::versions_handler::<S>))
        .route("/health", get(handlers::health_handler::<S>))
        .route("/_liveness", get(handlers::health::liveness_handler))
        .route("/_readiness", get(handlers::health::readiness_handler::<S>))
        .route(
            "/.well-known/smart-configuration",
            get(handlers::smart_discovery::smart_configuration_handler::<S>),
        )
        .route(
            "/.well-known/bulk-submit-jwks.json",
            get(handlers::bulk_submit_jwks_handler::<S>),
        )
        .route("/_history", get(handlers::history_system_handler::<S>))
        // Per-user UI settings. The leading `_` keeps these authenticated yet
        // exempt from FHIR scope checks, and out of the FHIR resource namespace.
        .route(
            "/_user/settings",
            get(handlers::get_user_settings::<S>)
                .put(handlers::put_user_settings::<S>)
                .patch(handlers::patch_user_settings::<S>),
        )
        // Natural-language search translation (#255): returns a generated
        // query for the client to review and run via the normal search path.
        .route("/$nl-search", post(handlers::nl_search_handler::<S>))
        // `GET [base]?params` and `[base]/_search` are system-level search,
        // which is not implemented. They are routed — rather than left to fall
        // through as a bare `405` and as "`_search` is not a resource type" —
        // so the client gets a `501` OperationOutcome saying so (#1338).
        // `POST /` stays the batch/transaction endpoint whatever its
        // Content-Type: the spec's POST form of this search is `/_search`.
        .route(
            "/",
            post(handlers::batch_handler::<S>).get(handlers::search_system_not_supported_handler),
        )
        .route(
            "/_search",
            get(handlers::search_system_not_supported_handler)
                .post(handlers::search_system_not_supported_handler),
        )
        // Bulk Data Export ($export) — operation routes precede the catch-all.
        .route(
            "/$export",
            get(handlers::system_export_kickoff_handler::<S>)
                .post(handlers::system_export_kickoff_handler::<S>),
        )
        .route(
            "/Patient/$export",
            get(handlers::patient_export_kickoff_handler::<S>)
                .post(handlers::patient_export_kickoff_handler::<S>),
        )
        .route(
            "/Patient/$everything",
            get(handlers::patient_everything_type_handler::<S>)
                .post(handlers::patient_everything_type_handler::<S>),
        )
        .route(
            "/Patient/{id}/$everything",
            get(handlers::patient_everything_instance_handler::<S>)
                .post(handlers::patient_everything_instance_handler::<S>),
        )
        .route(
            "/Group/{id}/$export",
            get(handlers::group_export_kickoff_handler::<S>)
                .post(handlers::group_export_kickoff_handler::<S>),
        )
        .route(
            "/export-status/{job_id}",
            get(handlers::export_status_handler::<S>).delete(handlers::export_cancel_handler::<S>),
        )
        .route(
            "/export-file/{job_id}/{part}",
            get(handlers::export_download_handler::<S>),
        )
        // Bulk Data Submit ($bulk-submit) — operation routes precede the catch-all.
        .route(
            "/$bulk-submit",
            post(handlers::bulk_submit_kickoff_handler::<S>),
        )
        .route(
            "/$bulk-submit-status",
            post(handlers::bulk_submit_status_kickoff_handler::<S>),
        )
        .route(
            "/bulk-submit-status/{poll_token}",
            get(handlers::bulk_submit_poll_handler::<S>)
                .delete(handlers::bulk_submit_cancel_handler::<S>),
        )
        .route(
            "/bulk-submit-file/{poll_token}/{part}",
            get(handlers::bulk_submit_file_handler::<S>),
        )
        // $reindex — system level. Registered before the type-level routes so
        // `/$reindex` is not swallowed by `/{resource_type}`.
        .route("/$reindex", post(handlers::reindex_system_handler::<S>))
        .route(
            "/$reindex-status/{job_id}",
            get(handlers::reindex_status_handler::<S>)
                .delete(handlers::reindex_cancel_handler::<S>),
        )
        // Resource validation ($validate) — operation routes precede the
        // catch-all (matchit gives static segments priority over {id}).
        .route(
            "/{resource_type}/$validate",
            post(handlers::validate_type_handler::<S>),
        )
        .route(
            "/{resource_type}/{id}/$validate",
            get(handlers::validate_instance_get_handler::<S>)
                .post(handlers::validate_instance_post_handler::<S>),
        )
        // `$meta`, `$meta-add`, `$meta-delete` — before the catch-alls, like
        // `$validate`. The system/type-level `$meta` summary is refused (4xx),
        // as the operation definition allows.
        .route(
            "/$meta",
            get(handlers::meta_summary_not_supported_handler)
                .post(handlers::meta_summary_not_supported_handler),
        )
        .route(
            "/{resource_type}/$meta",
            get(handlers::meta_summary_not_supported_handler)
                .post(handlers::meta_summary_not_supported_handler),
        )
        .route(
            "/{resource_type}/{id}/$meta",
            get(handlers::meta_instance_handler::<S>).post(handlers::meta_instance_handler::<S>),
        )
        .route(
            "/{resource_type}/{id}/_history/{version_id}/$meta",
            get(handlers::meta_version_handler::<S>).post(handlers::meta_version_handler::<S>),
        )
        .route(
            "/{resource_type}/{id}/$meta-add",
            post(handlers::meta_add_handler::<S>),
        )
        .route(
            "/{resource_type}/{id}/$meta-delete",
            post(handlers::meta_delete_handler::<S>),
        )
        // Type-level routes
        .route("/{resource_type}", get(handlers::search_get_handler::<S>))
        .route("/{resource_type}", post(handlers::create_handler::<S>))
        // Conditional update: PUT [base]/[type]?[search-params]
        .route(
            "/{resource_type}",
            put(handlers::conditional_update_handler::<S>),
        )
        // Conditional delete: DELETE [base]/[type]?[search-params]
        .route(
            "/{resource_type}",
            delete(handlers::conditional_delete_handler::<S>),
        )
        // Conditional patch: PATCH [base]/[type]?[search-params]
        .route(
            "/{resource_type}",
            patch(handlers::conditional_patch_handler::<S>),
        )
        .route(
            "/{resource_type}/_search",
            post(handlers::search_post_handler::<S>),
        )
        .route(
            "/{resource_type}/_history",
            get(handlers::history_type_handler::<S>),
        )
        // $purge / $reindex — type- and instance-scoped. Both must be registered
        // before the `/{resource_type}/{id}` catch-all below, or `$purge` would
        // be routed as a read of a resource whose id is literally "$purge".
        .route(
            "/{resource_type}/$reindex",
            post(handlers::reindex_type_handler::<S>),
        )
        .route(
            "/{resource_type}/$purge",
            post(handlers::purge_type_handler::<S>),
        )
        .route(
            "/{resource_type}/{id}/$purge",
            delete(handlers::purge_instance_handler::<S>),
        )
        // Instance-level routes
        .route("/{resource_type}/{id}", get(handlers::read_handler::<S>))
        // HEAD for read - returns headers without body
        .route(
            "/{resource_type}/{id}",
            head(handlers::head_read_handler::<S>),
        )
        .route("/{resource_type}/{id}", put(handlers::update_handler::<S>))
        .route("/{resource_type}/{id}", patch(handlers::patch_handler::<S>))
        .route(
            "/{resource_type}/{id}",
            delete(handlers::delete_handler::<S>),
        )
        .route(
            "/{resource_type}/{id}/_history",
            get(handlers::history_instance_handler::<S>),
        )
        // Delete instance history (FHIR v6.0.0 Trial Use)
        .route(
            "/{resource_type}/{id}/_history",
            delete(handlers::delete_instance_history_handler::<S>),
        )
        .route(
            "/{resource_type}/{id}/_history/{version_id}",
            get(handlers::vread_handler::<S>),
        )
        // Delete specific version (FHIR v6.0.0 Trial Use)
        .route(
            "/{resource_type}/{id}/_history/{version_id}",
            delete(handlers::delete_version_handler::<S>),
        );

    // Subscription operations (feature-gated, before compartment search).
    // They exist on `Subscription` only, so the type segment is static: the
    // same operation name under another type is not routed to these handlers.
    #[cfg(feature = "subscriptions")]
    let router = router
        .route(
            "/Subscription/{id}/$status",
            get(handlers::subscriptions::subscription_status_handler::<S>),
        )
        .route(
            "/Subscription/{id}/$events",
            get(handlers::subscriptions::subscription_events_handler::<S>),
        )
        .route(
            "/Subscription/{id}/$get-ws-binding-token",
            get(handlers::subscriptions::get_ws_binding_token_handler::<S>),
        )
        .route(
            "/ws/subscriptions/bind",
            get(handlers::ws::ws_bind_handler::<S>),
        );

    // Compartment search: GET [base]/[compartment-type]/[id]/[target-type]?params
    router
        .route(
            "/{compartment_type}/{compartment_id}/{target_type}",
            get(handlers::compartment_search_handler::<S>),
        )
        // SQL-on-FHIR operations
        .merge(create_sof_routes::<S>())
}

/// Creates SQL-on-FHIR operation routes.
fn create_sof_routes<S>() -> Router<AppState<S>>
where
    S: SearchProvider
        + ConditionalStorage
        + InstanceHistoryProvider
        + BundleProvider
        + ResourceStorage
        + Send
        + Sync
        + 'static,
{
    Router::new()
        // This server's own OperationDefinitions for `$sql-run` and
        // `$sql-export`. HFS supports a subset of the guide's parameters
        // (no `context`, no `source`), and
        // operations-capability.html#partial-operation-support requires such a
        // server to publish its own definition — with `base` naming the
        // guide's — and to cite that from its CapabilityStatement.
        .route(
            "/OperationDefinition/{id}",
            get(handlers::sof::sof_operation_definition_handler::<S>),
        )
        // `$sql-run` — system level only (`system=true, type=false,
        // instance=false`). The subject is named by `subjectCanonical`,
        // `subjectReference` or `subjectResource` rather than by the path,
        // which is why one endpoint serves ViewDefinitions, SQLQuery Libraries
        // and SQLView Libraries alike.
        //
        // GET is available whenever every supplied parameter is primitive —
        // that is, when the subject arrives as `subjectCanonical` or
        // `subjectReference` and no `resource` is supplied. That is what keeps
        // the operation usable from a browser or a command line.
        .route(
            "/$sql-run",
            post(handlers::sof::sql_run_handler::<S>).get(handlers::sof::sql_run_handler::<S>),
        )
        // `$sql-export` — system level only, POST only, since it creates a job.
        // Each repetition of `subject` names one artifact and produces one
        // output entry in one manifest; any mixture of the three kinds may be
        // named in a single request.
        .route("/$sql-export", post(handlers::sof::sql_export_handler::<S>))
        // Export status: GET /export/{job-id}/status
        // (DELETE on the same URL cancels the job, per spec)
        .route(
            "/export/{job_id}/status",
            get(handlers::sof::get_export_status_handler::<S>)
                .delete(handlers::sof::cancel_export_handler::<S>),
        )
        // Export result: GET /export/{job-id}/result
        // Per the FHIR Asynchronous Interaction Request Pattern, the completing
        // status poll returns `303 See Other` pointing here. This endpoint
        // serves the manifest `Parameters` (200 OK) on success, or the relevant
        // error status code with an `OperationOutcome` on failure. The static
        // `result` segment takes priority over the `{filename}` download route
        // below (matchit 0.8).
        .route(
            "/export/{job_id}/result",
            get(handlers::sof::get_export_result_handler::<S>),
        )
        // Export download: GET /export/{job-id}/{filename}
        .route(
            "/export/{job_id}/{filename}",
            get(handlers::sof::download_export_file_handler::<S>),
        )
}

/// Creates a minimal set of routes for testing.
///
/// This is useful for integration tests that only need a subset
/// of functionality.
pub fn create_minimal_routes<S>(state: AppState<S>) -> Router
where
    // `ConditionalStorage`: `/metadata` reads which conditional interactions
    // the storage serves (#1384).
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + BundleProvider
        + Send
        + Sync
        + 'static,
{
    Router::new()
        .route("/health", get(handlers::health_handler::<S>))
        .route("/metadata", get(handlers::capabilities_handler::<S>))
        .route("/{resource_type}/{id}", get(handlers::read_handler::<S>))
        .layer(no_heuristic_caching())
        .with_state(state)
}

#[cfg(test)]
mod tests {
    // Route tests will be in integration tests
}
