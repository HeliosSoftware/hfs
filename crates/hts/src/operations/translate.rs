//! Handler for `ConceptMap/$translate`.
//!
//! Reads the request, asks the backend to translate each concept it names
//! ([`ConceptMapOperations::translate`], whose rules are in
//! [`crate::translate_engine`]) and writes the answer in the form of the FHIR
//! version this server is built for.
//!
//! # The request
//!
//! The parameter names of R4 and of R5 are both read, whichever version the
//! server speaks:
//!
//! | | R4 | R5 |
//! |---|---|---|
//! | the concept to translate | `code` + `system`, `coding`, `codeableConcept` | `sourceCode` + `sourceSystem` (or `system`), `sourceCoding`, `sourceCodeableConcept` |
//! | its code system version | `version` | `version` |
//! | the target concept, to ask what maps to it | `reverse` = true, which makes the concept above a target concept | `targetCode` + `targetSystem`, `targetCoding`, `targetCodeableConcept` |
//! | the code system wanted | `targetsystem` | `targetSystem` |
//! | the value set the concept is in | `source` | `sourceScope` |
//! | the value set the targets have to be in | `target` | `targetScope` |
//! | the map | `url`, `conceptMapVersion` | `url`, `conceptMapVersion` |
//!
//! `reverse` is not an R5 parameter: a server built for R5 refuses it (400,
//! `not-supported`). Every coding of a CodeableConcept is translated, up to
//! [`MAX_CODINGS`].
//!
//! # The answer
//!
//! A `Parameters` resource: `result`, `message`, one `match` per mapping, an
//! `error` per target code that is not valid in its code system, a
//! `used-conceptmap` per map a delegation (`unmapped.mode = other-map`) went
//! through, and `issues` (an OperationOutcome) saying why the map the
//! request named gave no translation. A `match` has `concept` (the target
//! Coding) or `noMap`, `originMap`, `sourceConcept`, and where the map has
//! them `sourceComment`, `targetComment`, `dependsOn` and `product`. The
//! relationship is `relationship` with the R5 codes on an R5 server, and
//! `equivalence` with the R4 codes on an R4 server, which also repeats
//! `originMap` as `source`.
//!
//! # FHIR specification
//! <https://hl7.org/fhir/conceptmap-operation-translate.html>,
//! <https://hl7.org/fhir/R4/conceptmap-operation-translate.html>

use axum::{
    Json,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, header},
    response::Response,
};
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use crate::backends::{MAX_TRANSLATE_MATCHES, ensure_translate_within};
use crate::error::HtsError;
use crate::state::AppState;
use crate::traits::{ConceptMapOperations, TerminologyBackend};
use crate::translate_engine::versioned;
use crate::types::{TranslateIssue, TranslateRequest, TranslateResponse, TranslationMatch};

use super::format::{fhir_respond, negotiate_format};
use super::params::{
    codeable_concept_from_parameter, coding_entries_from_codeable_concept, extract_coding_full,
    extract_parameter_array, find_str_param, parse_query_string, query_params_to_fhir_params,
};

/// The most codings of a CodeableConcept that one request may ask to
/// translate. Each is a translation of its own.
pub const MAX_CODINGS: usize = 20;

/// Whether this server speaks the R5 form of the operation.
const R5_FORM: bool = cfg!(any(feature = "R5", feature = "R6"));

const MESSAGE_ID_EXTENSION: &str =
    "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id";
const TX_ISSUE_TYPE: &str = "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type";

/// A concept the request names: code system, code, code system version.
type Named = (Option<String>, String, Option<String>);

fn first_param(params: &[Value], names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| find_str_param(params, name))
        .filter(|value| !value.is_empty())
}

