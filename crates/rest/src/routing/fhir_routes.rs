//! FHIR route configuration.
//!
//! Defines all routes for the FHIR RESTful API, supporting multiple
//! tenant routing modes.

use axum::{
    Router,
    body::Body,
    extract::Request,
    handler::Handler,
    http::{HeaderValue, header},
    routing::{get, on},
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
use crate::routing::requirements::{self, RouteMethod};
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
        .layer(no_content_sniffing())
        .layer(inert_document_policy())
        .with_state(state)
}

/// `X-Content-Type-Options: nosniff` on every FHIR response.
///
/// A FHIR body holds strings its author chose. The browser has to treat the
/// response as the `Content-Type` the server sent and never guess HTML or a
/// script from what the body looks like.
fn no_content_sniffing() -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::if_not_present(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    )
}

/// The `Content-Security-Policy` of every FHIR response.
pub const FHIR_CONTENT_SECURITY_POLICY: &str =
    "default-src 'none'; frame-ancestors 'none'; sandbox";

/// A `Content-Security-Policy` that keeps a FHIR response inert when a
/// browser opens it as a document (GHSA-h2vw-29cv-v5v5).
///
/// A browser renders `application/fhir+xml` as an XML document, and XHTML
/// elements in it are live. The XML serializer writes the narrative from an
/// allowlist, so there should be no script to run; this policy is the second
/// barrier. `default-src 'none'` stops scripts and every fetch, and `sandbox`
/// gives the document an opaque origin, so it is not same-origin with the
/// server and its requests never carry the web UI's session. It has no effect
/// on an API client or on `fetch` from the web UI, which read the body and do
/// not render it.
fn inert_document_policy() -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::if_not_present(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(FHIR_CONTENT_SECURITY_POLICY),
    )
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
///
/// Every route here is declared in [`requirements`], with what it requires of
/// its caller: adding one means adding its declaration there too.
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
    let routes = DeclaredRoutes::<AppState<S>>::new()
        // System-level routes
        .get("/metadata", handlers::capabilities_handler::<S>)
        .get("/$versions", handlers::versions_handler::<S>)
        .get("/health", handlers::health_handler::<S>)
        .get("/_liveness", handlers::health::liveness_handler)
        .get("/_readiness", handlers::health::readiness_handler::<S>)
        .get(
            "/.well-known/smart-configuration",
            handlers::smart_discovery::smart_configuration_handler::<S>,
        )
        .get(
            "/.well-known/bulk-submit-jwks.json",
            handlers::bulk_submit_jwks_handler::<S>,
        )
        .get("/_history", handlers::history_system_handler::<S>)
        // Per-user UI settings. The leading `_` keeps them out of the FHIR
        // resource namespace; they are authenticated and run no FHIR scope
        // check.
        .get("/_user/settings", handlers::get_user_settings::<S>)
        .put("/_user/settings", handlers::put_user_settings::<S>)
        .patch("/_user/settings", handlers::patch_user_settings::<S>)
        // Natural-language search translation (#255): returns a generated
        // query for the client to review and run via the normal search path.
        .post("/$nl-search", handlers::nl_search_handler::<S>)
        // `GET [base]?params` and `[base]/_search` are system-level search,
        // which is not implemented. They are routed — rather than left to fall
        // through as a bare `405` and as "`_search` is not a resource type" —
        // so the client gets a `501` OperationOutcome saying so (#1338).
        // `POST /` stays the batch/transaction endpoint whatever its
        // Content-Type: the spec's POST form of this search is `/_search`.
        .post("/", handlers::batch_handler::<S>)
        .get("/", handlers::search_system_not_supported_handler)
        .get("/_search", handlers::search_system_not_supported_handler)
        .post("/_search", handlers::search_system_not_supported_handler)
        // Bulk Data Export ($export) — operation routes precede the catch-all.
        .get("/$export", handlers::system_export_kickoff_handler::<S>)
        .post("/$export", handlers::system_export_kickoff_handler::<S>)
        .get(
            "/Patient/$export",
            handlers::patient_export_kickoff_handler::<S>,
        )
        .post(
            "/Patient/$export",
            handlers::patient_export_kickoff_handler::<S>,
        )
        .get(
            "/Patient/$everything",
            handlers::patient_everything_type_handler::<S>,
        )
        .post(
            "/Patient/$everything",
            handlers::patient_everything_type_handler::<S>,
        )
        .get(
            "/Patient/{id}/$everything",
            handlers::patient_everything_instance_handler::<S>,
        )
        .post(
            "/Patient/{id}/$everything",
            handlers::patient_everything_instance_handler::<S>,
        )
        .get(
            "/Group/{id}/$export",
            handlers::group_export_kickoff_handler::<S>,
        )
        .post(
            "/Group/{id}/$export",
            handlers::group_export_kickoff_handler::<S>,
        )
        .get(
            "/export-status/{job_id}",
            handlers::export_status_handler::<S>,
        )
        .delete(
            "/export-status/{job_id}",
            handlers::export_cancel_handler::<S>,
        )
        .get(
            "/export-file/{job_id}/{part}",
            handlers::export_download_handler::<S>,
        )
        // Bulk Data Submit ($bulk-submit) — operation routes precede the catch-all.
        .post("/$bulk-submit", handlers::bulk_submit_kickoff_handler::<S>)
        .post(
            "/$bulk-submit-status",
            handlers::bulk_submit_status_kickoff_handler::<S>,
        )
        .get(
            "/bulk-submit-status/{poll_token}",
            handlers::bulk_submit_poll_handler::<S>,
        )
        .delete(
            "/bulk-submit-status/{poll_token}",
            handlers::bulk_submit_cancel_handler::<S>,
        )
        .get(
            "/bulk-submit-file/{poll_token}/{part}",
            handlers::bulk_submit_file_handler::<S>,
        )
        // $reindex — system level. Registered before the type-level routes so
        // `/$reindex` is not swallowed by `/{resource_type}`.
        .post("/$reindex", handlers::reindex_system_handler::<S>)
        .get(
            "/$reindex-status/{job_id}",
            handlers::reindex_status_handler::<S>,
        )
        .delete(
            "/$reindex-status/{job_id}",
            handlers::reindex_cancel_handler::<S>,
        )
        // Terminology operations, forwarded to `HFS_TERMINOLOGY_SERVER`
        // (#4230) — operation routes precede the parameterized ones.
        .get(
            "/CodeSystem/$lookup",
            handlers::terminology_type_handler::<S>,
        )
        .post(
            "/CodeSystem/$lookup",
            handlers::terminology_type_handler::<S>,
        )
        .get(
            "/CodeSystem/$validate-code",
            handlers::terminology_type_handler::<S>,
        )
        .post(
            "/CodeSystem/$validate-code",
            handlers::terminology_type_handler::<S>,
        )
        .get(
            "/CodeSystem/$subsumes",
            handlers::terminology_type_handler::<S>,
        )
        .post(
            "/CodeSystem/$subsumes",
            handlers::terminology_type_handler::<S>,
        )
        .get("/ValueSet/$expand", handlers::terminology_type_handler::<S>)
        .post("/ValueSet/$expand", handlers::terminology_type_handler::<S>)
        .get(
            "/ValueSet/$validate-code",
            handlers::terminology_type_handler::<S>,
        )
        .post(
            "/ValueSet/$validate-code",
            handlers::terminology_type_handler::<S>,
        )
        .get("/ValueSet/$lookup", handlers::terminology_type_handler::<S>)
        .post("/ValueSet/$lookup", handlers::terminology_type_handler::<S>)
        .get(
            "/ConceptMap/$translate",
            handlers::terminology_type_handler::<S>,
        )
        .post(
            "/ConceptMap/$translate",
            handlers::terminology_type_handler::<S>,
        )
        .get(
            "/ValueSet/{id}/$expand",
            handlers::terminology_instance_handler::<S>,
        )
        .post(
            "/ValueSet/{id}/$expand",
            handlers::terminology_instance_handler::<S>,
        )
        .get(
            "/ValueSet/{id}/$validate-code",
            handlers::terminology_instance_handler::<S>,
        )
        .post(
            "/ValueSet/{id}/$validate-code",
            handlers::terminology_instance_handler::<S>,
        )
        // Resource validation ($validate) — operation routes precede the
        // catch-all (matchit gives static segments priority over {id}).
        .post(
            "/{resource_type}/$validate",
            handlers::validate_type_handler::<S>,
        )
        .get(
            "/{resource_type}/{id}/$validate",
            handlers::validate_instance_get_handler::<S>,
        )
        .post(
            "/{resource_type}/{id}/$validate",
            handlers::validate_instance_post_handler::<S>,
        )
        // `$meta`, `$meta-add`, `$meta-delete` — before the catch-alls, like
        // `$validate`. The system/type-level `$meta` summary is refused (4xx),
        // as the operation definition allows.
        .get("/$meta", handlers::meta_summary_not_supported_handler)
        .post("/$meta", handlers::meta_summary_not_supported_handler)
        .get(
            "/{resource_type}/$meta",
            handlers::meta_summary_not_supported_handler,
        )
        .post(
            "/{resource_type}/$meta",
            handlers::meta_summary_not_supported_handler,
        )
        .get(
            "/{resource_type}/{id}/$meta",
            handlers::meta_instance_handler::<S>,
        )
        .post(
            "/{resource_type}/{id}/$meta",
            handlers::meta_instance_handler::<S>,
        )
        .get(
            "/{resource_type}/{id}/_history/{version_id}/$meta",
            handlers::meta_version_handler::<S>,
        )
        .post(
            "/{resource_type}/{id}/_history/{version_id}/$meta",
            handlers::meta_version_handler::<S>,
        )
        .post(
            "/{resource_type}/{id}/$meta-add",
            handlers::meta_add_handler::<S>,
        )
        .post(
            "/{resource_type}/{id}/$meta-delete",
            handlers::meta_delete_handler::<S>,
        )
        // Type-level routes
        .get("/{resource_type}", handlers::search_get_handler::<S>)
        .post("/{resource_type}", handlers::create_handler::<S>)
        // Conditional update: PUT [base]/[type]?[search-params]
        .put(
            "/{resource_type}",
            handlers::conditional_update_handler::<S>,
        )
        // Conditional delete: DELETE [base]/[type]?[search-params]
        .delete(
            "/{resource_type}",
            handlers::conditional_delete_handler::<S>,
        )
        // Conditional patch: PATCH [base]/[type]?[search-params]
        .patch("/{resource_type}", handlers::conditional_patch_handler::<S>)
        .post(
            "/{resource_type}/_search",
            handlers::search_post_handler::<S>,
        )
        .get(
            "/{resource_type}/_history",
            handlers::history_type_handler::<S>,
        )
        // $purge / $reindex — type- and instance-scoped. Both must be registered
        // before the `/{resource_type}/{id}` catch-all below, or `$purge` would
        // be routed as a read of a resource whose id is literally "$purge".
        .post(
            "/{resource_type}/$reindex",
            handlers::reindex_type_handler::<S>,
        )
        .post("/{resource_type}/$purge", handlers::purge_type_handler::<S>)
        .delete(
            "/{resource_type}/{id}/$purge",
            handlers::purge_instance_handler::<S>,
        )
        // Instance-level routes
        .get("/{resource_type}/{id}", handlers::read_handler::<S>)
        // HEAD for read - returns headers without body
        .head("/{resource_type}/{id}", handlers::head_read_handler::<S>)
        .put("/{resource_type}/{id}", handlers::update_handler::<S>)
        .patch("/{resource_type}/{id}", handlers::patch_handler::<S>)
        .delete("/{resource_type}/{id}", handlers::delete_handler::<S>)
        .get(
            "/{resource_type}/{id}/_history",
            handlers::history_instance_handler::<S>,
        )
        // Delete instance history (FHIR v6.0.0 Trial Use)
        .delete(
            "/{resource_type}/{id}/_history",
            handlers::delete_instance_history_handler::<S>,
        )
        .get(
            "/{resource_type}/{id}/_history/{version_id}",
            handlers::vread_handler::<S>,
        )
        // Delete specific version (FHIR v6.0.0 Trial Use)
        .delete(
            "/{resource_type}/{id}/_history/{version_id}",
            handlers::delete_version_handler::<S>,
        );

    // Subscription operations (feature-gated, before compartment search).
    // They exist on `Subscription` only, so the type segment is static: the
    // same operation name under another type is not routed to these handlers.
    #[cfg(feature = "subscriptions")]
    let routes = routes
        .get(
            "/Subscription/{id}/$status",
            handlers::subscriptions::subscription_status_handler::<S>,
        )
        .get(
            "/Subscription/{id}/$events",
            handlers::subscriptions::subscription_events_handler::<S>,
        )
        .get(
            "/Subscription/{id}/$get-ws-binding-token",
            handlers::subscriptions::get_ws_binding_token_handler::<S>,
        )
        .get("/ws/subscriptions/bind", handlers::ws::ws_bind_handler::<S>);

    // Compartment search: GET [base]/[compartment-type]/[id]/[target-type]?params
    routes
        .get(
            "/{compartment_type}/{compartment_id}/{target_type}",
            handlers::compartment_search_handler::<S>,
        )
        // SQL-on-FHIR operations
        .merge(create_sof_routes::<S>())
        .into_router()
}

