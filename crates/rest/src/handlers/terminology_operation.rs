//! FHIR terminology operations, forwarded to `HFS_TERMINOLOGY_SERVER` (#4230).
//!
//! HFS evaluates no terminology itself. These routes send the client's request
//! to the configured terminology server and answer with what it answers:
//!
//! - `GET|POST CodeSystem/$lookup`, `CodeSystem/$validate-code`,
//!   `CodeSystem/$subsumes`
//! - `GET|POST ValueSet/$expand`, `ValueSet/$validate-code`
//! - `GET|POST ConceptMap/$translate`
//! - `GET|POST ValueSet/$lookup`, which FHIR does not define but its example
//!   transaction uses: an alias of `CodeSystem/$lookup`
//! - `GET|POST ValueSet/[id]/$expand`, `ValueSet/[id]/$validate-code`: the
//!   ValueSet is read from this server and sent along as the `valueSet`
//!   parameter, so it need not exist on the terminology server
//!
//! The other instance-level forms are not served. `$subsumes` and `$translate`
//! have no parameter HTS reads a CodeSystem or ConceptMap from; it would ignore
//! the one sent and answer from its own content.
//!
//! The caller is authorized here. The terminology server sees the operation's
//! inputs and the `Accept-Language`, never the caller's credentials.

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header::ACCEPT_LANGUAGE};
use axum::response::{IntoResponse, Response};
use helios_persistence::core::ResourceStorage;
use serde_json::{Value, json};

use crate::error::{RestError, RestResult, create_operation_outcome};
use crate::extractors::fhir_resource::FhirResourceRejection;
use crate::extractors::query_pairs::{last_value, parse_query_pairs};
use crate::extractors::{FhirResource, TenantExtractor};
use crate::middleware::content_type::negotiate_format;
use crate::responses::format_resource_response;
use crate::state::AppState;
use crate::terminology::{ForwardError, ForwardedInputs, TerminologyError, truncate_chars};

/// How much of an upstream issue's text is passed on, in characters.
const ISSUE_TEXT_CHARS: usize = 2000;

/// How many upstream issues are passed on.
const MAX_ISSUES: usize = 50;

/// One forwarded operation, as this server routes it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TerminologyOperation {
    /// The type in this server's route.
    resource_type: &'static str,
    /// With its `$`.
    pub(crate) name: &'static str,
    /// The type it is forwarded to.
    target_type: &'static str,
    /// The resource type a successful answer has.
    answers: &'static str,
}

const fn operation(
    resource_type: &'static str,
    name: &'static str,
    target_type: &'static str,
    answers: &'static str,
) -> TerminologyOperation {
    TerminologyOperation {
        resource_type,
        name,
        target_type,
        answers,
    }
}

static OPERATIONS: [TerminologyOperation; 7] = [
    operation("CodeSystem", "$lookup", "CodeSystem", "Parameters"),
    operation("CodeSystem", "$validate-code", "CodeSystem", "Parameters"),
    operation("CodeSystem", "$subsumes", "CodeSystem", "Parameters"),
    operation("ValueSet", "$expand", "ValueSet", "ValueSet"),
    operation("ValueSet", "$validate-code", "ValueSet", "Parameters"),
    operation("ValueSet", "$lookup", "CodeSystem", "Parameters"),
    operation("ConceptMap", "$translate", "ConceptMap", "Parameters"),
];

impl TerminologyOperation {
    /// The operation served as `[resource_type]/[name]`.
    pub(crate) fn find(resource_type: &str, name: &str) -> Option<&'static Self> {
        OPERATIONS
            .iter()
            .find(|op| op.resource_type == resource_type && op.name == name)
    }

    fn target(&self) -> String {
        format!("{}/{}", self.target_type, self.name)
    }
}

/// The CapabilityStatement `operation` entries of a resource type. The
/// `ValueSet/$lookup` alias is not listed: no OperationDefinition describes it.
pub(crate) fn advertised(resource_type: &str) -> impl Iterator<Item = Value> {
    OPERATIONS
        .iter()
        .filter(move |op| op.resource_type == resource_type && op.target_type == resource_type)
        .map(|op| {
            let name = op.name.trim_start_matches('$');
            json!({
                "name": name,
                "definition": format!(
                    "http://hl7.org/fhir/OperationDefinition/{}-{name}",
                    op.target_type
                ),
            })
        })
}

