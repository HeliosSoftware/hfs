//! Update interaction handler.
//!
//! Implements the FHIR [update interaction](https://hl7.org/fhir/http.html#update):
//! `PUT [base]/[type]/[id]`

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use helios_persistence::core::{ConditionalStorage, ResourceStorage, SearchProvider, WriteKind};
use helios_persistence::error::{ResourceError, StorageError};
use tracing::debug;

use crate::error::{RestError, RestResult};
use crate::extractors::{FhirResource, FhirVersionExtractor, TenantExtractor};
use crate::fhir_types::admit_resource_type;
use crate::handlers::extract_patient_from_resource;
use crate::middleware::conditional::ConditionalHeaders;
use crate::middleware::content_type::{FhirFormat, negotiate_format};
use crate::middleware::prefer::PreferHeader;
use crate::patient_compartment::PatientCompartment;
use crate::responses::format_resource_response;
use crate::responses::headers::ResourceHeaders;
use crate::state::AppState;

/// Handler for the update interaction.
///
/// Updates an existing resource, or creates it if it doesn't exist (upsert).
///
/// # HTTP Request
///
/// `PUT [base]/[type]/[id]`
///
/// # Headers
///
/// - `Content-Type` - Must be application/fhir+json or application/fhir+xml
/// - `If-Match` - Optimistic locking (ETag of current version)
/// - `Prefer` - Response preference
///
/// # Response
///
/// - `200 OK` - Resource updated successfully
/// - `201 Created` - Resource created (upsert)
/// - `400 Bad Request` - Invalid resource
/// - `405 Method Not Allowed` - No current resource to update, and
///   `HFS_UPDATE_CREATE` does not let a `PUT` create this type (#3611)
/// - `409 Conflict` - Version conflict (concurrent modification)
/// - `412 Precondition Failed` - If-Match condition not met
///
/// # Example
///
/// ```http
/// PUT /Patient/123 HTTP/1.1
/// Host: fhir.example.com
/// Content-Type: application/fhir+json
/// If-Match: W/"1"
///
/// {"resourceType": "Patient", "id": "123", "name": [{"family": "Smith"}]}
/// ```
#[allow(clippy::too_many_arguments)]
pub async fn update_handler<S>(
    State(state): State<AppState<S>>,
    Path((resource_type, id)): Path<(String, String)>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    compartment: PatientCompartment,
    principal: Option<axum::Extension<helios_auth::Principal>>,
    conditional: ConditionalHeaders,
    prefer: PreferHeader,
    req_headers: HeaderMap,
    FhirResource(mut resource): FhirResource,
) -> RestResult<Response>
where
    S: ResourceStorage + ConditionalStorage + SearchProvider + Send + Sync + 'static,
{
    // Determine FHIR version from header or use server default
    let fhir_version = version.storage_version_or(state.config().default_fhir_version);

    admit_resource_type(&resource_type, &resource, fhir_version)?;
    super::subscription_authority::admit_write(
        &state,
        &tenant,
        fhir_version,
        &resource_type,
        &resource,
        principal.as_ref().map(|p| &p.0),
    )?;

    // A `patient/` scope updates inside the launch patient's compartment only
    // (#1618). Both ends are checked: the submitted payload must stay in the
    // compartment, and the resource being replaced must already be in it —
    // otherwise another patient's resource could be overwritten by one that
    // names the launch patient. A deleted resource has no current payload to
    // prove membership with, so it cannot be restored under this grant; it is
    // refused like a live one outside the compartment (#3643).
    if compartment.is_confined() {
        let registry = || state.storage().search_param_registry(tenant.context());
        compartment.assert_member(registry, fhir_version, &resource, "update")?;
        match state
            .storage()
            .read(tenant.context(), &resource_type, &id)
            .await
        {
            Ok(Some(existing)) => compartment.assert_member(
                registry,
                existing.fhir_version(),
                existing.content(),
                "update",
            )?,
            Ok(None) => {}
            Err(e) => return Err(compartment.current_state_error(e, "update")),
        }
    }

    // AuditEvent resources are immutable — block write operations
    if resource_type == "AuditEvent" {
        return Err(RestError::MethodNotAllowed {
            method: "PUT".to_string(),
            resource_type: resource_type.to_string(),
        });
    }

    // Negotiate response format from Accept header
    let negotiated = negotiate_format(&req_headers, None);

    debug!(
        resource_type = %resource_type,
        id = %id,
        tenant = %tenant.tenant_id(),
        fhir_version = %fhir_version,
        if_match = ?conditional.if_match_tags(),
        "Processing update request"
    );

    match resource.get("id") {
        None => {
            return Err(RestError::MissingElement {
                message: format!(
                    "PUT {resource_type}/{id} requires the resource body to carry an id matching the URL; it has none"
                ),
            });
        }
        Some(body_id) => match body_id.as_str() {
            None => {
                return Err(RestError::InvalidElementValue {
                    message: format!(
                        "PUT {resource_type}/{id} requires the resource body id to be a string matching the URL"
                    ),
                });
            }
            Some(body_id) if body_id != id => {
                return Err(RestError::BadRequest {
                    message: format!("Resource ID in body ({body_id}) does not match URL ({id})"),
                });
            }
            Some(_) => {}
        },
    }

    // Check if If-Match is required
    if state.require_if_match() && !conditional.has_if_match() {
        return Err(RestError::PreconditionFailed {
            message: "If-Match header is required for updates".to_string(),
        });
    }

    // Empty-element cleanup (#2554) and write-path validation
    // (HFS_VALIDATION_MODE: off | log | enforce).
    state
        .validation()
        .prepare_write(
            tenant.tenant_id(),
            fhir_version,
            &resource_type,
            &mut resource,
        )
        .await?;
    super::subscription_activation::apply_to_update(
        &state,
        tenant.context(),
        fhir_version,
        &resource_type,
        &id,
        &mut resource,
    )
    .await;

    // #1014: an unknown ViewDefinition.resource is rejected on every write.
    super::sof::reject_unknown_view_definition_resource(&resource_type, &resource)?;

    // #3609: under `HFS_REFERENCE_POLICY`, every literal reference resolves
    // in this tenant.
    crate::reference_integrity::check_write(
        &state,
        &tenant,
        principal.as_ref().map(|p| &p.0),
        &resource_type,
        Some(&id),
        &resource,
    )
    .await?;

    // #1824: a SQLQuery/SQLView Library's ValueSet/ConceptMap dependencies
    // are expanded by the terminology server before anything is stored.
    let terminology = super::sof::terminology::prepare_library_write(
        &state,
        tenant.context(),
        &resource_type,
        &resource,
    )
    .await?;

    // Handle the If-Match precondition (RFC 9110 §13.1.1).
    //
    // `If-Match` is a comma-separated list and is satisfied when ANY listed tag
    // matches; comparing the field value as one string made every multi-valued
    // header a permanent 412 (issue #311). A malformed value is a *failed*
    // precondition, not an absent one — degrading it to "no precondition" would
    // turn a guarded update into an unconditional overwrite.
    //
    // `*` asserts that a current representation exists, so it does NOT license
    // an update-as-create: with no existing resource (or a deleted one, which
    // has no current representation) it fails like any other tag.
    //
    // Parsed before storage is touched, as `delete_handler` already does: a
    // malformed value is rejected without costing a round trip and cannot be
    // used as a probe.
    let if_match = conditional
        .if_match_tags()
        .map_err(|e| RestError::PreconditionFailed {
            message: format!("Malformed If-Match header: {e}"),
        })?;

    // Perform the update (or create).
    //
    // This handler used to read the resource unconditionally and then call
    // `create_or_update`, which reads it *again* to decide between update,
    // create and restore. Two reads of the same row, one per layer, on every
    // `PUT`. `patch_handler` has always done it the other way round — read
    // once, hand the row to `update` — and this brings `PUT` into line.
    //
    // The two branches below are not an optimisation of one path; they are two
    // genuinely different requests:
    //
    // * **No `If-Match`.** `EntityTagPrecondition::Absent` is satisfied by
    //   *everything* (`preconditions.rs`), so the read this handler did could
    //   not change the outcome by construction: `current_version` was computed
    //   and then compared against a precondition that returns `true` without
    //   looking at it. Nothing else in this function consulted `existing`. So
    //   the read is dropped outright and `create_or_update` does the single
    //   read it was always going to do. Last-writer-wins is preserved exactly:
    //   the decision is still made from the row `create_or_update` reads, at
    //   the same instant it read it before.
    //
    // * **`If-Match` present.** The read has to happen here, because the
    //   precondition is evaluated here. Handing the row it produced to `update`
    //   — rather than throwing it away and letting `create_or_update` fetch its
    //   own — removes the second read *and closes a lost update*:
    //
    //     handler reads v1 → `If-Match: W/"1"` is satisfied → a concurrent
    //     writer commits v2 → `create_or_update` reads v2 → `update` compares
    //     and swaps against v2, succeeds, and returns 200.
    //
    //   The client asked to write only if the resource was still v1; it was
    //   not, and its write silently overwrote v2 anyway. Passing the row the
    //   precondition was actually evaluated against makes the compare-and-swap
    //   in `update` test *that* version, so the race now ends in
    //   `VersionConflict` → 409 instead of a lost update. The window does not
    //   move; it is the same read-to-write gap, minus one round trip inside it.
    //
    //   Two consequences of that, stated rather than hidden. A racing writer
    //   that lands between the read and the write now yields 409 where the old
    //   code returned 200 — that is the bug being fixed, not a regression. And
    //   if the row is *soft-deleted* in that same window, the answer is 404
    //   (`update`'s CAS matches no live row) rather than the old 201 from
    //   `create_or_update`'s restore path: a client that conditioned its write
    //   on a specific live version should not silently resurrect a tombstone.
    //
    //   A satisfied *present* precondition implies a current representation
    //   — `Any` requires `current_version.is_some()` and `Tags` cannot match
    //   `None` — so `existing` is `Some` on that path. The `None` arm is
    //   unreachable and defers to the generic path rather than panicking.
    //
    // `Gone` is mapped to `None` exactly as before: a deleted resource is
    // brought back to life by a subsequent update
    // (https://hl7.org/fhir/http.html#delete), so it is not an error — it means
    // there is no current version to match `If-Match` against, and (on the
    // no-precondition path) the storage layer restores the resource on write.
    let (stored, created) = if if_match.is_present() {
        let existing = match state
            .storage()
            .read(tenant.context(), &resource_type, &id)
            .await
        {
            Ok(existing) => existing,
            Err(StorageError::Resource(ResourceError::Gone { .. })) => None,
            Err(e) => return Err(e.into()),
        };

        let current_version = existing.as_ref().map(|stored| stored.version_id());
        if !if_match.if_match_satisfied(current_version) {
            let message = match current_version {
                Some(current) => format!(
                    "If-Match precondition failed: no supplied entity-tag matches the current version W/\"{current}\""
                ),
                None => {
                    "If-Match precondition failed: the resource has no current version to match"
                        .to_string()
                }
            };
            return Err(RestError::PreconditionFailed { message });
        }

        match existing {
            Some(current) => (
                state
                    .storage()
                    .update(tenant.context(), &current, resource)
                    .await?,
                false,
            ),
            None => {
                state
                    .storage()
                    .create_or_update(
                        tenant.context(),
                        &resource_type,
                        &id,
                        resource,
                        fhir_version,
                    )
                    .await?
            }
        }
    } else if !state.allows_update_create(&resource_type) {
        // Only the server assigns ids for this type (`HFS_UPDATE_CREATE`,
        // #3611): the write may replace a current resource and nothing else.
        (
            update_existing_only(&state, tenant.context(), &resource_type, &id, resource).await?,
            false,
        )
    } else {
        state
            .storage()
            .create_or_update(
                tenant.context(),
                &resource_type,
                &id,
                resource,
                fhir_version,
            )
            .await?
    };
    super::sof::terminology::commit_library_write(
        &state,
        tenant.context(),
        stored.id(),
        terminology,
    )
    .await;
    super::subscription_authority::record_writer(
        &state,
        tenant.context(),
        &resource_type,
        stored.id(),
        principal.as_ref().map(|p| &p.0),
    )
    .await;
    // A create — including the restore of a deleted resource, which storage
    // reports as created — adds a live resource; a plain update does not.
    super::write_event::report(
        &state,
        tenant.context(),
        fhir_version,
        &resource_type,
        i64::from(created),
        Some(super::write_event::stored_notice(
            super::write_event::upsert_kind(created),
            &stored,
        )),
    );

    // Stored StructureDefinitions feed the tenant's profile registry.
    if resource_type == "StructureDefinition" {
        state.validation().upsert_stored_profile(
            tenant.tenant_id(),
            fhir_version,
            stored.content(),
        );
    }

    let headers = ResourceHeaders::from_stored(&stored, &state);
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };

    debug!(
        resource_type = %resource_type,
        id = %id,
        version = %stored.version_id(),
        created = created,
        "Resource updated"
    );

    let location = created.then(|| state.location_for_request(&tenant, &stored));
    build_update_response(
        status,
        &stored,
        headers,
        location.as_deref(),
        created,
        &prefer,
        negotiated.format,
    )
    .map(|mut response| {
        response
            .extensions_mut()
            .insert(helios_audit::AuditResponseContext {
                resource_type: Some(resource_type.clone()),
                resource_id: Some(stored.id().to_string()),
                patient_reference: extract_patient_from_resource(&resource_type, stored.content()),
            });
        response
    })
}