/// Creates SQL-on-FHIR operation routes.
fn create_sof_routes<S>() -> DeclaredRoutes<AppState<S>>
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
    DeclaredRoutes::<AppState<S>>::new()
        // This server's own OperationDefinitions for `$sql-run` and
        // `$sql-export`. HFS supports a subset of the guide's parameters
        // (no `context`, no `source`), and
        // operations-capability.html#partial-operation-support requires such a
        // server to publish its own definition — with `base` naming the
        // guide's — and to cite that from its CapabilityStatement.
        .get(
            "/OperationDefinition/{id}",
            handlers::sof::sof_operation_definition_handler::<S>,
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
        .post("/$sql-run", handlers::sof::sql_run_handler::<S>)
        .get("/$sql-run", handlers::sof::sql_run_handler::<S>)
        // `$sql-export` — system level only, POST only, since it creates a job.
        // Each repetition of `subject` names one artifact and produces one
        // output entry in one manifest; any mixture of the three kinds may be
        // named in a single request.
        .post("/$sql-export", handlers::sof::sql_export_handler::<S>)
        // Export status: GET /export/{job-id}/status
        // (DELETE on the same URL cancels the job, per spec)
        .get(
            "/export/{job_id}/status",
            handlers::sof::get_export_status_handler::<S>,
        )
        .delete(
            "/export/{job_id}/status",
            handlers::sof::cancel_export_handler::<S>,
        )
        // Export result: GET /export/{job-id}/result
        // Per the FHIR Asynchronous Interaction Request Pattern, the completing
        // status poll returns `303 See Other` pointing here. This endpoint
        // serves the manifest `Parameters` (200 OK) on success, or the relevant
        // error status code with an `OperationOutcome` on failure. The static
        // `result` segment takes priority over the `{filename}` download route
        // below (matchit 0.8).
        .get(
            "/export/{job_id}/result",
            handlers::sof::get_export_result_handler::<S>,
        )
        // Export download: GET /export/{job-id}/{filename}
        .get(
            "/export/{job_id}/{filename}",
            handlers::sof::download_export_file_handler::<S>,
        )
}