/// The concepts named by one side of the request: `code_names` with
/// `system`, else a Coding, else every coding of a CodeableConcept.
///
/// `None` when the request names none on this side.
fn named_concepts(
    params: &[Value],
    code_names: &[&str],
    system: Option<&str>,
    version: Option<&str>,
    coding_names: &[&str],
    codeable_concept_names: &[&str],
) -> Result<Option<Vec<Named>>, HtsError> {
    if let Some(code) = first_param(params, code_names) {
        return Ok(Some(vec![(
            system.map(str::to_owned),
            code,
            version.map(str::to_owned),
        )]));
    }
    for name in coding_names {
        if let Some((coding_system, code, _display, coding_version)) =
            extract_coding_full(params, name)
        {
            return Ok(Some(vec![(
                Some(coding_system)
                    .filter(|value| !value.is_empty())
                    .or_else(|| system.map(str::to_owned)),
                code,
                coding_version
                    .filter(|value| !value.is_empty())
                    .or_else(|| version.map(str::to_owned)),
            )]));
        }
    }
    for name in codeable_concept_names {
        let Some(concept) = params
            .iter()
            .find(|param| param.get("name").and_then(Value::as_str) == Some(*name))
            .and_then(codeable_concept_from_parameter)
        else {
            continue;
        };
        let codings = coding_entries_from_codeable_concept(&concept).unwrap_or_default();
        if codings.len() > MAX_CODINGS {
            return Err(HtsError::InvalidRequest(format!(
                "{name} has {} codings; at most {MAX_CODINGS} are translated in one request",
                codings.len()
            )));
        }
        // A coding without a code or without a system names no concept.
        let named: Vec<Named> = codings
            .iter()
            .filter_map(|coding| {
                let text = |key: &str| {
                    coding
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                Some((Some(text("system")?), text("code")?, text("version")))
            })
            .collect();
        if named.is_empty() {
            return Err(HtsError::InvalidRequest(format!(
                "{name} has no coding with a system and a code, so there is nothing to translate"
            )));
        }
        return Ok(Some(named));
    }
    Ok(None)
}

/// Translate what `params` asks for and build the `Parameters` answer.
///
/// Shared by the POST and GET handlers, the instance-level routes and the
/// batch endpoint. See the module documentation for the parameters read and
/// the answer written.
///
/// ## Errors
///
/// [`HtsError::InvalidRequest`] when the request names no concept, a code
/// without a code system, or both a source and a target concept;
/// [`HtsError::ParameterNotSupported`] for `reverse` on an R5 server.
pub(crate) async fn process_translate<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
) -> Result<Value, HtsError> {
    super::params::ensure_scalar_params_within_limit(&params)?;
    crate::modifiers::ensure_request_usable(state, &params).await?;

    // `reverse` arrives as a valueBoolean (POST) or the string "true" (GET).
    let reverse = find_str_param(&params, "reverse").is_some_and(|value| value == "true");
    if reverse && R5_FORM {
        return Err(HtsError::ParameterNotSupported(
            "The 'reverse' parameter is not defined in R5: name the target concept with \
             targetCode, targetCoding or targetCodeableConcept instead"
                .into(),
        ));
    }

    let source_system = first_param(&params, &["sourceSystem", "system"]);
    let target_system = first_param(&params, &["targetSystem", "targetsystem"]);
    let version = first_param(&params, &["version"]);
    let sources = named_concepts(
        &params,
        &["sourceCode", "code"],
        source_system.as_deref(),
        version.as_deref(),
        &["sourceCoding", "coding"],
        &["sourceCodeableConcept", "codeableConcept"],
    )?;
    let targets = named_concepts(
        &params,
        &["targetCode", "targetcode"],
        target_system.as_deref(),
        version.as_deref(),
        &["targetCoding"],
        &["targetCodeableConcept"],
    )?;

    let shared = TranslateRequest {
        url: first_param(&params, &["url"]),
        concept_map_version: first_param(&params, &["conceptMapVersion"]),
        source: first_param(&params, &["sourceScope", "source"]),
        target: first_param(&params, &["targetScope", "target"]),
        reverse,
        date: first_param(&params, &["date"]),
        ..Default::default()
    };
    let requests: Vec<TranslateRequest> = match (sources, targets) {
        (Some(_), Some(_)) => {
            return Err(HtsError::InvalidRequest(
                "Name either the concept to translate (code, coding, codeableConcept; R5 \
                 sourceCode, sourceCoding, sourceCodeableConcept) or the target concept \
                 (targetCode, targetCoding, targetCodeableConcept), not both"
                    .into(),
            ));
        }
        (Some(sources), None) => sources
            .into_iter()
            .map(|(system, code, version)| TranslateRequest {
                system,
                code,
                version,
                target_system: target_system.clone(),
                ..shared.clone()
            })
            .collect(),
        // The target concept is named: `system` is then the code system the
        // answers come from.
        (None, Some(targets)) => targets
            .into_iter()
            .map(|(system, code, version)| TranslateRequest {
                system: source_system.clone(),
                target_system: system,
                target_code: Some(code),
                version,
                reverse: false,
                ..shared.clone()
            })
            .collect(),
        (None, None) => {
            return Err(HtsError::InvalidRequest(
                "Missing source concept: provide code (with system), coding, or codeableConcept \
                 (R5 aliases sourceCode/sourceSystem, sourceCoding, sourceCodeableConcept accepted); \
                 for a reverse translation supply targetCode, targetCoding, or targetCodeableConcept"
                    .into(),
            ));
        }
    };

    // A coding that repeats an earlier one has the answer of the earlier
    // one, so it is translated once.
    let mut distinct: Vec<TranslateRequest> = Vec::with_capacity(requests.len());
    for request in requests {
        if !distinct.contains(&request) {
            distinct.push(request);
        }
    }

    // One call for all the codings: they share what is read and the budgets
    // of the engine (see `crate::translate_engine::Reader`).
    let ctx = TenantContext::system();
    // Every value set evaluated on the way counts towards one total of rows.
    let answers = crate::backends::request_rows::with_total(ConceptMapOperations::translate_all(
        state.backend(),
        &ctx,
        distinct,
    ))
    .await?;
    let answer = combine(answers);
    // Each coding is held to the limit by the engine; so is what they add up
    // to.
    ensure_translate_within(answer.matches.len(), MAX_TRANSLATE_MATCHES, "matches")?;
    Ok(parameters_of(answer))
}

/// One answer for the codings of a CodeableConcept: every match, and
/// `result` true when any coding was translated. What explains a coding
/// that was not translated is left out when another one was.
fn combine(mut answers: Vec<TranslateResponse>) -> TranslateResponse {
    if answers.len() == 1 {
        return answers.remove(0);
    }
    let result = answers.iter().any(|answer| answer.result);
    let mut combined = TranslateResponse {
        result,
        ..Default::default()
    };
    let mut messages: Vec<String> = Vec::new();
    // What a later coding repeats of an earlier one's answer is left out.
    // The matches can be many, so they are told apart by a set, in the
    // order they came.
    fn add<T: PartialEq>(to: &mut Vec<T>, items: Vec<T>) {
        for item in items {
            if !to.contains(&item) {
                to.push(item);
            }
        }
    }
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for answer in answers {
        for found in answer.matches {
            // A match that cannot be written as a key is kept.
            let key = serde_json::to_string(&found).unwrap_or_default();
            if key.is_empty() || seen.insert(key) {
                combined.matches.push(found);
            }
        }
        add(&mut combined.errors, answer.errors);
        add(&mut combined.used_concept_maps, answer.used_concept_maps);
        if answer.result || !result {
            add(&mut combined.issues, answer.issues);
            add(&mut messages, answer.message.into_iter().collect());
        }
    }
    combined.message = (!messages.is_empty()).then(|| messages.join("; "));
    combined
}

