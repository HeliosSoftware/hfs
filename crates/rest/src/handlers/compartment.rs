//! Compartment search handler.
//!
//! Implements FHIR [compartment search](https://hl7.org/fhir/compartmentdefinition.html):
//! `GET [base]/[compartment-type]/[id]/[resource-type]?params`
//!
//! Compartment search allows finding all resources related to a specific resource,
//! such as all Observations for a specific Patient.

use axum::{
    Json,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use helios_persistence::core::{ResourceStorage, SearchProvider};
use tracing::debug;

use crate::chain_access::ChainAccess;
use crate::error::{RestError, RestResult};
use crate::extractors::query_pairs::parse_query_pairs;
use crate::extractors::{
    FhirVersionExtractor, SearchParams, TenantExtractor, build_search_query_for_version,
    unknown_search_params,
};
use crate::handlers::search::{
    ContainerAccess, append_ignored_params_outcome, append_omitted_types_outcome,
    append_truncation_outcomes, finish_includes, narrow_includes,
};
use crate::middleware::prefer::PreferHeader;
use crate::patient_compartment::PatientCompartment;
use crate::state::AppState;

/// Handler for compartment search.
///
/// Searches for resources within a specific compartment.
///
/// # HTTP Request
///
/// `GET [base]/[compartment-type]/[id]/[resource-type]?params`
///
/// # Examples
///
/// - `GET /Patient/123/Observation?code=8867-4` - Observations for patient 123
/// - `GET /Patient/123/Condition` - All conditions for patient 123
/// - `GET /Encounter/456/Procedure` - Procedures for encounter 456
///
/// # Response
///
/// Returns a Bundle of type "searchset" containing matching resources.
///
/// `_include` and `_revinclude` are resolved as in a type-level search, on
/// every backend.
///
/// Under a compartment-confined grant the matches are confined by the path
/// (the authorization middleware admits only the launch patient's own
/// compartment), with one exception the handler closes: the Patient
/// compartment lists Patient through `link`, so a Patient target is pinned to
/// the launch patient's id. An `_include` or `_revinclude` follows references
/// wherever they lead, so the included resources are filtered to the
/// compartment's members as a type-level search filters them.
#[allow(clippy::too_many_arguments)]
pub async fn compartment_search_handler<S>(
    State(state): State<AppState<S>>,
    Path((compartment_type, compartment_id, target_type)): Path<(String, String, String)>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    compartment: PatientCompartment,
    chains: ChainAccess,
    req_headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    let pairs = parse_query_pairs(raw_query.as_deref());
    let strict = PreferHeader::from_headers(&req_headers).is_strict();
    debug!(
        compartment_type = %compartment_type,
        compartment_id = %compartment_id,
        target_type = %target_type,
        tenant = %tenant.tenant_id(),
        params = ?pairs,
        "Processing compartment search request"
    );

    let fhir_version = version.storage_version_or(state.config().default_fhir_version);
    let bundle = execute_compartment_search_bundle(
        &state,
        &tenant,
        fhir_version,
        &compartment,
        &chains,
        &compartment_type,
        &compartment_id,
        &target_type,
        pairs,
        strict,
    )
    .await?;
    Ok((StatusCode::OK, Json(bundle)).into_response())
}

/// The searchset of `[compartment-type]/[id]/[resource-type]` (or `/*`), for
/// the handler and for a Bundle `GET` entry naming the same URL (#2669),
/// which must answer the search it names and not a read of
/// `[compartment-type]/[id]`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_compartment_search_bundle<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: helios_fhir::FhirVersion,
    compartment: &PatientCompartment,
    chains: &ChainAccess,
    compartment_type: &str,
    compartment_id: &str,
    target_type: &str,
    pairs: Vec<(String, String)>,
    strict: bool,
) -> RestResult<serde_json::Value>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    // `GET [base]/[compartment]/[id]/*` searches every resource type that is a
    // member of the compartment, rather than a single target type.
    if target_type == "*" {
        return compartment_search_all(
            state,
            compartment_type,
            compartment_id,
            tenant,
            fhir_version,
            compartment,
            chains,
            pairs,
            strict,
        )
        .await;
    }

    // Get the reference parameters for this compartment/target combination
    let ref_params =
        helios_fhir::get_compartment_params(fhir_version, compartment_type, target_type);

    // Check if the resource type is a member of the compartment
    if ref_params.is_empty() {
        return Err(RestError::BadRequest {
            message: format!(
                "Resource type '{}' is not a member of the '{}' compartment",
                target_type, compartment_type
            ),
        });
    }

    // Build the compartment reference
    let compartment_ref = format!("{}/{}", compartment_type, compartment_id);

    // A parameter with no value is ignored, as in a type-level search (#1380).
    let pairs = crate::extractors::drop_empty_parameters(pairs);
    crate::extractors::check_search_request_size(&pairs)?;
    crate::handlers::search::validate_membership_params(&pairs, fhir_version)?;
    let mut search_params = SearchParams::from_pairs(pairs);

    // Unknown search parameters. Per FHIR search error handling these may be
    // ignored only under lenient handling and only if that is reported; under
    // `Prefer: handling=strict` they are an error. Type-level search has always
    // done this (see [`crate::handlers::search`]); compartment search used to
    // hand the unrecognized name straight to the backend, where it matched
    // nothing while the self link still claimed the filter had been applied.
    //
    // Scope the registry read guard tightly so it doesn't span any await —
    // parking_lot guards aren't Send by default, which would make this async fn
    // !Send.
    let unknown = {
        let reg = state.storage().search_param_registry(tenant.context());
        let registry = reg.read();
        unknown_search_params(target_type, &search_params, &registry)
    };
    let ignored_params = resolve_unknown_params(unknown, &mut search_params, strict)?;
    if !ignored_params.is_empty() {
        debug!(
            target_type = %target_type,
            params = %ignored_params.join(", "),
            "Ignoring unknown search parameter(s) under lenient handling"
        );
    }

    // Convert REST params to persistence SearchQuery. Scope the registry read
    // guard tightly so it doesn't span any await.
    let mut query = {
        let reg = state.storage().search_param_registry(tenant.context());
        let registry = reg.read();
        build_search_query_for_version(target_type, &search_params, &registry, fhir_version)?
    };

    // Restrict to compartment members. A resource joins a compartment if it
    // references the compartment through ANY of the membership reference params
    // (e.g. AllergyIntolerance via `patient`, `recorder`, OR `asserter`), so we
    // pass all of them — not just the first — and the backend ORs them. This
    // avoids the under-inclusive "first param only" behaviour.
    query.compartment = Some(helios_persistence::types::CompartmentMembership {
        params: ref_params.iter().map(|s| s.to_string()).collect(),
        reference: compartment_ref,
    });
    compartment.confine_compartment_query(compartment_type, compartment_id, &mut query)?;

    // Clamp page size to the configured default/maximum.
    let count = query
        .count
        .map(|c| c as usize)
        .unwrap_or(state.default_page_size())
        .min(state.max_page_size());
    query.count = Some(count as u32);

    let mut query = resolve_out_of_band(state, tenant, chains, query, fhir_version).await?;
    let omitted_include_types = narrow_includes(state, tenant, chains, &mut query.includes);
    // Under `_contained` the matches are containers of any type.
    let containers = ContainerAccess::for_query(compartment, chains, fhir_version, &mut query);

    // Execute the search
    let mut result = state
        .storage()
        .search(tenant.context(), &query)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "Compartment search failed");
            RestError::from(e)
        })?;
    containers.confine(state, tenant, &mut result);

    // Resolve the includes the backend did not (only MongoDB resolves them
    // inline), confine them to the patient compartment, and take out the
    // #1061 truncation markers, re-emitted below as warnings.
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
    let self_link = build_compartment_search_url(
        &public_base,
        compartment_type,
        compartment_id,
        target_type,
        &search_params,
    );

    // Convert result to FHIR Bundle (moving, not cloning, each resource).
    let match_count = result.resources.len();
    let mut bundle = result.into_bundle_with_page_size(&public_base, &self_link, Some(count));
    crate::public_url::rewrite_bundle_full_urls(&mut bundle, |resource_type, id| {
        state.public_url_for_request(tenant, [resource_type, id])
    });

    debug!(
        compartment_type = %compartment_type,
        compartment_id = %compartment_id,
        target_type = %target_type,
        results = match_count,
        "Compartment search completed"
    );

    let mut bundle_json = bundle_to_json(bundle);
    // Report the parameters that were ignored under lenient handling. The self
    // link above already omits them; this names them explicitly, which is what
    // FHIR requires before a server may ignore a parameter at all.
    if !ignored_params.is_empty() {
        append_ignored_params_outcome(&mut bundle_json, &ignored_params);
    }
    append_truncation_outcomes(&mut bundle_json, &includes.truncation);
    append_omitted_types_outcome(&mut bundle_json, &omitted_include_types);

    Ok(bundle_json)
}