/// The FHIR router under construction, with the authorization requirement of
/// every route it registers taken from [`requirements`] (#3464).
///
/// A route is registered one method at a time, and only if the table declares
/// that method for that template; [`into_router`](Self::into_router) then
/// refuses to finish while a declared route is unregistered. Both failures
/// panic while the router is built, so a route added without a requirement, or
/// a requirement left behind by a removed route, stops the server — and every
/// test that builds it — before a request is served.
struct DeclaredRoutes<St> {
    router: Router<St>,
    registered: Vec<(&'static str, RouteMethod)>,
}

impl<St> DeclaredRoutes<St>
where
    St: Clone + Send + Sync + 'static,
{
    fn new() -> Self {
        Self {
            router: Router::new(),
            registered: Vec::new(),
        }
    }

    #[track_caller]
    fn on<H, T>(mut self, method: RouteMethod, pattern: &'static str, handler: H) -> Self
    where
        H: Handler<T, St>,
        T: 'static,
    {
        assert!(
            requirements::declared_requirement(pattern, method).is_some(),
            "route {} {pattern} declares no authorization requirement in routing::requirements",
            method.as_str()
        );
        self.registered.push((pattern, method));
        self.router = self.router.route(pattern, on(method.filter(), handler));
        self
    }

    #[track_caller]
    fn get<H, T>(self, pattern: &'static str, handler: H) -> Self
    where
        H: Handler<T, St>,
        T: 'static,
    {
        self.on(RouteMethod::Get, pattern, handler)
    }

    #[track_caller]
    fn head<H, T>(self, pattern: &'static str, handler: H) -> Self
    where
        H: Handler<T, St>,
        T: 'static,
    {
        self.on(RouteMethod::Head, pattern, handler)
    }

    #[track_caller]
    fn post<H, T>(self, pattern: &'static str, handler: H) -> Self
    where
        H: Handler<T, St>,
        T: 'static,
    {
        self.on(RouteMethod::Post, pattern, handler)
    }

    #[track_caller]
    fn put<H, T>(self, pattern: &'static str, handler: H) -> Self
    where
        H: Handler<T, St>,
        T: 'static,
    {
        self.on(RouteMethod::Put, pattern, handler)
    }

    #[track_caller]
    fn patch<H, T>(self, pattern: &'static str, handler: H) -> Self
    where
        H: Handler<T, St>,
        T: 'static,
    {
        self.on(RouteMethod::Patch, pattern, handler)
    }

    #[track_caller]
    fn delete<H, T>(self, pattern: &'static str, handler: H) -> Self
    where
        H: Handler<T, St>,
        T: 'static,
    {
        self.on(RouteMethod::Delete, pattern, handler)
    }

    fn merge(mut self, other: Self) -> Self {
        self.router = self.router.merge(other.router);
        self.registered.extend(other.registered);
        self
    }

    /// The finished router, once every declared route is registered.
    fn into_router(self) -> Router<St> {
        for declaration in requirements::declarations() {
            assert!(
                self.registered
                    .contains(&(declaration.pattern, declaration.method)),
                "routing::requirements declares {} {}, which the FHIR router does not register",
                declaration.method.as_str(),
                declaration.pattern
            );
        }
        self.router
    }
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
        .layer(no_content_sniffing())
        .layer(inert_document_policy())
        .with_state(state)
}

#[cfg(test)]
mod tests {
    // Route tests will be in integration tests
}
