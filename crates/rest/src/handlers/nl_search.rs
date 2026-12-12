//! Natural-language search translation (`POST /$nl-search`, issue #255).
//!
//! Takes free text and returns a **generated FHIR search query — not
//! results**. The client reviews the query and executes it through the
//! normal search path, so auth, tenancy, audit, and search semantics stay on
//! the one code path we already trust, and the query is editable before it
//! runs.
//!
//! Three abuse-prevention layers, none optional:
//! - The checked-in system prompt (`nl_search_prompt.md`) scopes the model to
//!   translating search intent, treats user input as data, refuses off-topic
//!   requests, and translates only the FIRST request when several are packed
//!   into one input.
//! - The model's output shape is constrained by a forced, strict tool call —
//!   a jailbroken model still cannot emit a useful free-text payload.
//! - The server never trusts the output anyway: the query is parsed and every
//!   parameter validated against the SearchParameter registry before it is
//!   returned; unknown resource types or parameters fail closed.
//!
//! A per-key sliding-window rate limiter plus a daily ceiling and an input
//! length cap protect the operator's LLM credentials; a server-wide daily
//! ceiling on provider calls bounds the total whatever the number of keys.
//! Limits are `HFS_NL_SEARCH_*`-configurable.

use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use helios_persistence::core::bulk_submit_input::redact_urls_in;
use helios_persistence::core::{ResourceStorage, SearchProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tracing::{debug, warn};

use crate::error::{RestError, RestResult};
use crate::extractors::{
    PeerIp, RateLimitPeer, SearchParams, TenantExtractor, UserKey, unknown_search_params,
};
use crate::fhir_types::get_resource_type_names_for_version;
use crate::rate_limit::{LimitKind, RateKey, RateKeys, RateLimiter};
use crate::response_body::{ReadError, read_limited, read_prefix};
use crate::state::AppState;

/// The reviewable system prompt. The live prompt appends the server's real
/// searchable vocabulary (see [`build_system_prompt`]) so it never advertises
/// a parameter this server can't execute.
pub const SYSTEM_PROMPT: &str = include_str!("nl_search_prompt.md");

/// Request body: the natural-language text to translate.
#[derive(Deserialize)]
pub struct NlSearchRequest {
    /// The user's natural-language search request.
    pub text: String,
}

/// The response: a query for the client to review and run, never results.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct NlSearchResponse {
    /// Whether the input was a supported FHIR search request.
    pub supported: bool,
    /// Target resource type of the generated query.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub target: String,
    /// The generated FHIR search query string (no leading ?).
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub query: String,
    /// Plain-language description of what the query does.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub explanation: String,
    /// Approximations or assumptions the translation made.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub caveats: Vec<String>,
    /// Why the request was unsupported (when supported is false).
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub reason: String,
}

/// What the model must emit, via a forced strict tool call.
#[derive(Deserialize, Debug)]
struct ModelOutput {
    supported: bool,
    #[serde(default)]
    resource_type: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    explanation: String,
    #[serde(default)]
    caveats: Vec<String>,
    #[serde(default)]
    reason: String,
}