/// Searches across all resource types in a compartment.
///
/// Implements `GET [base]/[compartment-type]/[id]/*`: returns every resource
/// that is a member of the compartment, regardless of type. Membership is
/// resolved per type from the bundled FHIR `CompartmentDefinition`s (via
/// [`helios_fhir::get_compartment_params`]) — the same source the single-type
/// compartment search uses.
///
/// Each member type is searched independently and the matches are merged into a
/// single `searchset` Bundle. Query parameters are applied per type on a
/// best-effort basis: a type for which a parameter is not a valid search
/// parameter is skipped (it cannot match that constraint anyway).
///
/// # Pagination
///
/// Cross-type keyset pagination is not supported. Results are capped at the
/// effective page size (`_count`, clamped to the server maximum) and no
/// `next`/`previous` links are emitted. `_count` therefore acts as an overall
/// ceiling across all member types.
#[allow(clippy::too_many_arguments)]
async fn compartment_search_all<S>(
    state: &AppState<S>,
    compartment_type: &str,
    compartment_id: &str,
    tenant: &TenantExtractor,
    fhir_version: helios_fhir::FhirVersion,
    compartment: &PatientCompartment,
    chains: &ChainAccess,
    pairs: Vec<(String, String)>,
    strict: bool,
) -> RestResult<serde_json::Value>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    let compartment_ref = format!("{}/{}", compartment_type, compartment_id);
    // A parameter with no value is ignored, as in a type-level search (#1380).
    let pairs = crate::extractors::drop_empty_parameters(pairs);
    crate::extractors::check_search_request_size(&pairs)?;
    crate::handlers::search::validate_membership_params(&pairs, fhir_version)?;
    // `_type` picks which member types are searched; it is not a filter any
    // backend evaluates. Left in the per-type queries, SQLite refuses it as a
    // parameter it cannot build a condition for (#866), and other backends
    // ignored it and answered with every member type.
    let requested_types = requested_types(&pairs, fhir_version)?;
    let (type_pairs, other_pairs): (Vec<_>, Vec<_>) =
        pairs.into_iter().partition(|(name, _)| name == "_type");
    let mut search_params = SearchParams::from_pairs(other_pairs);

    // Member types of this compartment, resolved once: they decide both which
    // searches run below and which parameters count as unknown.
    let member_types: Vec<&'static str> =
        crate::fhir_types::get_resource_type_names_for_version(fhir_version)
            .iter()
            .copied()
            .filter(|target_type| {
                !helios_fhir::get_compartment_params(fhir_version, compartment_type, target_type)
                    .is_empty()
            })
            .filter(|target_type| {
                requested_types
                    .as_ref()
                    .is_none_or(|types| types.iter().any(|t| t == target_type))
            })
            .collect();

    // A parameter is unknown to an all-types compartment search only when NO
    // member type knows it. `code` is meaningless for Patient but valid for
    // Observation, and the per-type loop below already skips the member types
    // that cannot satisfy a parameter — rejecting on the first such type would
    // make `Patient/{id}/*?code=...` fail where `Patient/{id}/Observation` works.
    let unknown = {
        let reg = state.storage().search_param_registry(tenant.context());
        let registry = reg.read();
        let mut unknown_to_all: Option<Vec<String>> = None;
        for target_type in &member_types {
            let unknown_here = unknown_search_params(target_type, &search_params, &registry);
            match unknown_to_all.as_mut() {
                None => unknown_to_all = Some(unknown_here),
                Some(acc) => acc.retain(|name| unknown_here.contains(name)),
            }
            if unknown_to_all.as_ref().is_some_and(|acc| acc.is_empty()) {
                break;
            }
        }
        unknown_to_all.unwrap_or_default()
    };
    let ignored_params = resolve_unknown_params(unknown, &mut search_params, strict)?;
    if !ignored_params.is_empty() {
        debug!(
            compartment_type = %compartment_type,
            params = %ignored_params.join(", "),
            "Ignoring unknown search parameter(s) under lenient handling"
        );
    }

    // Effective overall page size, clamped to the server maximum.
    let count = search_params
        .count()
        .unwrap_or(state.default_page_size())
        .min(state.max_page_size());

    // Enumerate compartment member types and pre-build a SearchQuery for each,
    // restricted to the compartment. Building happens under the registry read
    // lock (no await); the lock is released before any search executes.
    //
    // A query that fails to build for one member type skips that type. One that
    // fails for *every* member type is not a filter some types cannot satisfy
    // but a malformed search — an unknown modifier, a `:[type]` qualifier that
    // is not a resource type of this FHIR version — and is answered with the
    // `400` a typed compartment search gives, not an empty bundle (#1366).
    let mut first_build_error: Option<RestError> = None;
    let mut confine_error: Option<RestError> = None;
    let queries: Vec<helios_persistence::types::SearchQuery> = {
        let reg = state.storage().search_param_registry(tenant.context());
        let registry = reg.read();
        member_types
            .iter()
            .filter_map(|target_type| {
                let ref_params = helios_fhir::get_compartment_params(
                    fhir_version,
                    compartment_type,
                    target_type,
                );

                // A parameter that is invalid for this member type means the type
                // cannot satisfy it — skip the type rather than failing the request.
                let mut query = match build_search_query_for_version(
                    target_type,
                    &search_params,
                    &registry,
                    fhir_version,
                ) {
                    Ok(q) => q,
                    Err(e) => {
                        debug!(
                            target_type = %target_type,
                            error = %e,
                            "Skipping compartment member type: query not applicable"
                        );
                        first_build_error.get_or_insert(e);
                        return None;
                    }
                };

                query.compartment = Some(helios_persistence::types::CompartmentMembership {
                    params: ref_params.iter().map(|s| s.to_string()).collect(),
                    reference: compartment_ref.clone(),
                });
                // No contained Patient is the launch patient, the only one a
                // patient/ scope reaches: the member type has no matches,
                // where a typed search of it is refused.
                if compartment.is_confined()
                    && query.resource_type == "Patient"
                    && query.contained != helios_persistence::types::ContainedMode::Off
                {
                    return None;
                }
                // Under a patient/ scope the Patient member type is pinned to
                // the launch patient: the compartment lists other patients
                // through `link`.
                if let Err(e) = compartment.confine_compartment_query(
                    compartment_type,
                    compartment_id,
                    &mut query,
                ) {
                    confine_error.get_or_insert(e);
                    return None;
                }
                // Cross-type paging is unsupported; cap each type at the overall
                // ceiling and drop any client cursor/offset.
                query.count = Some(count as u32);
                query.cursor = None;
                query.offset = None;
                Some(query)
            })
            .collect()
    };

    if let Some(e) = confine_error {
        return Err(e);
    }
    if queries.is_empty() {
        if let Some(e) = first_build_error {
            return Err(e);
        }
    }

    // Validate without resolving lists or chains. Even a zero-sized page must
    // refuse unsupported contained search and incompatible criteria before the
    // cap prevents any member-type search from executing.
    for query in &queries {
        validate_out_of_band(state.storage().supports_contained_search(), query)?;
    }

    // Run each member-type search, accumulating matches up to the page-size cap.
    let mut collected: Vec<helios_persistence::types::StoredResource> = Vec::new();
    for query in queries {
        if collected.len() >= count {
            break;
        }
        let mut query = resolve_out_of_band(state, tenant, chains, query, fhir_version).await?;
        // Under `_contained` each member type's matches are containers of
        // any type.
        let containers = ContainerAccess::for_query(compartment, chains, fhir_version, &mut query);
        let query = &query;
        match state.storage().search(tenant.context(), query).await {
            Ok(mut result) => {
                containers.retain(state, tenant, &mut result.resources.items);
                collected.extend(result.resources.items)
            }
            Err(e) => {
                tracing::warn!(
                    resource_type = %query.resource_type,
                    error = %e,
                    "Compartment all-types search failed for member type"
                );
                return Err(RestError::from(e));
            }
        }
    }
    collected.truncate(count);

    // Merge into a single searchset Bundle (no cross-type paging links).
    let page =
        helios_persistence::types::Page::new(collected, helios_persistence::types::PageInfo::end());
    let result = helios_persistence::core::SearchResult::new(page);

    let public_base = state.public_base_url_for_request(tenant);
    let self_link = build_compartment_search_url(
        &public_base,
        compartment_type,
        compartment_id,
        "*",
        &SearchParams::from_pairs(
            search_params
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .chain(type_pairs)
                .collect(),
        ),
    );
    let match_count = result.resources.len();
    let mut bundle = result.into_bundle(&public_base, &self_link);
    crate::public_url::rewrite_bundle_full_urls(&mut bundle, |resource_type, id| {
        state.public_url_for_request(tenant, [resource_type, id])
    });

    debug!(
        compartment_type = %compartment_type,
        compartment_id = %compartment_id,
        results = match_count,
        "Compartment all-types search completed"
    );

    let mut bundle_json = bundle_to_json(bundle);
    if !ignored_params.is_empty() {
        append_ignored_params_outcome(&mut bundle_json, &ignored_params);
    }

    Ok(bundle_json)
}