/// A terminology operation whose inputs were accepted, not yet sent.
///
/// The direct handlers and a Bundle entry (`bundle_operation`) both go through
/// it.
#[derive(Debug)]
pub(crate) struct TerminologyCall {
    operation: &'static TerminologyOperation,
    /// The stored ValueSet to send, for the instance-level forms.
    stored_id: Option<String>,
    inputs: ForwardedInputs,
}

impl TerminologyCall {
    /// Judges the inputs, reading and sending nothing.
    ///
    /// `body` is the `Parameters` of a `POST`, `None` for a `GET` or an empty
    /// `POST`.
    pub(crate) fn prepare<S>(
        state: &AppState<S>,
        operation: &'static TerminologyOperation,
        stored_id: Option<String>,
        mut pairs: Vec<(String, String)>,
        body: Option<&Value>,
    ) -> RestResult<Self>
    where
        S: ResourceStorage + Send + Sync,
    {
        if state.terminology_forwarder().is_none() {
            return Err(RestError::NotImplemented {
                feature: format!(
                    "operation {} without a terminology server (set HFS_TERMINOLOGY_SERVER)",
                    operation.name
                ),
            });
        }
        // They shape this server's response, not the operation.
        pairs.retain(|(name, _)| name != "_format" && name != "_pretty");

        if body.is_none() && stored_id.is_none() {
            return Ok(Self {
                operation,
                stored_id,
                inputs: ForwardedInputs::Query(pairs),
            });
        }

        let mut parameters = match body {
            Some(body) => parameters_of(body, operation)?,
            None => Vec::new(),
        };
        for (name, value) in pairs {
            parameters.push(typed_parameter(&name, &value)?);
        }
        if stored_id.is_some()
            && let Some(name) = parameters
                .iter()
                .filter_map(|parameter| parameter["name"].as_str())
                .find(|name| ["url", "valueSet", "valueSetVersion"].contains(name))
        {
            return Err(RestError::BadRequest {
                message: format!(
                    "{} on a ValueSet instance takes no '{name}' parameter: the URL names the \
                     ValueSet",
                    operation.name
                ),
            });
        }
        Ok(Self {
            operation,
            stored_id,
            inputs: ForwardedInputs::Parameters(parameters),
        })
    }

    /// Whether the answer depends on what this server stores.
    pub(crate) fn reads_storage(&self) -> bool {
        self.stored_id.is_some()
    }

    /// Sends the operation and returns the resource it answers with.
    pub(crate) async fn execute<S>(
        self,
        state: &AppState<S>,
        tenant: &TenantExtractor,
        accept_language: Option<&str>,
    ) -> RestResult<Value>
    where
        S: ResourceStorage + Send + Sync,
    {
        let Self {
            operation,
            stored_id,
            mut inputs,
        } = self;
        if let Some(id) = stored_id {
            let stored = state
                .storage()
                .read(tenant.context(), "ValueSet", &id)
                .await?
                .ok_or_else(|| RestError::NotFound {
                    resource_type: "ValueSet".to_string(),
                    id,
                })?;
            if let ForwardedInputs::Parameters(parameters) = &mut inputs {
                parameters.push(json!({ "name": "valueSet", "resource": stored.content() }));
            }
        }
        // `prepare` refused the call when there is none.
        let Some(client) = state.terminology_forwarder() else {
            return Err(RestError::InternalError {
                message: "no terminology server is configured".to_string(),
            });
        };
        let answer = client
            .forward(&operation.target(), &inputs, accept_language)
            .await
            .map_err(|error| forward_failure(operation, error))?;
        let answered = answer["resourceType"].as_str();
        if answered != Some(operation.answers) {
            tracing::warn!(
                operation = operation.name,
                answered = ?answered,
                "terminology server answered with an unexpected resource type"
            );
            return Err(unusable_answer(operation));
        }
        Ok(answer)
    }
}

/// The `parameter` array of a `POST` body, which must be a `Parameters`.
fn parameters_of(body: &Value, operation: &TerminologyOperation) -> RestResult<Vec<Value>> {
    if body["resourceType"] != "Parameters" {
        return Err(RestError::BadRequest {
            message: format!(
                "POST {} requires a Parameters resource body",
                operation.name
            ),
        });
    }
    match body.get("parameter") {
        None => Ok(Vec::new()),
        Some(Value::Array(parameters)) => Ok(parameters.clone()),
        Some(_) => Err(RestError::BadRequest {
            message: "Parameters.parameter must be an array".to_string(),
        }),
    }
}

