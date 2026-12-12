//! Patch interaction handler.
//!
//! Implements the FHIR [patch interaction](https://hl7.org/fhir/http.html#patch):
//! `PATCH [base]/[type]/[id]`, and its conditional form
//! `PATCH [base]/[type]?[search-params]`.
//!
//! Supports multiple patch formats:
//! - JSON Patch (RFC 6902) - application/json-patch+json
//! - JSON Merge Patch (RFC 7386) - application/merge-patch+json
//! - FHIRPath Patch - application/fhir+json with Parameters resource

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use helios_auth::{FhirOperation, Principal, SmartScopePolicy};
use helios_persistence::core::{
    ConditionalStorage, PatchFormat, ResourceStorage, SearchProvider, StoredContentUse,
    patch_stored_content_use,
};
use helios_persistence::search::SearchParameterRegistry;
use helios_persistence::types::StoredResource;
use parking_lot::RwLock;
use serde_json::Value;
use std::sync::Arc;
use tracing::debug;

use crate::error::{RestError, RestResult};
use crate::extractors::TenantExtractor;
use crate::handlers::extract_patient_from_resource;
use crate::middleware::conditional::ConditionalHeaders;
use crate::middleware::content_type::{FhirFormat, negotiate_format};
use crate::middleware::prefer::PreferHeader;
use crate::patient_compartment::PatientCompartment;
use crate::responses::format_resource_response;
use crate::responses::headers::ResourceHeaders;
use crate::state::AppState;

/// What the caller's `read` grant on the patched type lets a patch disclose.
///
/// A patch is authorized as an update, and an update grant is not a grant to
/// read. Two things about a patch answer what the resource holds: the patched
/// resource in the response, and a patch that uses stored content (see
/// [`patch_stored_content_use`]). One that tests it confirms a value by its
/// success or failure even when no body is returned; one that relocates it
/// (a JSON Patch `copy` or `move`) can have the value quoted back by a
/// validation failure of the patched resource (#3485). Both need `read` on
/// the type, confined to the launch patient's compartment when that grant
/// rests on a `patient/` scope. Without a principal (authentication disabled)
/// nothing is withheld.
///
/// A third is the text of a validation failure: the patched resource is
/// mostly stored content, and an issue can quote any of it, whatever the
/// patch did (#3743). Without `read` the `422` keeps each issue's `severity`,
/// `code` and `expression` and carries [`WITHHELD_ISSUE_TEXT`] in place of
/// its text.
pub(crate) struct StoredContentGrant(Option<PatientCompartment>);

impl StoredContentGrant {
    /// The `read` grant `principal` holds on `resource_type`.
    pub(crate) fn of(principal: Option<&Principal>, resource_type: &str) -> Self {
        let Some(principal) = principal else {
            return Self(Some(PatientCompartment::unconfined()));
        };
        Self(
            SmartScopePolicy::check(principal, resource_type, FhirOperation::Read)
                .ok()
                .map(|scope| PatientCompartment::from_access_scope(Some(&scope))),
        )
    }

