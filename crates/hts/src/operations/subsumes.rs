//! `$subsumes` operation on `CodeSystem`.
//!
//! Accepts a FHIR Parameters resource (POST) or query string (GET) containing
//! either `system` + `codeA` + `codeB` + optional `version`, or two
//! `valueCoding` parameters (`codingA`, `codingB`).  Returns a Parameters
//! resource whose single `outcome` value is one of:
//!
//! - `"equivalent"` — the two codes are identical
//! - `"subsumes"` — codeA is an ancestor of codeB
//! - `"subsumed-by"` — codeA is a descendant of codeB
//! - `"not-subsumed"` — no hierarchical relationship exists
//!
//! The hierarchy is the one the code system states by nesting concepts and by
//! its parent and child properties, taken together
//! ([`crate::import::hierarchy_edges`]). A code system whose
//! `hierarchyMeaning` is not `is-a` is refused
//! ([`crate::backends::hierarchy::ensure_hierarchy_means_subsumption`]), and a
//! code the code system does not have is answered with a `code-invalid` issue
//! that names the code, the code system and the parameter.
//!
//! Spec: <https://hl7.org/fhir/codesystem-operation-subsumes.html>

use axum::{
    Json,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use crate::error::HtsError;
use crate::state::AppState;
use crate::traits::{CodeSystemOperations, TerminologyBackend};
use crate::types::{SubsumesRequest, SubsumptionOutcome};

use super::format::{ResponseFormat, fhir_respond, negotiate_format};
use super::params::{
    extract_coding, extract_parameter_array, find_str_param, parse_query_string,
    query_params_to_fhir_params,
};

/// Core subsumption logic shared by the POST and GET handlers.
///
/// Accepts two input forms (detected by inspecting `params`):
///
/// - **Bare code form** — `system` + `codeA` + `codeB` as separate parameters.
/// - **Coding form** — `codingA` and `codingB` as `valueCoding` objects.
///   Both codings must reference the same code system; an HTTP 400 is returned
///   if they differ.
///
/// ## Returns
///
/// A FHIR `Parameters` resource with a single `outcome` parameter whose
/// `valueCode` is one of `"equivalent"`, `"subsumes"`, `"subsumed-by"`, or
/// `"not-subsumed"`.
///
/// ## Errors
///
/// | Condition | Error |
/// |-----------|-------|
/// | Missing `system` (either form) | [`HtsError::InvalidData`] |
/// | Cross-system codings | [`HtsError::InvalidRequest`] |
/// | Neither form detected | [`HtsError::InvalidRequest`] |
/// | Unknown code system | [`HtsError::NotFound`] |
/// | `hierarchyMeaning` other than `is-a` | [`HtsError::ParameterNotSupported`] |
/// | Code the code system does not have | [`SubsumesError::UnknownCode`] |
async fn process_subsumes<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
) -> Result<Value, SubsumesError> {
    super::params::ensure_scalar_params_within_limit(&params)?;
    crate::modifiers::ensure_request_usable(state, &params).await?;
    // ── Resolve (system, codeA, codeB) from one of two input forms ───────────
    //
    // Form 1: bare `codeA` + `codeB` + shared `system` parameter.
    // Form 2: `codingA` (valueCoding) + `codingB` (valueCoding) — system is
    //         embedded in each Coding and they MUST be the same code system.
    let (system, code_a, code_b, form) = match (
        find_str_param(&params, "codeA"),
        find_str_param(&params, "codeB"),
    ) {
        (Some(code_a), Some(code_b)) => {
            // Bare code form — explicit `system` parameter is required. The
            // request is the problem, not a code system that cannot be found.
            let system = find_str_param(&params, "system")
                .filter(|system| !system.is_empty())
                .ok_or_else(|| {
                    HtsError::InvalidData(
                        "$subsumes needs the code system of codeA and codeB: \
                         the system parameter is missing"
                            .into(),
                    )
                })?;
            (system, code_a, code_b, InputForm::Codes)
        }
        _ => {
            if let Some(name) = coding_without_system(&params) {
                return Err(HtsError::InvalidData(format!(
                    "$subsumes needs the code system of both codes: {name} has no system"
                ))
                .into());
            }
            // Coding form — look for codingA and codingB valueCoding objects.
            match (
                extract_coding(&params, "codingA"),
                extract_coding(&params, "codingB"),
            ) {
                (Some((sys_a, code_a, _)), Some((sys_b, code_b, _))) => {
                    // FHIR spec: both codings MUST belong to the same code system.
                    if sys_a != sys_b {
                        return Err(HtsError::InvalidRequest(format!(
                            "codingA.system ({sys_a}) and codingB.system ({sys_b}) \
                             must be the same code system for $subsumes"
                        ))
                        .into());
                    }
                    (sys_a, code_a, code_b, InputForm::Codings)
                }
                _ => {
                    return Err(HtsError::InvalidRequest(
                        "Must provide either (system + codeA + codeB) \
                         or (codingA + codingB) parameters"
                            .into(),
                    )
                    .into());
                }
            }
        }
    };

    let req = SubsumesRequest {
        system,
        version: find_str_param(&params, "version"),
        code_a,
        code_b,
    };

    let ctx = TenantContext::system();
    let resp = match CodeSystemOperations::subsumes(state.backend(), &ctx, req.clone()).await {
        Ok(resp) => resp,
        Err(HtsError::NotFound(message)) => {
            return Err(
                match unknown_code(state.backend(), &ctx, &req, form).await? {
                    Some(unknown) => SubsumesError::UnknownCode(unknown),
                    None => HtsError::NotFound(message).into(),
                },
            );
        }
        Err(other) => return Err(other.into()),
    };

    let outcome_str = match resp.outcome {
        SubsumptionOutcome::Equivalent => "equivalent",
        SubsumptionOutcome::Subsumes => "subsumes",
        SubsumptionOutcome::SubsumedBy => "subsumed-by",
        SubsumptionOutcome::NotSubsumed => "not-subsumed",
    };

    Ok(json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "outcome", "valueCode": outcome_str}
        ]
    }))
}