/// Applies the criteria a backend's `search()` does not: the ones the type
/// search handler resolves before it runs the query (#1407). A compartment
/// search used to skip all of this, so `Patient/1/Observation?_list=l1` and
/// `?_has:…` returned the whole compartment and `_contained` reached backends
/// that cannot answer it.
///
/// - `_contained=true|both` needs a backend that indexes contained resources
///   (501 otherwise), and cannot be combined with `_list`, `_has` or a chained
///   parameter, which select top-level resources (400, as in the type search).
/// - `_list`, `_has` and chained parameters are resolved into an `_id` filter,
///   each hop judged against the token ([`ChainAccess`], #2501), as is the
///   container a `_list` or `_in` names (#3070).
///   Unlike the type search this passes no terminology expander: a
///   terminology-backed modifier on a chain's terminal parameter is refused by
///   the resolver rather than expanded.
async fn resolve_out_of_band<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    chains: &ChainAccess,
    query: helios_persistence::types::SearchQuery,
    fhir_version: helios_fhir::FhirVersion,
) -> RestResult<helios_persistence::types::SearchQuery>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    validate_out_of_band(state.storage().supports_contained_search(), &query)?;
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
    let query = helios_persistence::search::resolve_list_with(
        state.storage(),
        tenant.context(),
        &query,
        membership_guard,
    )
    .await
    .map_err(RestError::from)?;
    let query = crate::handlers::search::resolve_membership(
        state.storage(),
        tenant.context(),
        query,
        fhir_version,
        membership_guard,
    )
    .await?;
    // Every hop of a chain or `_has` is judged against the token, as the
    // type search judges it (#2501).
    let hop_guard = chains.guard(fhir_version);
    let options = helios_persistence::search::ChainResolveOptions {
        hop_guard: hop_guard
            .as_ref()
            .map(|g| g as &dyn helios_persistence::search::ChainHopGuard),
        ..Default::default()
    };
    helios_persistence::search::resolve_chains_with(
        state.storage(),
        tenant.context(),
        &query,
        options,
    )
    .await
    .map_err(RestError::from)
}