    /// True when the grant covers every resource of the type.
    pub(crate) fn is_unconfined(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|compartment| !compartment.is_confined())
    }

    /// Refuses, with `403`, a patch that tests or relocates the content of
    /// `existing` when the grant does not cover reading it.
    pub(crate) fn admit_use_of(
        &self,
        registry: impl FnOnce() -> Arc<RwLock<SearchParameterRegistry>>,
        existing: &StoredResource,
        patch: &PatchFormat,
    ) -> RestResult<()> {
        let Some(usage) = patch_stored_content_use(patch) else {
            return Ok(());
        };
        match &self.0 {
            Some(compartment) => compartment.assert_member(
                registry,
                existing.fhir_version(),
                existing.content(),
                &format!("a patch that {} the stored content", verb(usage)),
            ),
            None => Err(use_needs_read(existing.resource_type(), None, usage)),
        }
    }

    /// [`Self::admit_use_of`] for a patch whose target is not loaded before
    /// the patch is evaluated: a conditional patch, and a Bundle entry.
    /// Membership of a compartment cannot be judged first there, so a grant
    /// that rests on a `patient/` scope is refused too. `entry` names the
    /// Bundle entry the refusal is about.
    pub(crate) fn admit_unseen_use(
        &self,
        resource_type: &str,
        patch: &PatchFormat,
        entry: Option<&str>,
    ) -> RestResult<()> {
        let Some(usage) = patch_stored_content_use(patch) else {
            return Ok(());
        };
        if self.is_unconfined() {
            return Ok(());
        }
        if self.0.is_none() {
            return Err(use_needs_read(resource_type, entry, usage));
        }
        let location = entry.map(|entry| format!(" ({entry})")).unwrap_or_default();
        let verb = verb(usage);
        let moment = match usage {
            StoredContentUse::Tests => "the test runs",
            StoredContentUse::Relocates => "the patch is applied",
        };
        Err(RestError::Forbidden {
            message: format!(
                "A patch that {verb} stored content of {resource_type}{location} is not available \
                 here under a patient/ read scope: the target cannot be confined to the launch \
                 patient's compartment before {moment}; use PATCH {resource_type}/[id]"
            ),
        })
    }

    /// `error`, a refusal to store the patched form of `existing`, as it is
    /// answered: a validation failure loses its issue text (see
    /// [`without_issue_text`]) unless the grant covers reading `existing`.
    pub(crate) fn validation_refusal(
        &self,
        registry: impl FnOnce() -> Arc<RwLock<SearchParameterRegistry>>,
        existing: &StoredResource,
        error: RestError,
    ) -> RestError {
        let may_read = self.0.as_ref().is_some_and(|compartment| {
            compartment.is_member(registry, existing.fhir_version(), existing.content())
        });
        if may_read {
            error
        } else {
            without_issue_text(error)
        }
    }

    /// [`Self::validation_refusal`] for a conditional patch and a Bundle
    /// entry. As for the patched resource in their answers, only a grant that
    /// covers every resource of the type keeps the issue text.
    pub(crate) fn unseen_validation_refusal(&self, error: RestError) -> RestError {
        if self.is_unconfined() {
            error
        } else {
            without_issue_text(error)
        }
    }

    /// Whether the patched resource may be returned: the grant must cover the
    /// resource as it was before the patch and as it is stored now.
    pub(crate) fn discloses(
        &self,
        registry: impl Fn() -> Arc<RwLock<SearchParameterRegistry>>,
        before: &StoredResource,
        after: &StoredResource,
    ) -> bool {
        self.0.as_ref().is_some_and(|compartment| {
            compartment.is_member(&registry, before.fhir_version(), before.content())
                && compartment.is_member(&registry, after.fhir_version(), after.content())
        })
    }
}

fn verb(usage: StoredContentUse) -> &'static str {
    match usage {
        StoredContentUse::Tests => "tests",
        StoredContentUse::Relocates => "relocates",
    }
}

/// The `403` for a patch that tests or relocates stored content without a
/// `read` grant.
fn use_needs_read(resource_type: &str, entry: Option<&str>, usage: StoredContentUse) -> RestError {
    let location = entry.map(|entry| format!(" ({entry})")).unwrap_or_default();
    let reason = match usage {
        StoredContentUse::Tests => {
            "the patch tests stored content (a JSON Patch 'test' operation or a FHIRPath where() \
             predicate), and its outcome tells what the resource holds"
        }
        StoredContentUse::Relocates => {
            "the patch relocates stored content (a JSON Patch 'copy' or 'move' operation), and \
             its outcome can tell what the resource holds"
        }
    };
    RestError::Forbidden {
        message: format!("Insufficient scope for read on {resource_type}{location}: {reason}"),
    }
}

/// The text of every issue of a validation failure answered to a caller that
/// may not read the patched resource.
pub(crate) const WITHHELD_ISSUE_TEXT: &str = "The patched resource is not valid. The text of this \
     issue is withheld: it can quote stored content, and the request carries no read grant that \
     covers the resource";

/// `error` without the text of its issues, when it is a validation failure
/// ([`RestError::ValidationFailed`]): each issue keeps its `severity`, `code`,
/// `expression` and `location`, loses `diagnostics`, and has
/// [`WITHHELD_ISSUE_TEXT`] as its `details`. Any other error is returned as
/// it is.
///
/// The outcome as the validator wrote it is logged at `debug`, so an operator
/// can still see why the write was refused; it stays on the server.
fn without_issue_text(error: RestError) -> RestError {
    let mut outcome = match error {
        RestError::ValidationFailed { outcome } => outcome,
        other => return other,
    };
    debug!(
        %outcome,
        "validation issue text withheld from a caller without read on the resource"
    );
    if let Some(outcome) = outcome.as_object_mut() {
        outcome.remove("text");
    }
    if let Some(issues) = outcome.get_mut("issue").and_then(Value::as_array_mut) {
        for issue in issues.iter_mut().filter_map(Value::as_object_mut) {
            issue.remove("diagnostics");
            issue.insert(
                "details".to_string(),
                serde_json::json!({"text": WITHHELD_ISSUE_TEXT}),
            );
        }
    }
    RestError::ValidationFailed { outcome }
}