/// Which of the two input forms a request used; it decides the parameter an
/// issue about one of the codes points at.
#[derive(Clone, Copy)]
enum InputForm {
    Codes,
    Codings,
}

impl InputForm {
    fn parameter(self, first: bool) -> &'static str {
        match (self, first) {
            (InputForm::Codes, true) => "codeA",
            (InputForm::Codes, false) => "codeB",
            (InputForm::Codings, true) => "codingA",
            (InputForm::Codings, false) => "codingB",
        }
    }
}

/// The name of a `codingA` / `codingB` parameter that carries a code and no
/// system, if there is one.
fn coding_without_system(params: &[Value]) -> Option<&'static str> {
    ["codingA", "codingB"].into_iter().find(|name| {
        params.iter().any(|param| {
            param.get("name").and_then(Value::as_str) == Some(name)
                && param.get("valueCoding").is_some_and(|coding| {
                    coding.get("code").and_then(Value::as_str).is_some()
                        && coding
                            .get("system")
                            .and_then(Value::as_str)
                            .is_none_or(str::is_empty)
                })
        })
    })
}

/// A code of a `$subsumes` request that its code system does not have.
#[derive(Debug)]
struct UnknownCode {
    code: String,
    system: String,
    /// The version of the code system that was asked, when it has one.
    version: Option<String>,
    /// The request parameter that carries the code.
    parameter: &'static str,
}

impl UnknownCode {
    /// The answer: an OperationOutcome whose one issue is `code-invalid`
    /// with the `invalid-code` terminology issue type, names the code and
    /// the code system, and points at the parameter.
    fn operation_outcome(&self) -> Value {
        let (message_id, text) = match &self.version {
            Some(version) => (
                "Unknown_Code_in_Version",
                format!(
                    "Unknown code '{}' in the CodeSystem '{}' version '{}'",
                    self.code, self.system, version
                ),
            ),
            None => (
                "Unknown_Code_in",
                format!(
                    "Unknown code '{}' in the CodeSystem '{}'",
                    self.code, self.system
                ),
            ),
        };
        json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "extension": [{
                    "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
                    "valueString": message_id
                }],
                "severity": "error",
                "code": "code-invalid",
                "details": {
                    "coding": [{
                        "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                        "code": "invalid-code"
                    }],
                    "text": text
                },
                "diagnostics": text,
                "expression": [self.parameter]
            }]
        })
    }
}