/// Checks criteria that require no storage reads, including for wildcard pages
/// that do not execute a search. Resolution stays in `resolve_out_of_band`.
fn validate_out_of_band(
    supports_contained_search: bool,
    query: &helios_persistence::types::SearchQuery,
) -> RestResult<()> {
    if query.contained != helios_persistence::types::ContainedMode::Off {
        if !supports_contained_search {
            return Err(RestError::NotImplemented {
                feature: "'_contained' search is not supported by this storage backend".to_string(),
            });
        }
        let chained = query.parameters.iter().find(|p| !p.chain.is_empty());
        let refused = if !query.list.is_empty() {
            Some("_list".to_string())
        } else if helios_persistence::search::query_has_in(query) {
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

    Ok(())
}

/// The resource types a `_type` parameter of an all-types compartment search
/// restricts it to, or `None` without one. Repeated `_type` parameters and
/// comma-separated lists are unioned. A name that is not a resource type of
/// `fhir_version` is a `400`, as it is for `$everything`; a resource type that
/// is not a member of the compartment simply contributes no results.
fn requested_types(
    pairs: &[(String, String)],
    fhir_version: helios_fhir::FhirVersion,
) -> RestResult<Option<Vec<String>>> {
    let mut types: Option<Vec<String>> = None;
    for (_, value) in pairs.iter().filter(|(name, _)| name == "_type") {
        let types = types.get_or_insert_with(Vec::new);
        for t in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if !crate::fhir_types::is_valid_resource_type_for_version(t, fhir_version) {
                return Err(RestError::InvalidParameter {
                    param: "_type".to_string(),
                    message: format!("'{t}' is not a resource type in FHIR {fhir_version}"),
                });
            }
            if !types.iter().any(|x| x == t) {
                types.push(t.to_string());
            }
        }
    }
    Ok(types)
}

/// Applies FHIR unknown-parameter handling to a compartment search.
///
/// Under `Prefer: handling=strict` an unknown parameter is an error. Under
/// lenient handling it is dropped from `search_params` — so it reaches neither
/// the executed query nor the self link — and returned for the caller to report
/// as an `OperationOutcome` entry on the searchset.
fn resolve_unknown_params(
    unknown: Vec<String>,
    search_params: &mut SearchParams,
    strict: bool,
) -> RestResult<Vec<String>> {
    if unknown.is_empty() {
        return Ok(unknown);
    }
    if strict {
        return Err(RestError::InvalidParameter {
            param: unknown.join(", "),
            message: format!(
                "unknown search parameter(s) rejected under Prefer: handling=strict: {}",
                unknown.join(", ")
            ),
        });
    }
    let retained: Vec<(String, String)> = search_params
        .iter()
        .filter(|(name, _)| !unknown.contains(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    *search_params = SearchParams::from_pairs(retained);
    Ok(unknown)
}

/// Builds a compartment search URL.
fn build_compartment_search_url(
    base_url: &str,
    compartment_type: &str,
    compartment_id: &str,
    target_type: &str,
    params: &SearchParams,
) -> String {
    let query: String = params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    crate::public_url::PublicUrl::parse(base_url)
        .expect("request public base was built from validated configuration")
        .with_segments_and_query([compartment_type, compartment_id, target_type], &query)
}

/// Converts a SearchBundle to a serde_json::Value for response.
fn bundle_to_json(mut bundle: helios_persistence::types::SearchBundle) -> serde_json::Value {
    // Compartment search's own rendering never emitted `entry.search.score`,
    // while the shared one does. Only Elasticsearch ever populates a score, but
    // adopting the shared renderer should not change what a compartment search
    // returns on that backend, so drop them explicitly rather than silently
    // widening the response.
    for entry in &mut bundle.entry {
        if let Some(search) = entry.search.as_mut() {
            search.score = None;
        }
    }
    // Compartment search does not subset, so the resource passes through
    // untouched — and, unlike the local copy of this rendering it replaces, it
    // is moved into its entry rather than cloned.
    crate::responses::bundle::searchset_to_json(bundle, |resource| resource)
}

// URL encoding helper
mod urlencoding {
    pub fn encode(s: &str) -> String {
        url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helios_fhir::FhirVersion;

    #[test]
    fn test_get_compartment_params_patient_observation() {
        // Test that Patient compartment includes Observation with subject and performer params
        let params =
            helios_fhir::get_compartment_params(FhirVersion::default(), "Patient", "Observation");
        assert!(!params.is_empty());
        assert!(params.contains(&"subject"));
    }

    #[test]
    fn test_get_compartment_params_patient_immunization() {
        // Test that Patient compartment includes Immunization with patient param
        let params =
            helios_fhir::get_compartment_params(FhirVersion::default(), "Patient", "Immunization");
        assert!(!params.is_empty());
        assert!(params.contains(&"patient"));
    }

    #[test]
    fn test_get_compartment_params_encounter_procedure() {
        // Test that Encounter compartment includes Procedure with encounter param
        let params =
            helios_fhir::get_compartment_params(FhirVersion::default(), "Encounter", "Procedure");
        assert!(!params.is_empty());
        assert!(params.contains(&"encounter"));
    }

    #[test]
    fn test_get_compartment_params_unknown() {
        // Test that unknown resource types return an empty slice
        let params =
            helios_fhir::get_compartment_params(FhirVersion::default(), "Patient", "UnknownType");
        assert!(params.is_empty());
    }

    #[test]
    fn test_get_compartment_params_multiple() {
        // Test that some resources have multiple compartment params
        // AllergyIntolerance in Patient compartment has: patient, recorder, asserter
        let params = helios_fhir::get_compartment_params(
            FhirVersion::default(),
            "Patient",
            "AllergyIntolerance",
        );
        assert!(
            params.len() >= 2,
            "Expected multiple params for AllergyIntolerance"
        );
        assert!(params.contains(&"patient"));
    }

    #[test]
    fn test_build_compartment_search_url_no_params() {
        let url = build_compartment_search_url(
            "http://example.com/fhir",
            "Patient",
            "123",
            "Observation",
            &SearchParams::from_pairs(vec![]),
        );
        assert_eq!(url, "http://example.com/fhir/Patient/123/Observation");
    }

    #[test]
    fn test_build_compartment_search_url_with_params() {
        let params = SearchParams::from_pairs(vec![("code".to_string(), "8867-4".to_string())]);

        let url = build_compartment_search_url(
            "http://example.com/fhir",
            "Patient",
            "123",
            "Observation",
            &params,
        );

        assert!(url.starts_with("http://example.com/fhir/Patient/123/Observation?"));
        assert!(url.contains("code=8867-4"));
    }
}
