//! Create interaction handler.
//!
//! Implements the FHIR [create interaction](https://hl7.org/fhir/http.html#create):
//! `POST [base]/[type]`

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use helios_persistence::core::{ConditionalStorage, ResourceStorage, SearchProvider, WriteKind};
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

/// Handler for the create interaction.
///
/// Creates a new resource. The server assigns the resource ID.
///
/// # HTTP Request
///
/// `POST [base]/[type]`
///
/// # Headers
///
/// - `Content-Type` - Must be application/fhir+json or application/fhir+xml
/// - `If-None-Exist` - Conditional create search parameters
/// - `Prefer` - Response preference (return=minimal, return=representation, return=OperationOutcome)
///
/// # Response
///
/// - `201 Created` - Resource created successfully
/// - `200 OK` - Conditional create matched existing resource
/// - `400 Bad Request` - Invalid resource
/// - `412 Precondition Failed` - Conditional create matched multiple resources
///
/// # Example
///
/// ```http
/// POST /Patient HTTP/1.1
/// Host: fhir.example.com
/// Content-Type: application/fhir+json
/// Prefer: return=representation
///
/// {"resourceType": "Patient", "name": [{"family": "Smith"}]}
/// ```
#[allow(clippy::too_many_arguments)]
pub async fn create_handler<S>(
    State(state): State<AppState<S>>,
    Path(resource_type): Path<String>,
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

    // A `patient/` scope creates inside the launch patient's compartment only
    // (#1618): the submitted payload must reference the launch patient through
    // a compartment parameter. A conditional create is refused outright — its
    // `If-None-Exist` match could be another patient's resource, which the
    // response would then disclose.
    if compartment.is_confined() {
        if conditional.if_none_exist().is_some() {
            return Err(compartment.outside_compartment(
                "a conditional create is not available under a patient/ scope: the If-None-Exist match cannot be confined to the launch patient's compartment".to_string(),
            ));
        }
        compartment.assert_member(
            || state.storage().search_param_registry(tenant.context()),
            fhir_version,
            &resource,
            "create",
        )?;
    }

    if conditional.if_none_exist().is_some() {
        super::conditional_support::require_search_grant(
            principal.as_ref().map(|p| &p.0),
            &resource_type,
            helios_persistence::core::ConditionalInteraction::Create,
            None,
        )?;
    }

    // AuditEvent resources are immutable — block write operations
    if resource_type == "AuditEvent" {
        return Err(RestError::MethodNotAllowed {
            method: "POST".to_string(),
            resource_type: resource_type.to_string(),
        });
    }

    // Negotiate response format from Accept header
    let negotiated = negotiate_format(&req_headers, None);

    debug!(
        resource_type = %resource_type,
        tenant = %tenant.tenant_id(),
        fhir_version = %fhir_version,
        conditional = ?conditional.if_none_exist(),
        "Processing create request"
    );

    // Per http.html#create "the server ignores the id provided in the
    // resource" — a create always assigns a fresh server id. Honoring a
    // client id made a second POST of the same document answer 409, which
    // broke standard transaction ingestion of bundles that repeat shared
    // resources (#647). Internal callers that rely on caller-supplied ids
    // for idempotency (spec seeding) go straight to storage, not through
    // this handler.
    if let Some(obj) = resource.as_object_mut() {
        obj.remove("id");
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
    // in this tenant. A create has no id of its own to refer to.
    crate::reference_integrity::check_write(
        &state,
        &tenant,
        principal.as_ref().map(|p| &p.0),
        &resource_type,
        None,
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

    // Check for conditional create
    if let Some(search_params) = conditional.if_none_exist() {
        super::conditional_support::require_create(state.storage())?;
        debug!(search_params = %search_params, "Processing conditional create");

        let result = state
            .storage()
            .conditional_create(
                tenant.context(),
                &resource_type,
                resource,
                search_params,
                fhir_version,
            )
            .await?;

        use helios_persistence::core::ConditionalCreateResult;
        return match result {
            ConditionalCreateResult::Created(stored) => {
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
                // A conditional create that created announces like the
                // unconditional one (#862). The `Exists` arm below wrote
                // nothing and reports nothing.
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
                // Stored StructureDefinitions feed the tenant's profile
                // registry.
                if resource_type == "StructureDefinition" {
                    state.validation().upsert_stored_profile(
                        tenant.tenant_id(),
                        fhir_version,
                        stored.content(),
                    );
                }
                let headers = ResourceHeaders::from_stored(&stored, &state);
                let location = state.location_for_request(&tenant, &stored);

                debug!(
                    resource_type = %resource_type,
                    id = %stored.id(),
                    "Resource created (conditional)"
                );

                build_create_response(
                    StatusCode::CREATED,
                    &stored,
                    headers,
                    &location,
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
            ConditionalCreateResult::Exists(stored) => {
                let headers = ResourceHeaders::from_stored(&stored, &state);
                // R5 http.html#ccreate, one match: "returns 200 OK, with
                // headers and body populated as they would have been if a
                // create had actually occurred. (i.e. ... location and etag
                // headers set, etc.)" — so the match's `Location`, as the
                // batch arm's `ifNoneExist` match already answers it.
                let location = state.location_for_request(&tenant, &stored);

                debug!(
                    resource_type = %resource_type,
                    id = %stored.id(),
                    "Existing resource matched conditional create"
                );

                // Return 200 OK with the existing resource
                build_existing_response(&stored, headers, &location, &prefer, negotiated.format)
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
            ConditionalCreateResult::MultipleMatches(count) => Err(RestError::MultipleMatches {
                operation: "create".to_string(),
                count,
            }),
        };
    }

    // Standard create
    let stored = state
        .storage()
        .create(tenant.context(), &resource_type, resource, fhir_version)
        .await?;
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

    // Stored StructureDefinitions feed the tenant's profile registry.
    if resource_type == "StructureDefinition" {
        state.validation().upsert_stored_profile(
            tenant.tenant_id(),
            fhir_version,
            stored.content(),
        );
    }

    let headers = ResourceHeaders::from_stored(&stored, &state);
    let location = state.location_for_request(&tenant, &stored);

    debug!(
        resource_type = %resource_type,
        id = %stored.id(),
        "Resource created"
    );

    build_create_response(
        StatusCode::CREATED,
        &stored,
        headers,
        &location,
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

/// Builds the response for a successful create.
fn build_create_response(
    status: StatusCode,
    stored: &helios_persistence::types::StoredResource,
    headers: ResourceHeaders,
    location: &str,
    prefer: &PreferHeader,
    format: FhirFormat,
) -> RestResult<Response> {
    let mut header_map = headers.to_header_map();
    header_map.insert(header::LOCATION, location.parse().unwrap());

    match prefer.return_preference() {
        Some("minimal") => Ok((status, header_map).into_response()),
        Some("OperationOutcome") => {
            let outcome = serde_json::json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "information",
                    "code": "informational",
                    "details": {
                        "text": format!("Resource created: {}", location)
                    }
                }]
            });
            format_resource_response(status, header_map, &outcome, format)
        }
        _ => {
            // Default: return=representation
            format_resource_response(status, header_map, &stored.content_with_meta(), format)
        }
    }
}

/// Builds the response for an existing resource (conditional create match).
fn build_existing_response(
    stored: &helios_persistence::types::StoredResource,
    headers: ResourceHeaders,
    location: &str,
    prefer: &PreferHeader,
    format: FhirFormat,
) -> RestResult<Response> {
    let mut header_map = headers.to_header_map();
    header_map.insert(header::LOCATION, location.parse().unwrap());

    match prefer.return_preference() {
        Some("minimal") => Ok((StatusCode::OK, header_map).into_response()),
        _ => format_resource_response(
            StatusCode::OK,
            header_map,
            &stored.content_with_meta(),
            format,
        ),
    }
}