/// Conditional update handler.
///
/// Updates a resource based on search criteria instead of ID.
///
/// # HTTP Request
///
/// `PUT [base]/[type]?[search-params]`
///
/// # `If-Match`
///
/// Honoured (#1381): once the criteria resolve to exactly one resource, the
/// update proceeds only if a supplied entity-tag matches that resource's
/// current version, and answers `412 Precondition Failed` otherwise — a
/// malformed value included. With **no match** the request would fall through
/// to a create; a precondition naming a version cannot hold for a resource that
/// does not exist (RFC 9110 §13.1.1), so that is `412` too and nothing is
/// created, exactly as `PUT [type]/[id]` with `If-Match` refuses to create.
/// `If-None-Match` and `If-Modified-Since` are not consulted.
#[allow(clippy::too_many_arguments)]
pub async fn conditional_update_handler<S>(
    State(state): State<AppState<S>>,
    Path(resource_type): Path<String>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    principal: Option<axum::Extension<helios_auth::Principal>>,
    conditional: ConditionalHeaders,
    prefer: PreferHeader,
    req_headers: HeaderMap,
    FhirResource(mut resource): FhirResource,
) -> RestResult<Response>
where
    S: ResourceStorage + ConditionalStorage + SearchProvider + Send + Sync + 'static,
{
    super::conditional_support::require_update(state.storage())?;

    // Determine FHIR version from header or use server default
    let fhir_version = version.storage_version_or(state.config().default_fhir_version);

    admit_resource_type(&resource_type, &resource, fhir_version)?;
    super::subscription_authority::admit_write(
        &state,
        &tenant,
        fhir_version,
        &resource_type,
        &resource,
        principal.as_ref().map(|p| &p.0),
    )?;
    super::conditional_support::require_search_grant(
        principal.as_ref().map(|p| &p.0),
        &resource_type,
        helios_persistence::core::ConditionalInteraction::Update,
        None,
    )?;

    if resource_type == "AuditEvent" {
        return Err(RestError::MethodNotAllowed {
            method: "PUT".to_string(),
            resource_type: resource_type.to_string(),
        });
    }

    // Negotiate response format from Accept header
    let negotiated = negotiate_format(&req_headers, None);

    // The raw query, handed over as written. A `HashMap` of it keeps only the
    // last occurrence of a repeated parameter, which FHIR ANDs
    // (`date=ge…&date=le…`), so the write matched more than it named (#1321);
    // and re-joining decoded pairs turns a decoded `&` or `=` inside a value
    // into a pair boundary (#1322). The shared criteria builder splits, then
    // decodes, once.
    let search_params = raw_query.unwrap_or_default();

    debug!(
        resource_type = %resource_type,
        search_params = %search_params,
        tenant = %tenant.tenant_id(),
        fhir_version = %fhir_version,
        "Processing conditional update request"
    );

    // Empty-element cleanup (#2554) and write-path validation
    // (HFS_VALIDATION_MODE: off | log | enforce).
    state
        .validation()
        .prepare_write(
            tenant.tenant_id(),
            fhir_version,
            &resource_type,
            &mut resource,
        )
        .await?;
    super::subscription_activation::apply(
        &state,
        fhir_version,
        &resource_type,
        &mut resource,
        None,
    );

    // #1014: an unknown ViewDefinition.resource is rejected on every write.
    super::sof::reject_unknown_view_definition_resource(&resource_type, &resource)?;

    // #3609: under `HFS_REFERENCE_POLICY`, every literal reference resolves
    // in this tenant.
    crate::reference_integrity::check_write(
        &state,
        &tenant,
        principal.as_ref().map(|p| &p.0),
        &resource_type,
        resource.get("id").and_then(|id| id.as_str()),
        &resource,
    )
    .await?;

    // #1824: a SQLQuery/SQLView Library's ValueSet/ConceptMap dependencies
    // are expanded by the terminology server before anything is stored.
    let terminology = super::sof::terminology::prepare_library_write(
        &state,
        tenant.context(),
        &resource_type,
        &resource,
    )
    .await?;

    // `If-Match` is honoured, not ignored (#1381). It is evaluated by the
    // backend, against the one resource the criteria resolve to and ahead of
    // the compare-and-swap that writes it — this handler never holds that row.
    let if_match = conditional_if_match(&conditional)?;

    let upsert = conditional_update_may_create(&state, &resource_type, &resource);
    let result = state
        .storage()
        .conditional_update(
            tenant.context(),
            &resource_type,
            resource,
            &search_params,
            upsert,
            fhir_version,
            if_match,
        )
        .await
        .map_err(|e| conditional_write_error(e, &resource_type))?;

    use helios_persistence::core::ConditionalUpdateResult;
    if let ConditionalUpdateResult::Updated(stored) | ConditionalUpdateResult::Created(stored) =
        &result
    {
        super::sof::terminology::commit_library_write(
            &state,
            tenant.context(),
            stored.id(),
            terminology,
        )
        .await;
        super::subscription_authority::record_writer(
            &state,
            tenant.context(),
            &resource_type,
            stored.id(),
            principal.as_ref().map(|p| &p.0),
        )
        .await;
    }
    match result {
        ConditionalUpdateResult::Updated(stored) => {
            // Announced like the unconditional update (#862).
            super::write_event::report(
                &state,
                tenant.context(),
                fhir_version,
                &resource_type,
                0,
                Some(super::write_event::stored_notice(
                    WriteKind::Update,
                    &stored,
                )),
            );
            let headers = ResourceHeaders::from_stored(&stored, &state);
            build_update_response(
                StatusCode::OK,
                &stored,
                headers,
                None,
                false,
                &prefer,
                negotiated.format,
            )
            .map(|mut response| {
                response
                    .extensions_mut()
                    .insert(helios_audit::AuditResponseContext {
                        resource_type: Some(resource_type.clone()),
                        resource_id: Some(stored.id().to_string()),
                        patient_reference: extract_patient_from_resource(
                            &resource_type,
                            stored.content(),
                        ),
                    });
                response
            })
        }
        ConditionalUpdateResult::Created(stored) => {
            // The upsert created: announced as a create (#862).
            super::write_event::report(
                &state,
                tenant.context(),
                fhir_version,
                &resource_type,
                1,
                Some(super::write_event::stored_notice(
                    WriteKind::Create,
                    &stored,
                )),
            );
            let headers = ResourceHeaders::from_stored(&stored, &state);
            let location = state.location_for_request(&tenant, &stored);
            build_update_response(
                StatusCode::CREATED,
                &stored,
                headers,
                Some(&location),
                true,
                &prefer,
                negotiated.format,
            )
            .map(|mut response| {
                response
                    .extensions_mut()
                    .insert(helios_audit::AuditResponseContext {
                        resource_type: Some(resource_type.clone()),
                        resource_id: Some(stored.id().to_string()),
                        patient_reference: extract_patient_from_resource(
                            &resource_type,
                            stored.content(),
                        ),
                    });
                response
            })
        }
        // Only reached without upsert: the body named an id this deployment
        // does not let a client assign (#3611).
        ConditionalUpdateResult::NoMatch => Err(RestError::UpdateCreateNotAllowed {
            target: format!("{resource_type}?{search_params}"),
        }),
        ConditionalUpdateResult::MultipleMatches(count) => Err(RestError::MultipleMatches {
            operation: "update".to_string(),
            count,
        }),
    }
}