/// A query parameter as a `Parameters.parameter`, typed as the operation
/// definitions type that name. A name none of them gives another type is a
/// string.
fn typed_parameter(name: &str, value: &str) -> RestResult<Value> {
    let invalid = |expected: &str| RestError::InvalidParameter {
        param: name.to_string(),
        message: format!("expected {expected}"),
    };
    let (key, value) = match name {
        "count" | "offset" => (
            "valueInteger",
            json!(value.parse::<i32>().map_err(|_| invalid("an integer"))?),
        ),
        "abstract"
        | "activeOnly"
        | "excludeNested"
        | "excludeNotForUI"
        | "excludePostCoordinated"
        | "includeDefinition"
        | "includeDesignations"
        | "inferSystem"
        | "lenient-display-validation"
        | "reverse" => (
            "valueBoolean",
            json!(
                value
                    .parse::<bool>()
                    .map_err(|_| invalid("true or false"))?
            ),
        ),
        "url" | "system" | "context" | "source" | "target" | "targetsystem" | "targetSystem"
        | "sourceScope" | "targetScope" => ("valueUri", json!(value)),
        "exclude-system"
        | "system-version"
        | "check-system-version"
        | "force-system-version"
        | "default-valueset-version"
        | "useSupplement" => ("valueCanonical", json!(value)),
        "code" | "codeA" | "codeB" | "contextDirection" | "displayLanguage" | "sourceCode"
        | "targetCode" => ("valueCode", json!(value)),
        "date" => ("valueDateTime", json!(value)),
        _ => ("valueString", json!(value)),
    };
    Ok(json!({ "name": name, key: value }))
}

/// The client's error for an operation the terminology server did not answer.
///
/// A status that describes the client's request (`400`, `404`, `409`, `410`,
/// `422`, `501`) is passed on with the issues of its OperationOutcome. One that
/// describes this server's relation to the terminology server is not: the
/// client can do nothing about a refused credential or a redirect.
fn forward_failure(operation: &TerminologyOperation, error: ForwardError) -> RestError {
    let name = operation.name;
    let unavailable = |what: &str| RestError::ServiceUnavailable {
        message: format!("the terminology server {what} operation {name}"),
    };
    match error {
        ForwardError::Answered { status, body } => {
            tracing::debug!(
                operation = name,
                status,
                body = %truncate_chars(&body, ISSUE_TEXT_CHARS),
                "terminology server refused a forwarded operation"
            );
            match status {
                400 | 404 | 409 | 410 | 422 | 501 => {
                    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
                    RestError::TerminologyOperationFailed {
                        status,
                        outcome: upstream_outcome(&body).unwrap_or_else(|| {
                            create_operation_outcome(
                                "error",
                                issue_code(status),
                                &format!(
                                    "the terminology server answered operation {name} with HTTP \
                                     {status}"
                                ),
                            )
                        }),
                    }
                }
                429 | 503 | 504 => unavailable("is not available for"),
                _ => bad_gateway(format!(
                    "the terminology server failed operation {name} (HTTP {status})"
                )),
            }
        }
        ForwardError::Failed(TerminologyError::ResponseTooLarge { limit }) => {
            RestError::TerminologyOperationFailed {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                outcome: create_operation_outcome(
                    "error",
                    "too-costly",
                    &format!(
                        "the terminology server's answer to operation {name} is larger than this \
                         server reads ({limit} bytes)"
                    ),
                ),
            }
        }
        ForwardError::Failed(TerminologyError::Parse(reason)) => {
            tracing::warn!(operation = name, %reason, "unreadable terminology server answer");
            unusable_answer(operation)
        }
        ForwardError::Failed(error) => {
            tracing::warn!(operation = name, %error, "terminology server request failed");
            unavailable("could not be reached for")
        }
    }
}

fn unusable_answer(operation: &TerminologyOperation) -> RestError {
    bad_gateway(format!(
        "the terminology server answered operation {} with something other than a {}",
        operation.name, operation.answers
    ))
}

fn bad_gateway(message: String) -> RestError {
    RestError::TerminologyOperationFailed {
        status: StatusCode::BAD_GATEWAY,
        outcome: create_operation_outcome("error", "exception", &message),
    }
}