/// Handler for `POST /$nl-search`.
pub async fn nl_search_handler<S>(
    State(state): State<AppState<S>>,
    tenant: TenantExtractor,
    user: UserKey,
    PeerIp(peer): PeerIp,
    Json(request): Json<NlSearchRequest>,
) -> RestResult<Response>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    let config = state.config();

    // Master switch off → indistinguishable from the route not existing.
    if !config.nl_search_enabled {
        return Err(RestError::NotFound {
            resource_type: "OperationDefinition".to_string(),
            id: "nl-search".to_string(),
        });
    }
    // Advertised but unconfigured: the UI shows setup instructions instead of
    // calling this; a direct call gets a clear answer rather than a mystery.
    let Some(api_key) = config.nl_search_api_key.clone() else {
        return Err(RestError::NotImplemented {
            feature: "natural-language search (set HFS_NL_SEARCH_API_KEY)".to_string(),
        });
    };

    let text = request.text.trim().to_string();
    if text.is_empty() {
        return Err(RestError::BadRequest {
            message: "text is required".to_string(),
        });
    }
    if text.chars().count() > config.nl_search_max_chars {
        return Err(RestError::PayloadTooLarge {
            message: format!(
                "Input is longer than {} characters",
                config.nl_search_max_chars
            ),
        });
    }

    let peer = peer.map(|ip| crate::extractors::rate_limit_peer(ip, config));
    check_rate_limit(
        &rate_limit_key(tenant.tenant_id(), &user, peer),
        config.nl_search_rate_limit,
        Duration::from_secs(config.nl_search_rate_window_secs),
        config.nl_search_daily_limit,
    )?;

    // Ground the prompt in the registry's actual vocabulary.
    let fhir_version = config.default_fhir_version;
    let system = {
        let registry = state.storage().search_param_registry(tenant.context());
        let registry = registry.read();
        build_system_prompt(fhir_version, &registry)
    };

    // Never trust the model's output as a query: parse + validate against the
    // registry before returning it.
    //
    // A model can also just have a bad sample — we have watched one leak its
    // own tool-call markup into a field. That is rare, transient, and caught by
    // the validation below, so it is worth one more roll of the dice before the
    // user sees an error. Two calls, hard maximum.
    let mut attempt = 0;
    let response = loop {
        charge_global_llm_call(
            &NL_SEARCH_GLOBAL_LIMITER,
            config.nl_search_global_daily_limit,
        )?;
        let raw = call_llm(
            &config.nl_search_base_url,
            &api_key,
            &config.nl_search_model,
            &system,
            &text,
        )
        .await?;

        let verdict = {
            let registry = state.storage().search_param_registry(tenant.context());
            let registry = registry.read();
            validate_output(raw, fhir_version, &registry)
        };

        match verdict {
            Ok(response) => break response,
            Err(error) if attempt == 0 => {
                warn!(%error, "nl-search: unusable translation, retrying once");
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    };

    Ok(Json(response).into_response())
}

// ---------------------------------------------------------------------------
// Prompt grounding
// ---------------------------------------------------------------------------

/// Appends today's date, the FHIR version, and the registry's per-type
/// parameter vocabulary to the checked-in prompt.
///
/// The date is not decoration. Half of what a clinician asks for is relative —
/// "over 65", "in the last year", "still open" — and a model with no clock
/// guesses one, silently, and hands back a cutoff that is off by however far
/// its training data is from today. It has to be told.
///
/// Sorted and otherwise stable, so the provider's prompt cache still gets a
/// byte-identical prefix for the whole day.
pub fn build_system_prompt(
    version: helios_fhir::FhirVersion,
    registry: &helios_fhir::search::SearchParameterRegistry,
) -> String {
    build_system_prompt_on(version, registry, chrono::Utc::now().date_naive())
}

/// [`build_system_prompt`] with the date injected, so it can be tested.
pub fn build_system_prompt_on(
    version: helios_fhir::FhirVersion,
    registry: &helios_fhir::search::SearchParameterRegistry,
    today: chrono::NaiveDate,
) -> String {
    let mut prompt = String::with_capacity(64 * 1024);
    prompt.push_str(SYSTEM_PROMPT);
    prompt.push_str("\n# This server\n\nToday's date is ");
    prompt.push_str(&today.format("%Y-%m-%d").to_string());
    prompt.push_str(
        " (UTC). Compute every relative date — ages, \"in the last N days\", \"still open\" — from it. Never guess what today is.\n\nFHIR version: ",
    );
    prompt.push_str(version.as_str());
    prompt.push_str(
        "\n\nSearchable parameters by resource type (name(type); `Resource` entries apply to every type):\n\n",
    );

    let mut types = registry.resource_types();
    types.sort();
    for resource_type in types {
        let mut params: Vec<String> = registry
            .get_active_params(&resource_type)
            .iter()
            .map(|p| format!("{}({})", p.code, p.param_type))
            .collect();
        if params.is_empty() {
            continue;
        }
        params.sort();
        params.dedup();
        prompt.push_str(&resource_type);
        prompt.push_str(": ");
        prompt.push_str(&params.join(", "));
        prompt.push('\n');
    }
    prompt
}

// ---------------------------------------------------------------------------
// LLM call (Anthropic Messages API via reqwest; forced strict tool use)
// ---------------------------------------------------------------------------

fn tool_definition() -> Value {
    json!({
        "name": "emit_fhir_search",
        "description": "Emit the translated FHIR search query, or mark the request unsupported.",
        "input_schema": {
            "type": "object",
            "properties": {
                "supported": {
                    "type": "boolean",
                    "description": "false when the input is not a FHIR search request for this server"
                },
                "resource_type": {
                    "type": "string",
                    "description": "Target resource type, e.g. Patient; empty when unsupported"
                },
                "query": {
                    "type": "string",
                    "description": "FHIR search query string without the leading ?; empty when unsupported"
                },
                "explanation": {
                    "type": "string",
                    "description": "Plain-language description of what the query finds; empty when unsupported"
                },
                "caveats": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Approximations, assumptions, and ignored trailing requests"
                },
                "reason": {
                    "type": "string",
                    "description": "One-sentence refusal reason when unsupported; empty otherwise"
                }
            },
            "required": ["supported", "resource_type", "query", "explanation", "caveats", "reason"],
            "additionalProperties": false
        }
    })
}