/// Whether a conditional update whose criteria match nothing may create.
///
/// With no match and no id in the body the server creates the resource and
/// assigns its id, which is a plain create. With an id in the body FHIR
/// treats it as an update as create, under the client's id, "or rejects it, if
/// it does not support Update as Create"
/// (<https://hl7.org/fhir/R5/http.html#cond-update>) — so that one case follows
/// `HFS_UPDATE_CREATE` (#3611).
pub(super) fn conditional_update_may_create<S: ResourceStorage>(
    state: &AppState<S>,
    resource_type: &str,
    resource: &serde_json::Value,
) -> bool {
    let names_an_id = resource
        .get("id")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.is_empty());
    !names_an_id || state.allows_update_create(resource_type)
}

/// Replaces the current resource at `[type]/[id]`, and never creates one.
///
/// The `PUT` of a type whose ids only the server assigns (`HFS_UPDATE_CREATE`,
/// #3611). An id that was never stored and a deleted resource are answered
/// alike, `405`: neither has a current resource, and restoring a deleted one
/// is a create under an id the client chose to reuse.
///
/// `create_or_update` cannot be asked to do this — it decides between update,
/// create and restore itself — so the row is read here and handed to `update`,
/// whose compare-and-swap writes only over the version that was read. That
/// keeps the refusal honest under a race: a delete landing after the read
/// makes `update` find no live row, which is the same `405`, never a restore.
///
/// A concurrent *update* landing in that window is a version conflict, which
/// an unconditional `PUT` must not report: without `If-Match` the last writer
/// wins. So the read and write are retried against the newer version, a
/// bounded number of times; a `PUT` still losing after that answers the `409`
/// the conflict maps to.
pub(super) async fn update_existing_only<S>(
    state: &AppState<S>,
    tenant: &helios_persistence::tenant::TenantContext,
    resource_type: &str,
    id: &str,
    resource: serde_json::Value,
) -> RestResult<helios_persistence::types::StoredResource>
where
    S: ResourceStorage + Send + Sync,
{
    use helios_persistence::error::ConcurrencyError;

    const ATTEMPTS: usize = 4;
    let refused = || RestError::UpdateCreateNotAllowed {
        target: format!("{resource_type}/{id}"),
    };

    let mut attempt = 1;
    loop {
        let current = match state.storage().read(tenant, resource_type, id).await {
            Ok(Some(current)) => current,
            Ok(None) | Err(StorageError::Resource(ResourceError::Gone { .. })) => {
                return Err(refused());
            }
            Err(e) => return Err(e.into()),
        };
        match state
            .storage()
            .update(tenant, &current, resource.clone())
            .await
        {
            Ok(stored) => return Ok(stored),
            Err(StorageError::Concurrency(ConcurrencyError::VersionConflict { .. }))
                if attempt < ATTEMPTS =>
            {
                attempt += 1;
            }
            // Deleted between the read and the write.
            Err(StorageError::Resource(
                ResourceError::NotFound { .. } | ResourceError::Gone { .. },
            )) => return Err(refused()),
            Err(e) => return Err(e.into()),
        }
    }
}