fn issue_code(status: StatusCode) -> &'static str {
    match status {
        StatusCode::NOT_FOUND | StatusCode::GONE => "not-found",
        StatusCode::CONFLICT => "conflict",
        StatusCode::NOT_IMPLEMENTED => "not-supported",
        StatusCode::BAD_REQUEST => "invalid",
        _ => "processing",
    }
}

/// An OperationOutcome with the issues of the one in `body`, keeping only the
/// elements that describe the problem. `None` when `body` is anything else.
fn upstream_outcome(body: &str) -> Option<Value> {
    let upstream: Value = serde_json::from_str(body).ok()?;
    if upstream["resourceType"] != "OperationOutcome" {
        return None;
    }
    let issues: Vec<Value> = upstream["issue"]
        .as_array()?
        .iter()
        .take(MAX_ISSUES)
        .filter_map(|issue| {
            // Both are mandatory; without them it is no issue.
            let mut kept = json!({
                "severity": issue["severity"].as_str()?,
                "code": issue["code"].as_str()?,
            });
            if issue["details"].is_object() {
                let mut details = json!({});
                if issue["details"]["coding"].is_array() {
                    details["coding"] = issue["details"]["coding"].clone();
                }
                if let Some(text) = issue["details"]["text"].as_str() {
                    details["text"] = json!(truncate_chars(text, ISSUE_TEXT_CHARS));
                }
                if details != json!({}) {
                    kept["details"] = details;
                }
            }
            if let Some(text) = issue["diagnostics"].as_str() {
                kept["diagnostics"] = json!(truncate_chars(text, ISSUE_TEXT_CHARS));
            }
            for element in ["location", "expression"] {
                if issue[element].is_array() {
                    kept[element] = issue[element].clone();
                }
            }
            Some(kept)
        })
        .collect();
    (!issues.is_empty()).then(|| json!({ "resourceType": "OperationOutcome", "issue": issues }))
}

/// `GET|POST /[type]/$[operation]`
pub async fn terminology_type_handler<S>(
    State(state): State<AppState<S>>,
    tenant: TenantExtractor,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync,
{
    run(&state, &tenant, None, request).await
}

/// `GET|POST /ValueSet/{id}/$expand` and `/ValueSet/{id}/$validate-code`
pub async fn terminology_instance_handler<S>(
    State(state): State<AppState<S>>,
    Path(id): Path<String>,
    tenant: TenantExtractor,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync,
{
    run(&state, &tenant, Some(id), request).await
}

async fn run<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    id: Option<String>,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync,
{
    // The route is a literal, so the first and last segments are its own.
    let path = request.uri().path();
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let operation = segments
        .next()
        .zip(segments.next_back())
        .and_then(|(resource_type, name)| TerminologyOperation::find(resource_type, name))
        .ok_or_else(|| RestError::InternalError {
            message: format!("no terminology operation is served at {path}"),
        })?;
    let pairs = parse_query_pairs(request.uri().query());
    let headers = request.headers().clone();
    let format = negotiate_format(&headers, last_value(&pairs, "_format").as_deref()).format;

    let body = if request.method() == Method::POST {
        match posted_body(request).await {
            Ok(body) => body,
            Err(rejection) => return Ok(rejection.into_response()),
        }
    } else {
        None
    };
    let accept_language = headers
        .get(ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok());

    let answer = TerminologyCall::prepare(state, operation, id, pairs, body.as_ref())?
        .execute(state, tenant, accept_language)
        .await?;
    format_resource_response(StatusCode::OK, HeaderMap::new(), &answer, format)
}

/// The resource in a `POST` body, read as every FHIR route reads one. `None`
/// for an empty body: the inputs may all be in the query, or in the path.
async fn posted_body(request: Request) -> Result<Option<Value>, FhirResourceRejection> {
    let (parts, body) = request.into_parts();
    let request = Request::from_parts(parts.clone(), body);
    let bytes = Bytes::from_request(request, &())
        .await
        .map_err(|e| match e.status() {
            StatusCode::PAYLOAD_TOO_LARGE => FhirResourceRejection::PayloadTooLarge(e.body_text()),
            _ => FhirResourceRejection::InvalidJson(e.body_text()),
        })?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let request = Request::from_parts(parts, Body::from(bytes));
    let FhirResource(body) = FhirResource::from_request(request, &()).await?;
    Ok(Some(body))
}