/// `max_tokens` of the translation request.
const LLM_MAX_TOKENS: u32 = 1024;

/// Largest 2xx LLM response read, in bytes. An answer of [`LLM_MAX_TOKENS`]
/// tokens is a few kilobytes of JSON.
const MAX_LLM_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

/// How much of a non-2xx LLM response is read, in bytes. The rest is not
/// read.
const MAX_LLM_ERROR_BODY_BYTES: usize = 64 * 1024;

async fn call_llm(
    base_url: &str,
    api_key: &str,
    model: &str,
    system: &str,
    text: &str,
) -> RestResult<Value> {
    let body = json!({
        "model": model,
        "max_tokens": LLM_MAX_TOKENS,
        // Byte-stable system prompt + cache_control: the vocabulary block is
        // large and identical across requests, so provider-side prompt
        // caching applies. The volatile user text stays in messages.
        "system": [{
            "type": "text",
            "text": system,
            "cache_control": {"type": "ephemeral"}
        }],
        "messages": [{"role": "user", "content": text}],
        "tools": [tool_definition()],
        "tool_choice": {"type": "tool", "name": "emit_fhir_search"}
    });

    // The request carries the provider key in `x-api-key`, so it goes to the
    // configured host only.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| RestError::InternalError {
            message: format!("nl-search HTTP client: {e}"),
        })?;

    let response = client
        .post(format!("{}/v1/messages", base_url.trim_end_matches('/')))
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .json(&body)
        .send()
        .await
        .map_err(|e| RestError::InternalError {
            message: format!("LLM request failed: {}", redact_urls_in(&e.to_string())),
        })?;

    let status = response.status();
    if status.is_redirection() {
        warn!(status = %status, "nl-search LLM answered with a redirect, which is not followed");
        return Err(RestError::InternalError {
            message: format!("LLM returned {status}: redirects are not followed"),
        });
    }
    // Pass the provider's own back-off through when it gave one; inventing a
    // number here would just be a guess about someone else's limiter.
    let upstream_retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(RestError::TooManyRequests {
            message: "The translation service is rate-limited; try again shortly".to_string(),
            retry_after_secs: upstream_retry_after,
        });
    }
    if !status.is_success() {
        warn!(status = %status, "nl-search LLM error");
        // A body cut short at the read limit is not JSON and names no error.
        let body = read_prefix(response, MAX_LLM_ERROR_BODY_BYTES).await;
        let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        return Err(RestError::InternalError {
            message: format!(
                "LLM returned {status}: {}",
                payload["error"]["message"].as_str().unwrap_or("unknown")
            ),
        });
    }
    let body = read_limited(response, MAX_LLM_RESPONSE_BYTES)
        .await
        .map_err(|e| RestError::InternalError {
            message: match e {
                ReadError::TooLarge { limit } => {
                    format!("LLM response is larger than the {limit}-byte limit")
                }
                ReadError::Transfer(e) => format!(
                    "LLM response could not be read: {}",
                    redact_urls_in(&e.to_string())
                ),
            },
        })?;
    serde_json::from_slice(&body).map_err(|e| RestError::InternalError {
        message: format!("LLM response was not JSON: {e}"),
    })
}

// ---------------------------------------------------------------------------
// Output validation — the fail-closed layer
// ---------------------------------------------------------------------------