/// The `Parameters` resource for `answer`, in the form of the FHIR version
/// this server speaks.
fn parameters_of(answer: TranslateResponse) -> Value {
    let mut parameter: Vec<Value> = Vec::with_capacity(answer.matches.len() + 4);
    parameter.push(json!({"name": "result", "valueBoolean": answer.result}));
    if let Some(message) = answer.message.filter(|message| !message.is_empty()) {
        parameter.push(json!({"name": "message", "valueString": message}));
    }
    for found in &answer.matches {
        parameter.push(json!({"name": "match", "part": match_parts(found, R5_FORM)}));
    }
    for error in answer.errors {
        parameter.push(json!({"name": "error", "valueString": error}));
    }
    for map in answer.used_concept_maps {
        parameter.push(json!({"name": "used-conceptmap", "valueUri": map}));
    }
    if !answer.issues.is_empty() {
        parameter.push(json!({"name": "issues", "resource": issues_outcome(&answer.issues)}));
    }
    json!({
        "resourceType": "Parameters",
        "parameter": parameter
    })
}

fn issues_outcome(issues: &[TranslateIssue]) -> Value {
    let issue: Vec<Value> = issues
        .iter()
        .map(|issue| {
            json!({
                "extension": [{"url": MESSAGE_ID_EXTENSION, "valueString": issue.message_id}],
                "severity": "error",
                "code": issue.code,
                "details": {
                    "coding": [{"system": TX_ISSUE_TYPE, "code": issue.tx_issue_type}],
                    "text": issue.text,
                },
            })
        })
        .collect();
    json!({"resourceType": "OperationOutcome", "issue": issue})
}

fn coding(system: &str, version: Option<&str>, code: &str, display: Option<&str>) -> Value {
    let mut coding = serde_json::Map::new();
    coding.insert("system".into(), json!(system));
    if let Some(version) = version.filter(|version| !version.is_empty()) {
        coding.insert("version".into(), json!(version));
    }
    coding.insert("code".into(), json!(code));
    if let Some(display) = display.filter(|display| !display.is_empty()) {
        coding.insert("display".into(), json!(display));
    }
    Value::Object(coding)
}

/// The parts of one `match`, in the R5 form or the R4 form.
fn match_parts(found: &TranslationMatch, r5: bool) -> Vec<Value> {
    let mut parts: Vec<Value> = Vec::with_capacity(8);
    if found.no_map {
        parts.push(json!({"name": "noMap", "valueBoolean": true}));
    } else {
        parts.push(json!({
            "name": "concept",
            "valueCoding": coding(
                &found.concept_system,
                found.concept_version.as_deref(),
                &found.concept_code,
                found.concept_display.as_deref(),
            ),
        }));
        // The map's relationship in the vocabulary of the version served. A
        // code of neither vocabulary is passed on as the map has it.
        if !found.equivalence.is_empty() {
            let stored = found.equivalence.as_str();
            if r5 {
                // R4's `unmatched` has no R5 code: it is what `noMap` says.
                if stored != "unmatched" {
                    let code = crate::translate_engine::relationship_r5(stored).unwrap_or(stored);
                    parts.push(json!({"name": "relationship", "valueCode": code}));
                }
            } else {
                let code = crate::translate_engine::equivalence_r4(stored).unwrap_or(stored);
                parts.push(json!({"name": "equivalence", "valueCode": code}));
            }
        }
    }
    if let Some(map) = found.source.as_deref().filter(|map| !map.is_empty()) {
        let canonical = versioned(map, found.map_version.as_deref());
        parts.push(json!({"name": "originMap", "valueCanonical": canonical}));
        // R4 names the map `source`; `originMap` is sent as well, for the
        // clients that read the newer name.
        if !r5 {
            parts.push(json!({"name": "source", "valueCanonical": canonical}));
        }
    }
    if let Some(comment) = found.source_comment.as_deref() {
        parts.push(json!({"name": "sourceComment", "valueString": comment}));
    }
    if let (Some(system), Some(code)) =
        (found.source_system.as_deref(), found.source_code.as_deref())
    {
        parts.push(json!({
            "name": "sourceConcept",
            "valueCoding": coding(system, found.source_version.as_deref(), code, None),
        }));
    }
    if let Some(comment) = found.target_comment.as_deref() {
        parts.push(json!({"name": "targetComment", "valueString": comment}));
    }
    if let Some(note) = found.note.as_deref() {
        parts.push(json!({"name": "note", "valueString": note}));
    }
    for (name, attributes) in [
        ("dependsOn", &found.depends_on),
        ("product", &found.product),
    ] {
        for attribute in attributes {
            if let Some(attribute_parts) = attribute_parts(attribute, r5) {
                parts.push(json!({"name": name, "part": attribute_parts}));
            }
        }
    }
    parts
}

