//! `$validate` operation handlers.
//!
//! Implements the FHIR [Resource-validate operation](https://hl7.org/fhir/OperationDefinition/Resource-validate):
//!
//! - `POST [base]/[type]/$validate` — validate the body (a raw resource or
//!   a `Parameters` wrapper carrying `resource`/`mode`/`profile` parts)
//! - `GET  [base]/[type]/[id]/$validate` — validate the **stored** resource
//! - `POST [base]/[type]/[id]/$validate` — validate the body in the context
//!   of the addressed instance (update semantics)
//!
//! Per the operation definition, validation **always returns `200 OK`**
//! with an `OperationOutcome` — an invalid resource is a successful
//! validation with error issues. Non-200 responses are reserved for
//! malformed requests (unknown type, missing body, bad `Parameters`,
//! `mode=profile` without a profile).
//!
//! `mode=delete` performs no content validation (no referential-integrity
//! checking yet) and reports the all-clear outcome.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use helios_persistence::core::ResourceStorage;
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::error::{RestError, RestResult};
use crate::extractors::{FhirResource, FhirVersionExtractor, TenantExtractor};
use crate::middleware::content_type::negotiate_format;
use crate::responses::format_resource_response;
use crate::responses::operation_outcome::{IssueType, OperationOutcomeBuilder};
use crate::state::AppState;
use crate::validation::validation_outcome;

/// Query-string fallbacks for the operation inputs (GET, or POST without a
/// `Parameters` wrapper).
#[derive(Debug, Default, Deserialize)]
pub struct ValidateQuery {
    pub(crate) mode: Option<String>,
    pub(crate) profile: Option<String>,
}

