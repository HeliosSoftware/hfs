//! FHIR `Patient/$everything` operation.
//!
//! Composed in the REST layer over the per-type [`SearchProvider::search`]
//! and the query-time compartment predicate that `GET /Patient/{id}/*` uses.
//! Design: #966 (implemented in #1118).

pub(crate) mod cursor;
pub(crate) mod grants;
pub(crate) mod params;
pub(crate) mod scope;
pub(crate) mod walk;

use axum::{
    Json,
    extract::{Path, Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use helios_auth::Principal;
use helios_fhir::FhirVersion;
use helios_persistence::core::{ResourceStorage, SearchProvider, SearchResult};
use helios_persistence::types::{BundleEntry, Page, PageInfo};
use tracing::debug;

use crate::error::{RestError, RestResult};
use crate::extractors::{FhirVersionExtractor, TenantExtractor};
use crate::handlers::bulk_common::{pairs_from_parameters, parse_query_pairs};
use crate::state::AppState;
use cursor::EverythingCursor;
use grants::TypeGrants;
use params::EverythingParams;
use walk::{WalkLimits, WalkOutput};

/// `GET|POST /Patient/{id}/$everything`
pub async fn patient_everything_instance_handler<S>(
    State(state): State<AppState<S>>,
    Path(id): Path<String>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    run(state, Some(id), None, tenant, version, request).await
}

/// The patient a type-level `$everything` is narrowed to: the principal's SMART `patient`
/// launch context, when it names one (`<id>` or `Patient/<id>`, see
/// [`helios_auth::LaunchContext::patient_id`]).
pub(crate) fn launch_patient_id(principal: Option<&Principal>) -> Option<String> {
    let context = principal?.launch_context.as_ref()?;
    let raw = context.patient.as_deref()?;
    match context.patient_id() {
        Some(id) => {
            debug!(
                patient = %id,
                "Type-level $everything narrowed to the SMART patient launch context"
            );
            Some(id.to_string())
        }
        None => {
            let shown: String = raw.chars().take(80).collect();
            debug!(
                patient = ?shown,
                "Ignoring SMART patient launch context: not `<id>` or `Patient/<id>`; walking every patient"
            );
            None
        }
    }
}

/// `GET|POST /Patient/$everything`
///
/// Without a principal launch context it walks every patient the caller can
/// see. When the caller's [`Principal`] carries a SMART `patient` launch
/// context, the request is associated with that single patient record and is
/// answered exactly as `Patient/<id>/$everything`, including that operation's
/// 404 for a missing patient and 410 for a deleted one. Bare `<id>` and
/// `Patient/<id>` are accepted; any other value is ignored (logged at debug)
/// and every patient is walked. Narrowing applies whatever the token's scope
/// context.
///
/// The authorization boundary is elsewhere (#1618): when the grant rests on a
/// `patient/` scope, the authorization middleware has already refused every
/// `Patient/<other>/$everything`, and the policy has already refused the token
/// if its `patient` claim was missing or unusable — so under such a grant the
/// launch patient is always usable here and the fallback to every patient is
/// only ever taken by a `user/` or `system/` grant.
///
/// The middleware admits the operation on a `Patient` read alone; which member
/// and supporting types the walk may return is decided per type here, from the
/// token's scopes ([`grants`]).
pub async fn patient_everything_type_handler<S>(
    State(state): State<AppState<S>>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    let launch_patient = launch_patient_id(request.extensions().get::<Principal>());
    run(state, None, launch_patient, tenant, version, request).await
}

/// The parameters of a `POST $everything` body, which must be a `Parameters`.
pub(crate) fn pairs_from_body(body: &serde_json::Value) -> RestResult<Vec<(String, String)>> {
    if body.get("resourceType").and_then(|v| v.as_str()) != Some("Parameters") {
        return Err(RestError::BadRequest {
            message: "POST $everything requires a Parameters resource body".to_string(),
        });
    }
    Ok(pairs_from_parameters(body))
}

async fn decode_pairs(request: Request) -> RestResult<Vec<(String, String)>> {
    let method = request.method().clone();
    let mut pairs = parse_query_pairs(request.uri().query());
    if method == Method::POST {
        let bytes = axum::body::to_bytes(request.into_body(), 1024 * 1024)
            .await
            .map_err(|e| RestError::BadRequest {
                message: format!("Unreadable request body: {e}"),
            })?;
        if !bytes.is_empty() {
            let body: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|e| RestError::BadRequest {
                    message: format!("Invalid JSON body: {e}"),
                })?;
            pairs.extend(pairs_from_body(&body)?);
        }
    }
    Ok(pairs)
}

async fn run<S>(
    state: AppState<S>,
    path_id: Option<String>,
    launch_patient: Option<String>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    let fhir_version = version.storage_version_or(state.config().default_fhir_version);
    let principal = request.extensions().get::<Principal>().cloned();
    let pairs = decode_pairs(request).await?;
    let prepared = EverythingRequest::prepare(
        &state,
        &tenant,
        fhir_version,
        principal.as_ref(),
        path_id,
        launch_patient,
        pairs,
    )?;
    let patient_id = prepared.patient_id.clone();
    let bundle = prepared.execute(&state, &tenant).await?;

    let mut response = (StatusCode::OK, Json(bundle)).into_response();
    response
        .extensions_mut()
        .insert(helios_audit::AuditResponseContext {
            resource_type: Some("Patient".to_string()),
            resource_id: patient_id.clone(),
            patient_reference: patient_id.as_ref().map(|id| format!("Patient/{id}")),
        });
    Ok(response)
}

/// A `$everything` invocation whose parameters and grants have been judged,
/// and which has read nothing yet.
///
/// The direct handlers and a Bundle entry (`bundle_operation`) both go through
/// it. The two steps are apart so that a transaction can refuse a bad
/// invocation before it writes anything.
pub(crate) struct EverythingRequest {
    /// The patient the request's path names. Only this shapes the self link,
    /// which echoes the request as made.
    path_id: Option<String>,
    /// The patient whose compartment is walked: the path's, or, for the
    /// type-level operation, the one the token's launch context names.
    patient_id: Option<String>,
    fhir_version: FhirVersion,
    grants: TypeGrants,
    pairs: Vec<(String, String)>,
    params: EverythingParams,
    omitted_members: Vec<String>,
    omitted_supporting: Vec<String>,
    resume: Option<EverythingCursor>,
}

impl EverythingRequest {
    pub(crate) fn prepare<S>(
        state: &AppState<S>,
        tenant: &TenantExtractor,
        fhir_version: FhirVersion,
        principal: Option<&Principal>,
        path_id: Option<String>,
        launch_patient: Option<String>,
        pairs: Vec<(String, String)>,
    ) -> RestResult<Self>
    where
        S: ResourceStorage + Send + Sync,
    {
        let patient_id = path_id.clone().or(launch_patient);
        let grants = TypeGrants::for_principal(principal).walking(patient_id.as_deref());
        let mut params = EverythingParams::from_pairs(&pairs, fhir_version, state.max_page_size())?;
        // Before the fingerprint: a cursor minted under other grants walks other
        // segments and must not resume this walk.
        let omitted_members = grants::narrow_member_types(&mut params, fhir_version, &grants)?;
        let omitted_supporting = grants::omitted_supporting_types(fhir_version, &grants);
        let fp_input =
            params.fingerprint_input(patient_id.as_deref(), tenant.tenant_id(), fhir_version);
        let resume = match &params.cursor {
            Some(token) => Some(EverythingCursor::decode(token, &fp_input)?),
            None => None,
        };
        Ok(Self {
            path_id,
            patient_id,
            fhir_version,
            grants,
            pairs,
            params,
            omitted_members,
            omitted_supporting,
            resume,
        })
    }

    /// Walks the compartment and returns the searchset Bundle.
    pub(crate) async fn execute<S>(
        self,
        state: &AppState<S>,
        tenant: &TenantExtractor,
    ) -> RestResult<serde_json::Value>
    where
        S: ResourceStorage + SearchProvider + Send + Sync,
    {
        let Self {
            path_id,
            patient_id,
            fhir_version,
            grants,
            pairs,
            params,
            omitted_members,
            omitted_supporting,
            resume,
        } = self;
        let limits = WalkLimits {
            page: params.count,
            unpaged_ceiling: state.everything_max_unpaged(),
            per_query: state.max_page_size(),
        };
        debug!(patient = ?patient_id, tenant = %tenant.tenant_id(), params = ?params, "Processing $everything");

        let out: WalkOutput = match &patient_id {
            Some(pid) => {
                walk::walk_patient(
                    state,
                    tenant.context(),
                    fhir_version,
                    pid,
                    &params,
                    resume,
                    limits,
                    &grants,
                )
                .await?
            }
            None => {
                walk::walk_all_patients(
                    state,
                    tenant.context(),
                    fhir_version,
                    &params,
                    resume,
                    limits,
                    &grants,
                )
                .await?
            }
        };

        let public_base = state.public_base_url_for_request(tenant);
        let self_link = build_self_link(&public_base, path_id.as_deref(), &pairs);
        let paged = params.count.is_some() || params.cursor.is_some() || out.ceiling_hit;
        let total = if paged {
            None
        } else {
            Some(out.matches.len() as u64)
        };
        let next_token = out.next.as_ref().map(EverythingCursor::encode);
        let page_info = PageInfo {
            next_cursor: next_token.clone(),
            previous_cursor: None,
            total,
            has_next: next_token.is_some(),
            has_previous: false,
        };
        let result = SearchResult {
            resources: Page::new(out.matches, page_info),
            included: out.included,
            total,
            scores: Default::default(),
        };
        let mut bundle = result.into_bundle(&public_base, &self_link);
        if out.ceiling_hit {
            bundle.entry.push(BundleEntry::outcome_entry(serde_json::json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "information",
                "code": "informational",
                "diagnostics": format!(
                    "Result exceeded the server's unpaged limit of {} entries and was paged; follow the 'next' link for the remainder",
                    state.everything_max_unpaged()
                )
            }]
        })));
        }
        if out.includes_truncated {
            bundle
            .entry
            .push(BundleEntry::outcome_entry(serde_json::json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "information",
                    "code": "informational",
                    "diagnostics": format!(
                        "Supporting resources exceeded the server's limit of {} and were truncated",
                        state.everything_max_unpaged()
                    )
                }]
            })));
        }
        let omitted: std::collections::BTreeSet<&str> = omitted_members
            .iter()
            .chain(omitted_supporting.iter())
            .map(String::as_str)
            .collect();
        if !omitted.is_empty() {
            bundle
                .entry
                .push(BundleEntry::outcome_entry(serde_json::json!({
                    "resourceType": "OperationOutcome",
                    "issue": [{
                        "severity": "information",
                        "code": "informational",
                        "diagnostics": format!(
                            "Omitted resource types the token's scopes do not cover: {}",
                            omitted.into_iter().collect::<Vec<_>>().join(", ")
                        )
                    }]
                })));
        }
        crate::public_url::rewrite_bundle_full_urls(&mut bundle, |resource_type, id| {
            state.public_url_for_request(tenant, [resource_type, id])
        });

        Ok(crate::responses::bundle::searchset_to_json(
            bundle,
            |resource| resource,
        ))
    }
}

fn build_self_link(base_url: &str, patient_id: Option<&str>, pairs: &[(String, String)]) -> String {
    let query: String = pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                k,
                url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    let url = crate::public_url::PublicUrl::parse(base_url)
        .expect("request public base was built from validated configuration");
    match patient_id {
        Some(id) => url.with_segments_and_query(["Patient", id, "$everything"], &query),
        None => url.with_segments_and_query(["Patient", "$everything"], &query),
    }
}