/// Why a `$subsumes` request was not answered.
#[derive(Debug)]
enum SubsumesError {
    /// Any failure the other operations share.
    Hts(HtsError),
    /// One of the two codes is not in the code system. This is a statement
    /// about the code, not a resource that is missing, so it is answered
    /// with 400 and `code-invalid`; a code system that is not stored stays
    /// [`HtsError::NotFound`].
    UnknownCode(UnknownCode),
}

impl From<HtsError> for SubsumesError {
    fn from(error: HtsError) -> Self {
        SubsumesError::Hts(error)
    }
}

impl IntoResponse for SubsumesError {
    fn into_response(self) -> Response {
        match self {
            SubsumesError::Hts(error) => error.into_response(),
            SubsumesError::UnknownCode(unknown) => {
                (StatusCode::BAD_REQUEST, Json(unknown.operation_outcome())).into_response()
            }
        }
    }
}

/// Finds the code a backend meant when it answered `$subsumes` with
/// [`HtsError::NotFound`], or `None` when the code system (at the version
/// asked for) is what is missing.
///
/// Only a failed request gets here. One read says whether the code system
/// is stored and which of the two codes it lists; the request failed, so a
/// code it lists leaves the other one as the unknown code. Only when it
/// lists neither is `codeA` tried against itself, which asks the backend "do
/// you have this code" by the rule it answers `$subsumes` with: for a code
/// system that is not case sensitive that is not the same as "is a concept
/// stored under exactly this code". `codeA` is reported when both are
/// unknown.
async fn unknown_code<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    req: &SubsumesRequest,
    form: InputForm,
) -> Result<Option<UnknownCode>, HtsError> {
    let listed = CodeSystemOperations::concept_codes_present(
        backend,
        ctx,
        &req.system,
        req.version.as_deref(),
        &[req.code_a.clone(), req.code_b.clone()],
    )
    .await?;
    if !listed.system_known {
        return Ok(None);
    }
    let first = if listed.present.contains(&req.code_a) {
        false
    } else if listed.present.contains(&req.code_b) {
        true
    } else {
        let alone = SubsumesRequest {
            system: req.system.clone(),
            version: req.version.clone(),
            code_a: req.code_a.clone(),
            code_b: req.code_a.clone(),
        };
        match CodeSystemOperations::subsumes(backend, ctx, alone).await {
            Ok(_) => false,
            Err(HtsError::NotFound(_)) => true,
            Err(other) => return Err(other),
        }
    };
    let version = match &req.version {
        Some(version) => Some(version.clone()),
        None => {
            CodeSystemOperations::code_system_version_for_url(backend, ctx, &req.system).await?
        }
    };
    Ok(Some(UnknownCode {
        code: if first { &req.code_a } else { &req.code_b }.clone(),
        system: req.system.clone(),
        version,
        parameter: form.parameter(first),
    }))
}

/// Renders the answer of [`process_subsumes`] in the negotiated format.
fn respond(result: Result<Value, SubsumesError>, format: ResponseFormat) -> Response {
    match result {
        Ok(body) => fhir_respond(body, format),
        Err(error) => error.into_response(),
    }
}

/// POST /CodeSystem/$subsumes
pub async fn subsumes_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let params = extract_parameter_array(&body)?;
    let result = super::on_request_state!(&state, &params, |st| process_subsumes(st, params).await);
    Ok(respond(result, format))
}