/// Handler for the patch interaction.
///
/// Applies a partial update to a resource.
///
/// The patched resource is returned only to a caller that may read it: one
/// whose token holds `update` without `read` on the type is answered as with
/// `Prefer: return=minimal` (or with the OperationOutcome it asked for), and
/// a patch that tests or relocates stored content (a JSON Patch `test`,
/// `copy` or `move`, a FHIRPath `where()` predicate) is refused with `403`.
/// A `422` for a patched resource that fails validation keeps the `severity`,
/// `code` and `expression` of its issues for that caller, and not their text.
/// See `StoredContentGrant`.
///
/// # HTTP Request
///
/// `PATCH [base]/[type]/[id]`
///
/// # Headers
///
/// - `Content-Type` - Patch format:
///   - `application/json-patch+json` - JSON Patch (RFC 6902)
///   - `application/merge-patch+json` - JSON Merge Patch (RFC 7386)
///   - `application/fhir+json` - FHIRPath Patch (Parameters resource)
/// - `If-Match` - Optimistic locking (ETag)
/// - `Accept` - Response format (`application/fhir+json` or
///   `application/fhir+xml`), negotiated as on update. The patch document
///   itself is always JSON.
///
/// # Response
///
/// - `200 OK` - Resource patched successfully
/// - `400 Bad Request` - Invalid patch document
/// - `404 Not Found` - Resource does not exist
/// - `406 Not Acceptable` - XML was requested from a build without the `xml`
///   feature
/// - `412 Precondition Failed` - If-Match condition not met
/// - `415 Unsupported Media Type` - Unknown patch format
#[allow(clippy::too_many_arguments)]
pub async fn patch_handler<S>(
    State(state): State<AppState<S>>,
    Path((resource_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    tenant: TenantExtractor,
    compartment: PatientCompartment,
    principal: Option<axum::Extension<helios_auth::Principal>>,
    conditional: ConditionalHeaders,
    prefer: PreferHeader,
    body: Bytes,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    // AuditEvent resources are immutable — block write operations
    if resource_type == "AuditEvent" {
        return Err(RestError::MethodNotAllowed {
            method: "PATCH".to_string(),
            resource_type: resource_type.to_string(),
        });
    }

    // Negotiate response format from Accept header, and refuse a format this
    // build cannot write before anything is patched.
    let negotiated = negotiate_format(&headers, None);
    require_writable_answer(negotiated.format, &prefer)?;

    debug!(
        resource_type = %resource_type,
        id = %id,
        tenant = %tenant.tenant_id(),
        "Processing patch request"
    );

    // Determine patch format from Content-Type
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json-patch+json");

    let patch_format = parse_patch_format(content_type, &body)?;

    // Read existing resource. Under a `patient/` scope a deleted one is
    // refused like a live one outside the compartment (#3643).
    let existing = state
        .storage()
        .read(tenant.context(), &resource_type, &id)
        .await
        .map_err(|e| compartment.current_state_error(e, "patch"))?
        .ok_or_else(|| RestError::NotFound {
            resource_type: resource_type.clone(),
            id: id.clone(),
        })?;

    // A `patient/` scope patches inside the launch patient's compartment only
    // (#1618): the resource must be in it now, and must still be in it after
    // the patch (checked below, once the patched content exists).
    compartment.assert_member(
        || state.storage().search_param_registry(tenant.context()),
        existing.fhir_version(),
        existing.content(),
        "patch",
    )?;

    let read = StoredContentGrant::of(principal.as_ref().map(|p| &p.0), &resource_type);
    read.admit_use_of(
        || state.storage().search_param_registry(tenant.context()),
        &existing,
        &patch_format,
    )?;

    // Check the If-Match precondition (RFC 9110 §13.1.1).
    //
    // List-aware: satisfied when ANY supplied entity-tag matches. A malformed
    // value fails the precondition rather than being ignored. The resource is
    // known to exist here (the read above 404s otherwise), so `*` always
    // matches. See `helios_persistence::core::preconditions`.
    let if_match = conditional
        .if_match_tags()
        .map_err(|e| RestError::PreconditionFailed {
            message: format!("Malformed If-Match header: {e}"),
        })?;

    if !if_match.if_match_satisfied(Some(existing.version_id())) {
        return Err(RestError::PreconditionFailed {
            message: format!(
                "If-Match precondition failed: no supplied entity-tag matches the current version W/\"{}\"",
                existing.version_id()
            ),
        });
    }

    // Apply the patch: the applier `PATCH [type]?criteria` uses inside the
    // storage layer (#1406). It refuses a patch that changes `resourceType` or
    // `id`.
    let mut patched_content = helios_persistence::core::apply_patch_for_version(
        existing.content(),
        &patch_format,
        existing.fhir_version(),
    )?;
    super::subscription_activation::apply(
        &state,
        existing.fhir_version(),
        &resource_type,
        &mut patched_content,
        Some(existing.content()),
    );

    // The patch may not move the resource out of the compartment (#1618).
    compartment.assert_member(
        || state.storage().search_param_registry(tenant.context()),
        existing.fhir_version(),
        &patched_content,
        "patch",
    )?;

    super::subscription_authority::admit_write(
        &state,
        &tenant,
        existing.fhir_version(),
        &resource_type,
        &patched_content,
        principal.as_ref().map(|p| &p.0),
    )?;

    let invalid = |error: RestError| {
        read.validation_refusal(
            || state.storage().search_param_registry(tenant.context()),
            &existing,
            error,
        )
    };
    state
        .validation()
        .check_write(
            tenant.tenant_id(),
            existing.fhir_version(),
            &resource_type,
            &patched_content,
        )
        .await
        .map_err(invalid)?;
    super::sof::reject_unknown_view_definition_resource(&resource_type, &patched_content)
        .map_err(invalid)?;
    // #3609: under `HFS_REFERENCE_POLICY`, the references this patch
    // introduces resolve in this tenant.
    crate::reference_integrity::check_patch(
        &state,
        &tenant,
        principal.as_ref().map(|p| &p.0),
        &patch_format,
        &resource_type,
        &patched_content,
    )
    .await?;

    // Update the resource
    let stored = state
        .storage()
        .update(tenant.context(), &existing, patched_content)
        .await?;

    if resource_type == "StructureDefinition" {
        state.validation().upsert_stored_profile(
            tenant.tenant_id(),
            stored.fhir_version(),
            stored.content(),
        );
    }

    let headers = ResourceHeaders::from_stored(&stored, &state);

    debug!(
        resource_type = %resource_type,
        id = %id,
        version = %stored.version_id(),
        "Resource patched"
    );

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
        stored.fhir_version(),
        &resource_type,
        0,
        Some(super::write_event::stored_notice(
            helios_persistence::core::WriteKind::Update,
            &stored,
        )),
    );

    let disclose = read.discloses(
        || state.storage().search_param_registry(tenant.context()),
        &existing,
        &stored,
    );
    build_patch_response(&stored, headers, &prefer, negotiated.format, disclose).map(
        |mut response| {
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
        },
    )
}

/// Conditional patch handler.
///
/// Patches the one resource a search selects, instead of one named by id.
///
/// # HTTP Request
///
/// `PATCH [base]/[type]?[search-params]`
///
/// The criteria go through the pipeline every conditional interaction shares
/// (`helios_persistence::search::conditional`): the raw query, decoded once,
/// unknown parameters and empty values refused.
///
/// # Response
///
/// FHIR R4, R4B and R5 word the three outcomes identically
/// ([conditional patch](https://hl7.org/fhir/R4/http.html#patch)): "No matches:
/// The server returns a 404 Not Found"; "One Match: The server performs the
/// update against the matching resource"; "Multiple matches: The server returns
/// a 412 Precondition Failed error".
///
/// - `200 OK` - the single match was patched
/// - `400 Bad Request` - no criteria, criteria that cannot be evaluated, or an
///   invalid patch document
/// - `404 Not Found` - nothing matched; nothing is created
/// - `405 Method Not Allowed` - `AuditEvent` resources are immutable
/// - `406 Not Acceptable` - XML was requested from a build without the `xml`
///   feature
/// - `412 Precondition Failed` - more than one resource matched, or `If-Match`
///   was supplied and is not satisfied
/// - `415 Unsupported Media Type` - unknown patch format
/// - `501 Not Implemented` - storage without conditional patch (S3 on its own)
///
/// # `If-Match`
///
/// Honoured, as on conditional update and delete (#1381; it was refused with
/// `400` before). [`ConditionalStorage::conditional_patch`] evaluates it
/// against the one resource the criteria resolve to and hands that same row to
/// the compare-and-swap that writes the patched content, so a writer landing in
/// between ends in `409`, never in a patch over a version the client did not
/// name. A malformed value fails the precondition. With no match the answer
/// stays `404` — what `PATCH [type]/[id]` answers for a missing resource,
/// `If-Match` or not — and nothing is written.
#[allow(clippy::too_many_arguments)]
pub async fn conditional_patch_handler<S>(
    State(state): State<AppState<S>>,
    Path(resource_type): Path<String>,
    headers: HeaderMap,
    tenant: TenantExtractor,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    principal: Option<axum::Extension<helios_auth::Principal>>,
    conditional: ConditionalHeaders,
    prefer: PreferHeader,
    body: Bytes,
) -> RestResult<Response>
where
    S: ResourceStorage + ConditionalStorage + SearchProvider + Send + Sync,
{
    super::conditional_support::require_patch(state.storage())?;
    super::conditional_support::require_search_grant(
        principal.as_ref().map(|p| &p.0),
        &resource_type,
        helios_persistence::core::ConditionalInteraction::Patch,
        None,
    )?;

    // AuditEvent resources are immutable — block write operations
    if resource_type == "AuditEvent" {
        return Err(RestError::MethodNotAllowed {
            method: "PATCH".to_string(),
            resource_type: resource_type.to_string(),
        });
    }

    // Negotiate response format from Accept header, and refuse a format this
    // build cannot write before anything is patched.
    let negotiated = negotiate_format(&headers, None);
    require_writable_answer(negotiated.format, &prefer)?;

    // The raw query, as written: every occurrence of a repeated parameter
    // (#1321), decoded once by the shared criteria builder (#1322).
    let search_params = raw_query.unwrap_or_default();

    debug!(
        resource_type = %resource_type,
        search_params = %search_params,
        tenant = %tenant.tenant_id(),
        "Processing conditional patch request"
    );

    // `PATCH /Patient` names neither an instance nor criteria. The backend
    // would answer "no match", and a 404 for a missing id or query string
    // sends the client looking for a resource that was never named.
    if helios_persistence::search::parse_conditional_criteria(&search_params).is_empty() {
        return Err(RestError::BadRequest {
            message: format!(
                "PATCH {resource_type} names no resource: use PATCH {resource_type}/[id], or \
                 PATCH {resource_type}?[search parameters] for a conditional patch"
            ),
        });
    }

    let if_match = super::update::conditional_if_match(&conditional)?;

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json-patch+json");

    let patch_format = parse_patch_format(content_type, &body)?;

    let read = StoredContentGrant::of(principal.as_ref().map(|p| &p.0), &resource_type);
    read.admit_unseen_use(&resource_type, &patch_format, None)?;

    let prepared = state
        .storage()
        .prepare_conditional_patch(
            tenant.context(),
            &resource_type,
            &search_params,
            &patch_format,
            if_match,
        )
        .await
        .map_err(|e| super::update::conditional_write_error(e, &resource_type))?;

    use helios_persistence::core::ConditionalPatchPreparation;
    match prepared {
        ConditionalPatchPreparation::Ready {
            current,
            mut patched,
        } => {
            super::subscription_activation::apply(
                &state,
                current.fhir_version(),
                &resource_type,
                &mut patched,
                Some(current.content()),
            );
            state
                .validation()
                .check_write(
                    tenant.tenant_id(),
                    current.fhir_version(),
                    &resource_type,
                    &patched,
                )
                .await
                .map_err(|error| read.unseen_validation_refusal(error))?;
            super::subscription_authority::admit_write(
                &state,
                &tenant,
                current.fhir_version(),
                &resource_type,
                &patched,
                principal.as_ref().map(|p| &p.0),
            )?;
            super::sof::reject_unknown_view_definition_resource(&resource_type, &patched)
                .map_err(|error| read.unseen_validation_refusal(error))?;
            crate::reference_integrity::check_patch(
                &state,
                &tenant,
                principal.as_ref().map(|p| &p.0),
                &patch_format,
                &resource_type,
                &patched,
            )
            .await?;
            let stored = state
                .storage()
                .update(tenant.context(), &current, patched)
                .await
                .map_err(|e| super::update::conditional_write_error(e, &resource_type))?;
            if resource_type == "StructureDefinition" {
                state.validation().upsert_stored_profile(
                    tenant.tenant_id(),
                    stored.fhir_version(),
                    stored.content(),
                );
            }
            super::subscription_authority::record_writer(
                &state,
                tenant.context(),
                &resource_type,
                stored.id(),
                principal.as_ref().map(|p| &p.0),
            )
            .await;
            // Announced like the instance patch above (#862).
            super::write_event::report(
                &state,
                tenant.context(),
                stored.fhir_version(),
                &resource_type,
                0,
                Some(super::write_event::stored_notice(
                    helios_persistence::core::WriteKind::Update,
                    &stored,
                )),
            );
            let headers = ResourceHeaders::from_stored(&stored, &state);
            let disclose = read.is_unconfined();
            build_patch_response(&stored, headers, &prefer, negotiated.format, disclose).map(
                |mut response| {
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
                },
            )
        }
        ConditionalPatchPreparation::NoMatch => Err(RestError::NotFound {
            resource_type,
            id: "conditional".to_string(),
        }),
        ConditionalPatchPreparation::MultipleMatches(count) => Err(RestError::MultipleMatches {
            operation: "patch".to_string(),
            count,
        }),
    }
}

/// Parses the patch format from Content-Type and body.
fn parse_patch_format(content_type: &str, body: &Bytes) -> RestResult<PatchFormat> {
    let patch_value: Value = serde_json::from_slice(body).map_err(|e| RestError::BadRequest {
        message: format!("Invalid JSON in patch body: {}", e),
    })?;

    if content_type.contains("json-patch+json") {
        Ok(PatchFormat::JsonPatch(patch_value))
    } else if content_type.contains("merge-patch+json") {
        Ok(PatchFormat::MergePatch(patch_value))
    } else if content_type.contains("fhir+json") {
        // FHIRPath Patch uses a Parameters resource
        if patch_value.get("resourceType") == Some(&Value::String("Parameters".to_string())) {
            Ok(PatchFormat::FhirPathPatch(patch_value))
        } else {
            Err(RestError::BadRequest {
                message: "FHIRPath patch must be a Parameters resource".to_string(),
            })
        }
    } else {
        Err(RestError::UnsupportedMediaType {
            content_type: content_type.to_string(),
        })
    }
}

/// Refuses, before the patch is applied, an answer this build cannot write.
///
/// Without the `xml` feature an XML answer can only be refused, and refusing
/// it after the write leaves a `406` over a committed change. A patch is not
/// idempotent (a JSON Patch `add` to an array appends again), so a client
/// retrying that `406` would apply it twice. `Prefer: return=minimal` sends no
/// body, so it needs no format and is let through.
fn require_writable_answer(format: FhirFormat, prefer: &PreferHeader) -> RestResult<()> {
    let needs_body = prefer.return_preference() != Some("minimal");
    if needs_body && !cfg!(feature = "xml") && format == FhirFormat::Xml {
        return Err(RestError::NotAcceptable {
            message: "XML format is not supported (xml feature not enabled)".to_string(),
        });
    }
    Ok(())
}

/// Builds the response for a successful patch.
///
/// The body, when there is one, is written in the negotiated `format` through
/// [`format_resource_response`], as on create and update, so a build without
/// the `xml` feature refuses an XML request with `406`. `Prefer:
/// return=minimal` sends no body and needs no format.
///
/// `disclose` is whether the caller may read the patched resource (see
/// [`StoredContentGrant`]). When it may not, the default
/// `return=representation` is answered as `return=minimal`; the
/// OperationOutcome names only the type and id the request addressed and is
/// sent either way.
fn build_patch_response(
    stored: &StoredResource,
    headers: ResourceHeaders,
    prefer: &PreferHeader,
    format: FhirFormat,
    disclose: bool,
) -> RestResult<Response> {
    let content = match prefer.return_preference() {
        Some("minimal") => return Ok((StatusCode::OK, headers.to_header_map()).into_response()),
        Some("OperationOutcome") => serde_json::json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "information",
                "code": "informational",
                "details": {
                    "text": format!("Resource patched: {}/{}", stored.resource_type(), stored.id())
                }
            }]
        }),
        _ if !disclose => return Ok((StatusCode::OK, headers.to_header_map()).into_response()),
        _ => stored.content_with_meta(),
    };

    // `ResourceHeaders` defaults to `application/fhir+json`, and its
    // Content-Type replaces the one the body would set: an XML body must say so.
    let header_map = headers
        .with_content_type(format.mime_type())
        .to_header_map();
    format_resource_response(StatusCode::OK, header_map, &content, format)
}
