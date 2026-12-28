//! Handlers for `POST /ValueSet/$batch-validate-code` and
//! `POST /CodeSystem/$batch-validate-code`.
//!
//! The `$batch-validate-code` operation, used by the HL7 FHIR Tx Ecosystem
//! conformance suite, accepts an input Parameters resource that bundles:
//!
//! * parameters shared by every validation: `url` (the ValueSet, or the
//!   CodeSystem, to validate against), `lenient-display-validation`,
//!   `displayLanguage` and so on;
//! * on `ValueSet`, one or more `tx-resource` parameters carrying transient
//!   ValueSet resources (or other terminology resources) to validate against;
//! * one or more `validation` parameters, each whose value is a Parameters
//!   resource describing a single code to validate. A parameter it gives
//!   itself replaces the shared one of that name.
//!
//! The response is a Parameters resource with one output entry per input
//! `validation` parameter, in the same order. Each output entry is either:
//!
//! * the Parameters resource `$validate-code` of the same resource type
//!   answers for the entry's parameters together with the shared ones; or
//! * the OperationOutcome `$validate-code` answers for them where it fails,
//!   for example because the entry names no coding/code/codeableConcept. One
//!   entry that fails does not fail the batch. The refusal of too many
//!   repeated parameters also says how many of them are shared.
//!
//! Both forms refuse a request with too many entries or too large an answer
//! ([`MAX_BATCH_VALIDATIONS`], `MAX_BATCH_RESPONSE_BYTES`) as a whole, and run
//! in the batch slots they share with `POST /`.
//!
//! Implementation strategy: this module does NOT reimplement validation. It
//! merges the shared parameters into each entry and delegates to
//! `process_vs_validate_code` or `process_validate_code` (the code paths of
//! `POST /ValueSet/$validate-code` and `POST /CodeSystem/$validate-code`). On
//! `ValueSet`, the principal `tx-resource` ValueSet is validated against as an
//! inline `valueSet`, expanded once for the whole batch — that way it does
//! not need to be persistently stored.

use axum::{
    extract::{RawQuery, State},
    http::{HeaderMap, header},
    response::Response,
};
use serde_json::{Value, json};

use crate::error::HtsError;
use crate::state::AppState;
use crate::traits::TerminologyBackend;

use super::batch::{BatchBody, ResponseEntries, TimeSlice};
use super::expand::inject_accept_language;
use super::format::{ResponseFormat, negotiate_format};
use super::params::{
    coding_entries_from_codeable_concept, ensure_codeable_concept_within_limit,
    ensure_fan_out_within_limit, ensure_request_codings_within_limit,
    ensure_scalar_params_within_limit, ensure_validation_repeats_within_limit,
    ensure_value_set_scalar_params_within_limit, extract_coding_full, find_codeable_concept_param,
    find_str_param, shared_param_bytes, take_parameter_array,
};
use super::validate_code::{
    InlineValueSet, process_validate_code, process_vs_validate_code,
    process_vs_validate_code_against,
};

/// Parameters of a `ValueSet/$batch-validate-code` request that are forwarded
/// into each delegated `$validate-code` call. Per-validation params take
/// precedence (the per-validation entry is forwarded first; `find_str_param`
/// returns the first match).
///
/// `useSupplement` is a repeated parameter — [`inherited_params`] forwards
/// all its occurrences, not just the first.
const VS_BATCH_INHERITED_KEYS: &[&str] = &[
    "lenient-display-validation",
    "displayLanguage",
    "valueSetVersion",
    "default-valueset-version",
    "abstract",
    "system-version",
    "force-system-version",
    "check-system-version",
    "date",
];

/// Parameters of a `CodeSystem/$batch-validate-code` request that are
/// forwarded into each delegated `$validate-code` call: `url` and `version`
/// name the code system, the others are the ones [`VS_BATCH_INHERITED_KEYS`]
/// has that `CodeSystem/$validate-code` reads.
const CS_BATCH_INHERITED_KEYS: &[&str] = &[
    "url",
    "version",
    "lenient-display-validation",
    "displayLanguage",
    "abstract",
    "system-version",
    "force-system-version",
    "check-system-version",
    "date",
];

/// Most `validation` parameters one `$batch-validate-code` request may carry,
/// in either form.
///
/// Every one produces an output entry.
/// [`MAX_BATCH_RESPONSE_BYTES`](super::batch::MAX_BATCH_RESPONSE_BYTES) bounds
/// what they add up to, and [`BATCH_SLOTS`](super::batch::BATCH_SLOTS) how many
/// batches run at once.
pub const MAX_BATCH_VALIDATIONS: usize = 1000;

/// Pick the principal `tx-resource` ValueSet to validate against.
///
/// Strategy:
///  1. If the batch supplies a top-level `url` parameter, return the
///     tx-resource VS whose `url` matches it.
///  2. Otherwise, return the first ValueSet tx-resource.
fn principal_value_set(params: &[Value]) -> Option<&Value> {
    let target_url = find_str_param(params, "url");
    let mut first_vs: Option<&Value> = None;

    for p in params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some("tx-resource"))
    {
        let Some(res) = p.get("resource") else {
            continue;
        };
        if res.get("resourceType").and_then(|v| v.as_str()) != Some("ValueSet") {
            continue;
        }
        if first_vs.is_none() {
            first_vs = Some(res);
        }
        if let Some(ref u) = target_url {
            if res.get("url").and_then(|v| v.as_str()) == Some(u.as_str()) {
                return Some(res);
            }
        }
    }

    first_vs
}

fn has_param(params: &[Value], name: &str) -> bool {
    params
        .iter()
        .any(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
}

/// The batch-level parameters forwarded into every `$validate-code` call:
/// those named in `keys`, in that order, then every `useSupplement`.
fn inherited_params(batch_params: &[Value], keys: &[&str]) -> Vec<Value> {
    keys.iter()
        .chain(&["useSupplement"])
        .flat_map(|key| {
            batch_params
                .iter()
                .filter(move |p| p.get("name").and_then(|v| v.as_str()) == Some(*key))
        })
        .cloned()
        .collect()
}

/// The `validation` entries of a batch request, in the order given.
///
/// More than [`MAX_BATCH_VALIDATIONS`] are refused with
/// [`HtsError::TooCostly`], before any of them runs.
fn validation_entries(params: &[Value]) -> Result<Vec<&Value>, HtsError> {
    let validations: Vec<&Value> = params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some("validation"))
        .collect();
    if validations.len() > MAX_BATCH_VALIDATIONS {
        return Err(HtsError::TooCostly(format!(
            "$batch-validate-code accepts at most {MAX_BATCH_VALIDATIONS} validation parameters \
             per request, got {}",
            validations.len()
        )));
    }
    Ok(validations)
}