/// GET /CodeSystem/$subsumes?system=...&codeA=...&codeB=...
pub async fn get_subsumes_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let pairs = parse_query_string(raw.as_deref().unwrap_or(""));
    let params = query_params_to_fhir_params(pairs);
    let result = super::on_request_state!(&state, &params, |st| process_subsumes(st, params).await);
    Ok(respond(result, format))
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::Request, routing::post};
    use tower::ServiceExt;

    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::state::AppState;

    fn make_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs1', 'http://example.org/hier', '1.0', 'Hier CS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs1', 'A', 'Concept A'),
                        (2, 'cs1', 'B', 'Concept B'),
                        (3, 'cs1', 'C', 'Concept C'),
                        (4, 'cs1', 'D', 'Concept D');

                 -- A → B → C  (direct edges only)
                 INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES ('cs1', 'A', 'B'),
                        ('cs1', 'B', 'C');",
            )
            .unwrap();
            crate::backends::sqlite::schema::build_concept_closure(
                &backend.pool().get().unwrap(),
                "cs1",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/CodeSystem/$subsumes",
                post(subsumes_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    async fn post_json(app: Router, uri: &str, body: Value) -> axum::response::Response {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn outcome(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        json["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "outcome")
            .unwrap()["valueCode"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn params_body(code_a: &str, code_b: &str) -> Value {
        json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/hier"},
                {"name": "codeA", "valueCode": code_a},
                {"name": "codeB", "valueCode": code_b}
            ]
        })
    }

    #[tokio::test]
    async fn equivalent_same_code() {
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", params_body("A", "A")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "equivalent");
    }

    #[tokio::test]
    async fn a_subsumes_b_direct() {
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", params_body("A", "B")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "subsumes");
    }

    #[tokio::test]
    async fn a_subsumes_c_transitive() {
        // A → B → C: A is a two-hop ancestor of C.
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", params_body("A", "C")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "subsumes");
    }

    #[tokio::test]
    async fn c_subsumed_by_a_transitive() {
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", params_body("C", "A")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "subsumed-by");
    }

    #[tokio::test]
    async fn b_subsumed_by_a_direct() {
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", params_body("B", "A")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "subsumed-by");
    }

    #[tokio::test]
    async fn not_subsumed_unrelated() {
        // D has no hierarchical relationship to A.
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", params_body("A", "D")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "not-subsumed");
    }

    #[tokio::test]
    async fn not_subsumed_siblings() {
        // B and D are unrelated.
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", params_body("B", "D")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "not-subsumed");
    }

    #[tokio::test]
    async fn missing_system_returns_400() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "codeA", "valueCode": "A"},
                {"name": "codeB", "valueCode": "B"}
            ]
        });
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn missing_code_a_returns_400() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/hier"},
                {"name": "codeB", "valueCode": "B"}
            ]
        });
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn missing_code_b_returns_400() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/hier"},
                {"name": "codeA", "valueCode": "A"}
            ]
        });
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn unknown_system_returns_404() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://unknown.org/cs"},
                {"name": "codeA", "valueCode": "A"},
                {"name": "codeB", "valueCode": "B"}
            ]
        });
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn wrong_resource_type_returns_400() {
        let body = json!({"resourceType": "CodeSystem", "parameter": []});
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 400);
    }

    // ── codingA / codingB (valueCoding) input form ────────────────────────────

    #[tokio::test]
    async fn coding_form_subsumes_direct() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {
                    "name": "codingA",
                    "valueCoding": {"system": "http://example.org/hier", "code": "A"}
                },
                {
                    "name": "codingB",
                    "valueCoding": {"system": "http://example.org/hier", "code": "B"}
                }
            ]
        });
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "subsumes");
    }

    #[tokio::test]
    async fn coding_form_equivalent() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {
                    "name": "codingA",
                    "valueCoding": {"system": "http://example.org/hier", "code": "A"}
                },
                {
                    "name": "codingB",
                    "valueCoding": {"system": "http://example.org/hier", "code": "A"}
                }
            ]
        });
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(outcome(resp).await, "equivalent");
    }

    #[tokio::test]
    async fn cross_system_codings_returns_400() {
        // codingA and codingB from different systems — must be rejected.
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {
                    "name": "codingA",
                    "valueCoding": {"system": "http://example.org/hier", "code": "A"}
                },
                {
                    "name": "codingB",
                    "valueCoding": {"system": "http://other.org/cs", "code": "B"}
                }
            ]
        });
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn missing_coding_b_returns_400() {
        // codingA provided but codingB missing — falls through to error.
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {
                    "name": "codingA",
                    "valueCoding": {"system": "http://example.org/hier", "code": "A"}
                }
            ]
        });
        let resp = post_json(make_app(), "/CodeSystem/$subsumes", body).await;
        assert_eq!(resp.status(), 400);
    }
}