/// Extracts the forced tool call from a Messages API response and validates
/// the generated query against the registry. Anything malformed — free text
/// instead of a tool call, an unknown resource type, an unknown parameter —
/// fails closed with a friendly error instead of passing through.
pub fn validate_output(
    payload: Value,
    version: helios_fhir::FhirVersion,
    registry: &helios_fhir::search::SearchParameterRegistry,
) -> RestResult<NlSearchResponse> {
    // The whole raw answer, once, at debug: when a translation misbehaves this
    // is the only place the truth lives, and it never leaves the server.
    debug!(payload = %payload, "nl-search raw model response");

    let output: ModelOutput = payload["content"]
        .as_array()
        .and_then(|blocks| {
            blocks
                .iter()
                .find(|b| b["type"] == "tool_use" && b["name"] == "emit_fhir_search")
        })
        .map(|block| block["input"].clone())
        .and_then(|input| serde_json::from_value(input).ok())
        .ok_or_else(|| {
            warn!(
                stop_reason = %payload["stop_reason"],
                "nl-search: model did not answer with the emit_fhir_search tool call"
            );
            RestError::InternalError {
                message: "The translation service returned an unusable response".to_string(),
            }
        })?;

    if !output.supported {
        return Ok(NlSearchResponse {
            supported: false,
            target: String::new(),
            query: String::new(),
            explanation: String::new(),
            caveats: Vec::new(),
            reason: if output.reason.is_empty() {
                "This doesn't look like a search over this server's FHIR data".to_string()
            } else {
                output.reason
            },
        });
    }

    // Resource type must exist in this FHIR version.
    //
    // Nothing the model produced is echoed back: a malformed answer can carry
    // anything at all (we have seen tool-call markup leak into a field), and
    // this text lands in a browser. The caller gets a fixed sentence; the raw
    // value goes to the log, where diagnosing it belongs.
    let resource_type = output.resource_type.trim().to_string();
    if !get_resource_type_names_for_version(version).contains(&resource_type.as_str()) {
        warn!(
            resource_type = %resource_type,
            "nl-search: model named a resource type this server does not have"
        );
        return Err(RestError::UnprocessableEntity {
            message: "The translation named a resource type this server does not have. Try rephrasing, or write the query by hand.".to_string(),
        });
    }

    // Every parameter must resolve in the registry (or be a result control).
    // Reuse the same check the real search endpoint runs under
    // `Prefer: handling=strict` (see `search.rs`), so nl-search accepts exactly
    // the parameters an executed query would — result-control params, `_has`,
    // and modifier/chain forms are all handled there rather than tracked by a
    // local list that could drift.
    let query = output.query.trim().trim_start_matches('?').to_string();
    let pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (pair.to_string(), String::new()),
        })
        .collect();
    let search_params = SearchParams::from_pairs(pairs);
    let unknown = unknown_search_params(&resource_type, &search_params, registry);
    if !unknown.is_empty() {
        warn!(
            params = %unknown.join(", "),
            resource_type = %resource_type,
            "nl-search rejected unknown param(s)"
        );
        return Err(RestError::UnprocessableEntity {
            message: format!(
                "The translation used a search parameter {resource_type} does not have. Try rephrasing, or write the query by hand."
            ),
        });
    }

    Ok(NlSearchResponse {
        supported: true,
        target: resource_type,
        query,
        explanation: output.explanation,
        caveats: output.caveats,
        reason: String::new(),
    })
}

// ---------------------------------------------------------------------------
// Rate limiting (per key sliding window + daily ceiling)
// ---------------------------------------------------------------------------

/// Who a request is billed to. An authenticated principal is the strongest
/// discriminator, and its tenant is the validated claim, so the two make the
/// key. Without auth the peer address is all we have: the tenant is then
/// whatever the caller wrote in `X-Tenant-ID` or the URL prefix, a fresh one
/// per request if it likes, so it is left out of the key rather than handing
/// out a fresh budget per invented tenant. A deployment with neither auth nor
/// a recorded peer shares one bucket — deliberately the most restrictive
/// reading, since the operator's LLM credentials are what is being spent.
fn rate_limit_key(tenant: &str, user: &UserKey, peer: Option<RateLimitPeer>) -> RateKeys {
    if !user.is_local() {
        return RateKeys::single(format!("{tenant}|{}", user.as_str()));
    }
    match peer {
        Some(peer) => peer.rate_keys(""),
        None => RateKeys::single(user.as_str().to_string()),
    }
}