/// The operation inputs after unwrapping body/query.
pub(crate) struct ValidateInputs {
    resource: Option<Value>,
    mode: ValidateMode,
    profiles: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ValidateMode {
    General,
    Create,
    Update,
    Delete,
    Profile,
}

impl ValidateMode {
    fn parse(raw: Option<&str>) -> Result<Self, RestError> {
        match raw {
            None => Ok(ValidateMode::General),
            Some("create") => Ok(ValidateMode::Create),
            Some("update") => Ok(ValidateMode::Update),
            Some("delete") => Ok(ValidateMode::Delete),
            Some("profile") => Ok(ValidateMode::Profile),
            Some(other) => Err(RestError::BadRequest {
                message: format!(
                    "Invalid $validate mode '{other}' (expected create | update | delete | profile)"
                ),
            }),
        }
    }
}

/// Unwrap the request body: either a raw resource, or a `Parameters`
/// carrying `resource` / `mode` / `profile` parts. Query parameters fill in
/// whatever the body did not provide.
pub(crate) fn unwrap_inputs(
    body: Option<Value>,
    query: &ValidateQuery,
) -> Result<ValidateInputs, RestError> {
    let mut resource = None;
    let mut mode_raw: Option<String> = None;
    let mut profiles: Vec<String> = Vec::new();

    if let Some(body) = body {
        if body.get("resourceType").and_then(Value::as_str) == Some("Parameters") {
            for param in body
                .get("parameter")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or_default()
            {
                match param.get("name").and_then(Value::as_str) {
                    Some("resource") => {
                        resource = param.get("resource").cloned();
                    }
                    Some("mode") => {
                        mode_raw = param
                            .get("valueCode")
                            .or_else(|| param.get("valueString"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                    }
                    Some("profile") => {
                        if let Some(p) = param
                            .get("valueUri")
                            .or_else(|| param.get("valueCanonical"))
                            .or_else(|| param.get("valueString"))
                            .and_then(Value::as_str)
                        {
                            profiles.push(p.to_string());
                        }
                    }
                    _ => {}
                }
            }
        } else {
            resource = Some(body);
        }
    }

    if mode_raw.is_none() {
        mode_raw = query.mode.clone();
    }
    if let Some(p) = &query.profile
        && !profiles.iter().any(|existing| existing == p)
    {
        profiles.push(p.clone());
    }

    let mode = ValidateMode::parse(mode_raw.as_deref())?;
    if mode == ValidateMode::Profile && profiles.is_empty() {
        return Err(RestError::BadRequest {
            message: "$validate mode=profile requires a profile parameter".to_string(),
        });
    }

    Ok(ValidateInputs {
        resource,
        mode,
        profiles,
    })
}

impl ValidateInputs {
    /// The same inputs, for a resource read from storage.
    pub(crate) fn with_resource(mut self, resource: Value) -> Self {
        self.resource = Some(resource);
        self
    }

    /// Refuses inputs that cannot be validated as a `resource_type`: no
    /// resource, or one of another type. A delete validates no content.
    pub(crate) fn admit(&self, resource_type: &str) -> RestResult<()> {
        if self.mode == ValidateMode::Delete {
            return Ok(());
        }
        let Some(resource) = &self.resource else {
            return Err(RestError::BadRequest {
                message:
                    "$validate requires a resource (in the body or as the 'resource' parameter)"
                        .to_string(),
            });
        };
        // The resource must be of the addressed type.
        if let Some(body_type) = resource.get("resourceType").and_then(Value::as_str)
            && body_type != resource_type
        {
            return Err(RestError::BadRequest {
                message: format!(
                    "Resource type in body ({body_type}) does not match URL ({resource_type})"
                ),
            });
        }
        Ok(())
    }
}

/// Runs the validation and returns its OperationOutcome. Shared by the direct
/// handlers and a Bundle entry (`bundle_operation`).
pub(crate) async fn run_validation<S>(
    state: &AppState<S>,
    fhir_version: helios_fhir::FhirVersion,
    inputs: ValidateInputs,
    resource_type: &str,
    tenant_id: &str,
) -> RestResult<Value>
where
    S: ResourceStorage + Send + Sync,
{
    inputs.admit(resource_type)?;

    // Delete validation: no content checks yet (no referential integrity).
    // `admit` lets no other mode through without a resource.
    let Some(resource) = inputs
        .resource
        .filter(|_| inputs.mode != ValidateMode::Delete)
    else {
        return Ok(OperationOutcomeBuilder::new()
            .information(
                IssueType::Informational,
                "Delete validation not performed: no checks configured",
            )
            .build());
    };

    let issues = state
        .validation()
        .validate_resource(fhir_version, &resource, inputs.profiles, Some(tenant_id))
        .await;

    debug!(
        resource_type = %resource_type,
        issue_count = issues.len(),
        "$validate completed"
    );

    Ok(validation_outcome(&issues))
}

/// Shared tail: run validation and shape the 200 OperationOutcome response.
async fn respond<S>(
    state: &AppState<S>,
    fhir_version: helios_fhir::FhirVersion,
    inputs: ValidateInputs,
    resource_type: &str,
    tenant_id: &str,
    req_headers: &HeaderMap,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync,
{
    let negotiated = negotiate_format(req_headers, None);

    let outcome = run_validation(state, fhir_version, inputs, resource_type, tenant_id).await?;
    format_resource_response(
        StatusCode::OK,
        HeaderMap::new(),
        &outcome,
        negotiated.format,
    )
}

/// `POST [base]/[type]/$validate`
pub async fn validate_type_handler<S>(
    State(state): State<AppState<S>>,
    Path(resource_type): Path<String>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    Query(query): Query<ValidateQuery>,
    req_headers: HeaderMap,
    FhirResource(body): FhirResource,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync,
{
    let inputs = unwrap_inputs(Some(body), &query)?;
    respond(
        &state,
        version.storage_version_or(state.config().default_fhir_version),
        inputs,
        &resource_type,
        tenant.tenant_id(),
        &req_headers,
    )
    .await
}

/// `GET [base]/[type]/[id]/$validate` — validate the stored resource.
pub async fn validate_instance_get_handler<S>(
    State(state): State<AppState<S>>,
    Path((resource_type, id)): Path<(String, String)>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    Query(query): Query<ValidateQuery>,
    req_headers: HeaderMap,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync,
{
    let stored = state
        .storage()
        .read(tenant.context(), &resource_type, &id)
        .await?
        .ok_or_else(|| RestError::NotFound {
            resource_type: resource_type.clone(),
            id: id.clone(),
        })?;

    let inputs = unwrap_inputs(None, &query)?.with_resource(stored.content().clone());
    respond(
        &state,
        version.storage_version_or(state.config().default_fhir_version),
        inputs,
        &resource_type,
        tenant.tenant_id(),
        &req_headers,
    )
    .await
}

/// `POST [base]/[type]/[id]/$validate` — validate the body in the context
/// of the addressed instance (update semantics).
pub async fn validate_instance_post_handler<S>(
    State(state): State<AppState<S>>,
    Path((resource_type, _id)): Path<(String, String)>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    Query(query): Query<ValidateQuery>,
    req_headers: HeaderMap,
    FhirResource(body): FhirResource,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync,
{
    let inputs = unwrap_inputs(Some(body), &query)?;
    respond(
        &state,
        version.storage_version_or(state.config().default_fhir_version),
        inputs,
        &resource_type,
        tenant.tenant_id(),
        &req_headers,
    )
    .await
}
