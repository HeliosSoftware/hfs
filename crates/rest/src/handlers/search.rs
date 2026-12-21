//! Search interaction handler.
//!
//! Implements the FHIR [search interaction](https://hl7.org/fhir/http.html#search):
//! - `GET [base]/[type]?params` - Type-level search
//! - `POST [base]/[type]/_search` - Type-level search (POST)
//!
//! System-level search (`GET [base]?params`, `POST [base]/_search`) is not
//! served: both forms are routed to [`search_system_not_supported_handler`],
//! which answers `501` + OperationOutcome (#1338).
//!
//! The search handler connects to the persistence layer's SearchProvider trait
//! to execute searches against the storage backend.

use axum::{
    extract::{Path, RawForm, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use helios_persistence::core::{
    IncludeProvider, MultiTypeSearchProvider, ResourceStorage, RevincludeProvider, SearchProvider,
    SearchResult, is_include_truncation_marker, resolve_includes_iterate_continuation,
    resolve_includes_iterative,
};
use helios_persistence::error::{SearchError, StorageError};
use helios_persistence::search::{
    TerminologyExpander, TerminologyExpansion, param_requires_terminology, validate_modifier,
};
use helios_persistence::types::{
    IncludeDirective, IncludeType, SearchBundle, SearchModifier, SearchParamType, StoredResource,
    TotalMode,
};
use tracing::{debug, warn};

use helios_fhir::FhirVersion;

use crate::chain_access::ChainAccess;
use crate::error::{RestError, RestResult};
use crate::extractors::query_pairs::{last_value, parse_query_pairs};
use crate::extractors::{
    SearchParams, TenantExtractor, build_search_query_for_version, unknown_search_params,
};
use crate::middleware::content_type::{FhirFormat, get_accept_fhir_version, negotiate_format};
use crate::middleware::prefer::PreferHeader;
use crate::patient_compartment::PatientCompartment;
use crate::responses::format_resource_response;
use crate::responses::subsetting::{SummaryMode, apply_elements, apply_summary};
use crate::state::AppState;
use crate::terminology::{TerminologyError, TerminologyServiceClient};

/// Handler for GET search.
///
/// Searches for resources of a specific type.
///
/// # HTTP Request
///
/// `GET [base]/[type]?params`
///
/// # Response
///
/// Returns a Bundle of type "searchset".
pub async fn search_get_handler<S>(
    State(state): State<AppState<S>>,
    Path(resource_type): Path<String>,
    tenant: TenantExtractor,
    compartment: PatientCompartment,
    chains: ChainAccess,
    req_headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + IncludeProvider + RevincludeProvider + Send + Sync,
{
    let pairs = parse_query_pairs(raw_query.as_deref());
    debug!(
        resource_type = %resource_type,
        tenant = %tenant.tenant_id(),
        params = ?pairs,
        "Processing search GET request"
    );

    let format_param = last_value(&pairs, "_format");
    let negotiated = negotiate_format(&req_headers, format_param.as_deref());
    let strict = PreferHeader::from_headers(&req_headers).is_strict();

    execute_search(
        &state,
        tenant,
        &compartment,
        &chains,
        &resource_type,
        pairs,
        negotiated.format,
        strict,
        get_accept_fhir_version(&req_headers),
    )
    .await
}

/// Handler for POST search.
///
/// Searches for resources using form-encoded parameters.
///
/// # HTTP Request
///
/// `POST [base]/[type]/_search`
///
/// This is useful when search parameters are too long for a GET URL.
pub async fn search_post_handler<S>(
    State(state): State<AppState<S>>,
    Path(resource_type): Path<String>,
    tenant: TenantExtractor,
    compartment: PatientCompartment,
    chains: ChainAccess,
    req_headers: HeaderMap,
    RawForm(form): RawForm,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + IncludeProvider + RevincludeProvider + Send + Sync,
{
    let body = String::from_utf8_lossy(form.as_ref());
    let pairs = parse_query_pairs(Some(&body));
    debug!(
        resource_type = %resource_type,
        tenant = %tenant.tenant_id(),
        params = ?pairs,
        "Processing search POST request"
    );

    let negotiated = negotiate_format(&req_headers, None);
    let strict = PreferHeader::from_headers(&req_headers).is_strict();

    execute_search(
        &state,
        tenant,
        &compartment,
        &chains,
        &resource_type,
        pairs,
        negotiated.format,
        strict,
        get_accept_fhir_version(&req_headers),
    )
    .await
}

/// What a client is told when it attempts a system-level search (#1338).
/// Worded to sit inside [`RestError::NotImplemented`]'s "Feature '…' is not
/// implemented." sentence.
const SYSTEM_SEARCH_NOT_SUPPORTED: &str = "system-level search (GET [base]?[parameters] or POST \
     [base]/_search, with or without _type); search one resource type at a time instead, with \
     GET [base]/[type]?[parameters] or POST [base]/[type]/_search";

/// Handler that refuses system-level search.
///
/// # HTTP Request
///
/// `GET [base]?params`, `POST [base]/_search` (and `GET [base]/_search`)
///
/// # Response
///
/// `501 Not Implemented` with an OperationOutcome (`not-supported`) naming the
/// type-level search to use instead. The CapabilityStatement does not list
/// `search-system`. Before #1338 these requests fell through the router: a
/// bare `405` with no body for `GET [base]`, and "`_search` is not a resource
/// type" for `[base]/_search`.
///
/// The tenant is still resolved first, so a request that names a bad tenant is
/// refused exactly as it is on every other FHIR route.
pub async fn search_system_not_supported_handler(_tenant: TenantExtractor) -> RestError {
    RestError::NotImplemented {
        feature: SYSTEM_SEARCH_NOT_SUPPORTED.to_string(),
    }
}

/// Handler for system-level search — **not routed** (#1338).
///
/// Kept as the starting point for the deferred implementation. It is not
/// mounted because it is not ready to be: it needs
/// [`MultiTypeSearchProvider`], which only the SQLite and PostgreSQL backends
/// implement (the router is generic over every backend), and it skips what the
/// type-level path does around the query — unknown-parameter handling,
/// terminology expansion, `_include`/`_revinclude`, paging links.
/// `[base]?params` is answered by [`search_system_not_supported_handler`].
///
/// # HTTP Request
///
/// `GET [base]?params`
pub async fn search_system_handler<S>(
    State(state): State<AppState<S>>,
    tenant: TenantExtractor,
    req_headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> RestResult<Response>
where
    S: ResourceStorage + MultiTypeSearchProvider + Send + Sync,
{
    let pairs = parse_query_pairs(raw_query.as_deref());
    debug!(
        tenant = %tenant.tenant_id(),
        params = ?pairs,
        "Processing system-level search request"
    );

    let format_param = last_value(&pairs, "_format");
    let negotiated = negotiate_format(&req_headers, format_param.as_deref());

    execute_system_search(&state, tenant, pairs, negotiated.format).await
}

/// Whether `_in` (List/Group membership) exists in `version`: R5 and R6 only.
pub(crate) fn membership_supported(version: helios_fhir::FhirVersion) -> bool {
    matches!(version.as_mime_param(), "5.0" | "6.0")
}

/// Refuses the `_in` forms this server does not resolve, from the raw query
/// pairs: a chained `_in` (`patient._in`) is never answered (nor is a `_has`
/// terminal `_in`, which the query builder refuses), and a `CareTeam`
/// container (`_in=CareTeam/1`, `_in:CareTeam`) is valid in the spec but not
/// implemented. Without this a chained `_in` would
/// slip past the unknown-parameter check (it is judged by its first segment) and
/// reach a backend unresolved.
pub(crate) fn validate_membership_params(
    pairs: &[(String, String)],
    version: helios_fhir::FhirVersion,
) -> RestResult<()> {
    for (key, value) in pairs {
        let base = |name: &str| name.split(':').next().unwrap_or(name).to_string();
        // A `_has` terminal `_in` (`_has:…:_in`, `patient._has:…:_in:List`)
        // is refused where the `_has` is parsed, from its parsed terminal.
        let chained = key.contains('.') && base(key.rsplit('.').next().unwrap_or(key)) == "_in";
        if chained {
            return Err(RestError::InvalidParameter {
                param: key.clone(),
                message: format!(
                    "'_in' cannot be used in a chained or reverse-chained search ('{key}')"
                ),
            });
        }
        if membership_supported(version) && base(key) == "_in" {
            let care_team = key.split_once(':').is_some_and(|(_, m)| m == "CareTeam")
                || value.split(',').any(|v| v.contains("CareTeam/"));
            if care_team {
                return Err(RestError::NotImplemented {
                    feature: "'_in' with a CareTeam is not supported; use a List or Group"
                        .to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Resolves `_in` filters into an `_id` filter on R5/R6; otherwise returns the
/// query unchanged. `guard` judges every container read against the token
/// (#3070); `None` reads them unjudged.
pub(crate) async fn resolve_membership<S>(
    storage: &S,
    tenant: &helios_persistence::tenant::TenantContext,
    query: helios_persistence::types::SearchQuery,
    version: helios_fhir::FhirVersion,
    guard: Option<&dyn helios_persistence::search::MembershipGuard>,
) -> RestResult<helios_persistence::types::SearchQuery>
where
    S: ResourceStorage + ?Sized,
{
    if !membership_supported(version) || !helios_persistence::search::query_has_in(&query) {
        return Ok(query);
    }
    helios_persistence::search::resolve_in_with(storage, tenant, &query, guard)
        .await
        .map_err(|e| {
            warn!(error = %e, "Membership (_in) resolution failed");
            RestError::from(e)
        })
}

/// Executes a type-level search and returns a Bundle response.
#[allow(clippy::too_many_arguments)]
async fn execute_search<S>(
    state: &AppState<S>,
    tenant: TenantExtractor,
    compartment: &PatientCompartment,
    chains: &ChainAccess,
    resource_type: &str,
    pairs: Vec<(String, String)>,
    format: FhirFormat,
    strict: bool,
    requested_version: Option<FhirVersion>,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + IncludeProvider + RevincludeProvider + Send + Sync,
{
    let bundle_json = execute_search_bundle(
        state,
        &tenant,
        compartment,
        chains,
        resource_type,
        pairs,
        strict,
        requested_version,
    )
    .await?;
    format_resource_response(StatusCode::OK, HeaderMap::new(), &bundle_json, format)
}

/// Executes a type-level search and returns the searchset Bundle as JSON.
///
/// The HTTP search handlers wrap this in content negotiation; bundle
/// processing (`GET [type]?params` entries in batch/transaction Bundles,
/// #478) embeds the returned Bundle as an entry resource.
///
/// Under a compartment-confined grant (`patient/` scope, #1618) `compartment`
/// filters the query to the launch patient's compartment and drops included
/// resources outside it; see [`PatientCompartment`]. `chains` judges every
/// hop of a chained or `_has` parameter against the token (#2501); see
/// [`ChainAccess`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_search_bundle<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    compartment: &PatientCompartment,
    chains: &ChainAccess,
    resource_type: &str,
    pairs: Vec<(String, String)>,
    strict: bool,
    requested_version: Option<FhirVersion>,
) -> RestResult<serde_json::Value>
where
    S: ResourceStorage + SearchProvider + IncludeProvider + RevincludeProvider + Send + Sync,
{
    // A search resolves in the version the client named with the `fhirVersion`
    // MIME parameter on `Accept`, else in the server default (#2254). Naming
    // one also restricts the matches to resources stored under it (set on the
    // query below); naming none keeps the version-blind search.
    let fhir_version = requested_version.unwrap_or(state.config().default_fhir_version);

    // Direct requests were already judged by the router's resource-type gate
    // (`middleware::resource_type`); a `GET [type]?[params]` entry inside a
    // batch or transaction Bundle arrives here without passing through it, and
    // must not answer an unknown type with an empty `200` searchset either
    // (#989). The type is judged against the version the search resolves in.
    if !crate::fhir_types::is_valid_resource_type_for_version(resource_type, fhir_version) {
        return Err(RestError::UnknownResourceType {
            resource_type: resource_type.to_string(),
            version: fhir_version,
        });
    }

    // Reject known-but-unimplemented control parameters instead of silently
    // ignoring them (which returns an unfiltered, misleading `200`). `_query`
    // (named queries) is not implemented by any backend. (`_list` is implemented
    // via list resolution; `_score` as an output/`_sort` concept; `_contained` /
    // `_containedType` are parsed below and gated per backend capability.)
    //
    // `_in` (R5/R6) is not rejected here: it is resolved application-side into an
    // `_id` filter below (#638). On R4/R4B it is not a search parameter at all
    // and takes the unknown-parameter path.
    // A parameter with no value (`family=`) is ignored, per FHIR; from here on
    // it is as if the client had not sent it (#1380).
    let pairs = crate::extractors::drop_empty_parameters(pairs);
    crate::extractors::check_search_request_size(&pairs)?;

    const UNSUPPORTED_PARAMS: [&str; 1] = ["_query"];
    if let Some((key, _)) = pairs
        .iter()
        .find(|(k, _)| UNSUPPORTED_PARAMS.contains(&k.as_str()))
    {
        return Err(RestError::InvalidParameter {
            param: key.clone(),
            message: format!("search parameter '{key}' is not supported by this server"),
        });
    }

    validate_membership_params(&pairs, fhir_version)?;

    // A terminology-backed modifier (`:in` / `:not-in` / `:above` / `:below`)
    // the parameter's type does not define is a client error — `name:in`,
    // `birthdate:below` — and must be the `400` any other mismatched modifier
    // gets, not one of the `501`s below, which are for a *valid* modifier this
    // server cannot answer (#1339). It has to be settled here, ahead of the
    // query builder's own `validate_modifier` call: with a terminology server
    // `expand_terminology_params` would otherwise rewrite the key into a plain
    // parameter, and without one the guard would answer first.
    //
    // Direct parameters only, like everything else down to the expansion: the
    // terminal parameter of a chained or `_has` search is typed — and checked,
    // expanded or rejected, in this same order — by the chain resolver
    // (`check_terminal_modifier`), the only place its type is known (#1365).
    {
        let reg = state.storage().search_param_registry(tenant.context());
        let registry = reg.read();
        for (key, _) in &pairs {
            if is_chained_key(key) {
                continue;
            }
            let Some((base, modifier)) = key.split_once(':') else {
                continue;
            };
            let Some(
                parsed @ (SearchModifier::In
                | SearchModifier::NotIn
                | SearchModifier::Above
                | SearchModifier::Below),
            ) = SearchModifier::parse(modifier)
            else {
                continue;
            };
            // An unregistered parameter has no declared type to check against
            // (`validate_modifier` only gates registered ones).
            let Some(param_type) = registry
                .get_param(resource_type, base)
                .or_else(|| registry.get_param("Resource", base))
                .map(|p| p.param_type)
            else {
                continue;
            };
            validate_modifier(&registry, resource_type, base, param_type, &parsed).map_err(
                |message| RestError::InvalidParameter {
                    param: key.clone(),
                    message,
                },
            )?;
        }
    }

    // `:not-in` requires negated value-set filtering, which no backend
    // implements. Reject it explicitly (501) regardless of whether a terminology
    // server is configured, rather than silently ignoring it (which would return
    // a superset of the intended results).
    if let Some((key, _)) = pairs
        .iter()
        .find(|(k, _)| k.ends_with(":not-in") && !is_chained_key(k))
    {
        return Err(RestError::NotImplemented {
            feature: format!(
                "search modifier ':not-in' is not supported ({key}); \
                 use ':in' or remove this modifier"
            ),
        });
    }

    // Pre-process :in / :above / :below modifiers via the terminology server.
    // A failed expansion is an error under `Prefer: handling=strict`; under
    // lenient handling the parameter is dropped and reported in an outcome
    // entry below (#3466).
    let mut terminology_dropped: Vec<DroppedTerminologyParam> = Vec::new();
    let pairs = if let Some(ts_url) = state.terminology_server_url() {
        let (pairs, dropped) = expand_terminology_params(pairs, ts_url, strict).await?;
        terminology_dropped = dropped;
        pairs
    } else {
        // No terminology server configured: token `:in` / `:above` / `:below`
        // cannot be satisfied. Reject them with `501` rather than silently
        // falling through to literal matching (which returns misleading results).
        // `:in` is token-only, so it always needs terminology; `:above`/`:below`
        // also apply to reference/uri, which resolve locally — only reject those
        // when the parameter is a token. See assessment item A2c.
        //
        // This sees direct parameters only. The terminal parameter of a chained
        // or `_has` search is typed by the chain resolver, which asks the same
        // question (`param_requires_terminology`) and raises the same error
        // (#1317) — see `resolve_chains_with` below.
        {
            let reg = state.storage().search_param_registry(tenant.context());
            let registry = reg.read();
            for (key, _) in &pairs {
                // A chain's terminal modifier is the resolver's to judge: only
                // it knows the terminal's type, and so whether the modifier is
                // valid there at all (`subject.name:in` is a `400`).
                if is_chained_key(key) {
                    continue;
                }
                let Some((base, modifier)) = key.split_once(':') else {
                    continue;
                };
                let Some(parsed) = SearchModifier::parse(modifier) else {
                    continue;
                };
                if param_requires_terminology(&registry, resource_type, base, &parsed) {
                    return Err(SearchError::TerminologyRequired {
                        modifier: modifier.to_string(),
                        param: base.to_string(),
                    }
                    .into());
                }
            }
        }
        pairs
    };

    let mut search_params = SearchParams::from_pairs(pairs);

    // Unknown search parameters. Per FHIR search error handling these may be
    // ignored only under lenient handling and only if that is reported; under
    // `Prefer: handling=strict` they are an error.
    //
    // Scope the registry read guard tightly so it doesn't span any await —
    // parking_lot guards aren't Send by default, which would make this async fn
    // !Send.
    let (ignored_params, sort_warnings) = {
        let reg = state.storage().search_param_registry(tenant.context());
        let registry = reg.read();
        (
            unknown_search_params(resource_type, &search_params, &registry),
            crate::extractors::search_query_builder::unsortable_sort_warnings(
                resource_type,
                &search_params,
                &registry,
            ),
        )
    };
    if !ignored_params.is_empty() {
        if strict {
            return Err(RestError::InvalidParameter {
                param: ignored_params.join(", "),
                message: format!(
                    "unknown search parameter(s) rejected under Prefer: handling=strict: {}",
                    ignored_params.join(", ")
                ),
            });
        }
        // Lenient: ignore them for real. Dropping them here keeps the filter out
        // of the executed query (an unrecognized name would otherwise be matched
        // against the search index and quietly return nothing), keeps them out of
        // the self link built below, and they are reported as an OperationOutcome
        // entry on the bundle.
        debug!(
            resource_type = %resource_type,
            params = %ignored_params.join(", "),
            "Ignoring unknown search parameter(s) under lenient handling"
        );
        let retained: Vec<(String, String)> = search_params
            .iter()
            .filter(|(k, _)| !ignored_params.contains(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        search_params = SearchParams::from_pairs(retained);
    }

    // Convert REST params to persistence SearchQuery. Scope the registry read
    // guard tightly so it doesn't span any await — parking_lot guards aren't
    // Send by default, which would make this async fn !Send.
    let mut query = {
        let reg = state.storage().search_param_registry(tenant.context());
        let registry = reg.read();
        // Against the version the search resolves in (see above), so a
        // `:[type]` qualifier cannot name a type only another version has.
        let built =
            build_search_query_for_version(resource_type, &search_params, &registry, fhir_version)?;
        // Under strict handling, reject a `_sort` on a field the server cannot
        // actually sort by (it would otherwise silently fall back to `id`). Only
        // `_id`, `_lastUpdated`, and registered indexed typed params sort
        // reliably; composite/special/unknown fields do not. See item A4a.
        if strict {
            for s in &built.sort {
                let sortable = s.parameter == "_id"
                    || s.parameter == "_lastUpdated"
                    // `_score` ranks by relevance on full-text backends
                    // (Elasticsearch); other backends fall back to default order.
                    || s.parameter == "_score"
                    || matches!(
                        s.param_type,
                        Some(t) if t != SearchParamType::Composite && t != SearchParamType::Special
                    );
                if !sortable {
                    return Err(RestError::InvalidParameter {
                        param: format!("_sort={}", s.parameter),
                        message: format!(
                            "cannot sort by '{}' (unsupported sort field) under Prefer: handling=strict",
                            s.parameter
                        ),
                    });
                }
            }
        }
        built
    };
    query.fhir_version = requested_version;

    // A `patient/` scope sees the launch patient's compartment only (#1618):
    // the filter is ANDed with everything the client asked for, before list,
    // chain and `_has` resolution narrow the query further.
    compartment.confine_query(fhir_version, &mut query)?;

    // `_contained=true|both` requires contained-resource indexing. Gate it on the
    // backend's capability so unsupported backends return a clear 501 rather than
    // silently ignoring the parameter and returning an unfiltered result.
    if query.contained != helios_persistence::types::ContainedMode::Off
        && !state.storage().supports_contained_search()
    {
        return Err(RestError::NotImplemented {
            feature: "'_contained' search is not supported by this storage backend".to_string(),
        });
    }

    // `_list`, `_has` and chained parameters select top-level resources and are
    // resolved below into an `_id` filter — but under `_contained`, `_id` names
    // a contained resource by its *local* id, so the resolved ids would select
    // unrelated contained resources that happen to share one (#1383). Nothing
    // outside its container can reference a contained resource, so there is
    // nothing to apply: refuse, before any resolution.
    if query.contained != helios_persistence::types::ContainedMode::Off {
        let chained = query.parameters.iter().find(|p| !p.chain.is_empty());
        let refused = if !query.list.is_empty() {
            Some("_list".to_string())
        } else if helios_persistence::search::query_has_in(&query) {
            Some("_in".to_string())
        } else if !query.reverse_chains.is_empty() {
            Some("_has".to_string())
        } else {
            chained.map(|p| p.chain_key())
        };
        if let Some(param) = refused {
            return Err(RestError::InvalidParameter {
                message: format!(
                    "'{param}' cannot be combined with _contained=true or both: it selects \
                     top-level resources, which a contained resource is not"
                ),
                param,
            });
        }
    }

    // Clamp page size to the configured default/maximum.
    let count = query
        .count
        .map(|c| c as usize)
        .unwrap_or(state.default_page_size())
        .min(state.max_page_size());
    query.count = Some(count as u32);

    // Resolve `_list` into an `_id` filter via application-side List lookup, so
    // any backend's `search()` can execute it. Functional list values (the
    // `$current-*` pseudo-lists) require patient-compartment clinical logic that
    // no backend implements; reject them explicitly rather than silently
    // returning an unfiltered result.
    if let Some(functional) = query.list.iter().find(|v| v.starts_with('$')) {
        return Err(RestError::NotImplemented {
            feature: format!(
                "functional list '{functional}' is not supported; \
                 use '_list=[List id]' with a stored List resource"
            ),
        });
    }
    let membership_access = if helios_persistence::search::query_has_list(&query)
        || helios_persistence::search::query_has_in(&query)
    {
        chains.membership_guard(fhir_version, || {
            state.storage().search_param_registry(tenant.context())
        })
    } else {
        None
    };
    let membership_guard = membership_access
        .as_ref()
        .map(|g| g as &dyn helios_persistence::search::MembershipGuard);
    let query = if helios_persistence::search::query_has_list(&query) {
        helios_persistence::search::resolve_list_with(
            state.storage(),
            tenant.context(),
            &query,
            membership_guard,
        )
        .await
        .map_err(|e| {
            warn!(error = %e, "List (_list) resolution failed");
            RestError::from(e)
        })?
    } else {
        query
    };

    // Resolve `_in` (R5/R6 List/Group membership) into an `_id` filter, the same
    // way.
    let query = resolve_membership(
        state.storage(),
        tenant.context(),
        query,
        fhir_version,
        membership_guard,
    )
    .await?;

    // Resolve chained / reverse-chained (`_has`) parameters into an `_id` filter
    // via application-side joins, so any backend's `search()` can execute them.
    let query = if helios_persistence::search::query_has_chains(&query) {
        // A terminology-backed modifier on a chain's terminal parameter is the
        // resolver's: it types the terminal, rejects a modifier that type does
        // not define (`400`), and only then has a valid one expanded — through
        // the same code as a direct parameter's — or, without a terminology
        // server, rejects it as the guard above does a direct one (`501`).
        // Once the terminology server was found unreachable for a direct
        // parameter, the chain terminals are dropped without asking it again.
        let unreachable = terminology_dropped
            .iter()
            .any(|d| d.reason == TERMINOLOGY_UNREACHABLE);
        let expander = state
            .terminology_server_url()
            .map(|ts_url| ChainTerminologyExpander::new(ts_url, strict, unreachable));
        let hop_guard = chains.guard(fhir_version);
        let options = helios_persistence::search::ChainResolveOptions {
            terminology: expander.as_ref().map(|e| e as &dyn TerminologyExpander),
            hop_guard: hop_guard
                .as_ref()
                .map(|g| g as &dyn helios_persistence::search::ChainHopGuard),
        };
        let resolved = helios_persistence::search::resolve_chains_with(
            state.storage(),
            tenant.context(),
            &query,
            options,
        )
        .await
        .map_err(|e| {
            warn!(error = %e, "Chained search resolution failed");
            // A terminal's expansion failed under strict handling: answer with
            // the status the terminology failure maps to (400 / 422 / 503),
            // not the resolver's generic parse error.
            if let Some(failure) = expander.as_ref().and_then(|x| x.take_failure()) {
                return failure;
            }
            match e {
                // A valid `:not-in` is unanswerable with a terminology server
                // too: report it as the direct form is, above.
                StorageError::Search(SearchError::TerminologyRequired { modifier, param })
                    if modifier == "not-in" =>
                {
                    RestError::NotImplemented {
                        feature: format!(
                            "search modifier ':not-in' is not supported ({param}:not-in); \
                             use ':in' or remove this modifier"
                        ),
                    }
                }
                e => RestError::from(e),
            }
        })?;
        if let Some(x) = &expander {
            terminology_dropped.extend(x.take_dropped());
        }
        resolved
    } else {
        query
    };

    // Before the backend sees them: MongoDB resolves hop 1 inside `search()`.
    let mut query = query;
    let omitted_include_types = narrow_includes(state, tenant, chains, &mut query.includes);
    let containers = ContainerAccess::for_query(compartment, chains, fhir_version, &mut query);

    // Execute the search
    let mut result = state
        .storage()
        .search(tenant.context(), &query)
        .await
        .map_err(|e| {
            warn!(error = %e, "Search failed");
            RestError::from(e)
        })?;
    containers.confine(state, tenant, &mut result);

    // Resolve the includes the backend did not, confine them to the patient
    // compartment, and take the #1061 truncation markers out of `included`.
    // The markers' diagnostics are re-emitted through
    // `append_warning_outcome_with_code` below, AFTER subsetting, the same
    // way ignored-parameter and sort warnings are.
    let includes = finish_includes(
        state,
        tenant,
        compartment,
        chains,
        &query.includes,
        &mut result,
    )
    .await?;

    // Build the self link URL
    let public_base = state.public_base_url_for_request(tenant);
    let self_link = build_search_url(&public_base, resource_type, &search_params);

    // Counts for the debug line below, taken before `into_bundle` consumes the
    // result.
    let match_count = result.resources.len();
    let include_count = result.included.len();

    // Convert result to FHIR Bundle. `into_bundle` moves each resource's JSON
    // into its entry; `to_bundle` would deep-clone every one of them and then
    // drop the originals.
    let mut bundle = result.into_bundle_with_page_size(&public_base, &self_link, Some(count));
    if query.total == Some(TotalMode::None) {
        bundle.total = None;
    }
    crate::public_url::rewrite_bundle_full_urls(&mut bundle, |resource_type, id| {
        state.public_url_for_request(tenant, [resource_type, id])
    });

    // Parse subsetting parameters
    let summary_mode = search_params
        .get("_summary")
        .and_then(|v| SummaryMode::parse(v));
    let elements: Option<Vec<&str>> = search_params
        .elements()
        .map(|e| e.iter().map(|s| s.as_str()).collect());

    debug!(
        resource_type = %resource_type,
        results = match_count,
        included = include_count,
        summary = ?summary_mode,
        elements = ?elements,
        "Search completed"
    );

    // Whether the resolved query actually requires an accurate total: either
    // requested explicitly via `_total=accurate` or implied by
    // `_summary=count` with no conflicting explicit `_total` (see
    // `build_search_query`). A missing total only fails closed when this
    // holds — an explicit `_total=none`/`_total=estimate` opts out (#254).
    let total_required = query.total == Some(TotalMode::Accurate);

    let mut bundle_json = bundle_to_json_with_subsetting(
        bundle,
        summary_mode,
        total_required,
        elements.as_deref(),
        fhir_version,
    )?;

    // Report the parameters that were ignored under lenient handling. Added
    // after subsetting so `_elements`/`_summary` don't strip the outcome.
    // `_summary=count` returns only `Bundle.total`, so there is no entry list to
    // attach it to.
    if !ignored_params.is_empty() && summary_mode != Some(SummaryMode::Count) {
        append_ignored_params_outcome(&mut bundle_json, &ignored_params);
    }
    // An unsortable `_sort` silently degrades to an id sort in the backends;
    // report the degradation the same way ignored parameters are (#958).
    if summary_mode != Some(SummaryMode::Count) {
        for warning in &sort_warnings {
            append_warning_outcome(&mut bundle_json, warning);
        }
        // #1061: include/revinclude resolution truncated at the configured
        // resource cap. Emitted here (post-subsetting) rather than by leaving
        // the marker in `included`, so `_elements`/`_summary` cannot strip it.
        append_truncation_outcomes(&mut bundle_json, &includes.truncation);
        append_omitted_types_outcome(&mut bundle_json, &omitted_include_types);
        // #3466: a terminology expansion failed under lenient handling and its
        // parameter was dropped — the results are wider than asked for, and
        // the client must be told so.
        append_terminology_dropped_outcome(&mut bundle_json, &terminology_dropped);
    }

    Ok(bundle_json)
}

/// What [`finish_includes`] took out of `included` and why: the #1061
/// truncation markers' diagnostics.
#[derive(Debug, Default)]
pub(crate) struct IncludeReport {
    pub(crate) truncation: Vec<String>,
}

/// Removes from `includes`, before anything is resolved, the directives whose
/// resources the token may never read, and returns the resource types left
/// out, in type order. Call it before the backend's `search()`.
///
/// The answer depends only on the directives, the search parameter
/// definitions and the token's scopes, never on what is stored, so the
/// outcome built from it ([`append_omitted_types_outcome`]) does not tell a
/// token whether resources it may not read exist. A removed directive costs
/// no resolution pass and takes none of the include cap (#1061).
///
/// Without a [`helios_auth::Principal`] (authentication disabled) nothing is
/// removed.
pub(crate) fn narrow_includes<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    chains: &ChainAccess,
    includes: &mut Vec<IncludeDirective>,
) -> Vec<String>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    let Some(principal) = chains.principal() else {
        return Vec::new();
    };
    if includes.is_empty() {
        return Vec::new();
    }
    let reg = state.storage().search_param_registry(tenant.context());
    let registry = reg.read();
    narrow_includes_for(principal, &registry, includes)
}

/// [`narrow_includes`] for a known principal and registry.
///
/// - `_revinclude=Source:param` returns `Source` resources: the directive is
///   kept when the token may read `Source`.
/// - `_include=Source:param:Target` returns `Target` resources: the directive
///   is kept when the token may read `Target`.
/// - `_include=Source:param` returns the types the parameter's definition
///   lists as targets. With every target readable the directive is kept as
///   it is; otherwise it is replaced by one typed directive per readable
///   target, and the unreadable targets are reported. A parameter with no
///   usable target list (unknown, none declared, or the abstract `Resource`)
///   is kept as it is and left to the per-resource filter in
///   [`finish_includes`].
///
/// A type granted only by a `patient/` scope counts as readable here; its
/// resources are confined to the launch patient after resolution.
fn narrow_includes_for(
    principal: &helios_auth::Principal,
    registry: &helios_persistence::search::SearchParameterRegistry,
    includes: &mut Vec<IncludeDirective>,
) -> Vec<String> {
    let readable = |resource_type: &str| {
        helios_auth::SmartScopePolicy::check(
            principal,
            resource_type,
            helios_auth::FhirOperation::Read,
        )
        .is_ok()
    };
    let mut omitted = std::collections::BTreeSet::new();
    let mut kept = Vec::with_capacity(includes.len());
    for directive in includes.drain(..) {
        let fixed_type = match directive.include_type {
            IncludeType::Revinclude => Some(directive.source_type.clone()),
            IncludeType::Include => directive.target_type.clone(),
        };
        if let Some(resource_type) = fixed_type {
            if readable(&resource_type) {
                kept.push(directive);
            } else {
                omitted.insert(resource_type);
            }
            continue;
        }
        let targets = registry
            .get_param(&directive.source_type, &directive.search_param)
            .and_then(|def| def.target.clone())
            .unwrap_or_default();
        if targets.is_empty() || targets.iter().any(|t| t == "Resource") {
            kept.push(directive);
            continue;
        }
        let (permitted, refused): (Vec<String>, Vec<String>) =
            targets.into_iter().partition(|t| readable(t));
        if refused.is_empty() {
            kept.push(directive);
            continue;
        }
        omitted.extend(refused);
        kept.extend(permitted.into_iter().map(|target| IncludeDirective {
            target_type: Some(target),
            ..directive.clone()
        }));
    }
    *includes = kept;
    omitted.into_iter().collect()
}

/// Completes the `_include` / `_revinclude` side of a search result, for the
/// type-level and the compartment search alike, and returns the diagnostics of
/// any #1061 include-truncation markers it removed.
///
/// 1. Resolves what the backend's `search()` did not. SQLite, PostgreSQL and
///    Elasticsearch resolve no includes inline: the Full pass runs the whole
///    backend-agnostic resolver (`core::resolve_includes_iterative`). MongoDB
///    resolves hop 1 inline through that same resolver, bounded by
///    `HFS_MONGODB_MAX_INCLUDED_RESOURCES` (#1061), and only hop 1 (#1063);
///    when a directive carries `:iterate`, the Continuation pass picks up from
///    what MongoDB returned without re-resolving hop 1. `backend_resolved`
///    treats an `included` holding only a truncation marker as "nothing real
///    resolved", so a reply truncated to zero real resources still takes the
///    Full path rather than iterating from a frontier containing the marker.
/// 2. Drains the truncation markers. The marker is control-plane information
///    about the search, not an included resource: left in `included`,
///    `_elements`/`_summary` subsetting could strip or mangle it, and the
///    compartment confinement below would drop it as a non-member, so a
///    `patient/` client would get a cut-short include list with no warning.
///    The caller re-emits the returned messages as `incomplete` warnings.
/// 3. Confines the includes to the patient compartment. An include follows
///    references wherever they lead; under a compartment-confined grant only
///    the launch patient's resources may come back (#1618, #2618). A no-op for
///    an unconfined request.
/// 4. Keeps only the resources of types the token may read. `includes` is
///    expected to have been through [`narrow_includes`], which reports the
///    omitted types; this filter covers what a directive cannot say in
///    advance and reports nothing.
pub(crate) async fn finish_includes<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    compartment: &PatientCompartment,
    chains: &ChainAccess,
    includes: &[IncludeDirective],
    result: &mut SearchResult,
) -> RestResult<IncludeReport>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    match iterative_pass(includes, backend_resolved(&result.included)) {
        IterativePass::None => {}
        IterativePass::Full => {
            let included = resolve_includes_iterative(
                state.storage(),
                tenant.context(),
                &result.resources.items,
                includes,
            )
            .await
            .map_err(|e| {
                warn!(error = %e, "Include resolution failed");
                RestError::from(e)
            })?;
            result.included = included;
        }
        IterativePass::Continuation => {
            let continuation = resolve_includes_iterate_continuation(
                state.storage(),
                tenant.context(),
                &result.resources.items,
                includes,
                &result.included,
            )
            .await
            .map_err(|e| {
                warn!(error = %e, "Include iterate continuation failed");
                RestError::from(e)
            })?;
            result.included.extend(continuation);
        }
    }
    let truncation = drain_truncation_markers(&mut result.included);
    compartment.retain_members(
        || state.storage().search_param_registry(tenant.context()),
        &mut result.included,
    );
    // An include follows references into any type; SMART scopes are granted
    // per type, so an included resource comes back only when the token may
    // read its type, as `$everything` keeps only the types it may read
    // (#2628). A type granted only by a `patient/` scope must also be a
    // member of that grant's patient compartment: `compartment` above is the
    // path type's grant, which is unconfined when the path type is granted by
    // a `user/` or `system/` scope (`user/Patient.rs patient/Observation.rs`).
    //
    // [`narrow_includes`] has already removed the directives the token may
    // never read and reported their types from the request alone. What is
    // dropped here is dropped without a report: naming a type only because a
    // resource of it was found would tell the token that it exists.
    if let Some(principal) = chains.principal() {
        let mut registry = None;
        result.included.retain(|resource| {
            granted_by_its_type(
                state,
                tenant,
                compartment,
                principal,
                helios_auth::FhirOperation::Read,
                &mut registry,
                resource,
            )
        });
    }
    Ok(IncludeReport { truncation })
}

/// Whether the token's grant on `resource`'s own type covers `resource`, for
/// a resource a search reached that is not of the searched type and that
/// `compartment`, the searched type's grant, has already been applied to.
///
/// A `user/` or `system/` grant covers every resource of the type. A
/// `patient/` grant covers the members of its launch patient's compartment:
/// `compartment` has settled that when it is confined to the same patient,
/// and the payload is tested when the searched type's grant is not confined
/// (`user/Patient.rs patient/Observation.rs`). `registry` caches the tenant's
/// search parameter registry across the resources of one result.
fn granted_by_its_type<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    compartment: &PatientCompartment,
    principal: &helios_auth::Principal,
    operation: helios_auth::FhirOperation,
    registry: &mut Option<
        std::sync::Arc<parking_lot::RwLock<helios_persistence::search::SearchParameterRegistry>>,
    >,
    resource: &StoredResource,
) -> bool
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    match helios_auth::SmartScopePolicy::check(principal, resource.resource_type(), operation) {
        Ok(helios_auth::AccessScope::Unrestricted) => true,
        Ok(helios_auth::AccessScope::PatientCompartment { patient_id }) => {
            compartment.patient_id() == Some(patient_id.as_str())
                || PatientCompartment::confined_to(patient_id).is_member(
                    || {
                        registry
                            .get_or_insert_with(|| {
                                state.storage().search_param_registry(tenant.context())
                            })
                            .clone()
                    },
                    resource.fhir_version(),
                    resource.content(),
                )
        }
        Err(_) => false,
    }
}

/// The token's access to the *container* resources a `_contained` search
/// returns (GHSA-hjqv-wmqg-j54h).
///
/// With `_containedType=container` (the default) the matches of a
/// `_contained=true|both` search are the resources that contain a match.
/// They can be of any type and belong to any patient, while the middleware
/// has authorized a search on the path's type only and the compartment
/// filter of a `patient/` scope has been applied to the contained resource,
/// not to its container. Each container is therefore judged after the
/// search, as an included resource is ([`finish_includes`]):
///
/// - under a `patient/` grant on the searched type, it must be a member of
///   the launch patient's compartment, whatever its type;
/// - when it is of another type than the searched one, the token must be
///   granted a *search* on that type (it is a match of this search, not a
///   resource read by id), and a `patient/` grant on that type confines it
///   to the launch patient too.
///
/// A withheld container is not reported: naming its type would tell the
/// token that it exists. `_contained` results are paged by `_offset` alone
/// and carry no `next` link, so a page can come back short without any
/// later match being lost.
///
/// `_containedType=contained` returns resources of the searched type, which
/// the query already confines; nothing is withheld there.
pub(crate) struct ContainerAccess<'a> {
    compartment: &'a PatientCompartment,
    principal: Option<&'a helios_auth::Principal>,
    /// The searched type, when the search returns containers.
    searched_type: Option<String>,
}

impl<'a> ContainerAccess<'a> {
    /// Reads `query` before it is run, and takes the total out of it when
    /// containers can be withheld from this token: the backend's total counts
    /// every container, the withheld ones too. Whether that happens depends
    /// on the token alone, never on what is stored.
    pub(crate) fn for_query(
        compartment: &'a PatientCompartment,
        chains: &'a ChainAccess,
        fhir_version: FhirVersion,
        query: &mut helios_persistence::types::SearchQuery,
    ) -> Self {
        let returns_containers = query.contained != helios_persistence::types::ContainedMode::Off
            && query.contained_return == helios_persistence::types::ContainedReturn::Container;
        let access = Self {
            compartment,
            principal: chains.principal(),
            searched_type: returns_containers.then(|| query.resource_type.clone()),
        };
        if access.can_withhold(fhir_version) {
            query.total = None;
        }
        access
    }

    /// True when some container could be withheld from this token.
    fn can_withhold(&self, fhir_version: FhirVersion) -> bool {
        let Some(searched_type) = self.searched_type.as_deref() else {
            return false;
        };
        if self.compartment.is_confined() {
            return true;
        }
        self.principal.is_some_and(|principal| {
            crate::fhir_types::get_resource_type_names_for_version(fhir_version)
                .iter()
                .any(|resource_type| {
                    *resource_type != searched_type
                        && !matches!(
                            helios_auth::SmartScopePolicy::check(
                                principal,
                                resource_type,
                                helios_auth::FhirOperation::Search,
                            ),
                            Ok(helios_auth::AccessScope::Unrestricted)
                        )
                })
        })
    }

    /// Withholds, from the matches of a search that has run, the containers
    /// the token may not see. Call it before the includes are resolved, so
    /// nothing is included for a withheld container.
    pub(crate) fn confine<S>(
        &self,
        state: &AppState<S>,
        tenant: &TenantExtractor,
        result: &mut SearchResult,
    ) where
        S: ResourceStorage + SearchProvider + Send + Sync,
    {
        let before = result.resources.items.len();
        self.retain(state, tenant, &mut result.resources.items);
        if result.resources.items.len() != before {
            // Unreachable for a query that went through `for_query`, which
            // asks for no total whenever anything can be withheld.
            result.total = None;
        }
    }

    /// [`Self::confine`] for a bare list of matches.
    pub(crate) fn retain<S>(
        &self,
        state: &AppState<S>,
        tenant: &TenantExtractor,
        matches: &mut Vec<StoredResource>,
    ) where
        S: ResourceStorage + SearchProvider + Send + Sync,
    {
        let Some(searched_type) = self.searched_type.as_deref() else {
            return;
        };
        self.compartment.retain_members(
            || state.storage().search_param_registry(tenant.context()),
            matches,
        );
        let Some(principal) = self.principal else {
            return;
        };
        let mut registry = None;
        matches.retain(|resource| {
            resource.resource_type() == searched_type
                || granted_by_its_type(
                    state,
                    tenant,
                    self.compartment,
                    principal,
                    helios_auth::FhirOperation::Search,
                    &mut registry,
                    resource,
                )
        });
    }
}

/// Appends one `information` outcome naming the included resource types the
/// token's scopes do not cover ([`narrow_includes`]), when there are any.
/// Call it after subsetting, like the other outcomes.
pub(crate) fn append_omitted_types_outcome(
    bundle_json: &mut serde_json::Value,
    omitted: &[String],
) {
    if omitted.is_empty() {
        return;
    }
    let outcome = crate::responses::OperationOutcomeBuilder::new()
        .information(
            crate::responses::operation_outcome::IssueType::Informational,
            format!(
                "Omitted included resource types the token's scopes do not cover: {}",
                omitted.join(", ")
            ),
        )
        .build();
    let entry = serde_json::json!({
        "search": { "mode": "outcome" },
        "resource": outcome,
    });
    match bundle_json.get_mut("entry").and_then(|e| e.as_array_mut()) {
        Some(entries) => entries.push(entry),
        None => bundle_json["entry"] = serde_json::json!([entry]),
    }
}

/// Appends one `incomplete` warning per #1061 include-truncation message to
/// the searchset. Call it after subsetting, so `_elements`/`_summary` cannot
/// strip the outcome.
pub(crate) fn append_truncation_outcomes(bundle_json: &mut serde_json::Value, messages: &[String]) {
    for message in messages {
        append_warning_outcome_with_code(
            bundle_json,
            crate::responses::operation_outcome::IssueType::Incomplete,
            message,
        );
    }
}

/// Decision made once `search()` returns, about whether (and how) to resolve
/// `:iterate` includes transitively (#1063).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IterativePass {
    /// No includes requested, or the backend already resolved everything
    /// there is to resolve (no directive carries `:iterate`).
    None,
    /// The backend does not resolve includes inline (SQLite, Postgres,
    /// Elasticsearch): run the full backend-agnostic resolver, hop 1
    /// included.
    Full,
    /// The backend resolved hop 1 inline (MongoDB, via the common resolver)
    /// and at least one directive carries `:iterate`: continue from hop 2
    /// without re-resolving hop 1.
    Continuation,
}

/// Pure decision table behind [`IterativePass`] — see its variants for the
/// rationale of each branch. Kept free of `state`/`result` so it is
/// unit-testable without a server.
fn iterative_pass(includes: &[IncludeDirective], backend_resolved: bool) -> IterativePass {
    if includes.is_empty() {
        IterativePass::None
    } else if !backend_resolved {
        IterativePass::Full
    } else if includes.iter().any(|d| d.iterate) {
        IterativePass::Continuation
    } else {
        IterativePass::None
    }
}

/// True when `included` holds at least one resource that is not the #1061
/// truncation marker — i.e. the backend genuinely resolved something inline,
/// as opposed to returning only a "truncated to zero" warning.
fn backend_resolved(included: &[StoredResource]) -> bool {
    included.iter().any(|r| !is_include_truncation_marker(r))
}

/// Removes every #1061 truncation marker from `included` in place, returning
/// each one's diagnostics message so the caller can re-emit them as bundle
/// warnings after subsetting.
fn drain_truncation_markers(included: &mut Vec<StoredResource>) -> Vec<String> {
    let mut messages = Vec::new();
    included.retain(|resource| {
        if is_include_truncation_marker(resource) {
            if let Some(msg) = resource.content()["issue"][0]["diagnostics"].as_str() {
                messages.push(msg.to_string());
            }
            false
        } else {
            true
        }
    });
    messages
}

/// Appends a `search.mode = outcome` entry to a searchset bundle reporting the
/// search parameters the server ignored under lenient handling.
///
/// FHIR allows an unsupported parameter to be ignored only if the server says
/// so; the self link already omits it, and this outcome names it explicitly.
///
/// Shared with [`crate::handlers::compartment`], whose searchsets report
/// ignored parameters exactly the same way.
pub(crate) fn append_ignored_params_outcome(
    bundle_json: &mut serde_json::Value,
    ignored: &[String],
) {
    append_warning_outcome(
        bundle_json,
        &format!(
            "search parameter(s) not supported by this server and ignored: {}",
            ignored.join(", ")
        ),
    );
}

/// Appends one `search.mode = outcome` warning entry naming the search
/// parameters dropped because their terminology expansion failed under lenient
/// handling (#3466). Nothing is appended when none were dropped.
///
/// The issue type is `incomplete`: the filter the client asked for was not
/// applied, so the matches are not the answer to the query as written.
fn append_terminology_dropped_outcome(
    bundle_json: &mut serde_json::Value,
    dropped: &[DroppedTerminologyParam],
) {
    if dropped.is_empty() {
        return;
    }
    let list = dropped
        .iter()
        .map(|d| format!("{} ({})", d.param, d.reason))
        .collect::<Vec<_>>()
        .join("; ");
    append_warning_outcome_with_code(
        bundle_json,
        crate::responses::operation_outcome::IssueType::Incomplete,
        &format!(
            "search parameter(s) dropped because their terminology expansion failed; \
             the results are not filtered by them (send Prefer: handling=strict to \
             fail the search instead): {list}"
        ),
    );
}

/// Appends one `search.mode = outcome`, `code = not-supported` warning entry
/// to the searchset. Prefer [`append_warning_outcome_with_code`] for a
/// warning whose FHIR issue type isn't "not supported" (e.g. #1061
/// truncation, which is `incomplete`).
fn append_warning_outcome(bundle_json: &mut serde_json::Value, message: &str) {
    append_warning_outcome_with_code(
        bundle_json,
        crate::responses::operation_outcome::IssueType::NotSupported,
        message,
    );
}

/// Appends one `search.mode = outcome` warning entry to the searchset, with
/// the given FHIR issue type.
fn append_warning_outcome_with_code(
    bundle_json: &mut serde_json::Value,
    code: crate::responses::operation_outcome::IssueType,
    message: &str,
) {
    let outcome = crate::responses::OperationOutcomeBuilder::new()
        .warning(code, message.to_string())
        .build();
    let entry = serde_json::json!({
        "search": { "mode": "outcome" },
        "resource": outcome,
    });
    match bundle_json.get_mut("entry").and_then(|e| e.as_array_mut()) {
        Some(entries) => entries.push(entry),
        None => bundle_json["entry"] = serde_json::json!([entry]),
    }
}

/// Executes a system-level search across all resource types.
#[allow(dead_code)]
async fn execute_system_search<S>(
    state: &AppState<S>,
    tenant: TenantExtractor,
    pairs: Vec<(String, String)>,
    format: FhirFormat,
) -> RestResult<Response>
where
    S: ResourceStorage + MultiTypeSearchProvider + Send + Sync,
{
    // A parameter with no value is ignored, as in a type-level search (#1380).
    let pairs = crate::extractors::drop_empty_parameters(pairs);
    crate::extractors::check_search_request_size(&pairs)?;
    // `_in` is resolved against one searched type; the multi-type path has no
    // resolver, and strict validation is skipped here, so it must not reach a
    // backend unresolved.
    if let Some((key, _)) = pairs
        .iter()
        .find(|(k, _)| k.split(['.', ':']).any(|seg| seg == "_in"))
    {
        return Err(RestError::InvalidParameter {
            param: key.clone(),
            message: format!("'_in' is not supported in a system-level search ('{key}')"),
        });
    }
    let search_params = SearchParams::from_pairs(pairs);

    // Get resource types from _type parameter (if specified)
    let type_param = search_params.get("_type").cloned();
    let resource_types: Vec<&str> = type_param
        .as_deref()
        .map(|t| t.split(',').map(|s| s.trim()).collect())
        .unwrap_or_default();

    // Build a search query (resource type doesn't matter much for system search).
    // Scope the registry read guard tightly so it doesn't span any await.
    // Note: strict unknown-parameter validation is intentionally skipped for
    // system search — parameters there are interpreted across many resource
    // types, so a per-"Resource" registry check would false-positive.
    let mut query = {
        let reg = state.storage().search_param_registry(tenant.context());
        let registry = reg.read();
        build_search_query_for_version(
            "Resource",
            &search_params,
            &registry,
            state.config().default_fhir_version,
        )?
    };

    // Clamp page size to the configured default/maximum.
    let count = query
        .count
        .map(|c| c as usize)
        .unwrap_or(state.default_page_size())
        .min(state.max_page_size());
    query.count = Some(count as u32);

    // Execute the multi-type search
    let result = state
        .storage()
        .search_multi(tenant.context(), &resource_types, &query)
        .await
        .map_err(|e| {
            warn!(error = %e, "System-level search failed");
            RestError::from(e)
        })?;

    // Build the self link URL
    let public_base = state.public_base_url_for_request(&tenant);
    let self_link = build_system_search_url(&public_base, &search_params);

    // Count for the debug line below, taken before `into_bundle` consumes the
    // result.
    let match_count = result.resources.len();

    // Convert result to FHIR Bundle (moving, not cloning, each resource).
    let mut bundle = result.into_bundle_with_page_size(&public_base, &self_link, Some(count));
    if query.total == Some(TotalMode::None) {
        bundle.total = None;
    }
    crate::public_url::rewrite_bundle_full_urls(&mut bundle, |resource_type, id| {
        state.public_url_for_request(&tenant, [resource_type, id])
    });

    // Parse subsetting parameters
    let summary_mode = search_params
        .get("_summary")
        .and_then(|v| SummaryMode::parse(v));
    let elements: Option<Vec<&str>> = search_params
        .elements()
        .map(|e| e.iter().map(|s| s.as_str()).collect());

    debug!(
        results = match_count,
        summary = ?summary_mode,
        elements = ?elements,
        "System-level search completed"
    );

    // Get FHIR version from config for subsetting
    let fhir_version = state.config().default_fhir_version;

    // See the type-level search handler above for why this check matters
    // (#254, #1012).
    let total_required = query.total == Some(TotalMode::Accurate);

    let bundle_json = bundle_to_json_with_subsetting(
        bundle,
        summary_mode,
        total_required,
        elements.as_deref(),
        fhir_version,
    )?;

    format_resource_response(StatusCode::OK, HeaderMap::new(), &bundle_json, format)
}

/// Builds a type-level search URL from base URL and parameters.
fn build_search_url(base_url: &str, resource_type: &str, params: &SearchParams) -> String {
    let query = encode_query(params);
    crate::public_url::PublicUrl::parse(base_url)
        .expect("request public base was built from validated configuration")
        .with_segments_and_query([resource_type], &query)
}

/// Builds a system-level search URL from base URL and parameters.
fn build_system_search_url(base_url: &str, params: &SearchParams) -> String {
    let query = encode_query(params);
    crate::public_url::PublicUrl::parse(base_url)
        .expect("request public base was built from validated configuration")
        .with_segments_and_query(std::iter::empty::<&str>(), &query)
}

/// Encodes search params back into a query string, preserving repeated keys.
fn encode_query(params: &SearchParams) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Converts a SearchBundle to a serde_json::Value for response with optional subsetting.
///
/// With `_summary=count`, the response carries only `Bundle.total`. When the
/// query required an accurate total (either implied by `_summary=count` or
/// requested explicitly via `_total=accurate`) and the backend did not
/// compute one, this returns `Err(RestError::InternalError)` instead of
/// silently emitting `"total": null`. If the client explicitly opted out of
/// an accurate total (e.g. `_total=none`), a missing total is omitted from
/// the Bundle, since that is the behavior the client asked for. `total` is
/// never serialized as `null`: FHIR JSON primitives are present with a value
/// or absent (#990).
fn bundle_to_json_with_subsetting(
    bundle: SearchBundle,
    summary_mode: Option<SummaryMode>,
    total_required: bool,
    elements: Option<&[&str]>,
    fhir_version: FhirVersion,
) -> Result<serde_json::Value, RestError> {
    // Handle _summary=count specially - only return count, no entries.
    if summary_mode == Some(SummaryMode::Count) {
        if total_required {
            // `_summary=count` implies an accurate total; a missing one is a
            // server fault and must surface as an error, never as
            // `"total": null` (#1012).
            let total = bundle.total.ok_or_else(|| RestError::InternalError {
                message: "search backend returned no total for _summary=count".to_string(),
            })?;
            return Ok(serde_json::json!({
                "resourceType": "Bundle",
                "type": bundle.bundle_type,
                "total": total
            }));
        }
        // An explicit `_total` other than `accurate` (e.g. `_total=none`) wins
        // over the `_summary=count` implication (#254); a missing total here
        // reflects that explicit choice, not a server fault. It is omitted
        // rather than emitted as `null`, which is not valid FHIR JSON (#990).
        let mut json = serde_json::json!({
            "resourceType": "Bundle",
            "type": bundle.bundle_type,
        });
        if let Some(total) = bundle.total {
            json["total"] = serde_json::json!(total);
        }
        return Ok(json);
    }

    Ok(crate::responses::bundle::searchset_to_json(
        bundle,
        |resource| apply_subsetting(resource, summary_mode, elements, fhir_version),
    ))
}

/// Applies subsetting to a resource based on _summary and _elements parameters.
fn apply_subsetting(
    resource: serde_json::Value,
    summary_mode: Option<SummaryMode>,
    elements: Option<&[&str]>,
    fhir_version: FhirVersion,
) -> serde_json::Value {
    // Takes the resource by value: with neither `_summary` nor `_elements` in
    // play — the overwhelmingly common case, and every request the benchmark
    // search suite makes — this function now does nothing at all instead of
    // deep-cloning the resource and returning the copy unchanged.
    let mut result = resource;
    let mut subsetted = false;

    // Apply _summary if specified
    if let Some(mode) = summary_mode {
        result = apply_summary(&result, mode, fhir_version);
        if mode != SummaryMode::False {
            subsetted = true;
        }
    }

    // Apply _elements if specified (takes precedence over _summary for element selection)
    if let Some(elem_list) = elements {
        if !elem_list.is_empty() {
            result = apply_elements(&result, elem_list);
            subsetted = true;
        }
    }

    // Flag incomplete representations with the SUBSETTED tag (FHIR spec).
    if subsetted {
        crate::responses::subsetting::add_subsetted_tag(&mut result);
    }

    result
}

// URL encoding helper
mod urlencoding {
    pub fn encode(s: &str) -> String {
        url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
    }
}

/// Whether a query key is a chained (`subject.name`, `subject:Patient.name`)
/// or reverse-chained (`_has:…`) parameter. The modifier such a key ends in
/// belongs to the chain's terminal parameter, whose type only the chain
/// resolver knows.
fn is_chained_key(key: &str) -> bool {
    key.contains('.') || key.starts_with("_has:")
}

/// A search parameter dropped from the search because its terminology
/// expansion failed under lenient handling (#3466), reported to the client in
/// a `search.mode = outcome` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DroppedTerminologyParam {
    /// The parameter as the client wrote it, e.g. `code:in=http://…`.
    param: String,
    /// Why the expansion failed, safe to show the client.
    reason: String,
}

/// The REST layer's terminology server, lent to the chain resolver: expands a
/// terminology-backed modifier on the terminal parameter of a chained / `_has`
/// search exactly as [`expand_terminology_params`] does a direct parameter's —
/// same requests, same empty-expansion sentinel, same failure policy.
///
/// Errors, logs and outcome entries name the parameter as the client wrote it
/// (`subject.gender:in`, `_has:Observation:subject:code:in`), as the resolver
/// passes it in.
///
/// When an expansion fails, under `Prefer: handling=strict` it answers
/// [`TerminologyExpansion::Failed`] and keeps the [`RestError`] the failure
/// maps to, which the caller returns in place of the resolver's generic error
/// ([`Self::take_failure`]). Under lenient handling it answers
/// [`TerminologyExpansion::Dropped`] and records the dropped parameter for the
/// outcome entry ([`Self::take_dropped`]); once the terminology server has
/// been found unreachable in this request, later terminals are dropped without
/// asking it again.
struct ChainTerminologyExpander<'a> {
    ts_url: &'a str,
    strict: bool,
    unreachable: std::sync::atomic::AtomicBool,
    failure: std::sync::Mutex<Option<RestError>>,
    dropped: std::sync::Mutex<Vec<DroppedTerminologyParam>>,
}

impl<'a> ChainTerminologyExpander<'a> {
    /// `unreachable`: the terminology server was already found unreachable in
    /// this request (only meaningful under lenient handling).
    fn new(ts_url: &'a str, strict: bool, unreachable: bool) -> Self {
        Self {
            ts_url,
            strict,
            unreachable: std::sync::atomic::AtomicBool::new(unreachable),
            failure: std::sync::Mutex::new(None),
            dropped: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The error of the first expansion that failed under strict handling.
    fn take_failure(&self) -> Option<RestError> {
        self.failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// The chain terminals dropped under lenient handling.
    fn take_dropped(&self) -> Vec<DroppedTerminologyParam> {
        std::mem::take(&mut *self.dropped.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

#[async_trait::async_trait]
impl TerminologyExpander for ChainTerminologyExpander<'_> {
    async fn expand(
        &self,
        param: &str,
        modifier: &SearchModifier,
        value: &str,
    ) -> TerminologyExpansion {
        // The resolver never asks for `:not-in` (it rejects it itself).
        if *modifier == SearchModifier::NotIn {
            return TerminologyExpansion::Unchanged;
        }
        // The direct form of the terminal parameter, for the expansion itself:
        // its name does not matter, but a chained key would be passed through
        // untouched. Failures are reported under `display`, the client's key.
        let key = format!("terminal:{modifier}");
        let display = format!("{param}:{modifier}");
        let pairs = vec![(key.clone(), value.to_string())];
        let mut unreachable = self.unreachable.load(std::sync::atomic::Ordering::Relaxed);
        let expanded = expand_terminology_params_with(
            pairs,
            self.ts_url,
            self.strict,
            Some(&display),
            &mut unreachable,
        )
        .await;
        if unreachable {
            self.unreachable
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        match expanded {
            Ok((pairs, dropped)) => match pairs.into_iter().next() {
                Some((k, _)) if k == key => TerminologyExpansion::Unchanged,
                Some((_, tokens)) => TerminologyExpansion::Tokens(tokens),
                None => {
                    // Not expanded and not kept: it was dropped, and recorded.
                    debug_assert!(!dropped.is_empty());
                    self.dropped
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .extend(dropped);
                    TerminologyExpansion::Dropped
                }
            },
            // Only under strict handling: the expansion failed.
            Err(e) => {
                let reason = e.to_string();
                let mut failure = self.failure.lock().unwrap_or_else(|p| p.into_inner());
                if failure.is_none() {
                    *failure = Some(e);
                }
                TerminologyExpansion::Failed(reason)
            }
        }
    }
}

/// The lenient reason recorded for a parameter whose expansion could not reach
/// the terminology server, or that was dropped without asking it because an
/// earlier expansion in the same request could not.
const TERMINOLOGY_UNREACHABLE: &str = "terminology server unreachable";

/// Maps a failed terminology expansion of `key=value` to the error a strict
/// search answers with (#3466):
///
/// | terminology server                              | search answers |
/// |-------------------------------------------------|----------------|
/// | OperationOutcome with issue code `too-costly`   | `422`          |
/// | `422` (too costly, circular ValueSet, …)        | `422`          |
/// | a 2xx body over `HFS_TERMINOLOGY_MAX_RESPONSE_BYTES` | `422`     |
/// | `401`, `403`, `429` (refused HFS, not the client)| `503`         |
/// | `404` (unknown ValueSet / code system), other `4xx` | `400`      |
/// | `501` (operation not supported)                 | `501`          |
/// | other `5xx`, unreachable, unusable response     | `503`          |
/// | `3xx` (a redirect that was not followed)        | `503`          |
///
/// The terminology server's response body and transport error text are not
/// echoed to the client; the caller logs them.
fn expansion_failure_error(key: &str, value: &str, err: &TerminologyError) -> RestError {
    match err {
        TerminologyError::ServerError {
            status,
            too_costly: true,
            ..
        } => RestError::UnprocessableEntity {
            message: format!(
                "the terminology expansion for search parameter '{key}={value}' is too \
                     large (too-costly, terminology server HTTP {status}); the filter cannot \
                     be applied"
            ),
        },
        TerminologyError::ServerError { status: 422, .. } => RestError::UnprocessableEntity {
            message: format!(
                "the terminology server could not process the expansion of '{key}={value}' \
                 (HTTP 422)"
            ),
        },
        TerminologyError::ServerError {
            status: status @ (401 | 403 | 429),
            ..
        } => RestError::ServiceUnavailable {
            message: format!(
                "the terminology server refused this server's request to expand search \
                 parameter '{key}={value}' (HTTP {status})"
            ),
        },
        TerminologyError::ServerError { status: 404, .. } => RestError::InvalidParameter {
            param: key.to_string(),
            message: format!(
                "the terminology server does not know '{value}' (HTTP 404); search \
                 parameter '{key}' cannot be expanded"
            ),
        },
        TerminologyError::ServerError { status, .. } if (400..500).contains(status) => {
            RestError::InvalidParameter {
                param: key.to_string(),
                message: format!(
                    "the terminology server rejected the expansion of '{key}={value}' \
                     (HTTP {status})"
                ),
            }
        }
        TerminologyError::ServerError { status: 501, .. } => RestError::NotImplemented {
            feature: format!(
                "the terminology server does not support the expansion of search parameter \
                 '{key}={value}' (HTTP 501)"
            ),
        },
        TerminologyError::ServerError { status, .. } => RestError::ServiceUnavailable {
            message: format!(
                "the terminology server failed to expand search parameter '{key}={value}' \
                 (HTTP {status})"
            ),
        },
        TerminologyError::Network(_) => RestError::ServiceUnavailable {
            message: format!(
                "the terminology server could not be reached to expand search parameter \
                 '{key}={value}'"
            ),
        },
        TerminologyError::Parse(_) => RestError::ServiceUnavailable {
            message: format!(
                "the terminology server answered the expansion of search parameter \
                 '{key}={value}' with an unusable response"
            ),
        },
        TerminologyError::ResponseTooLarge { limit } => RestError::UnprocessableEntity {
            message: format!(
                "the terminology expansion for search parameter '{key}={value}' is larger \
                 than this server reads ({limit} bytes); the filter cannot be applied"
            ),
        },
    }
}

/// Short, client-safe reason for a failed expansion, for the lenient outcome
/// entry. The terminology server's response body is not included.
fn expansion_failure_reason(err: &TerminologyError) -> String {
    match err {
        TerminologyError::ServerError {
            status,
            too_costly: true,
            ..
        } => {
            format!("expansion too large: too-costly, terminology server HTTP {status}")
        }
        TerminologyError::ServerError { status, .. } => {
            format!("terminology server returned HTTP {status}")
        }
        TerminologyError::Network(_) => TERMINOLOGY_UNREACHABLE.to_string(),
        TerminologyError::Parse(_) => "unusable terminology server response".to_string(),
        TerminologyError::ResponseTooLarge { limit } => {
            format!("expansion too large: over this server's {limit}-byte response limit")
        }
    }
}

/// Applies the failure policy to a failed expansion of `key=value`: under
/// strict handling, the error the search answers with; under lenient handling,
/// a warning, and the parameter is recorded in `dropped` and left out of the
/// search.
fn handle_expansion_failure(
    key: &str,
    value: &str,
    err: &TerminologyError,
    strict: bool,
    dropped: &mut Vec<DroppedTerminologyParam>,
) -> Result<(), RestError> {
    if strict {
        warn!(
            param = %key,
            value = %value,
            error = %err,
            "Terminology expansion failed; rejecting the search (Prefer: handling=strict)"
        );
        return Err(expansion_failure_error(key, value, err));
    }
    warn!(
        param = %key,
        value = %value,
        error = %err,
        "Terminology expansion failed; dropping the parameter and reporting it (lenient handling)"
    );
    dropped.push(DroppedTerminologyParam {
        param: format!("{key}={value}"),
        reason: expansion_failure_reason(err),
    });
    Ok(())
}

/// Rewrites the terminology-backed modifiers — `:in`, and `:above` / `:below`
/// on a token — of direct parameters into plain token parameters, using the
/// terminology server at `ts_url`.
///
/// Only called when a terminology server is configured. Without one the caller
/// (`execute_search_bundle`) rejects these modifiers with a `501` instead —
/// direct parameters in its own guard, chain terminals in the chain resolver —
/// rather than let them reach a backend, which would match the ValueSet URL or
/// the bare code literally. A modifier the parameter's type does not define
/// (`name:in`) has already been rejected with a `400` by then.
///
/// Keys are matched by suffix, the parameter's type unseen, which is why a
/// chained or `_has` key (`subject:Patient.gender:in`) is passed through
/// untouched: whether its modifier is valid depends on the terminal parameter's
/// type, which only the chain resolver knows. The resolver calls back here —
/// [`ChainTerminologyExpander`] — once it has checked the modifier, so
/// `subject.name:in` is a `400` instead of a search for `subject.name=<codes>`
/// (#1365).
///
/// **`:in`** — The ValueSet at the given URL is expanded, and the parameter is
/// replaced with a plain token parameter whose value is the expanded codes
/// joined by commas (FHIR OR semantics).
/// Example: `code:in=http://example.org/vs` → `code=http://cs|A,http://cs|B`
///
/// **`:below` / `:above`** — For a `system|code` value, the code is expanded to
/// itself plus its descendants (`is-a`) / ancestors (`generalizes`), and the
/// parameter is replaced the same way. A value without a `|` is the uri /
/// reference form, which is structural: it is passed through with its modifier
/// for the backend to resolve natively.
///
/// **`:not-in`** — Returns `Err(RestError::NotImplemented)`, a `501`. Silently
/// dropping a negation filter would return all resources instead of the
/// expected subset, which is worse than an honest error. (The caller rejects
/// `:not-in` itself before getting here; this arm keeps the function safe to
/// call on its own.)
///
/// All other parameters pass through unchanged. An empty expansion is replaced
/// by a sentinel value that matches nothing. If an expansion *fails* (#3466):
///
/// - under `Prefer: handling=strict` (`strict`), the search fails with the
///   error [`expansion_failure_error`] maps the failure to — `400` for an
///   unknown ValueSet, `422` for a too-costly expansion, `503` when the
///   terminology server is unreachable, fails or refuses this server, `501`
///   when it does not support the operation;
/// - under lenient handling, the parameter is dropped, the search continues
///   without that filter, and the dropped parameter is returned alongside the
///   rewritten pairs so the caller can report it in an outcome entry. Once
///   the terminology server proves unreachable, the remaining terminology-backed
///   parameters are dropped the same way without asking it again.
async fn expand_terminology_params(
    pairs: Vec<(String, String)>,
    ts_url: &str,
    strict: bool,
) -> Result<(Vec<(String, String)>, Vec<DroppedTerminologyParam>), RestError> {
    let mut unreachable = false;
    expand_terminology_params_with(pairs, ts_url, strict, None, &mut unreachable).await
}

/// [`expand_terminology_params`], with two knobs for
/// [`ChainTerminologyExpander`]:
///
/// - `display`, when set, is the name a failure is reported under — in the
///   error, the log and the dropped entry — in place of the pair's own key
///   (the chain expander passes a single synthetic `terminal:in` pair, and the
///   client's key here);
/// - `unreachable` says whether the terminology server was already found
///   unreachable in this request, and is set when it is found so here. While
///   it is set, under lenient handling, terminology-backed parameters are
///   dropped without a request. (Under strict handling the first failure
///   already ended the request.)
async fn expand_terminology_params_with(
    pairs: Vec<(String, String)>,
    ts_url: &str,
    strict: bool,
    display: Option<&str>,
    unreachable: &mut bool,
) -> Result<(Vec<(String, String)>, Vec<DroppedTerminologyParam>), RestError> {
    let client = TerminologyServiceClient::new(ts_url.to_string());
    let mut result: Vec<(String, String)> = Vec::with_capacity(pairs.len());
    let mut dropped: Vec<DroppedTerminologyParam> = Vec::new();

    for (key, value) in pairs {
        let needs_terminology = key.ends_with(":in")
            || ((key.ends_with(":below") || key.ends_with(":above")) && value.contains('|'));
        if is_chained_key(&key) {
            result.push((key, value));
        } else if *unreachable && !strict && needs_terminology {
            let name = display.unwrap_or(&key);
            warn!(
                param = %name,
                value = %value,
                "Terminology server unreachable earlier in this request; dropping the \
                 parameter without asking it (lenient handling)"
            );
            dropped.push(DroppedTerminologyParam {
                param: format!("{name}={value}"),
                reason: TERMINOLOGY_UNREACHABLE.to_string(),
            });
        } else if let Some(param_name) = key.strip_suffix(":in") {
            // Expand the ValueSet and join codes with commas for OR token search.
            match client.expand_value_set(&value).await {
                Ok(codes) if !codes.is_empty() => {
                    let token_list = codes
                        .iter()
                        .map(|c| c.as_token())
                        .collect::<Vec<_>>()
                        .join(",");
                    debug!(
                        param = %param_name,
                        vs_url = %value,
                        codes = %codes.len(),
                        "Expanded ValueSet for :in modifier"
                    );
                    result.push((param_name.to_string(), token_list));
                }
                Ok(_) => {
                    // Empty expansion — no code can match; use a sentinel value
                    // that will match nothing in the token index.
                    warn!(
                        param = %key,
                        vs_url = %value,
                        "ValueSet $expand returned empty expansion for :in modifier; \
                         injecting sentinel value so no resources match"
                    );
                    result.push((param_name.to_string(), HTS_EMPTY_EXPANSION.to_string()));
                }
                Err(e) => {
                    *unreachable |= matches!(e, TerminologyError::Network(_));
                    handle_expansion_failure(
                        display.unwrap_or(&key),
                        &value,
                        &e,
                        strict,
                        &mut dropped,
                    )?
                }
            }
        } else if let Some(param_name) = key.strip_suffix(":not-in") {
            // :not-in requires negated value-set filtering which the current
            // SQLite search backend does not support.  Return an explicit error
            // rather than silently dropping the parameter — a silent drop would
            // return all resources when the client expects a filtered subset.
            return Err(RestError::NotImplemented {
                feature: format!(
                    "search modifier ':not-in' is not supported (param: {param_name}, \
                     ValueSet: {value}); use ':in' or remove this modifier"
                ),
            });
        } else if let Some((param_name, op)) = key
            .strip_suffix(":below")
            .map(|p| (p, "is-a"))
            .or_else(|| key.strip_suffix(":above").map(|p| (p, "generalizes")))
        {
            // Token hierarchy: `code:below=system|code` expands to the code and
            // its descendants (is-a) / ancestors (generalizes) via the
            // terminology server. A bare value with no `system|code` is left
            // untouched — that is the URI form, resolved natively by the backend.
            if let Some((system, code)) = value.split_once('|') {
                let modifier = if op == "is-a" { ":below" } else { ":above" };
                if let Err(e) = expand_subsumption_into(
                    &mut result,
                    &client,
                    param_name,
                    system,
                    code,
                    op,
                    modifier,
                )
                .await
                {
                    *unreachable |= matches!(e, TerminologyError::Network(_));
                    handle_expansion_failure(
                        display.unwrap_or(&key),
                        &value,
                        &e,
                        strict,
                        &mut dropped,
                    )?;
                }
            } else {
                result.push((key, value));
            }
        } else {
            result.push((key, value));
        }
    }

    Ok((result, dropped))
}

/// Sentinel token that cannot match any indexed code, used to force an empty
/// result when a terminology expansion legitimately yields no codes.
const HTS_EMPTY_EXPANSION: &str = "__hts_empty_expansion__";

/// Expands a token hierarchy modifier (`:below`/`:above`) and inserts the
/// resulting comma-joined token list under `param_name`. Mirrors the `:in`
/// policy: empty expansion → sentinel (match nothing). A request error is
/// returned for the caller to apply the strict / lenient failure policy.
async fn expand_subsumption_into(
    result: &mut Vec<(String, String)>,
    client: &TerminologyServiceClient,
    param_name: &str,
    system: &str,
    code: &str,
    op: &str,
    modifier: &str,
) -> Result<(), TerminologyError> {
    let codes = client.expand_subsumption(system, code, op).await?;
    if codes.is_empty() {
        warn!(
            param = %param_name,
            modifier = %modifier,
            "Token hierarchy expansion returned no codes; injecting sentinel so no resources match"
        );
        result.push((param_name.to_string(), HTS_EMPTY_EXPANSION.to_string()));
    } else {
        let token_list = codes
            .iter()
            .map(|c| c.as_token())
            .collect::<Vec<_>>()
            .join(",");
        debug!(
            param = %param_name,
            system = %system,
            code = %code,
            modifier = %modifier,
            codes = codes.len(),
            "Expanded token hierarchy modifier"
        );
        result.push((param_name.to_string(), token_list));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};

    use crate::config::ServerConfig;
    use crate::tenant::TenantSource;

    /// Collapses result pairs into a last-wins map for assertions.
    fn as_map(pairs: &[(String, String)]) -> HashMap<String, String> {
        pairs.iter().cloned().collect()
    }

    fn sp(pairs: &[(&str, &str)]) -> SearchParams {
        SearchParams::from_pairs(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn include_directive(iterate: bool) -> IncludeDirective {
        IncludeDirective {
            include_type: helios_persistence::types::IncludeType::Include,
            source_type: "Observation".to_string(),
            search_param: "subject".to_string(),
            target_type: Some("Patient".to_string()),
            iterate,
        }
    }

    fn scoped_principal(scopes: &str) -> helios_auth::Principal {
        helios_auth::Principal {
            subject: "s".to_string(),
            issuer: "https://idp.example.com".to_string(),
            scopes: helios_auth::ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            launch_context: Some(helios_auth::LaunchContext {
                patient: Some("p1".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn directive(
        include_type: IncludeType,
        source_type: &str,
        search_param: &str,
        target_type: Option<&str>,
    ) -> IncludeDirective {
        IncludeDirective {
            include_type,
            source_type: source_type.to_string(),
            search_param: search_param.to_string(),
            target_type: target_type.map(str::to_string),
            iterate: false,
        }
    }

    /// The directives as request text, for assertions.
    fn labels(includes: &[IncludeDirective]) -> Vec<String> {
        includes
            .iter()
            .map(|d| {
                let name = match d.include_type {
                    IncludeType::Include => "_include",
                    IncludeType::Revinclude => "_revinclude",
                };
                match &d.target_type {
                    Some(t) => format!("{name}={}:{}:{t}", d.source_type, d.search_param),
                    None => format!("{name}={}:{}", d.source_type, d.search_param),
                }
            })
            .collect()
    }

    /// #2992: a directive whose type is fixed by the request is dropped
    /// before resolution when the token may not read that type, and the type
    /// is reported from the request alone.
    #[test]
    fn narrow_includes_drops_fixed_types_the_token_may_not_read() {
        let registry = crate::test_support::spec_registry_r4();
        let principal = scoped_principal("user/Patient.rs");
        let mut includes = vec![
            directive(IncludeType::Revinclude, "Encounter", "subject", None),
            directive(IncludeType::Revinclude, "Patient", "link", None),
            directive(
                IncludeType::Include,
                "Observation",
                "performer",
                Some("Practitioner"),
            ),
            directive(
                IncludeType::Include,
                "Observation",
                "subject",
                Some("Patient"),
            ),
        ];
        let omitted = narrow_includes_for(&principal, &registry, &mut includes);
        assert_eq!(omitted, ["Encounter", "Practitioner"]);
        assert_eq!(
            labels(&includes),
            [
                "_revinclude=Patient:link",
                "_include=Observation:subject:Patient"
            ]
        );
    }

    /// #2992: an untyped `_include` is narrowed to the targets the token may
    /// read; the others are reported whether or not anything references them.
    #[test]
    fn narrow_includes_splits_an_untyped_include_by_readable_target() {
        let registry = crate::test_support::spec_registry_r4();
        let untyped = || directive(IncludeType::Include, "Observation", "subject", None);

        // Some targets readable: one typed directive per readable target.
        let principal = scoped_principal("user/Observation.rs user/Patient.rs");
        let mut includes = vec![untyped()];
        includes[0].iterate = true;
        let omitted = narrow_includes_for(&principal, &registry, &mut includes);
        assert_eq!(omitted, ["Device", "Group", "Location"]);
        assert_eq!(labels(&includes), ["_include=Observation:subject:Patient"]);
        assert!(includes[0].iterate);

        // No target readable: the directive goes.
        let principal = scoped_principal("user/Observation.rs");
        let mut includes = vec![untyped()];
        let omitted = narrow_includes_for(&principal, &registry, &mut includes);
        assert_eq!(omitted, ["Device", "Group", "Location", "Patient"]);
        assert!(includes.is_empty(), "{:?}", labels(&includes));

        // Every target readable: untouched, nothing reported.
        for scopes in ["user/*.rs", "system/*.rs", "patient/*.rs"] {
            let principal = scoped_principal(scopes);
            let mut includes = vec![untyped()];
            let omitted = narrow_includes_for(&principal, &registry, &mut includes);
            assert!(omitted.is_empty(), "{scopes}: {omitted:?}");
            assert_eq!(
                labels(&includes),
                ["_include=Observation:subject"],
                "{scopes}"
            );
        }

        // A type granted only by a patient/ scope is readable here.
        let principal = scoped_principal("user/Observation.rs patient/Patient.rs");
        let mut includes = vec![directive(
            IncludeType::Include,
            "Observation",
            "subject",
            Some("Patient"),
        )];
        let omitted = narrow_includes_for(&principal, &registry, &mut includes);
        assert!(omitted.is_empty(), "{omitted:?}");
        assert_eq!(includes.len(), 1);

        // A parameter the registry does not know has no target list to
        // judge: the directive is kept for the per-resource filter.
        let principal = scoped_principal("user/Observation.rs");
        let mut includes = vec![directive(
            IncludeType::Include,
            "Observation",
            "no-such-param",
            None,
        )];
        let omitted = narrow_includes_for(&principal, &registry, &mut includes);
        assert!(omitted.is_empty(), "{omitted:?}");
        assert_eq!(includes.len(), 1);
    }

    fn real_resource() -> StoredResource {
        StoredResource::new(
            "Patient",
            "1",
            helios_persistence::tenant::TenantId::new("t1"),
            serde_json::json!({"resourceType": "Patient", "id": "1"}),
            helios_fhir::FhirVersion::default(),
        )
    }

    fn truncation_marker() -> StoredResource {
        let tenant = helios_persistence::tenant::TenantContext::new(
            helios_persistence::tenant::TenantId::new("t1"),
            helios_persistence::tenant::TenantPermissions::full_access(),
        );
        helios_persistence::core::include_truncation_outcome(
            &tenant,
            helios_fhir::FhirVersion::default(),
            5,
            "_include=Observation:subject",
            "increase the limit",
        )
    }

    /// #1063: pins the full truth table behind [`IterativePass`], including
    /// the `Continuation` case — unreachable before this change, since the
    /// old guard only ever produced two outcomes (nothing, or the full pass).
    #[test]
    fn iterative_pass_decision_table() {
        // No includes requested at all: never run anything, regardless of
        // whether the backend resolved something.
        assert_eq!(iterative_pass(&[], false), IterativePass::None);
        assert_eq!(iterative_pass(&[], true), IterativePass::None);

        // A non-iterate directive: run Full only if the backend resolved
        // nothing itself; otherwise the backend's hop 1 is already the whole
        // answer.
        assert_eq!(
            iterative_pass(&[include_directive(false)], false),
            IterativePass::Full
        );
        assert_eq!(
            iterative_pass(&[include_directive(false)], true),
            IterativePass::None
        );

        // A directive carrying `:iterate`: the backend having resolved hop 1
        // means there is a second hop left to chase (Continuation); the
        // backend not having resolved anything still means the Full
        // backend-agnostic pass (which itself walks every hop).
        assert_eq!(
            iterative_pass(&[include_directive(true)], true),
            IterativePass::Continuation
        );
        assert_eq!(
            iterative_pass(&[include_directive(true)], false),
            IterativePass::Full
        );

        // Mixed directives: one iterate directive is enough to trigger
        // Continuation once the backend has resolved something.
        assert_eq!(
            iterative_pass(&[include_directive(false), include_directive(true)], true),
            IterativePass::Continuation
        );
    }

    /// `backend_resolved` must not be fooled by an `included` that holds only
    /// the #1061 truncation marker — that is "truncated to zero real
    /// resources", not "the backend resolved something".
    #[test]
    fn backend_resolved_ignores_truncation_markers() {
        assert!(!backend_resolved(&[]));
        assert!(!backend_resolved(&[truncation_marker()]));
        assert!(backend_resolved(&[real_resource()]));
        assert!(backend_resolved(&[truncation_marker(), real_resource()]));
    }

    /// `drain_truncation_markers` removes the marker(s) and hands back their
    /// diagnostics text, leaving real resources untouched and in order.
    #[test]
    fn drain_truncation_markers_extracts_messages_and_leaves_real_resources() {
        let mut included = vec![real_resource(), truncation_marker()];
        let messages = drain_truncation_markers(&mut included);
        assert_eq!(included.len(), 1);
        assert_eq!(included[0].resource_type(), "Patient");
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("_include=Observation:subject"));
    }

    #[tokio::test]
    async fn system_search_uses_the_tenant_aware_public_base() {
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|path| path.parent())
            .map(|path| path.join("data"));
        let backend = Arc::new(
            SqliteBackend::with_config(
                ":memory:",
                SqliteBackendConfig {
                    data_dir,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        backend.init_schema().unwrap();
        let state = AppState::new(
            backend,
            ServerConfig {
                base_url: "https://public.example/fhir".to_string(),
                ..ServerConfig::for_testing()
            },
        );
        let tenant = TenantExtractor::new("acme", TenantSource::UrlPath);

        let response = execute_system_search(
            &state,
            tenant,
            vec![("_type".to_string(), "Patient".to_string())],
            FhirFormat::Json,
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let bundle: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(
            bundle["link"][0]["url"],
            "https://public.example/fhir/acme?_type=Patient"
        );
    }

    #[test]
    fn test_build_search_url_no_params() {
        let url = build_search_url("http://example.com/fhir", "Patient", &sp(&[]));
        assert_eq!(url, "http://example.com/fhir/Patient");
    }

    #[test]
    fn test_build_search_url_with_params() {
        let url = build_search_url(
            "http://example.com/fhir",
            "Patient",
            &sp(&[("name", "Smith"), ("_count", "10")]),
        );
        assert!(url.starts_with("http://example.com/fhir/Patient?"));
        assert!(url.contains("name=Smith"));
        assert!(url.contains("_count=10"));
    }

    #[test]
    fn test_build_search_url_preserves_repeated_keys() {
        let url = build_search_url(
            "http://example.com/fhir",
            "Observation",
            &sp(&[
                ("_include", "Observation:subject"),
                ("_include", "Observation:encounter"),
            ]),
        );
        assert!(url.contains("_include=Observation%3Asubject"));
        assert!(url.contains("_include=Observation%3Aencounter"));
    }

    #[test]
    fn test_build_system_search_url() {
        let url = build_system_search_url(
            "http://example.com/fhir",
            &sp(&[("_type", "Patient,Observation")]),
        );
        assert!(url.starts_with("http://example.com/fhir?"));
        assert!(url.contains("_type="));
    }

    // ─── expand_terminology_params ───────────────────────────────────────────

    /// Verifies that non-terminology params pass through unchanged, including
    /// repeated keys.
    #[tokio::test]
    async fn test_expand_terminology_params_passthrough() {
        let params = vec![
            ("name".to_string(), "Smith".to_string()),
            ("name".to_string(), "Jones".to_string()),
            ("_count".to_string(), "10".to_string()),
        ];

        // Use a URL that won't be reachable — but only :in/:above/:below keys trigger calls.
        let result = expand_terminology_params(params, "http://localhost:9999", false)
            .await
            .unwrap()
            .0;

        // Both repeated `name` values survive (FHIR AND semantics).
        let names: Vec<&str> = result
            .iter()
            .filter(|(k, _)| k == "name")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(names, vec!["Smith", "Jones"]);
        assert_eq!(as_map(&result).get("_count"), Some(&"10".to_string()));
    }

    /// #1365: a chained or `_has` key keeps its terminology modifier — the chain
    /// resolver types the terminal parameter first, then expands. (The
    /// unreachable server would otherwise drop the `:in` keys, and `:not-in`
    /// would be an error.)
    #[tokio::test]
    async fn test_expand_terminology_params_leaves_chained_keys_to_the_resolver() {
        let params: Vec<(String, String)> = [
            ("subject.name:in", "http://example.org/vs"),
            ("subject:Patient.gender:below", "http://cs|male"),
            ("_has:Observation:subject:code:in", "http://example.org/vs"),
            ("subject.gender:not-in", "http://example.org/vs"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let result = expand_terminology_params(params.clone(), "http://127.0.0.1:19999", false)
            .await
            .unwrap()
            .0;
        assert_eq!(result, params);
    }

    /// Verifies that a `:not-in` parameter returns `NotImplemented` rather than
    /// silently dropping the filter (which would return incorrect results).
    #[tokio::test]
    async fn test_expand_terminology_params_not_in_returns_not_implemented() {
        use crate::error::RestError;
        let params = vec![
            (
                "code:not-in".to_string(),
                "http://example.org/vs".to_string(),
            ),
            ("name".to_string(), "Smith".to_string()),
        ];

        let result = expand_terminology_params(params, "http://127.0.0.1:19999", false).await;

        // :not-in must return an explicit error, not silently drop the filter.
        assert!(matches!(result, Err(RestError::NotImplemented { .. })));
    }

    /// Under lenient handling a `:in` param is dropped on network error, and
    /// reported as dropped (#3466).
    #[tokio::test]
    async fn test_expand_terminology_params_in_dropped_on_network_error() {
        let params = vec![("code:in".to_string(), "http://example.org/vs".to_string())];

        let (result, dropped) = expand_terminology_params(params, "http://127.0.0.1:19999", false)
            .await
            .unwrap();

        // The :in key is gone; no code key was injected either.
        let map = as_map(&result);
        assert!(!map.contains_key("code:in"));
        assert!(!map.contains_key("code"));
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].param, "code:in=http://example.org/vs");
        assert_eq!(dropped[0].reason, "terminology server unreachable");
    }

    /// Under `Prefer: handling=strict` a `:in` whose expansion cannot reach the
    /// terminology server fails the search with a `503` (#3466).
    #[tokio::test]
    async fn test_expand_terminology_params_in_strict_network_error_is_503() {
        let params = vec![("code:in".to_string(), "http://example.org/vs".to_string())];

        let result = expand_terminology_params(params, "http://127.0.0.1:19999", true).await;

        assert!(
            matches!(result, Err(RestError::ServiceUnavailable { .. })),
            "{result:?}"
        );
    }

    /// Under lenient handling a token `:below` (`system|code`) is dropped on
    /// network error, and reported as dropped.
    #[tokio::test]
    async fn test_expand_terminology_params_below_token_dropped_on_network_error() {
        let params = vec![(
            "code:below".to_string(),
            "http://snomed.info/sct|73211009".to_string(),
        )];

        let (result, dropped) = expand_terminology_params(params, "http://127.0.0.1:19999", false)
            .await
            .unwrap();

        let map = as_map(&result);
        assert!(!map.contains_key("code:below"));
        assert!(!map.contains_key("code"));
        assert_eq!(dropped.len(), 1);
        assert_eq!(
            dropped[0].param,
            "code:below=http://snomed.info/sct|73211009"
        );
    }

    /// Under strict handling a token `:below` whose expansion fails is an error.
    #[tokio::test]
    async fn test_expand_terminology_params_below_token_strict_network_error_is_503() {
        let params = vec![(
            "code:below".to_string(),
            "http://snomed.info/sct|73211009".to_string(),
        )];

        let result = expand_terminology_params(params, "http://127.0.0.1:19999", true).await;

        assert!(
            matches!(result, Err(RestError::ServiceUnavailable { .. })),
            "{result:?}"
        );
    }

    /// #3466: how a failed expansion maps to the error a strict search answers.
    #[test]
    fn test_expansion_failure_error_mapping() {
        let server = crate::terminology::server_error_from_body;
        let map = |e: TerminologyError| expansion_failure_error("code:in", "http://vs", &e);
        let too_costly = r#"{"resourceType":"OperationOutcome","issue":[{"code":"too-costly"}]}"#;
        let processing = r#"{"resourceType":"OperationOutcome","issue":[{"code":"processing"}]}"#;

        // Unknown ValueSet and other client errors: the parameter is invalid.
        for status in [400, 404, 410] {
            assert!(
                matches!(
                    map(server(status, "{}")),
                    RestError::InvalidParameter { ref param, .. } if param == "code:in"
                ),
                "{status}"
            );
        }
        // A 404 whose body mentions a URL containing "too-costly" but whose
        // issue code is not-found is still an unknown ValueSet.
        let not_found = r#"{"resourceType":"OperationOutcome","issue":[{"code":"not-found",
            "diagnostics":"ValueSet http://example.org/too-costly not found"}]}"#;
        assert!(matches!(
            map(server(404, not_found)),
            RestError::InvalidParameter { .. }
        ));

        // Too costly: by issue code on any status.
        for status in [400, 422] {
            let RestError::UnprocessableEntity { message } = map(server(status, too_costly)) else {
                panic!("{status}: expected a 422")
            };
            assert!(message.contains("too large"), "{message}");
        }
        // Any other 422 (a circular ValueSet, …) is a 422 that does not claim
        // the expansion is too large.
        for body in ["{}", processing] {
            let RestError::UnprocessableEntity { message } = map(server(422, body)) else {
                panic!("expected a 422")
            };
            assert!(!message.contains("too large"), "{message}");
            assert!(message.contains("could not process"), "{message}");
        }
        assert_eq!(
            expansion_failure_reason(&server(422, processing)),
            "terminology server returned HTTP 422"
        );
        assert!(expansion_failure_reason(&server(422, too_costly)).contains("too-costly"));

        // An expansion larger than this server reads cannot be applied either.
        let too_large = || TerminologyError::ResponseTooLarge { limit: 1024 };
        let RestError::UnprocessableEntity { message } = map(too_large()) else {
            panic!("expected a 422")
        };
        assert!(message.contains("1024 bytes"), "{message}");
        assert!(expansion_failure_reason(&too_large()).contains("too large"));

        // The terminology server refusing this server is not the client's fault.
        for status in [401, 403, 429] {
            assert!(
                matches!(
                    map(server(status, "{}")),
                    RestError::ServiceUnavailable { .. }
                ),
                "{status}"
            );
        }
        // Not supported by the terminology server.
        assert!(matches!(
            map(server(501, "{}")),
            RestError::NotImplemented { .. }
        ));
        // A redirect that was not followed, other server errors, unreachable,
        // unusable answer.
        for status in [302, 307, 308, 500, 502, 503] {
            assert!(
                matches!(
                    map(server(status, "{}")),
                    RestError::ServiceUnavailable { .. }
                ),
                "{status}"
            );
        }
        assert!(matches!(
            map(TerminologyError::Network("refused".into())),
            RestError::ServiceUnavailable { .. }
        ));
        assert!(matches!(
            map(TerminologyError::Parse("no expansion".into())),
            RestError::ServiceUnavailable { .. }
        ));

        // Neither the terminology server's body nor the transport error text
        // is echoed to the client.
        let RestError::ServiceUnavailable { message } = map(server(500, "secret-body")) else {
            unreachable!()
        };
        assert!(!message.contains("secret-body"), "{message}");
        for e in [
            TerminologyError::Network("connect 10.0.0.7:8081 refused".into()),
            TerminologyError::Parse("secret-parse-detail".into()),
        ] {
            let RestError::ServiceUnavailable { message } = map(e) else {
                unreachable!()
            };
            assert!(!message.contains("10.0.0.7"), "{message}");
            assert!(!message.contains("secret-parse-detail"), "{message}");
        }
    }

    /// #3466: under lenient handling, once the terminology server proves
    /// unreachable the remaining terminology-backed parameters are dropped
    /// without asking it again, and every one is reported.
    #[tokio::test]
    async fn test_expand_terminology_params_lenient_unreachable_drops_the_rest() {
        let params = vec![
            ("code:in".to_string(), "http://example.org/vs1".to_string()),
            ("status".to_string(), "final".to_string()),
            (
                "category:in".to_string(),
                "http://example.org/vs2".to_string(),
            ),
            (
                "code:below".to_string(),
                "http://snomed.info/sct|73211009".to_string(),
            ),
        ];

        let (result, dropped) = expand_terminology_params(params, "http://127.0.0.1:19999", false)
            .await
            .unwrap();

        assert_eq!(result, [("status".to_string(), "final".to_string())]);
        let names: Vec<&str> = dropped.iter().map(|d| d.param.as_str()).collect();
        assert_eq!(
            names,
            [
                "code:in=http://example.org/vs1",
                "category:in=http://example.org/vs2",
                "code:below=http://snomed.info/sct|73211009",
            ]
        );
        assert!(dropped.iter().all(|d| d.reason == TERMINOLOGY_UNREACHABLE));

        // Already known unreachable: nothing is asked, everything is dropped.
        let mut unreachable = true;
        let (result, dropped) = expand_terminology_params_with(
            vec![("code:in".to_string(), "http://vs".to_string())],
            "http://127.0.0.1:19999",
            false,
            Some("subject.code:in"),
            &mut unreachable,
        )
        .await
        .unwrap();
        assert!(result.is_empty());
        assert_eq!(dropped[0].param, "subject.code:in=http://vs");
    }

    /// #3466: the chain expander reports a failure under the client's key —
    /// `subject.gender:in`, `_has:Observation:subject:code:in` — never the
    /// synthetic `terminal:` key it expands under.
    #[tokio::test]
    async fn test_chain_expander_names_the_client_key() {
        // Strict: the error names the client's key.
        let expander = ChainTerminologyExpander::new("http://127.0.0.1:19999", true, false);
        let answer = expander
            .expand("subject.gender", &SearchModifier::In, "http://vs")
            .await;
        let TerminologyExpansion::Failed(reason) = answer else {
            panic!("expected Failed, got {answer:?}")
        };
        assert!(reason.contains("'subject.gender:in=http://vs'"), "{reason}");
        assert!(!reason.contains("terminal:"), "{reason}");
        let failure = expander.take_failure().expect("the strict error");
        let RestError::ServiceUnavailable { message } = failure else {
            panic!("expected a 503, got {failure:?}")
        };
        assert!(
            message.contains("'subject.gender:in=http://vs'"),
            "{message}"
        );

        // Lenient: the dropped entry names it too, and a second terminal is
        // dropped without asking the unreachable server again.
        let expander = ChainTerminologyExpander::new("http://127.0.0.1:19999", false, false);
        for param in ["_has:Observation:subject:code", "subject.gender"] {
            assert_eq!(
                expander
                    .expand(param, &SearchModifier::In, "http://vs")
                    .await,
                TerminologyExpansion::Dropped
            );
        }
        let dropped = expander.take_dropped();
        let names: Vec<&str> = dropped.iter().map(|d| d.param.as_str()).collect();
        assert_eq!(
            names,
            [
                "_has:Observation:subject:code:in=http://vs",
                "subject.gender:in=http://vs"
            ]
        );
        assert!(dropped.iter().all(|d| d.reason == TERMINOLOGY_UNREACHABLE));
        assert!(expander.take_failure().is_none());
    }

    /// A strict `400` from the chain expander names the client's key as the
    /// invalid parameter (checked on the mapping the expander uses).
    #[test]
    fn test_invalid_parameter_from_chain_key() {
        let e = crate::terminology::server_error_from_body(404, "{}");
        assert!(matches!(
            expansion_failure_error("subject.gender:in", "http://vs", &e),
            RestError::InvalidParameter { ref param, .. } if param == "subject.gender:in"
        ));
    }

    /// The lenient outcome entry names each dropped parameter and its reason,
    /// and nothing is appended when none were dropped.
    #[test]
    fn test_append_terminology_dropped_outcome() {
        let mut bundle = serde_json::json!({"resourceType": "Bundle", "entry": []});
        append_terminology_dropped_outcome(&mut bundle, &[]);
        assert_eq!(bundle["entry"].as_array().unwrap().len(), 0);

        append_terminology_dropped_outcome(
            &mut bundle,
            &[DroppedTerminologyParam {
                param: "code:in=http://vs".into(),
                reason: "terminology server returned HTTP 404".into(),
            }],
        );
        let entries = bundle["entry"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["search"]["mode"], "outcome");
        let issue = &entries[0]["resource"]["issue"][0];
        assert_eq!(issue["severity"], "warning");
        assert_eq!(issue["code"], "incomplete");
        let text = issue["diagnostics"]
            .as_str()
            .unwrap_or_else(|| issue["details"]["text"].as_str().unwrap());
        assert!(text.contains("code:in=http://vs"), "{text}");
        assert!(text.contains("HTTP 404"), "{text}");
    }

    /// Happy path: a token `:below` expands to the code and its descendants via
    /// a mock terminology server, rewriting to a comma-joined token list.
    #[tokio::test]
    async fn test_expand_terminology_params_below_success() {
        use axum::{Json, Router, routing::post};
        use serde_json::json;

        let app = Router::new().route(
            "/ValueSet/$expand",
            post(|| async {
                Json(json!({
                    "resourceType": "ValueSet",
                    "expansion": { "contains": [
                        { "system": "http://snomed.info/sct", "code": "73211009" },
                        { "system": "http://snomed.info/sct", "code": "44054006" },
                        { "system": "http://snomed.info/sct", "code": "46635009" }
                    ]}
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let params = vec![(
            "code:below".to_string(),
            "http://snomed.info/sct|73211009".to_string(),
        )];
        let result = expand_terminology_params(params, &format!("http://{addr}"), false)
            .await
            .unwrap()
            .0;

        // Modifier consumed; rewritten to a plain token OR list of descendants.
        let map = as_map(&result);
        assert!(!map.contains_key("code:below"));
        let codes = map.get("code").expect("code param injected");
        assert!(codes.contains("http://snomed.info/sct|73211009"));
        assert!(codes.contains("http://snomed.info/sct|44054006"));
        assert!(codes.contains("http://snomed.info/sct|46635009"));
    }

    /// A `:below` value without a `system|code` (the URI form) is left untouched
    /// so the backend can resolve URI hierarchy natively — no terminology call.
    #[tokio::test]
    async fn test_expand_terminology_params_below_uri_passthrough() {
        let params = vec![(
            "url:below".to_string(),
            "http://example.org/fhir/ValueSet/x".to_string(),
        )];

        let result = expand_terminology_params(params, "http://127.0.0.1:19999", false)
            .await
            .unwrap()
            .0;

        // Unchanged — no `|`, so not treated as a token subsumption.
        assert_eq!(
            as_map(&result).get("url:below"),
            Some(&"http://example.org/fhir/ValueSet/x".to_string())
        );
    }

    #[test]
    fn test_bundle_json_emits_search_score() {
        use helios_persistence::types::{BundleEntry, SearchBundle};

        let bundle = SearchBundle::new().with_entry(
            BundleEntry::match_entry(
                "http://example.com/fhir/Patient/1",
                serde_json::json!({"resourceType": "Patient", "id": "1"}),
            )
            .with_score(Some(0.42)),
        );

        let json = bundle_to_json_with_subsetting(bundle, None, false, None, FhirVersion::R4)
            .expect("bundle without _summary=count always serializes");
        let search = &json["entry"][0]["search"];
        assert_eq!(search["mode"], "match");
        assert_eq!(search["score"], serde_json::json!(0.42));
    }

    #[test]
    fn test_bundle_json_omits_absent_search_score() {
        use helios_persistence::types::{BundleEntry, SearchBundle};

        let bundle = SearchBundle::new().with_entry(BundleEntry::match_entry(
            "http://example.com/fhir/Patient/1",
            serde_json::json!({"resourceType": "Patient", "id": "1"}),
        ));

        let json = bundle_to_json_with_subsetting(bundle, None, false, None, FhirVersion::R4)
            .expect("bundle without _summary=count always serializes");
        assert!(json["entry"][0]["search"].get("score").is_none());
    }

    /// `_summary=count` with a backend-supplied total returns only the count:
    /// `Bundle.total` as a number and no `entry` key at all.
    #[test]
    fn test_count_summary_emits_total_and_no_entries() {
        use helios_persistence::types::{BundleEntry, SearchBundle};

        let bundle = SearchBundle::new()
            .with_entry(BundleEntry::match_entry(
                "http://example.com/fhir/Patient/1",
                serde_json::json!({"resourceType": "Patient", "id": "1"}),
            ))
            .with_total(83);

        let json = bundle_to_json_with_subsetting(
            bundle,
            Some(SummaryMode::Count),
            true,
            None,
            FhirVersion::R4,
        )
        .expect("total is present, so _summary=count serializes");

        assert_eq!(json["resourceType"], "Bundle");
        assert_eq!(json["total"], serde_json::json!(83));
        assert!(json.get("entry").is_none());
    }

    /// `_summary=count` implies an accurate total (#1012); a backend that
    /// returns no total despite an accurate total being required is a server
    /// fault, not a silent `"total": null`.
    #[test]
    fn test_count_summary_without_total_is_internal_error() {
        use helios_persistence::types::SearchBundle;

        let bundle = SearchBundle::new();

        let result = bundle_to_json_with_subsetting(
            bundle,
            Some(SummaryMode::Count),
            true,
            None,
            FhirVersion::R4,
        );

        match result {
            Err(RestError::InternalError { message }) => {
                assert!(
                    message.contains("_summary=count"),
                    "message should mention _summary=count, got: {message}"
                );
            }
            other => panic!("expected RestError::InternalError, got: {other:?}"),
        }
    }

    /// The fail-closed behavior is exclusive to `_summary=count`: a normal
    /// FHIR search is allowed to omit `total`, and `searchset_to_json` then
    /// leaves the key out entirely — never `"total": null` (#990).
    #[test]
    fn test_non_count_summary_without_total_omits_the_key() {
        use helios_persistence::types::{BundleEntry, SearchBundle};

        let bundle = SearchBundle::new().with_entry(BundleEntry::match_entry(
            "http://example.com/fhir/Patient/1",
            serde_json::json!({"resourceType": "Patient", "id": "1"}),
        ));

        let json = bundle_to_json_with_subsetting(bundle, None, false, None, FhirVersion::R4)
            .expect("a missing total is not an error outside of _summary=count");

        assert!(
            json.get("total").is_none(),
            "a missing total must be absent, not null: {json}"
        );
        assert_eq!(json["entry"][0]["resource"]["id"], "1");
    }

    /// An explicit `_total` other than `accurate` (e.g. `_total=none`) wins
    /// over the `_summary=count` implication (#254): the caller signals this
    /// by passing `total_required = false`, and a missing total is then
    /// omitted (not `null`, #990) instead of failing closed.
    #[test]
    fn test_count_summary_with_total_not_required_omits_total_without_error() {
        use helios_persistence::types::SearchBundle;

        let bundle = SearchBundle::new();

        let json = bundle_to_json_with_subsetting(
            bundle,
            Some(SummaryMode::Count),
            false,
            None,
            FhirVersion::R4,
        )
        .expect("total_required = false opts out of the fail-closed check");

        assert_eq!(json["resourceType"], "Bundle");
        assert!(
            json.get("total").is_none(),
            "a missing total must be absent, not null: {json}"
        );
        assert!(json.get("entry").is_none());
    }

    /// A known-empty result (`total = Some(0)`, e.g. a resource type with no
    /// stored rows) serializes `_summary=count` as the number `0` (#990).
    #[test]
    fn test_count_summary_with_zero_total_emits_zero() {
        use helios_persistence::types::SearchBundle;

        let bundle = SearchBundle::new().with_total(0);

        let json = bundle_to_json_with_subsetting(
            bundle,
            Some(SummaryMode::Count),
            true,
            None,
            FhirVersion::R4,
        )
        .expect("a zero total is a value, not a missing total");

        assert_eq!(json["total"], serde_json::json!(0));
        assert!(json.get("entry").is_none());
    }
}