/// The parameters of one `validation` entry. An entry with no Parameters
/// resource has none, and is answered like a `$validate-code` with none.
fn entry_params(validation: &Value) -> &[Value] {
    validation
        .get("resource")
        .and_then(|r| r.get("parameter"))
        .and_then(|p| p.as_array())
        .map_or(&[][..], Vec::as_slice)
}

/// What `$validate-code` answers for a request that fails with `err`, to put in
/// the place of the entry that failed.
fn err_to_outcome(err: &HtsError) -> Value {
    err.log_server_fault();
    err.to_outcome()
}

/// Adds the answer of one entry. Refuses the whole batch when its answer
/// passes [`MAX_BATCH_RESPONSE_BYTES`](super::batch::MAX_BATCH_RESPONSE_BYTES).
fn push_answer(
    answers: &mut ResponseEntries,
    answer: Result<Value, HtsError>,
) -> Result<(), HtsError> {
    let resource = answer.unwrap_or_else(|err| err_to_outcome(&err));
    answers.push(json!({ "name": "validation", "resource": resource }))
}

/// The response to `validations` entries, before the first is answered: one
/// `validation` each.
fn batch_response(format: ResponseFormat, validations: usize) -> ResponseEntries {
    let envelope = json!({ "resourceType": "Parameters", "parameter": [] });
    ResponseEntries::new(format, envelope, "parameter", validations)
}

/// Validate the code of one `validation` entry of the `ValueSet` form.
///
/// The entry's own parameters come FIRST so they override the inherited ones
/// via `find_str_param`'s first-match semantics. An entry that names its own
/// `url` or `valueSet` is a plain `$validate-code`; every other one is
/// validated against the principal ValueSet, which therefore does not need to
/// be persistently stored.
async fn validate_entry<B: TerminologyBackend>(
    state: &AppState<B>,
    v_params: &[Value],
    inherited: &[Value],
    principal: Option<&InlineValueSet>,
) -> Result<Value, HtsError> {
    // Before the entry is copied.
    ensure_codeable_concept_within_limit(v_params)?;
    ensure_validation_repeats_within_limit(v_params, inherited)?;
    let names_value_set =
        find_str_param(v_params, "url").is_some() || has_param(v_params, "valueSet");
    let params = [v_params, inherited].concat();
    match principal {
        Some(value_set) if !names_value_set => {
            process_vs_validate_code_against(state, &params, value_set).await
        }
        _ => process_vs_validate_code(state, params).await,
    }
}

/// Process a `ValueSet/$batch-validate-code` request body.
///
/// The batch's ValueSet is evaluated once for all the items that use it; when
/// it is too costly, each of them reports that. An item with a ValueSet of
/// its own succeeds or fails on its own, but the rows of all of them count
/// towards one total, and the items after it is spent are too costly as well.
pub(crate) async fn process_vs_batch_validate<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
    format: ResponseFormat,
) -> Result<Response, HtsError> {
    crate::backends::request_rows::with_total(validate_vs_batch(state, params, format)).await
}

async fn validate_vs_batch<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
    format: ResponseFormat,
) -> Result<Response, HtsError> {
    // First, and for the whole request: no entry has been read yet.
    let validations = validation_entries(&params)?;
    ensure_request_codings_within_limit(validations.iter().copied().map(entry_params))?;
    ensure_value_set_scalar_params_within_limit(&params)?;
    crate::modifiers::ensure_request_usable(state, &params).await?;
    // A batch-level VCL `url` is translated once into the principal ValueSet
    // that every item validates against.
    let principal = match find_str_param(&params, "url").filter(|u| crate::vcl::is_vcl_url(u)) {
        Some(url) => Some(crate::vcl::value_set_from_vcl_url(&url)?),
        None => principal_value_set(&params).cloned(),
    }
    .map(|value_set| InlineValueSet::for_request(value_set, &params));
    let inherited = inherited_params(&params, VS_BATCH_INHERITED_KEYS);

    // Each entry reads the inherited parameters, and its messages may name the
    // principal ValueSet.
    let label_bytes = principal.as_ref().map_or(0, |vs| vs.label().len());
    ensure_fan_out_within_limit(
        validations.len(),
        shared_param_bytes(&inherited) + label_bytes,
    )?;

    let mut answers = batch_response(format, validations.len());
    let mut slice = TimeSlice::default();
    for v in validations {
        slice.next_entry().await;
        // An entry that cannot be validated is answered with what
        // `ValueSet/$validate-code` answers for it.
        let answer = validate_entry(state, entry_params(v), &inherited, principal.as_ref()).await;
        push_answer(&mut answers, answer)?;
    }
    Ok(answers.into_response())
}

/// Whether a `CodeSystem/$batch-validate-code` entry names a code system
/// other than the shared `url`, so that the shared `url` and `version` are not
/// its own. `$validate-code` would apply that `version` to whatever system the
/// entry validates against.
///
/// In the order `CodeSystem/$validate-code` reads its input:
///
/// * `url` or its alias `system`: the entry names its code system;
/// * else a bare `code`: it is validated against the shared `url`;
/// * else a `coding`, or a `codeableConcept`: the entry names its own code
///   system when the system of the coding, or of ANY of the codings, is not
///   the shared `url` (compared without a `|version`). The shared `version`
///   is one parameter for the whole entry, so a CodeableConcept that mixes
///   the shared code system with another one gets it for neither coding: the
///   coding on the shared system is then validated at its own
///   `Coding.version`, or the version the server picks, rather than the
///   other coding at a version of a different code system.
fn names_own_code_system(v_params: &[Value], shared_url: Option<&str>) -> bool {
    if has_param(v_params, "url") || has_param(v_params, "system") {
        return true;
    }
    if has_param(v_params, "code") {
        return false;
    }
    let shared = shared_url.map(|url| url.split('|').next().unwrap_or(url));
    let differs = |system: &str| !system.is_empty() && Some(system) != shared;
    if let Some((system, ..)) = extract_coding_full(v_params, "coding") {
        return differs(&system);
    }
    find_codeable_concept_param(v_params)
        .as_ref()
        .and_then(coding_entries_from_codeable_concept)
        .is_some_and(|codings| {
            codings
                .iter()
                .filter_map(|c| c.get("system").and_then(Value::as_str))
                .any(differs)
        })
}