/// The `If-Match` precondition of a conditional interaction (`PUT`, `PATCH`,
/// `DELETE [type]?[criteria]`), parsed before storage is touched.
///
/// A malformed value is a *failed* precondition — `412`, as on the instance
/// endpoints — never an absent one: degrading it would turn a guarded write
/// into an unconditional one.
pub(super) fn conditional_if_match(
    conditional: &ConditionalHeaders,
) -> RestResult<&helios_persistence::core::EntityTagPrecondition> {
    conditional
        .if_match_tags()
        .map_err(|e| RestError::PreconditionFailed {
            message: format!("Malformed If-Match header: {e}"),
        })
}

/// Renders a conditional write's storage error, wording the failed `If-Match`
/// for a resource the client named by criteria rather than by id.
///
/// The generic mapping says "Resource [type]/[id] was modified", which is
/// wrong when nothing matched (there is no id) and discloses the resolved id
/// and nothing else useful when something did. The current version is left out
/// for the reason `delete_handler` gives: a delete-only principal reaches this.
pub(super) fn conditional_write_error(err: StorageError, resource_type: &str) -> RestError {
    use helios_persistence::error::ConcurrencyError;
    match err {
        StorageError::Concurrency(ConcurrencyError::OptimisticLockFailure { id, .. }) => {
            let message = if id.is_empty() {
                format!(
                    "If-Match precondition failed: the criteria matched no {resource_type}, so \
                     there is no current version to match. Nothing was written"
                )
            } else {
                format!(
                    "If-Match precondition failed: no supplied entity-tag matches the current \
                     version of the {resource_type} the criteria selected. Nothing was written"
                )
            };
            RestError::PreconditionFailed { message }
        }
        other => other.into(),
    }
}

/// Builds the response for a successful update.
fn build_update_response(
    status: StatusCode,
    stored: &helios_persistence::types::StoredResource,
    headers: ResourceHeaders,
    location: Option<&str>,
    created: bool,
    prefer: &PreferHeader,
    format: FhirFormat,
) -> RestResult<Response> {
    let mut header_map = headers.to_header_map();

    if let Some(location) = location {
        header_map.insert(header::LOCATION, location.parse().unwrap());
    }

    match prefer.return_preference() {
        Some("minimal") => Ok((status, header_map).into_response()),
        Some("OperationOutcome") => {
            let action = if created { "created" } else { "updated" };
            let outcome = serde_json::json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "information",
                    "code": "informational",
                    "details": {
                        "text": format!("Resource {}: {}/{}", action, stored.resource_type(), stored.id())
                    }
                }]
            });
            format_resource_response(status, header_map, &outcome, format)
        }
        _ => format_resource_response(status, header_map, &stored.content_with_meta(), format),
    }
}