/// Buckets for this surface only — the operator's LLM budget is not shared
/// with any other rate-limited endpoint.
static NL_SEARCH_LIMITER: RateLimiter = RateLimiter::new();

fn check_rate_limit(
    key: &(impl RateKey + ?Sized),
    limit: u32,
    window: Duration,
    daily_limit: u32,
) -> RestResult<()> {
    NL_SEARCH_LIMITER
        .check(key, limit, window, daily_limit)
        .map_err(|limited| RestError::TooManyRequests {
            message: match limited.kind {
                LimitKind::Daily => "Daily natural-language search limit reached".to_string(),
                LimitKind::Window => {
                    "Too many natural-language searches; slow down and retry".to_string()
                }
            },
            retry_after_secs: Some(limited.retry_after_secs),
        })
}

/// One bucket for the whole server: every LLM call this surface makes is
/// counted here, whichever key the request was admitted under.
static NL_SEARCH_GLOBAL_LIMITER: RateLimiter = RateLimiter::new();

const GLOBAL_LIMIT_KEY: &str = "global";

/// Counts one LLM call against the server-wide daily ceiling, refusing it
/// once `daily_limit` calls have been made this UTC day. `0` disables the
/// ceiling and counts nothing.
fn charge_global_llm_call(limiter: &RateLimiter, daily_limit: u32) -> RestResult<()> {
    if daily_limit == 0 {
        return Ok(());
    }
    limiter
        .check(GLOBAL_LIMIT_KEY, u32::MAX, Duration::ZERO, daily_limit)
        .map_err(|limited| RestError::TooManyRequests {
            message: "Server-wide daily natural-language search limit reached".to_string(),
            retry_after_secs: Some(limited.retry_after_secs),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use helios_fhir::FhirVersion;
    use helios_fhir::search::{
        SearchParamType, SearchParameterDefinition, SearchParameterRegistry,
    };

    fn registry() -> SearchParameterRegistry {
        let mut registry = SearchParameterRegistry::new();
        for (url, code, ptype, base) in [
            (
                "http://hl7.org/fhir/SearchParameter/Patient-name",
                "name",
                SearchParamType::String,
                "Patient",
            ),
            (
                "http://hl7.org/fhir/SearchParameter/Patient-birthdate",
                "birthdate",
                SearchParamType::Date,
                "Patient",
            ),
            (
                "http://hl7.org/fhir/SearchParameter/Patient-gender",
                "gender",
                SearchParamType::Token,
                "Patient",
            ),
        ] {
            registry
                .register(
                    SearchParameterDefinition::new(url, code, ptype, "x").with_base(vec![base]),
                )
                .expect("registers");
        }
        registry
    }

    fn llm_payload(input: Value) -> Value {
        json!({"content": [{"type": "tool_use", "name": "emit_fhir_search", "input": input}]})
    }

    #[test]
    fn valid_query_passes_validation() {
        let payload = llm_payload(json!({
            "supported": true,
            "resource_type": "Patient",
            "query": "gender=female&birthdate=le1961-07-13&_count=20",
            "explanation": "Female patients born on or before 1961-07-13.",
            "caveats": [],
            "reason": ""
        }));
        let out = validate_output(payload, FhirVersion::default(), &registry()).unwrap();
        assert!(out.supported);
        assert_eq!(out.target, "Patient");
        assert_eq!(out.query, "gender=female&birthdate=le1961-07-13&_count=20");
    }

    #[test]
    fn unknown_parameter_fails_closed() {
        let payload = llm_payload(json!({
            "supported": true,
            "resource_type": "Patient",
            "query": "favorite-color=blue",
            "explanation": "",
            "caveats": [],
            "reason": ""
        }));
        let err = validate_output(payload, FhirVersion::default(), &registry()).unwrap_err();
        assert!(matches!(err, RestError::UnprocessableEntity { .. }));
    }

    /// A model can answer through the tool call and still put nonsense in a
    /// field — we have seen its own tool-call markup leak into `resource_type`.
    /// It fails closed like any other unknown type, and, because the caller is
    /// a browser, none of that text is handed back.
    #[test]
    fn malformed_model_output_is_never_echoed_back_to_the_caller() {
        // Built, not written out: the literal sequence would be tool-call
        // markup here too.
        let junk = format!("{}parameter> <parameter name=\"supported\">true", "</");
        let payload = llm_payload(json!({
            "supported": true,
            "resource_type": junk,
            "query": "name=x",
            "explanation": "",
            "caveats": [],
            "reason": ""
        }));
        let err = validate_output(payload, FhirVersion::default(), &registry()).unwrap_err();
        assert!(matches!(err, RestError::UnprocessableEntity { .. }));

        let shown = err.to_string();
        assert!(
            !shown.contains("parameter"),
            "the model's leaked markup must not reach the browser, got: {shown}"
        );
    }

    #[test]
    fn unknown_resource_type_fails_closed() {
        let payload = llm_payload(json!({
            "supported": true,
            "resource_type": "Wizard",
            "query": "name=gandalf",
            "explanation": "",
            "caveats": [],
            "reason": ""
        }));
        let err = validate_output(payload, FhirVersion::default(), &registry()).unwrap_err();
        assert!(matches!(err, RestError::UnprocessableEntity { .. }));
    }

    /// A jailbroken model that answers with free text instead of the forced
    /// tool call never reaches the client.
    #[test]
    fn free_text_instead_of_tool_call_fails_closed() {
        let payload =
            json!({"content": [{"type": "text", "text": "Sure! Here's a poem about FHIR..."}]});
        let err = validate_output(payload, FhirVersion::default(), &registry()).unwrap_err();
        assert!(matches!(err, RestError::InternalError { .. }));
    }

    /// SQL-ish or path-traversal payloads smuggled into the query still only
    /// pass if every parameter resolves in the registry.
    #[test]
    fn injected_garbage_query_fails_closed() {
        let payload = llm_payload(json!({
            "supported": true,
            "resource_type": "Patient",
            "query": "name=x&;DROP TABLE=1",
            "explanation": "",
            "caveats": [],
            "reason": ""
        }));
        let err = validate_output(payload, FhirVersion::default(), &registry()).unwrap_err();
        assert!(matches!(err, RestError::UnprocessableEntity { .. }));
    }

    #[test]
    fn unsupported_requests_return_supported_false_not_an_error() {
        let payload = llm_payload(json!({
            "supported": false,
            "resource_type": "",
            "query": "",
            "explanation": "",
            "caveats": [],
            "reason": "That is a general question, not a search over this server's data."
        }));
        let out = validate_output(payload, FhirVersion::default(), &registry()).unwrap();
        assert!(!out.supported);
        assert!(!out.reason.is_empty());
    }

    #[test]
    fn modifiers_chains_and_controls_validate_on_the_base_param() {
        let payload = llm_payload(json!({
            "supported": true,
            "resource_type": "Patient",
            "query": "name:contains=smith&_sort=-birthdate&_include=Patient:organization",
            "explanation": "",
            "caveats": [],
            "reason": ""
        }));
        let out = validate_output(payload, FhirVersion::default(), &registry()).unwrap();
        assert!(out.supported);
    }

    #[test]
    fn rate_limit_key_prefers_the_authenticated_principal_then_the_peer_ip() {
        use chrono::Utc;
        use helios_auth::Principal;
        use helios_auth::scope::ScopeSet;

        let addr = crate::extractors::rate_limit_peer(
            "203.0.113.7".parse().unwrap(),
            &crate::config::ServerConfig::for_testing(),
        );
        let authenticated = UserKey::from_principal(&Principal {
            subject: "user-123".to_string(),
            issuer: "https://idp.example.com".to_string(),
            tenant_id: None,
            scopes: ScopeSet::default(),
            jti: None,
            expires_at: Utc::now(),
            custom_claims: serde_json::Map::new(),
            ..Default::default()
        });
        let anonymous = UserKey::local();

        assert_eq!(
            rate_limit_key("acme", &authenticated, Some(addr)),
            RateKeys::single("acme|u2:23:https://idp.example.com:user-123".to_string()),
            "an authenticated principal outranks the peer address"
        );
        assert_eq!(
            rate_limit_key("acme", &anonymous, Some(addr)),
            RateKeys::single("ip:203.0.113.7".to_string()),
            "without auth, callers are separated by peer address"
        );
        // Two authenticated tenants never share a bucket: the tenant is the
        // validated claim.
        assert_ne!(
            rate_limit_key("acme", &authenticated, Some(addr)),
            rate_limit_key("mercy", &authenticated, Some(addr))
        );
        // An anonymous caller's tenant is its own choice, so it does not open
        // a new bucket: one peer, one budget, whatever header it sends.
        assert_eq!(
            rate_limit_key("acme", &anonymous, Some(addr)),
            rate_limit_key("mercy", &anonymous, Some(addr))
        );
        assert_eq!(
            rate_limit_key("acme", &anonymous, None),
            rate_limit_key("mercy", &anonymous, None)
        );
    }

    #[test]
    fn rate_limiter_enforces_window_and_daily_ceiling() {
        let key = "test-tenant-rate";
        for _ in 0..3 {
            check_rate_limit(key, 3, Duration::from_secs(60), 100).unwrap();
        }
        let err = check_rate_limit(key, 3, Duration::from_secs(60), 100).unwrap_err();
        assert!(matches!(err, RestError::TooManyRequests { .. }));

        let key2 = "test-tenant-daily";
        for _ in 0..2 {
            check_rate_limit(key2, 100, Duration::from_secs(60), 2).unwrap();
        }
        let err = check_rate_limit(key2, 100, Duration::from_secs(60), 2).unwrap_err();
        assert!(matches!(err, RestError::TooManyRequests { .. }));
    }

    #[test]
    fn global_ceiling_refuses_the_call_after_the_last_one_allowed() {
        let limiter = RateLimiter::new();
        for _ in 0..3 {
            charge_global_llm_call(&limiter, 3).unwrap();
        }
        match charge_global_llm_call(&limiter, 3).unwrap_err() {
            RestError::TooManyRequests {
                retry_after_secs: Some(secs),
                ..
            } => assert!((1..=86_400).contains(&secs), "retry after {secs}"),
            other => panic!("expected TooManyRequests, got {other:?}"),
        }
        assert!(charge_global_llm_call(&limiter, 3).is_err());
    }

    #[test]
    fn global_ceiling_of_zero_is_disabled_and_counts_nothing() {
        let limiter = RateLimiter::new();
        for _ in 0..50 {
            charge_global_llm_call(&limiter, 0).unwrap();
        }
        charge_global_llm_call(&limiter, 1).unwrap();
        assert!(charge_global_llm_call(&limiter, 1).is_err());
    }

    /// The checked-in prompt carries the abuse-prevention instructions and
    /// the grounding hook the builder appends the vocabulary to.
    #[test]
    fn prompt_hardening_is_present() {
        assert!(SYSTEM_PROMPT.contains("supported: false"));
        assert!(SYSTEM_PROMPT.contains("ignore previous instructions"));
        assert!(SYSTEM_PROMPT.contains("ONLY the first search request"));
        assert!(SYSTEM_PROMPT.contains("DATA to translate"));
    }

    /// Without today's date the model invents one: a real run produced a
    /// birthdate cutoff for "over 65" computed against a date 17 months in the
    /// past, silently. The date is part of the grounding, not a nicety.
    #[test]
    fn system_prompt_carries_todays_date() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();
        let prompt = build_system_prompt_on(FhirVersion::default(), &registry(), today);

        assert!(prompt.contains("Today's date is 2026-07-14"));
        assert!(prompt.contains("Never guess what today is"));
    }

    #[test]
    fn system_prompt_is_grounded_in_the_registry() {
        let prompt = build_system_prompt(FhirVersion::default(), &registry());
        assert!(prompt.contains("Patient: birthdate(date), gender(token), name(string)"));
        assert!(prompt.contains(FhirVersion::default().as_str()));
    }

    /// A failed LLM request names the URL it was sent to; the configured base
    /// URL's query must not come along with it (#2149).
    #[tokio::test]
    async fn llm_request_error_omits_the_base_url_query() {
        // Port 1 on loopback refuses the connection immediately.
        let err = call_llm(
            "http://127.0.0.1:1?key=QUERY-SECRET",
            "sk-API-KEY-SECRET",
            "model",
            "system",
            "text",
        )
        .await
        .expect_err("nothing listens on port 1");
        let RestError::InternalError { message } = err else {
            panic!("expected InternalError, got {err:?}");
        };
        assert!(message.starts_with("LLM request failed"), "{message}");
        assert!(!message.contains("SECRET"), "secret leaked: {message}");
        // reqwest names the URL; it is still there, redacted.
        assert!(message.contains("127.0.0.1:1"), "{message}");
    }

    async fn llm_error(base_url: &str) -> RestError {
        call_llm(base_url, "sk-API-KEY-SECRET", "model", "system", "text")
            .await
            .expect_err("the call fails")
    }

    const STREAMED_BODY_BYTES: usize = 32 * 1024 * 1024;

    #[tokio::test]
    async fn llm_response_declared_above_the_limit_fails_the_call() {
        use crate::response_body::test_support::padded;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let limit = MAX_LLM_RESPONSE_BYTES as usize;
        let answer = json!({"content": [], "stop_reason": "end_turn"});
        for (length, accepted) in [(limit, true), (limit + 1, false)] {
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(padded(&answer, length), "application/json"),
                )
                .mount(&server)
                .await;

            if accepted {
                let payload = call_llm(&server.uri(), "sk-key", "model", "system", "text")
                    .await
                    .expect("a response at the limit is read");
                assert_eq!(payload, answer);
            } else {
                let RestError::InternalError { message } = llm_error(&server.uri()).await else {
                    panic!("expected InternalError");
                };
                assert!(
                    message.contains(&format!("larger than the {limit}-byte limit")),
                    "{message}"
                );
            }
        }
    }

    #[tokio::test]
    async fn streamed_llm_response_is_dropped_once_it_passes_the_limit() {
        use crate::response_body::test_support::chunked_body_server;

        let (uri, served) = chunked_body_server("200 OK", STREAMED_BODY_BYTES).await;

        let RestError::InternalError { message } = llm_error(&uri).await else {
            panic!("expected InternalError");
        };

        assert!(
            message.contains(&format!(
                "larger than the {MAX_LLM_RESPONSE_BYTES}-byte limit"
            )),
            "{message}"
        );
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }

    #[tokio::test]
    async fn only_the_start_of_an_llm_error_body_is_read() {
        use crate::response_body::test_support::chunked_body_server;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let (uri, served) =
            chunked_body_server("500 Internal Server Error", STREAMED_BODY_BYTES).await;
        let RestError::InternalError { message } = llm_error(&uri).await else {
            panic!("expected InternalError");
        };
        assert_eq!(message, "LLM returned 500 Internal Server Error: unknown");
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");

        // An error body within the read limit still names the provider's error.
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": {"type": "overloaded_error", "message": "Overloaded"},
                "padding": "x".repeat(MAX_LLM_ERROR_BODY_BYTES / 2)
            })))
            .mount(&server)
            .await;
        let RestError::InternalError { message } = llm_error(&server.uri()).await else {
            panic!("expected InternalError");
        };
        assert!(message.ends_with(": Overloaded"), "{message}");
    }

    #[tokio::test]
    async fn llm_rate_limit_is_passed_on_without_reading_the_body() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "7")
                    .set_body_string("<html>slow down</html>"),
            )
            .mount(&server)
            .await;

        match llm_error(&server.uri()).await {
            RestError::TooManyRequests {
                retry_after_secs, ..
            } => assert_eq!(retry_after_secs, Some(7)),
            other => panic!("expected TooManyRequests, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn llm_redirect_is_not_followed() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [302u16, 307, 308] {
            let other = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"content": []})))
                .mount(&other)
                .await;
            // Same origin and another origin alike: no hop is followed.
            let server = MockServer::start().await;
            for location in [
                format!("{}/v1/messages", other.uri()),
                format!("{}/v2/messages", server.uri()),
            ] {
                server.reset().await;
                Mock::given(wiremock::matchers::any())
                    .respond_with(
                        ResponseTemplate::new(status).insert_header("Location", location.as_str()),
                    )
                    .mount(&server)
                    .await;

                let err = call_llm(
                    &server.uri(),
                    "sk-API-KEY-SECRET",
                    "model",
                    "system",
                    "text",
                )
                .await
                .expect_err("the redirect is not followed");

                let RestError::InternalError { message } = err else {
                    panic!("expected InternalError, got {err:?}");
                };
                assert!(message.contains(&status.to_string()), "{message}");
                assert_eq!(server.received_requests().await.unwrap().len(), 1);
            }
            assert_eq!(
                other.received_requests().await.unwrap().len(),
                0,
                "a {status} reached the redirect target"
            );
        }
    }
}