/// One `dependsOn` or `product` of a match, from the stored form
/// (`attribute` and a `value[x]`). R5 names the parts `attribute` and
/// `value`; R4 names them `element` and `concept`, a Coding.
fn attribute_parts(stored: &Value, r5: bool) -> Option<Vec<Value>> {
    let stored = stored.as_object()?;
    let attribute = stored.get("attribute").and_then(Value::as_str);
    let value = stored
        .iter()
        .find(|(key, _)| key.starts_with("value") && key.len() > "value".len());
    let mut parts = Vec::with_capacity(2);
    if let Some(attribute) = attribute {
        let name = if r5 { "attribute" } else { "element" };
        parts.push(json!({"name": name, "valueUri": attribute}));
    }
    match value {
        Some((key, value)) if r5 => {
            let mut part = serde_json::Map::new();
            part.insert("name".into(), json!("value"));
            part.insert(key.clone(), value.clone());
            parts.push(Value::Object(part));
        }
        Some((key, value)) => {
            let concept = if key == "valueCoding" {
                value.clone()
            } else {
                // R4 has only a Coding to say the value with.
                let code = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                json!({"code": code})
            };
            parts.push(json!({"name": "concept", "valueCoding": concept}));
        }
        None => {}
    }
    (!parts.is_empty()).then_some(parts)
}

/// POST /ConceptMap/$translate
pub async fn translate_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let params = extract_parameter_array(&body)?;
    Ok(fhir_respond(
        process_translate(&state, params).await?,
        format,
    ))
}

/// GET /ConceptMap/$translate?code=...&system=...
pub async fn get_translate_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let pairs = parse_query_string(raw.as_deref().unwrap_or(""));
    let params = query_params_to_fhir_params(pairs);
    Ok(fhir_respond(
        process_translate(&state, params).await?,
        format,
    ))
}

// ── Instance-level: /ConceptMap/{id}/$translate ───────────────────────────────

/// Inject (or replace) the `url` parameter in a params list.
fn inject_url(mut params: Vec<Value>, url: String) -> Vec<Value> {
    params.retain(|p| p.get("name").and_then(|v| v.as_str()) != Some("url"));
    let mut with_url = vec![json!({"name": "url", "valueUri": url})];
    with_url.append(&mut params);
    with_url
}

/// POST /ConceptMap/{id}/$translate
///
/// Resolves the ConceptMap canonical URL from its FHIR `id`, then delegates to
/// the same translate logic used by the system-level endpoint.
pub async fn translate_by_id_post<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let url = state
        .backend()
        .resource_url_by_id("ConceptMap", &id)
        .ok_or_else(|| HtsError::NotFound(format!("ConceptMap/{id}")))?;

    let raw_params = super::params::optional_parameter_array(body.as_ref().map(|Json(v)| v))?;
    Ok(fhir_respond(
        process_translate(&state, inject_url(raw_params, url)).await?,
        format,
    ))
}