/// Process a `CodeSystem/$batch-validate-code` request body.
///
/// Every entry is a `CodeSystem/$validate-code` of its own parameters and the
/// inherited ones ([`CS_BATCH_INHERITED_KEYS`], `useSupplement`). An entry
/// that names its code system itself ([`names_own_code_system`]) does not
/// inherit `url` and `version`; and one with no `url` at all is validated
/// against the code system its `coding` / `codeableConcept` names.
pub(crate) async fn process_cs_batch_validate<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
    format: ResponseFormat,
) -> Result<Response, HtsError> {
    // First, and for the whole request: no entry has been read yet.
    let validations = validation_entries(&params)?;
    ensure_request_codings_within_limit(validations.iter().copied().map(entry_params))?;
    ensure_scalar_params_within_limit(&params)?;
    let inherited = inherited_params(&params, CS_BATCH_INHERITED_KEYS);
    ensure_fan_out_within_limit(validations.len(), shared_param_bytes(&inherited))?;
    let shared_url = find_str_param(&params, "url");

    let mut answers = batch_response(format, validations.len());
    let mut slice = TimeSlice::default();
    for v in validations {
        slice.next_entry().await;
        let v_params = entry_params(v);
        // Before the entry is read or copied: an entry over the limit is
        // answered as `$validate-code` answers it.
        if let Err(err) = ensure_codeable_concept_within_limit(v_params) {
            push_answer(&mut answers, Err(err))?;
            continue;
        }
        let names_code_system = names_own_code_system(v_params, shared_url.as_deref());
        let shared = inherited.iter().filter(|p| {
            let name = p.get("name").and_then(|v| v.as_str());
            !(names_code_system && matches!(name, Some("url" | "version")))
        });
        // The entry's own parameters come first: the first of a name is the
        // one `$validate-code` reads.
        let entry: Vec<Value> = v_params.iter().chain(shared).cloned().collect();
        // The entry's own Parameters resource is refused as `$validate-code`
        // refuses its body (unknown `implicitRules`, #4125); what the entry
        // names is checked by `process_validate_code`.
        let refused = v
            .get("resource")
            .and_then(crate::modifiers::find_parameters_refusal);
        let answer = match refused {
            Some(refusal) => Err(HtsError::from(refusal)),
            None => match ensure_validation_repeats_within_limit(v_params, &inherited) {
                Ok(()) => process_validate_code(state, entry).await,
                Err(err) => Err(err),
            },
        };
        push_answer(&mut answers, answer)?;
    }
    Ok(answers.into_response())
}

/// `POST /ValueSet/$batch-validate-code`
///
/// `Accept-Language` acts as a batch-level `displayLanguage`: one in the batch
/// or in a `validation` parameter takes precedence.
pub async fn vs_batch_validate_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    BatchBody { body, slot: _slot }: BatchBody,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let mut params = take_parameter_array(body)?;
    inject_accept_language(&headers, &mut params);
    super::on_request_state!(&state, &params, |st| process_vs_batch_validate(
        st, params, format
    )
    .await)
}

/// `POST /CodeSystem/$batch-validate-code`
///
/// `Accept-Language` acts as a batch-level `displayLanguage`: one in the batch
/// or in a `validation` parameter takes precedence.
pub async fn cs_batch_validate_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    BatchBody { body, slot: _slot }: BatchBody,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let mut params = take_parameter_array(body)?;
    inject_accept_language(&headers, &mut params);
    super::on_request_state!(&state, &params, |st| process_cs_batch_validate(
        st, params, format
    )
    .await)
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use axum::{Router, body::Body, extract::DefaultBodyLimit, http::Request, routing::post};
    use tower::ServiceExt;

    use super::super::batch::{MAX_BATCH_RESPONSE_BYTES, assert_same_response, one_poll};
    use super::super::format::{fhir_respond, json_bytes};
    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::operations::validate_code::{validate_code_handler, vs_validate_code_handler};
    use crate::state::AppState;

    #[test]
    fn server_faults_do_not_put_their_message_in_a_validation_slot() {
        use crate::error::SERVER_FAULT_MESSAGE;

        for error in [
            HtsError::Internal("JSON serialization failed: key must be a string".into()),
            HtsError::StorageError("Pool error: unable to open database file hts.db".into()),
        ] {
            let outcome = err_to_outcome(&error);
            assert_eq!(outcome["issue"][0]["code"], "exception");
            assert_eq!(outcome["issue"][0]["details"]["text"], SERVER_FAULT_MESSAGE);
            let text = outcome.to_string();
            assert!(!text.contains("Pool error"));
            assert!(!text.contains("hts.db"));
            assert!(!text.contains("serialization"));
        }
    }

    #[test]
    fn a_validation_slot_keeps_the_code_and_message_of_the_error() {
        for (error, code) in [
            (HtsError::NotSupported("why".into()), "not-supported"),
            (HtsError::ExpansionTooCostly("why".into()), "too-costly"),
            (HtsError::TooCostly("why".into()), "too-costly"),
            (HtsError::Busy("why".into()), "throttled"),
            (HtsError::Gone("why".into()), "deleted"),
            (HtsError::Conflict("why".into()), "conflict"),
            (HtsError::CyclicValueSet("why".into()), "processing"),
            (HtsError::VsInvalid("why".into()), "invalid"),
        ] {
            let outcome = err_to_outcome(&error);
            assert_eq!(outcome["issue"][0]["code"], code);
            assert_eq!(outcome["issue"][0]["details"]["text"], "why");
        }
    }

    fn make_app() -> Router {
        app_of(make_state())
    }

    fn make_state() -> AppState<SqliteTerminologyBackend> {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-simple', 'http://hl7.org/fhir/test/CodeSystem/simple',
                         '0.1.0', 'SimpleCS', 'active', 'complete',
                         '2024-01-01', '2024-01-01');

                 INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-other', 'http://hl7.org/fhir/test/CodeSystem/other',
                         NULL, 'OtherCS', 'active', 'complete',
                         '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs-simple', 'code1', 'Display 1'),
                        (2, 'cs-simple', 'code2', 'Display 2'),
                        (3, 'cs-other', 'other1', 'Other 1');",
            )
            .unwrap();
        }
        AppState::new(backend)
    }

    fn app_of(state: AppState<SqliteTerminologyBackend>) -> Router {
        Router::new()
            .route(
                "/ValueSet/$batch-validate-code",
                post(vs_batch_validate_handler::<SqliteTerminologyBackend>),
            )
            .route(
                "/CodeSystem/$batch-validate-code",
                post(cs_batch_validate_handler::<SqliteTerminologyBackend>),
            )
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .route(
                "/CodeSystem/$validate-code",
                post(validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    async fn post_json(app: Router, body: Value) -> axum::response::Response {
        post_to(app, "/ValueSet/$batch-validate-code", body).await
    }

    async fn post_to(app: Router, uri: &str, body: Value) -> axum::response::Response {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/fhir+json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn batch_request_with_codes(codes: &[&str]) -> Value {
        let mut params = vec![
            json!({
                "name": "tx-resource",
                "resource": {
                    "resourceType": "ValueSet",
                    "url": "urn:uuid:test-vs",
                    "status": "active",
                    "compose": {
                        "include": [{
                            "system": "http://hl7.org/fhir/test/CodeSystem/simple",
                            "concept": [
                                {"code": "code1"},
                                {"code": "code2"}
                            ]
                        }]
                    }
                }
            }),
            json!({"name": "url", "valueUri": "urn:uuid:test-vs"}),
        ];
        for c in codes {
            params.push(json!({
                "name": "validation",
                "resource": {
                    "resourceType": "Parameters",
                    "parameter": [{
                        "name": "coding",
                        "valueCoding": {
                            "system": "http://hl7.org/fhir/test/CodeSystem/simple",
                            "code": c
                        }
                    }]
                }
            }));
        }
        json!({"resourceType": "Parameters", "parameter": params})
    }

    fn validation_resource(out: &Value, idx: usize) -> &Value {
        &out["parameter"][idx]["resource"]
    }

    fn find_named<'a>(parts: &'a Value, name: &str) -> Option<&'a Value> {
        parts["parameter"]
            .as_array()?
            .iter()
            .find(|p| p["name"] == name)
    }

    #[tokio::test]
    async fn returns_parameters_envelope_with_validation_per_input() {
        let app = make_app();
        let resp = post_json(app, batch_request_with_codes(&["code1", "code2", "code3"])).await;
        assert_eq!(resp.status(), 200);

        let body = body_json(resp).await;
        assert_eq!(body["resourceType"], "Parameters");

        let outer = body["parameter"].as_array().unwrap();
        assert_eq!(outer.len(), 3, "one validation output per input");
        for v in outer {
            assert_eq!(v["name"], "validation");
        }
    }

    #[tokio::test]
    async fn code_in_value_set_returns_true_with_display() {
        let app = make_app();
        let resp = post_json(app, batch_request_with_codes(&["code1"])).await;
        let body = body_json(resp).await;

        let r = validation_resource(&body, 0);
        // Delegated path returns a Parameters resource.
        assert_eq!(r["resourceType"], "Parameters");
        assert_eq!(find_named(r, "result").unwrap()["valueBoolean"], true);
        assert_eq!(
            find_named(r, "display").unwrap()["valueString"],
            "Display 1"
        );
    }

    #[tokio::test]
    async fn code_not_in_value_set_returns_false() {
        let app = make_app();
        let resp = post_json(app, batch_request_with_codes(&["code3"])).await;
        let body = body_json(resp).await;

        let r = validation_resource(&body, 0);
        assert_eq!(r["resourceType"], "Parameters");
        assert_eq!(find_named(r, "result").unwrap()["valueBoolean"], false);
    }

    /// What the single operation answers for `parameter`, which it refuses.
    async fn single_failure(uri: &str, parameter: Value) -> Value {
        let body = json!({"resourceType": "Parameters", "parameter": parameter});
        let response = post_to(make_app(), uri, body).await;
        assert_eq!(response.status(), 400);
        body_json(response).await
    }

    fn validation(parameter: Value) -> Value {
        json!({"name": "validation", "resource": {
            "resourceType": "Parameters", "parameter": parameter
        }})
    }

    fn tx_issue_type(outcome: &Value) -> &Value {
        let coding = &outcome["issue"][0]["details"]["coding"][0];
        assert_eq!(
            coding["system"],
            "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type"
        );
        &coding["code"]
    }

    #[tokio::test]
    async fn validation_without_coding_returns_operation_outcome() {
        // Mirrors the IG `batch-validate-bad` fixture: a validation entry that
        // names `codingX` (typo) instead of `coding` must come back as the
        // OperationOutcome `ValueSet/$validate-code` answers for it, with the
        // "Unable to find code …" text and the `invalid-data` issue type.
        let value_set = json!({
            "resourceType": "ValueSet",
            "url": "urn:uuid:test-vs",
            "status": "active",
            "compose": {"include": [{
                "system": "http://hl7.org/fhir/test/CodeSystem/simple",
                "concept": [{"code": "code1"}]
            }]}
        });
        let coding_x = json!({
            "name": "codingX",
            "valueCoding": {
                "system": "http://hl7.org/fhir/test/CodeSystem/simple",
                "code": "code2"
            }
        });
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "tx-resource", "resource": value_set},
                {"name": "url", "valueUri": "urn:uuid:test-vs"},
                validation(json!([coding_x])),
                validation(json!([])),
                {"name": "validation"}
            ]
        });
        let resp = post_json(make_app(), body).await;
        assert_eq!(resp.status(), 200);

        let body = body_json(resp).await;
        let r = validation_resource(&body, 0);
        assert_eq!(r["resourceType"], "OperationOutcome");
        let issue = &r["issue"][0];
        assert_eq!(issue["severity"], "error");
        assert_eq!(issue["code"], "invalid");
        assert_eq!(tx_issue_type(r), "invalid-data");
        assert_eq!(
            issue["details"]["text"],
            "Unable to find code to validate (looked for coding | codeableConcept | \
             code+system | code+inferSystem in parameters)"
        );
        assert_eq!(r, validation_resource(&body, 1));
        assert_eq!(r, validation_resource(&body, 2));

        let single = single_failure(
            "/ValueSet/$validate-code",
            json!([{"name": "valueSet", "resource": value_set}, coding_x]),
        )
        .await;
        assert_eq!(r, &single);
    }

    /// An entry that fails for another reason is answered like the single
    /// operation too: the same issue type and text.
    #[tokio::test]
    async fn a_failed_entry_is_what_validate_code_answers() {
        let bad_language = json!([
            {"name": "url", "valueUri": "http://hl7.org/fhir/test/CodeSystem/simple"},
            {"name": "code", "valueCode": "code1"},
            {"name": "displayLanguage", "valueCode": "-x-"}
        ]);
        let no_system = json!([{"name": "code", "valueCode": "code1"}]);
        let body = json!({"resourceType": "Parameters", "parameter": [
            validation(bad_language.clone()),
            validation(no_system.clone())
        ]});
        let answer =
            body_json(post_to(make_app(), "/CodeSystem/$batch-validate-code", body).await).await;

        for (i, parameter) in [bad_language, no_system].into_iter().enumerate() {
            let single = single_failure("/CodeSystem/$validate-code", parameter).await;
            assert_eq!(validation_resource(&answer, i), &single, "{answer}");
        }
        assert_eq!(
            tx_issue_type(validation_resource(&answer, 0)),
            "invalid-display"
        );
    }

    fn cs_batch(shared: Value, validations: Vec<Value>) -> Value {
        let mut parameter = shared.as_array().unwrap().clone();
        parameter.extend(validations);
        json!({"resourceType": "Parameters", "parameter": parameter})
    }

    async fn cs_batch_answer(body: Value) -> Value {
        let response = post_to(make_app(), "/CodeSystem/$batch-validate-code", body).await;
        assert_eq!(response.status(), 200);
        body_json(response).await
    }

    fn result(answer: &Value, i: usize) -> Value {
        find_named(validation_resource(answer, i), "result").unwrap()["valueBoolean"].clone()
    }

    const SIMPLE: &str = "http://hl7.org/fhir/test/CodeSystem/simple";
    const OTHER: &str = "http://hl7.org/fhir/test/CodeSystem/other";

    #[tokio::test]
    async fn code_system_batch_validates_each_entry_against_the_shared_url() {
        let code = |c: &str| validation(json!([{"name": "code", "valueCode": c}]));
        let answer = cs_batch_answer(cs_batch(
            json!([{"name": "url", "valueUri": SIMPLE}]),
            vec![
                code("code1"),
                code("nope"),
                validation(json!([
                    {"name": "coding", "valueCoding": {"system": SIMPLE, "code": "code2"}}
                ])),
            ],
        ))
        .await;

        assert_eq!(answer["parameter"].as_array().unwrap().len(), 3);
        for entry in answer["parameter"].as_array().unwrap() {
            assert_eq!(entry["name"], "validation");
            assert_eq!(entry["resource"]["resourceType"], "Parameters");
        }
        assert_eq!(result(&answer, 0), true, "{answer}");
        assert_eq!(result(&answer, 1), false, "{answer}");
        assert_eq!(result(&answer, 2), true, "{answer}");
        let first = validation_resource(&answer, 0);
        assert_eq!(
            find_named(first, "display").unwrap()["valueString"],
            "Display 1"
        );
        assert_eq!(find_named(first, "system").unwrap()["valueUri"], SIMPLE);
    }

    #[tokio::test]
    async fn code_system_batch_entries_name_their_own_code_system() {
        let coding = |system: &str, code: &str| {
            validation(json!([
                {"name": "coding", "valueCoding": {"system": system, "code": code}}
            ]))
        };
        // No shared `url`: each coding names its code system.
        let answer = cs_batch_answer(cs_batch(
            json!([]),
            vec![
                coding(SIMPLE, "code1"),
                coding(OTHER, "other1"),
                coding(OTHER, "code1"),
                coding("http://hl7.org/fhir/test/CodeSystem/unknown", "code1"),
            ],
        ))
        .await;
        let results: Vec<Value> = (0..4).map(|i| result(&answer, i)).collect();
        assert_eq!(results, [true, true, false, false], "{answer}");

        // A shared `url` and `version` do not reach the entry that names its
        // code system with `url` or `system`.
        let named = |name: &str| {
            validation(json!([
                {"name": name, "valueUri": OTHER},
                {"name": "code", "valueCode": "other1"}
            ]))
        };
        let answer = cs_batch_answer(cs_batch(
            json!([
                {"name": "url", "valueUri": SIMPLE},
                {"name": "version", "valueString": "0.1.0"}
            ]),
            vec![
                named("url"),
                named("system"),
                validation(json!([{"name": "code", "valueCode": "other1"}])),
            ],
        ))
        .await;
        let results: Vec<Value> = (0..3).map(|i| result(&answer, i)).collect();
        assert_eq!(results, [true, true, false], "{answer}");
    }

    #[test]
    fn an_entry_on_another_code_system_names_its_own() {
        let coding = |system: &str| json!({"name": "coding", "valueCoding": {"system": system, "code": "a"}});
        let concept = |systems: &[&str]| {
            let codings: Vec<Value> = systems
                .iter()
                .map(|s| json!({"system": s, "code": "a"}))
                .collect();
            json!({"name": "codeableConcept", "valueCodeableConcept": {"coding": codings}})
        };
        let code = json!({"name": "code", "valueCode": "a"});
        let versioned = format!("{SIMPLE}|0.1.0");
        for (entry, shared, own) in [
            (vec![coding(OTHER)], Some(SIMPLE), true),
            (vec![coding(SIMPLE)], Some(SIMPLE), false),
            (vec![coding(SIMPLE)], Some(versioned.as_str()), false),
            (vec![coding(SIMPLE)], None, true),
            (vec![concept(&[OTHER])], Some(SIMPLE), true),
            (vec![concept(&[SIMPLE])], Some(SIMPLE), false),
            (vec![concept(&[SIMPLE, OTHER])], Some(SIMPLE), true),
            (vec![concept(&[])], Some(SIMPLE), false),
            (vec![code.clone()], Some(SIMPLE), false),
            // A bare `code` is what `$validate-code` reads first.
            (vec![code.clone(), coding(OTHER)], Some(SIMPLE), false),
            (
                vec![code.clone(), json!({"name": "system", "valueUri": OTHER})],
                Some(SIMPLE),
                true,
            ),
            (vec![], Some(SIMPLE), false),
        ] {
            assert_eq!(
                names_own_code_system(&entry, shared),
                own,
                "{entry:?} {shared:?}"
            );
        }
    }

    /// The shared `version` belongs to the shared `url`: an entry whose coding
    /// is on another code system is not validated at it.
    #[tokio::test]
    async fn code_system_batch_keeps_the_shared_version_off_other_code_systems() {
        let coding = |system: &str, code: &str| json!({"name": "coding", "valueCoding": {"system": system, "code": code}});
        let answer = cs_batch_answer(cs_batch(
            json!([
                {"name": "url", "valueUri": SIMPLE},
                {"name": "version", "valueString": "0.1.0"}
            ]),
            vec![
                validation(json!([coding(OTHER, "other1")])),
                validation(json!([{"name": "codeableConcept", "valueCodeableConcept": {
                    "coding": [{"system": OTHER, "code": "other1"}]
                }}])),
                validation(json!([coding(SIMPLE, "code1")])),
                validation(json!([{"name": "code", "valueCode": "code1"}])),
            ],
        ))
        .await;
        let results: Vec<Value> = (0..4).map(|i| result(&answer, i)).collect();
        assert_eq!(results, [true, true, true, true], "{answer}");
        let version = |i| find_named(validation_resource(&answer, i), "version").cloned();
        assert!(version(0).is_none(), "{answer}");
        assert_eq!(version(2).unwrap()["valueString"], "0.1.0", "{answer}");
    }

    #[tokio::test]
    async fn code_system_batch_entry_overrides_a_shared_parameter() {
        let wrong_display = |extra: Value| {
            let mut parameter = vec![
                json!({"name": "code", "valueCode": "code1"}),
                json!({"name": "display", "valueString": "Wrong"}),
            ];
            parameter.extend(extra.as_array().unwrap().clone());
            validation(Value::Array(parameter))
        };
        let answer = cs_batch_answer(cs_batch(
            json!([
                {"name": "lenient-display-validation", "valueBoolean": true},
                {"name": "url", "valueUri": SIMPLE}
            ]),
            vec![
                wrong_display(json!([])),
                wrong_display(json!([
                    {"name": "lenient-display-validation", "valueBoolean": false}
                ])),
            ],
        ))
        .await;
        assert_eq!(result(&answer, 0), true, "{answer}");
        assert_eq!(result(&answer, 1), false, "{answer}");
    }

    /// Mirrors the IG `cs-batch-validate-bad` fixture: the entry that names
    /// nothing to validate gets the OperationOutcome
    /// `CodeSystem/$validate-code` answers, and the others are still answered.
    #[tokio::test]
    async fn code_system_batch_answers_an_entry_with_no_code_with_an_outcome() {
        let coding_x =
            json!({"name": "codingX", "valueCoding": {"system": SIMPLE, "code": "code2"}});
        let answer = cs_batch_answer(cs_batch(
            json!([{"name": "url", "valueUri": SIMPLE}]),
            vec![
                validation(json!([coding_x])),
                validation(json!([{"name": "code", "valueCode": "code1"}])),
                json!({"name": "validation"}),
            ],
        ))
        .await;

        let outcome = validation_resource(&answer, 0);
        assert_eq!(outcome["resourceType"], "OperationOutcome", "{answer}");
        assert_eq!(outcome["issue"][0]["code"], "invalid");
        assert_eq!(tx_issue_type(outcome), "invalid-data");
        assert_eq!(
            outcome["issue"][0]["details"]["text"],
            "Unable to find code to validate \
             (looked for coding | codeableConcept | code in parameters)"
        );
        assert_eq!(result(&answer, 1), true, "{answer}");
        assert_eq!(outcome, validation_resource(&answer, 2));

        let single = single_failure(
            "/CodeSystem/$validate-code",
            json!([{"name": "url", "valueUri": SIMPLE}, coding_x]),
        )
        .await;
        assert_eq!(outcome, &single);
    }

    #[tokio::test]
    async fn code_system_batch_has_the_limits_of_the_value_set_form() {
        use crate::operations::params::{MAX_FAN_OUT_BYTES, MAX_SCALAR_PARAM_BYTES};

        // No entries: an empty answer. Not a Parameters resource: refused.
        let empty = cs_batch_answer(cs_batch(json!([]), vec![])).await;
        assert_eq!(empty["parameter"].as_array().unwrap().len(), 0);
        let not_parameters = json!({"resourceType": "CodeSystem"});
        let response = post_to(
            make_app(),
            "/CodeSystem/$batch-validate-code",
            not_parameters,
        )
        .await;
        assert_eq!(response.status(), 400);

        // A shared scalar past the limit refuses the request; one in an entry
        // is that entry's failure.
        let too_long = "a".repeat(MAX_SCALAR_PARAM_BYTES + 1);
        let body = cs_batch(json!([{"name": "url", "valueUri": too_long}]), vec![]);
        let response = post_to(make_app(), "/CodeSystem/$batch-validate-code", body).await;
        assert_eq!(response.status(), 400);
        let answer = cs_batch_answer(cs_batch(
            json!([{"name": "url", "valueUri": SIMPLE}]),
            vec![
                validation(json!([{"name": "code", "valueCode": too_long}])),
                validation(json!([{"name": "code", "valueCode": "code1"}])),
            ],
        ))
        .await;
        let refused = validation_resource(&answer, 0);
        assert_eq!(refused["resourceType"], "OperationOutcome", "{answer}");
        assert_eq!(refused["issue"][0]["code"], "invalid");
        assert_eq!(result(&answer, 1), true, "{answer}");

        // More entries than one request may carry.
        let too_many = cs_batch(
            json!([]),
            vec![json!({"name": "validation"}); MAX_BATCH_VALIDATIONS + 1],
        );
        let response = post_to(make_app(), "/CodeSystem/$batch-validate-code", too_many).await;
        assert_eq!(response.status(), 422);
        let refused = body_json(response).await;
        assert_eq!(refused["issue"][0]["code"], "too-costly", "{refused}");
        assert!(refused.to_string().contains("got 1001"), "{refused}");

        // Entries times the shared parameters, as for the ValueSet form.
        let shared = json!({"name": "date", "valueDateTime": "2".repeat(8000)});
        let copies = MAX_FAN_OUT_BYTES / (8000 * MAX_BATCH_VALIDATIONS) + 1;
        let within = cs_batch(json!([shared]), vec![json!({"name": "validation"}); 2]);
        assert_eq!(
            post_to(make_app(), "/CodeSystem/$batch-validate-code", within)
                .await
                .status(),
            200
        );
        let past = cs_batch(
            Value::Array(vec![shared; copies]),
            vec![json!({"name": "validation"}); MAX_BATCH_VALIDATIONS],
        );
        let response = post_to(make_app(), "/CodeSystem/$batch-validate-code", past).await;
        assert_eq!(response.status(), 422);
        let refused = body_json(response).await;
        assert_eq!(refused["issue"][0]["code"], "too-costly");
        assert!(
            refused.to_string().contains("1000 codes to validate"),
            "{refused}"
        );
    }

    fn validations_without_a_code(n: usize) -> Value {
        json!({
            "resourceType": "Parameters",
            "parameter": vec![json!({"name": "validation"}); n]
        })
    }

    #[tokio::test]
    async fn validations_at_the_cap_are_served() {
        let body = validations_without_a_code(MAX_BATCH_VALIDATIONS);
        let resp = post_json(make_app(), body).await;
        assert_eq!(resp.status(), 200);
        let body = body_json(resp).await;
        assert_eq!(
            body["parameter"].as_array().unwrap().len(),
            MAX_BATCH_VALIDATIONS
        );
    }

    #[tokio::test]
    async fn validations_past_the_cap_are_too_costly() {
        let body = validations_without_a_code(MAX_BATCH_VALIDATIONS + 1);
        let resp = post_json(make_app(), body).await;
        assert_eq!(resp.status(), 422);
        let body = body_json(resp).await;
        assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
        let text = body["issue"][0]["details"]["text"].as_str().unwrap();
        assert!(text.contains("at most 1000 validation"), "{text}");
        assert!(text.contains("got 1001"), "{text}");
        assert!(!body.to_string().contains("VALUESET_TOO_COSTLY"), "{body}");
    }

    #[tokio::test]
    async fn validations_whose_answer_passes_the_byte_limit_are_too_costly() {
        // The server's own body limit is above axum's default.
        let app = make_app().layer(DefaultBodyLimit::disable());
        // The answer repeats the unknown code.
        let code = "Z".repeat(crate::operations::params::MAX_SCALAR_PARAM_BYTES);
        let resp = post_json(app.clone(), batch_request_with_codes(&[&code])).await;
        assert_eq!(resp.status(), 200);
        let entry_bytes = json_bytes(&body_json(resp).await["parameter"][0]);

        let fits = MAX_BATCH_RESPONSE_BYTES / entry_bytes;
        assert!(
            fits < MAX_BATCH_VALIDATIONS,
            "{entry_bytes} bytes per entry"
        );
        for (n, status) in [(fits, 200), (fits + 1, 422)] {
            let body = batch_request_with_codes(&vec![code.as_str(); n]);
            let resp = post_json(app.clone(), body).await;
            assert_eq!(resp.status(), status, "{n} validations");
            if status == 422 {
                let body = body_json(resp).await;
                assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
                assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
            }
        }
    }

    #[tokio::test]
    async fn validations_honour_accept_language() {
        let state = make_state();
        state
            .backend()
            .pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO concept_designations (concept_id, language, value)
                 VALUES (1, 'de', 'Anzeige 1'), (1, 'fr', 'Affichage 1');",
            )
            .unwrap();
        let post = async |uri: &str, body: &Value| {
            let request = Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/fhir+json")
                .header("accept-language", "de")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = app_of(state.clone()).oneshot(request).await.unwrap();
            assert_eq!(resp.status(), 200);
            body_json(resp).await
        };
        const BATCH: &str = "/ValueSet/$batch-validate-code";
        let french = json!({"name": "displayLanguage", "valueCode": "fr"});
        let add = |params: &mut Value, param: &Value| {
            params["parameter"]
                .as_array_mut()
                .unwrap()
                .push(param.clone());
        };
        let display = |answer: &Value| {
            find_named(validation_resource(answer, 0), "display").unwrap()["valueString"].clone()
        };

        // The header alone: the same answer as the direct operation.
        let batch = batch_request_with_codes(&["code1"]);
        let mut single = batch["parameter"][2]["resource"].clone();
        let value_set = &batch["parameter"][0]["resource"];
        add(
            &mut single,
            &json!({"name": "valueSet", "resource": value_set}),
        );
        let direct = post("/ValueSet/$validate-code", &single).await;
        let answer = post(BATCH, &batch).await;
        assert_eq!(display(&answer), "Anzeige 1", "{answer}");
        assert_eq!(validation_resource(&answer, 0), &direct);

        // A `displayLanguage` of the batch, or of the validation, wins.
        let mut of_batch = batch.clone();
        add(&mut of_batch, &french);
        assert_eq!(display(&post(BATCH, &of_batch).await), "Affichage 1");
        let mut of_validation = batch.clone();
        add(&mut of_validation["parameter"][2]["resource"], &french);
        assert_eq!(display(&post(BATCH, &of_validation).await), "Affichage 1");
    }

    #[tokio::test]
    async fn validations_share_the_batch_slots() {
        let state = make_state().with_batch_slots(1, Duration::from_millis(20));
        let held = state.batch_slots().acquire().await.unwrap();
        for uri in [
            "/ValueSet/$batch-validate-code",
            "/CodeSystem/$batch-validate-code",
        ] {
            let resp = post_to(app_of(state.clone()), uri, validations_without_a_code(1)).await;
            assert_eq!(resp.status(), 503);
            assert_eq!(body_json(resp).await["issue"][0]["code"], "throttled");
        }

        drop(held);
        let resp = post_json(app_of(state), validations_without_a_code(1)).await;
        assert_eq!(resp.status(), 200);
    }

    /// Everything around the loop, and one entry, is answered in one poll. A
    /// full batch of that entry takes several time slices (its answer is over
    /// 4 MB), so it is not: only the loop can have given control back.
    #[tokio::test]
    async fn a_timeout_ends_validations_that_never_wait() {
        let state = make_state();
        // Refused before anything waits, and the refusal repeats the name.
        let refused = json!({"name": "x".repeat(2048), "valueBoolean": []});
        for uri in [
            "/ValueSet/$batch-validate-code",
            "/CodeSystem/$batch-validate-code",
        ] {
            let post = |n| {
                let parameter = vec![validation(json!([refused])); n];
                let body = json!({"resourceType": "Parameters", "parameter": parameter});
                let app = app_of(state.clone()).layer(DefaultBodyLimit::disable());
                post_to(app, uri, body)
            };
            // The first request on a state waits for the index of refused
            // resources to load.
            assert_eq!(post(1).await.status(), 200);

            for n in [0, 1] {
                let answer = one_poll(post(n));
                assert_eq!(answer.expect("no wait outside the loop").status(), 200);
            }
            assert!(one_poll(post(MAX_BATCH_VALIDATIONS)).is_none(), "{uri}");
            assert_eq!(post(MAX_BATCH_VALIDATIONS).await.status(), 200);
        }
    }

    /// The answer, status, headers and bytes, is the one of the whole
    /// Parameters resource built as a value.
    #[tokio::test]
    async fn the_answer_is_the_serialized_parameters() {
        let state = make_state();
        let url = json!({"name": "url", "valueUri": SIMPLE});
        let coding = |code: &str| json!([{"name": "coding", "valueCoding": {"system": SIMPLE, "code": code}}]);
        let mixed = vec![
            coding("code1"),
            json!([]),
            coding("no \"such\" \\ code\u{1} é 漢 []"),
            json!([{"name": "displayLanguage", "valueCode": "de-"}]),
            coding("code2"),
        ];
        let value_set = json!({"name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active",
            "compose": {"include": [{"system": SIMPLE}]}
        }});
        for form in ["CodeSystem", "ValueSet"] {
            for mut entries in [vec![], vec![json!([])], mixed.clone()] {
                let mut shared = Vec::new();
                if form == "CodeSystem" {
                    shared.push(url.clone());
                } else {
                    for own in &mut entries {
                        own.as_array_mut().unwrap().push(value_set.clone());
                    }
                }
                let mut expected = Vec::new();
                for own in &entries {
                    let params = [own.as_array().unwrap(), &shared[..]].concat();
                    let answer = match form {
                        "CodeSystem" => process_validate_code(&state, params).await,
                        _ => process_vs_validate_code(&state, params).await,
                    };
                    let resource = answer.unwrap_or_else(|err| err_to_outcome(&err));
                    expected.push(json!({"name": "validation", "resource": resource}));
                }
                if entries.len() > 1 {
                    let kinds: std::collections::HashSet<_> = expected
                        .iter()
                        .map(|e| e["resource"]["resourceType"].as_str())
                        .collect();
                    assert_eq!(kinds.len(), 2, "answers and failures: {expected:?}");
                }
                let expected = json!({"resourceType": "Parameters", "parameter": expected});
                let body = cs_batch(
                    Value::Array(shared),
                    entries.into_iter().map(validation).collect(),
                );
                for (query, format) in [
                    ("", ResponseFormat::Json),
                    ("?_format=xml", ResponseFormat::Xml),
                ] {
                    let uri = format!("/{form}/$batch-validate-code{query}");
                    let answer = post_to(app_of(state.clone()), &uri, body.clone()).await;
                    assert_same_response(answer, fhir_respond(expected.clone(), format)).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn a_malformed_display_language_does_not_leak_a_marker() {
        // Without a principal ValueSet the item names its own `url`.
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "displayLanguage", "valueCode": "de-"},
                {"name": "validation", "resource": {
                    "resourceType": "Parameters",
                    "parameter": [
                        {"name": "url", "valueUri": "http://example.org/vs"},
                        {"name": "coding", "valueCoding": {
                            "system": "http://hl7.org/fhir/test/CodeSystem/simple",
                            "code": "code1"
                        }}
                    ]
                }}
            ]
        });
        let body = body_json(post_json(make_app(), body).await).await;
        let issue = &validation_resource(&body, 0)["issue"][0];
        assert_eq!(issue["code"], "processing", "{body}");
        assert_eq!(issue["details"]["text"], "Invalid displayLanguage: 'de-'");
    }

    #[tokio::test]
    async fn empty_request_returns_empty_parameters() {
        let app = make_app();
        let body = json!({"resourceType": "Parameters", "parameter": []});
        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 200);

        let body = body_json(resp).await;
        assert_eq!(body["resourceType"], "Parameters");
        assert_eq!(body["parameter"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn non_parameters_body_returns_400() {
        let app = make_app();
        let body = json!({"resourceType": "ValueSet"});
        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 400);
    }

    /// A refused stored expansion is in its slot what `$validate-code`
    /// answers on its own: `not-supported` / `vs-invalid` with the message
    /// id, not a fault of the server.
    #[test]
    fn a_refused_stored_expansion_is_in_its_slot_what_the_operation_answers() {
        let err = HtsError::StoredExpansionRefused {
            message_id: "VALUESET_STORED_EXPANSION_PARTIAL",
            message: "partial".into(),
        };
        let outcome = err_to_outcome(&err);
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(outcome, err.to_outcome());
        let issue = &outcome["issue"][0];
        assert_eq!(issue["code"], "not-supported");
        assert_eq!(issue["details"]["coding"][0]["code"], "vs-invalid");
        assert_eq!(issue["details"]["text"], "partial");
        assert_eq!(
            issue["extension"][0]["valueString"],
            "VALUESET_STORED_EXPANSION_PARTIAL"
        );
    }

    #[test]
    fn principal_value_set_matches_url_when_supplied() {
        let params = vec![
            json!({"name": "tx-resource", "resource": {
                "resourceType": "ValueSet", "url": "urn:other"
            }}),
            json!({"name": "tx-resource", "resource": {
                "resourceType": "ValueSet", "url": "urn:wanted"
            }}),
            json!({"name": "url", "valueUri": "urn:wanted"}),
        ];
        let chosen = principal_value_set(&params).unwrap();
        assert_eq!(chosen["url"], "urn:wanted");
    }

    #[test]
    fn principal_value_set_falls_back_to_first_vs_when_no_url_match() {
        let params = vec![json!({"name": "tx-resource", "resource": {
            "resourceType": "ValueSet", "url": "urn:only"
        }})];
        let chosen = principal_value_set(&params).unwrap();
        assert_eq!(chosen["url"], "urn:only");
    }

    #[test]
    fn principal_value_set_skips_non_value_set_tx_resources() {
        let params = vec![
            json!({"name": "tx-resource", "resource": {
                "resourceType": "CodeSystem", "url": "urn:cs"
            }}),
            json!({"name": "tx-resource", "resource": {
                "resourceType": "ValueSet", "url": "urn:vs"
            }}),
        ];
        let chosen = principal_value_set(&params).unwrap();
        assert_eq!(chosen["url"], "urn:vs");
    }

    #[test]
    fn inherited_params_follow_the_key_order_and_keep_repeats() {
        let batch = vec![
            json!({"name": "useSupplement", "valueCanonical": "http://s|1"}),
            json!({"name": "displayLanguage", "valueCode": "de"}),
            json!({"name": "url", "valueUri": "urn:vs"}),
            json!({"name": "useSupplement", "valueCanonical": "http://s|2"}),
            json!({"name": "lenient-display-validation", "valueBoolean": true}),
            json!({"name": "validation"}),
        ];
        let inherited = inherited_params(&batch, VS_BATCH_INHERITED_KEYS);
        let expected = [&batch[4], &batch[1], &batch[0], &batch[3]];
        assert_eq!(inherited.iter().collect::<Vec<_>>(), expected);
    }

    #[tokio::test]
    async fn a_parameter_of_the_entry_overrides_the_batch_level_one() {
        let mut body = batch_request_with_codes(&["code1", "code1"]);
        let parameter = body["parameter"].as_array_mut().unwrap();
        parameter.push(json!({"name": "lenient-display-validation", "valueBoolean": true}));
        for entry in &mut parameter[2..4] {
            entry["resource"]["parameter"][0]["valueCoding"]["display"] = json!("Wrong");
        }
        parameter[3]["resource"]["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "lenient-display-validation", "valueBoolean": false}));

        let answer = body_json(post_json(make_app(), body).await).await;
        let result = |i| {
            find_named(validation_resource(&answer, i), "result").unwrap()["valueBoolean"].clone()
        };
        assert_eq!(result(0), true, "{answer}");
        assert_eq!(result(1), false, "{answer}");
    }
}