/// GET /ConceptMap/{id}/$translate?code=...&system=...
pub async fn get_translate_by_id<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let url = state
        .backend()
        .resource_url_by_id("ConceptMap", &id)
        .ok_or_else(|| HtsError::NotFound(format!("ConceptMap/{id}")))?;

    let pairs = parse_query_string(raw.as_deref().unwrap_or(""));
    let params = query_params_to_fhir_params(pairs);
    Ok(fhir_respond(
        process_translate(&state, inject_url(params, url)).await?,
        format,
    ))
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
        make_app_with("")
    }

    /// [`make_app`] with the rows `more_rows` (SQL) adds.
    fn make_app_with(more_rows: &str) -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-src', 'http://example.org/src', '1.0', 'Source CS',
                         'active', 'complete', '2024-01-01', '2024-01-01'),
                        ('cs-tgt', 'http://example.org/tgt', '1.0', 'Target CS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs-src', 'A', 'Alpha'),
                        (2, 'cs-src', 'B', 'Beta'),
                        (10, 'cs-tgt', 'X', 'X-Ray'),
                        (11, 'cs-tgt', 'Y', 'Yankee');

                 INSERT INTO concept_maps
                     (id, url, version, source_uri, target_uri, status, created_at)
                 VALUES ('cm1', 'http://example.org/cm', '1.0',
                         'http://example.org/src', 'http://example.org/tgt',
                         'active', '2024-01-01');

                 INSERT INTO concept_map_elements
                     (map_id, source_system, source_code, target_system, target_code, equivalence)
                 VALUES ('cm1', 'http://example.org/src', 'A',
                         'http://example.org/tgt', 'X', 'equivalent'),
                        ('cm1', 'http://example.org/src', 'B',
                         'http://example.org/tgt', 'Y', 'wider');",
            )
            .unwrap();
            conn.execute_batch(more_rows).unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/ConceptMap/$translate",
                post(translate_handler::<SqliteTerminologyBackend>),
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

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    // ── Happy path ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn translate_returns_parameters_resource() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "A"},
                {"name": "system", "valueUri": "http://example.org/src"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "Parameters");
    }

    #[tokio::test]
    async fn translate_result_true_on_match() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "A"},
                {"name": "system", "valueUri": "http://example.org/src"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result_param["valueBoolean"], true);
    }

    #[tokio::test]
    async fn translate_match_contains_concept_coding() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "A"},
                {"name": "system", "valueUri": "http://example.org/src"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let match_param = params.iter().find(|p| p["name"] == "match").unwrap();
        let parts = match_param["part"].as_array().unwrap();

        let concept = parts.iter().find(|p| p["name"] == "concept").unwrap();
        assert_eq!(concept["valueCoding"]["code"], "X");
        assert_eq!(concept["valueCoding"]["system"], "http://example.org/tgt");
        // A target has no display unless the map gives one
        // (`unmapped.display`).
        assert!(concept["valueCoding"].get("display").is_none());
    }

    #[tokio::test]
    async fn translate_match_contains_equivalence() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "A"},
                {"name": "system", "valueUri": "http://example.org/src"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let match_param = params.iter().find(|p| p["name"] == "match").unwrap();
        let parts = match_param["part"].as_array().unwrap();

        // The build emits `equivalence` for R4/R4B and `relationship` for R5/R6;
        // either name carries the same valueCode.
        let key = if cfg!(any(feature = "R5", feature = "R6")) {
            "relationship"
        } else {
            "equivalence"
        };
        let equiv = parts.iter().find(|p| p["name"] == key).unwrap();
        assert_eq!(equiv["valueCode"], "equivalent");
    }

    #[tokio::test]
    async fn translate_result_false_on_no_match() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "UNKNOWN"},
                {"name": "system", "valueUri": "http://example.org/src"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result_param["valueBoolean"], false);
    }

    /// R4 `reverse`: the concept named is a target concept, and the match
    /// gives the source concept that maps to it in `sourceConcept`.
    #[cfg(not(any(feature = "R5", feature = "R6")))]
    #[tokio::test]
    async fn translate_reverse_finds_source_code() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "X"},
                {"name": "system", "valueUri": "http://example.org/tgt"},
                {"name": "reverse", "valueBoolean": true}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result_param["valueBoolean"], true);

        let match_param = params.iter().find(|p| p["name"] == "match").unwrap();
        let parts = match_param["part"].as_array().unwrap();
        let concept = parts.iter().find(|p| p["name"] == "concept").unwrap();
        assert_eq!(concept["valueCoding"]["code"], "X");
        assert_eq!(concept["valueCoding"]["system"], "http://example.org/tgt");
        let source = parts.iter().find(|p| p["name"] == "sourceConcept").unwrap();
        assert_eq!(source["valueCoding"]["code"], "A");
        assert_eq!(source["valueCoding"]["system"], "http://example.org/src");
    }

    /// `reverse` is not an R5 parameter: an R5 server refuses it as the
    /// request's fault, and says how to ask instead.
    #[cfg(any(feature = "R5", feature = "R6"))]
    #[tokio::test]
    async fn translate_reverse_is_refused_in_r5() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "sourceCode", "valueCode": "A"},
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "reverse", "valueBoolean": true}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 400);
        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "OperationOutcome");
        assert_eq!(json["issue"][0]["code"], "not-supported");
        assert_eq!(
            json["issue"][0]["details"]["text"],
            "The 'reverse' parameter is not defined in R5: name the target concept with \
             targetCode, targetCoding or targetCodeableConcept instead"
        );
    }

    // ── Coding / CodeableConcept source spellings (#287) ───────────────────────

    /// The spec allows the source concept as a `coding`, but the handler only read the
    /// scalar `code` + `system` pair, so this shape 400'd as "Missing required
    /// parameter". Regression test for #287.
    #[tokio::test]
    async fn translate_accepts_coding_param() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "coding", "valueCoding": {
                    "system": "http://example.org/src",
                    "code": "A"
                }},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);

        let m = params.iter().find(|p| p["name"] == "match").unwrap();
        let concept = m["part"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "concept")
            .unwrap();
        assert_eq!(concept["valueCoding"]["code"], "X");
    }

    /// R5 spelling of the same input.
    #[tokio::test]
    async fn translate_accepts_source_coding_param() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "sourceCoding", "valueCoding": {
                    "system": "http://example.org/src",
                    "code": "A"
                }},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let result = json["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "result")
            .unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    /// A `codeableConcept` with one coding translates it.
    #[tokio::test]
    async fn translate_accepts_codeable_concept_param() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "codeableConcept", "valueCodeableConcept": {
                    "coding": [{"system": "http://example.org/src", "code": "A"}]
                }},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let result = json["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "result")
            .unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    /// `targetCoding` drives reverse mode the same way a bare `targetCode` does.
    #[tokio::test]
    async fn translate_accepts_target_coding_param_for_reverse() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "targetCoding", "valueCoding": {
                    "system": "http://example.org/tgt",
                    "code": "X"
                }}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);

        let m = params.iter().find(|p| p["name"] == "match").unwrap();
        let source = m["part"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "sourceConcept")
            .unwrap();
        assert_eq!(source["valueCoding"]["code"], "A");
    }

    /// An explicit `code` outranks a `coding` sent alongside it, so a request mixing the
    /// spellings translates what the caller named rather than silently preferring one.
    #[tokio::test]
    async fn translate_scalar_code_wins_over_coding() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code",   "valueCode": "A"},
                {"name": "system", "valueUri": "http://example.org/src"},
                {"name": "coding", "valueCoding": {
                    "system": "http://example.org/src",
                    "code": "no-such-code"
                }},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);

        let m = params.iter().find(|p| p["name"] == "match").unwrap();
        let concept = m["part"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "concept")
            .unwrap();
        assert_eq!(concept["valueCoding"]["code"], "X");
    }

    // ── Error cases ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn translate_missing_code_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/src"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 400);
    }

    /// When no source concept is supplied, the 400 OperationOutcome must name
    /// every accepted spelling — including the Coding/CodeableConcept ones — so a
    /// client that sent a spec-legal-but-unread shape (e.g. R5 `sourceCoding`) has
    /// a hint about what HTS accepts. Regression test for #288: the old message
    /// listed only `code`/`sourceCode`/`targetCode`. Assert substring-contains per
    /// spelling (not exact-equality) so rewording the prose doesn't spuriously
    /// break CI while still guaranteeing each alias stays discoverable.
    #[tokio::test]
    async fn translate_missing_code_diagnostics_names_accepted_spellings() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/src"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 400);

        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "OperationOutcome");
        assert_eq!(json["issue"][0]["code"], "invalid");
        let diag = json["issue"][0]["diagnostics"]
            .as_str()
            .expect("diagnostics string");
        for spelling in [
            "sourceCoding",
            "coding",
            "sourceCodeableConcept",
            "codeableConcept",
            "sourceCode",
            "targetCoding",
            "targetCode",
        ] {
            assert!(
                diag.contains(spelling),
                "diagnostics must name the accepted `{spelling}` spelling, got: {diag}"
            );
        }
    }

    #[tokio::test]
    async fn translate_wrong_resource_type_returns_400() {
        let app = make_app();
        let body = json!({"resourceType": "ConceptMap", "parameter": []});

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 400);
    }

    // ── R5 parameter names + no-URL translation (tx-ecosystem IG) ──────────────

    /// `sourceCode` + `sourceSystem` + `targetSystem` (no `url`) — R5 names.
    /// Mirrors the IG `translate/translate-1` fixture shape.
    #[tokio::test]
    async fn translate_r5_param_names_without_url_finds_match() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "sourceCode",   "valueCode": "A"},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);

        let m = params.iter().find(|p| p["name"] == "match").unwrap();
        let parts = m["part"].as_array().unwrap();
        let concept = parts.iter().find(|p| p["name"] == "concept").unwrap();
        assert_eq!(concept["valueCoding"]["code"], "X");
        assert_eq!(concept["valueCoding"]["system"], "http://example.org/tgt");
    }

    /// Reverse translation the R5 way: `targetCode` + `targetSystem` name
    /// the target concept, `sourceSystem` where the answers come from. Read
    /// on an R4 server too.
    #[tokio::test]
    async fn translate_reverse_via_target_code_gives_the_source_concept() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "targetCode",   "valueCode": "X"},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let m = params.iter().find(|p| p["name"] == "match").unwrap();
        let parts = m["part"].as_array().unwrap();

        // `concept` is the target side of the mapping (the concept asked
        // for) and `sourceConcept` the source side (the answer).
        let concept = parts.iter().find(|p| p["name"] == "concept").unwrap();
        assert_eq!(concept["valueCoding"]["code"], "X");
        assert_eq!(concept["valueCoding"]["system"], "http://example.org/tgt");

        let source = parts.iter().find(|p| p["name"] == "sourceConcept").unwrap();
        assert_eq!(source["valueCoding"]["code"], "A");
        assert_eq!(source["valueCoding"]["system"], "http://example.org/src");
    }

    /// The parts of a match, forward and reverse alike: R5 has `concept`,
    /// `relationship`, `originMap` and `sourceConcept`; R4 has `equivalence`
    /// for `relationship` and repeats the map as `source`.
    #[tokio::test]
    async fn translate_match_has_the_parts_of_the_version_served() {
        for parameters in [
            json!([
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "sourceCode",   "valueCode": "A"},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]),
            json!([
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "targetCode",   "valueCode": "X"},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]),
        ] {
            let body = json!({"resourceType": "Parameters", "parameter": parameters});
            let resp = post_json(make_app(), "/ConceptMap/$translate", body).await;
            assert_eq!(resp.status(), 200);
            let json = body_json(resp).await;
            let params = json["parameter"].as_array().unwrap();
            let m = params.iter().find(|p| p["name"] == "match").unwrap();
            let parts = m["part"].as_array().unwrap();

            let mut names: Vec<&str> = parts.iter().filter_map(|p| p["name"].as_str()).collect();
            names.sort_unstable();
            let expected: Vec<&str> = if cfg!(any(feature = "R5", feature = "R6")) {
                vec!["concept", "originMap", "relationship", "sourceConcept"]
            } else {
                vec![
                    "concept",
                    "equivalence",
                    "originMap",
                    "source",
                    "sourceConcept",
                ]
            };
            assert_eq!(names, expected, "{json}");

            let part = |name: &str| parts.iter().find(|p| p["name"] == name).unwrap();
            assert_eq!(
                part("concept")["valueCoding"],
                json!({"system": "http://example.org/tgt", "code": "X"})
            );
            assert_eq!(
                part("sourceConcept")["valueCoding"],
                json!({"system": "http://example.org/src", "code": "A"})
            );
            assert_eq!(
                part("originMap")["valueCanonical"],
                "http://example.org/cm|1.0"
            );
            if !cfg!(any(feature = "R5", feature = "R6")) {
                assert_eq!(
                    part("source")["valueCanonical"],
                    "http://example.org/cm|1.0"
                );
            }
        }
    }

    /// The relationship is said in the vocabulary of the version served,
    /// whichever the map was written in: the R4 `wider` is the R5
    /// `source-is-narrower-than-target`.
    #[tokio::test]
    async fn translate_converts_the_relationship_to_the_version_served() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/src"},
                {"name": "code",   "valueCode": "B"}
            ]
        });
        let resp = post_json(make_app(), "/ConceptMap/$translate", body).await;
        let json = body_json(resp).await;
        let m = json["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "match")
            .unwrap()
            .clone();
        let parts = m["part"].as_array().unwrap();
        if cfg!(any(feature = "R5", feature = "R6")) {
            let rel = parts.iter().find(|p| p["name"] == "relationship").unwrap();
            assert_eq!(rel["valueCode"], "source-is-narrower-than-target");
        } else {
            let equiv = parts.iter().find(|p| p["name"] == "equivalence").unwrap();
            assert_eq!(equiv["valueCode"], "wider");
        }
    }

    /// A code without a code system names no concept ("if a code is
    /// provided, a system must be provided"): 400, unless the request names
    /// its map, whose groups then say which code system the code is in.
    #[tokio::test]
    async fn translate_code_without_system_needs_a_named_map() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "code", "valueCode": "A"}]
        });
        let resp = post_json(make_app(), "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 400);
        let json = body_json(resp).await;
        assert_eq!(json["issue"][0]["code"], "invalid");

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cm"},
                {"name": "code", "valueCode": "A"}
            ]
        });
        let resp = post_json(make_app(), "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let m = json["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "match")
            .unwrap_or_else(|| panic!("a match: {json}"))
            .clone();
        let source = m["part"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "sourceConcept")
            .unwrap();
        assert_eq!(
            source["valueCoding"],
            json!({"system": "http://example.org/src", "code": "A"})
        );
    }

    /// Naming a source concept and a target concept in one request is
    /// ambiguous, and refused.
    #[tokio::test]
    async fn translate_source_and_target_concept_together_returns_400() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "sourceCode",   "valueCode": "A"},
                {"name": "targetCode",   "valueCode": "X"},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });
        let resp = post_json(make_app(), "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 400);
    }

    /// A CodeableConcept may not ask for more translations than
    /// [`MAX_CODINGS`].
    #[tokio::test]
    async fn translate_refuses_a_codeable_concept_with_too_many_codings() {
        let codings: Vec<Value> = (0..=MAX_CODINGS)
            .map(|n| json!({"system": "http://example.org/src", "code": format!("c{n}")}))
            .collect();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "codeableConcept", "valueCodeableConcept": {"coding": codings}}
            ]
        });
        let resp = post_json(make_app(), "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 400);
    }

    /// The limit on the matches holds for what the codings of a
    /// CodeableConcept add up to: each of these is within it, and so are two
    /// that add up to exactly the limit.
    #[tokio::test]
    async fn translate_holds_the_codings_together_to_the_match_limit() {
        let most = MAX_TRANSLATE_MATCHES;
        let (half, rest) = (most / 2, most - most / 2);
        let app = make_app_with(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i <= {rest})
             INSERT INTO concept_map_elements
                 (map_id, source_system, source_code, target_system, target_code, equivalence)
             SELECT 'cm1', 'http://example.org/src', 'HALF', 'http://example.org/tgt',
                    'T' || i, 'equivalent' FROM n WHERE i <= {half}
             UNION ALL
             SELECT 'cm1', 'http://example.org/src', 'REST', 'http://example.org/tgt',
                    'T' || i, 'equivalent' FROM n WHERE i <= {rest}
             UNION ALL
             SELECT 'cm1', 'http://example.org/src', 'MORE', 'http://example.org/tgt',
                    'T' || i, 'equivalent' FROM n;"
        ));
        let translate = |codes: &[&str]| {
            let codings: Vec<Value> = codes
                .iter()
                .map(|code| json!({"system": "http://example.org/src", "code": code}))
                .collect();
            let body = json!({
                "resourceType": "Parameters",
                "parameter": [
                    {"name": "codeableConcept", "valueCodeableConcept": {"coding": codings}}
                ]
            });
            post_json(app.clone(), "/ConceptMap/$translate", body)
        };
        for (codes, expected) in [
            (&["HALF"][..], half),
            (&["MORE"][..], rest + 1),
            (&["HALF", "REST"][..], most),
        ] {
            let resp = translate(codes).await;
            assert_eq!(resp.status(), 200, "{codes:?}");
            let json = body_json(resp).await;
            let matches = json["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["name"] == "match")
                .count();
            assert_eq!(matches, expected, "{codes:?}");
        }
        let resp = translate(&["HALF", "MORE"]).await;
        assert_eq!(resp.status(), 422);
        let json = body_json(resp).await;
        assert_eq!(json["issue"][0]["code"], "too-costly", "{json}");
    }

    /// Every coding of a CodeableConcept is looked at, not only the first:
    /// the first has no map, the second translates.
    #[tokio::test]
    async fn translate_looks_at_every_coding_of_a_codeable_concept() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                    {"system": "http://example.org/local", "code": "L1"},
                    {"system": "http://example.org/src", "code": "A"},
                    {"system": "http://example.org/src", "code": "B"}
                ]}},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });
        let resp = post_json(make_app(), "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
        let targets: Vec<&str> = params
            .iter()
            .filter(|p| p["name"] == "match")
            .flat_map(|m| m["part"].as_array().unwrap().iter())
            .filter(|part| part["name"] == "concept")
            .filter_map(|part| part["valueCoding"]["code"].as_str())
            .collect();
        assert_eq!(targets, vec!["X", "Y"]);
        // What the first coding could not be translated for is not reported
        // when another coding was translated.
        assert!(params.iter().all(|p| p["name"] != "message"), "{json}");
    }

    /// A named map this server does not have is an answer, not a 404:
    /// `result` false and an `issues` OperationOutcome saying why.
    #[tokio::test]
    async fn translate_unknown_named_map_is_an_answer() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/no-such-map"},
                {"name": "system", "valueUri": "http://example.org/src"},
                {"name": "code", "valueCode": "A"}
            ]
        });
        let resp = post_json(make_app(), "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], false);
        let issues = params.iter().find(|p| p["name"] == "issues").unwrap();
        let issue = &issues["resource"]["issue"][0];
        assert_eq!(issues["resource"]["resourceType"], "OperationOutcome");
        assert_eq!(issue["severity"], "error");
        assert_eq!(issue["code"], "not-found");
        assert_eq!(issue["details"]["coding"][0]["code"], "not-found");
        assert_eq!(
            issue["extension"][0]["valueString"],
            "TRANSLATE_CONCEPTMAP_UNKNOWN"
        );
        assert!(
            issue["details"]["text"]
                .as_str()
                .unwrap()
                .contains("http://example.org/no-such-map")
        );
    }

    #[test]
    fn dependencies_and_products_are_written_in_both_forms() {
        let found = TranslationMatch {
            equivalence: "equivalent".into(),
            concept_system: "http://example.org/tgt".into(),
            concept_code: "X".into(),
            depends_on: vec![json!({
                "attribute": "http://example.org/attr/site",
                "valueCoding": {"system": "http://example.org/sites", "code": "left"}
            })],
            product: vec![json!({
                "attribute": "http://example.org/attr/units",
                "valueString": "mg"
            })],
            ..Default::default()
        };
        let part = |parts: &[Value], name: &str| {
            parts
                .iter()
                .find(|part| part["name"] == name)
                .unwrap_or_else(|| panic!("no {name}"))
                .clone()
        };

        let r5 = match_parts(&found, true);
        assert_eq!(
            part(&r5, "dependsOn")["part"],
            json!([
                {"name": "attribute", "valueUri": "http://example.org/attr/site"},
                {"name": "value", "valueCoding": {"system": "http://example.org/sites", "code": "left"}}
            ])
        );
        assert_eq!(
            part(&r5, "product")["part"],
            json!([
                {"name": "attribute", "valueUri": "http://example.org/attr/units"},
                {"name": "value", "valueString": "mg"}
            ])
        );

        let r4 = match_parts(&found, false);
        assert_eq!(
            part(&r4, "dependsOn")["part"],
            json!([
                {"name": "element", "valueUri": "http://example.org/attr/site"},
                {"name": "concept", "valueCoding": {"system": "http://example.org/sites", "code": "left"}}
            ])
        );
        assert_eq!(
            part(&r4, "product")["part"],
            json!([
                {"name": "element", "valueUri": "http://example.org/attr/units"},
                {"name": "concept", "valueCoding": {"code": "mg"}}
            ])
        );
    }

    #[test]
    fn a_no_map_match_has_no_concept_and_no_relationship() {
        let found = TranslationMatch {
            equivalence: "unmatched".into(),
            concept_system: "http://example.org/tgt".into(),
            no_map: true,
            source: Some("http://example.org/cm".into()),
            source_system: Some("http://example.org/src".into()),
            source_code: Some("A".into()),
            source_comment: Some("not mapped".into()),
            ..Default::default()
        };
        for r5 in [true, false] {
            let parts = match_parts(&found, r5);
            let mut names: Vec<&str> = parts.iter().filter_map(|p| p["name"].as_str()).collect();
            names.sort_unstable();
            let expected: Vec<&str> = if r5 {
                vec!["noMap", "originMap", "sourceComment", "sourceConcept"]
            } else {
                vec![
                    "noMap",
                    "originMap",
                    "source",
                    "sourceComment",
                    "sourceConcept",
                ]
            };
            assert_eq!(names, expected);
        }
    }

    #[test]
    fn a_codeable_concept_answer_keeps_the_reasons_only_when_nothing_translated() {
        let failed = |message: &str| TranslateResponse {
            message: Some(message.into()),
            ..Default::default()
        };
        let translated = TranslateResponse {
            result: true,
            matches: vec![TranslationMatch {
                equivalence: "equivalent".into(),
                concept_code: "X".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let one = combine(vec![failed("no map for the first"), translated.clone()]);
        assert!(one.result);
        assert_eq!(one.message, None);
        assert_eq!(one.matches.len(), 1);

        let none = combine(vec![failed("first"), failed("second"), failed("first")]);
        assert!(!none.result);
        assert_eq!(none.message.as_deref(), Some("first; second"));
    }

    /// `originMap` is emitted as `url|version` when the ConceptMap has a version.
    #[tokio::test]
    async fn translate_emits_origin_map_canonical_with_version() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "sourceCode",   "valueCode": "A"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let m = params.iter().find(|p| p["name"] == "match").unwrap();
        let parts = m["part"].as_array().unwrap();
        let origin = parts.iter().find(|p| p["name"] == "originMap").unwrap();
        assert_eq!(origin["valueCanonical"], "http://example.org/cm|1.0");
    }

    /// Neither `code` nor `targetCode` → 400.
    #[tokio::test]
    async fn translate_missing_both_code_and_target_code_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "sourceSystem", "valueUri": "http://example.org/src"},
                {"name": "targetSystem", "valueUri": "http://example.org/tgt"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$translate", body).await;
        assert_eq!(resp.status(), 400);
    }
}
