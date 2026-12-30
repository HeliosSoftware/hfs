//! Terminology client for FHIR terminology server operations
//!
//! This module provides an async HTTP client for interacting with FHIR terminology servers.
//! It implements the standard FHIR terminology operations including expand, lookup,
//! validate-code, subsumes, and translate.

use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use crate::error::{FhirPathError, FhirPathResult};
use helios_fhir::FhirVersion;
use helios_observability::redact::redact_url;

/// Default request timeout for terminology server calls.
///
/// Without a timeout, an unresponsive server hangs the evaluating thread indefinitely
/// (`Client::new()` applies no timeout).
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Environment variable overriding [`DEFAULT_REQUEST_TIMEOUT`], in whole seconds.
const REQUEST_TIMEOUT_ENV: &str = "FHIRPATH_TERMINOLOGY_TIMEOUT";

/// Largest 2xx response body a terminology call reads, in bytes after decompression.
const DEFAULT_MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;

/// Environment variable overriding [`DEFAULT_MAX_RESPONSE_BYTES`], in bytes.
const MAX_RESPONSE_BYTES_ENV: &str = "FHIRPATH_TERMINOLOGY_MAX_RESPONSE_BYTES";

/// How much of a non-2xx response body is read, in bytes. The rest is not read.
const ERROR_BODY_BYTES: usize = 64 * 1024;

/// Three retries after the initial request, with 1s, 2s and 4s backoff.
const GATEWAY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// Resolves the request timeout from [`REQUEST_TIMEOUT_ENV`].
///
/// Falls back to [`DEFAULT_REQUEST_TIMEOUT`] when unset or unparseable. `0` is accepted
/// and means "no timeout" — matching reqwest's own semantics for an absent timeout, for
/// callers who deliberately want to wait on a slow expansion indefinitely.
fn request_timeout() -> Option<Duration> {
    parse_request_timeout(std::env::var(REQUEST_TIMEOUT_ENV).ok().as_deref())
}

/// Pure half of [`request_timeout`], so the parsing rules can be tested without
/// mutating process-global environment state from a threaded test runner.
fn parse_request_timeout(raw: Option<&str>) -> Option<Duration> {
    match raw {
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(_) => Some(DEFAULT_REQUEST_TIMEOUT),
        },
        None => Some(DEFAULT_REQUEST_TIMEOUT),
    }
}

/// Resolves the 2xx response body limit from [`MAX_RESPONSE_BYTES_ENV`].
///
/// Falls back to [`DEFAULT_MAX_RESPONSE_BYTES`] when unset or unparseable. `0` means
/// "no limit".
fn max_response_bytes() -> u64 {
    parse_max_response_bytes(std::env::var(MAX_RESPONSE_BYTES_ENV).ok().as_deref())
}

/// Pure half of [`max_response_bytes`], so the parsing rules can be tested without
/// mutating process-global environment state from a threaded test runner.
fn parse_max_response_bytes(raw: Option<&str>) -> u64 {
    match raw.map(|raw| raw.trim().parse::<u64>()) {
        Some(Ok(0)) => u64::MAX,
        Some(Ok(bytes)) => bytes,
        Some(Err(_)) | None => DEFAULT_MAX_RESPONSE_BYTES,
    }
}

/// Why [`read_body`] did not return the whole body.
enum BodyError {
    /// The body is larger than the limit.
    TooLarge,
    /// The transfer failed.
    Transport(reqwest::Error),
}

/// Collects a response body of at most `max_bytes` decoded bytes, failing as soon as the
/// limit is passed rather than after the whole body has been buffered. A `Content-Length`
/// above the limit fails before any byte of the body is read.
async fn read_body(response: &mut Response, max_bytes: u64) -> Result<Vec<u8>, BodyError> {
    if response
        .content_length()
        .is_some_and(|declared| declared > max_bytes)
    {
        return Err(BodyError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(BodyError::Transport)? {
        if (body.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            return Err(BodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The first `max_bytes` decoded bytes of a response body, or fewer when the body is
/// shorter or the transfer fails. Nothing past them is read.
async fn read_body_prefix(response: &mut Response, max_bytes: usize) -> Vec<u8> {
    let mut body = Vec::new();
    while body.len() < max_bytes
        && let Ok(Some(chunk)) = response.chunk().await
    {
        let take = chunk.len().min(max_bytes - body.len());
        body.extend_from_slice(&chunk[..take]);
    }
    body
}

/// A failed terminology request: the public [`FhirPathError`] plus the delay the server
/// asked for in `Retry-After`.
///
/// `FhirPathError` is public and its `TerminologyHttpError` variant has shipped, so the
/// delay travels beside it in this crate-private type rather than on the variant.
/// `TerminologyFunctions::cached` reads it through `rate_limit_cooldown`, to decide how
/// long to keep a rate-limited failure instead of re-sending the request, and the
/// `TerminologySession` stores the resulting `retry_at`.
#[derive(Debug)]
pub(crate) struct RequestError {
    /// The error callers see.
    pub(crate) error: FhirPathError,
    /// How long the server asked the client to wait, from the `Retry-After` header of a 429
    /// or 503. `None` when the header is absent, unparseable or the status is another one.
    /// Not clamped here: the session bounds it.
    pub(crate) retry_after: Option<Duration>,
}

impl From<FhirPathError> for RequestError {
    fn from(error: FhirPathError) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

/// Result of a terminology request: the response JSON, or a [`RequestError`].
pub(crate) type RequestResult<T> = Result<T, RequestError>;

/// Parses a `Retry-After` value (RFC 9110 section 10.2.3): delta-seconds, or an HTTP-date in
/// any of the three formats a recipient must accept (IMF-fixdate, RFC 850, asctime).
///
/// A date in the past, relative to `now`, is [`Duration::ZERO`]. An empty, signed,
/// fractional or otherwise unparseable value is `None`. Delta-seconds too large for a `u64`
/// saturate to `u64::MAX` seconds; nothing is clamped here, the session bounds the wait.
fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).unwrap_or(Duration::ZERO))
}

/// The delay a 429 or 503 response asks for in `Retry-After`; `None` for any other status or
/// when the header is missing or unparseable (see [`parse_retry_after`]).
fn retry_after(status: StatusCode, headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if !matches!(status.as_u16(), 429 | 503) {
        return None;
    }
    parse_retry_after(headers.get(RETRY_AFTER)?.to_str().ok()?, now)
}

/// Reads a terminology server response: a 2xx body is parsed as JSON, any other status
/// becomes a [`FhirPathError::TerminologyHttpError`] carrying the status. A 429 or 503 also
/// reports its `Retry-After` delay in [`RequestError::retry_after`].
///
/// A 2xx body larger than `max_bytes` is not buffered: the call fails with a
/// [`FhirPathError::TerminologyError`] naming [`MAX_RESPONSE_BYTES_ENV`]. Only the first
/// [`ERROR_BODY_BYTES`] of any other body are read.
async fn read_response(
    mut response: Response,
    failure: &str,
    max_bytes: u64,
) -> RequestResult<Value> {
    if response.status().is_success() {
        let body = read_body(&mut response, max_bytes)
            .await
            .map_err(|e| match e {
                BodyError::TooLarge => FhirPathError::TerminologyError(format!(
                    "{failure}: the response body is larger than the {max_bytes}-byte limit \
                     ({MAX_RESPONSE_BYTES_ENV})"
                )),
                BodyError::Transport(e) => FhirPathError::NetworkError(transport_error_text(e)),
            })?;
        Ok(serde_json::from_slice(&body).map_err(|e| FhirPathError::ParseError(e.to_string()))?)
    } else {
        let status = response.status();
        let retry_after = retry_after(status, response.headers(), SystemTime::now());
        let body = read_body_prefix(&mut response, ERROR_BODY_BYTES).await;
        let body = String::from_utf8_lossy(&body);
        tracing::debug!(
            %status,
            body = %truncate_chars(&body, LOGGED_ERROR_BODY_CHARS),
            "{failure}"
        );
        let message = match operation_outcome_text(&body) {
            Some(detail) => format!("{failure} with status {status}: {detail}"),
            None => format!("{failure} with status {status}"),
        };
        Err(RequestError {
            error: FhirPathError::TerminologyHttpError {
                status: status.as_u16(),
                message,
            },
            retry_after,
        })
    }
}

/// How much of a failed response's body the error carries, in characters.
const ERROR_DETAIL_CHARS: usize = 500;

/// How much of a failed response's body the debug log carries, in characters.
const LOGGED_ERROR_BODY_CHARS: usize = 2048;

/// The text a failed terminology response explains itself with, for the
/// evaluating caller: the `diagnostics` (else `details.text`) of each issue
/// of an OperationOutcome body, joined and cut to [`ERROR_DETAIL_CHARS`].
/// Any other body (an HTML error page, a proxy's message, a stack trace) is
/// not relayed: the error reaches fhirpath-server and HFS clients, and the
/// body is whatever the upstream chose to send. The debug log keeps it.
fn operation_outcome_text(body: &str) -> Option<String> {
    let outcome: Value = serde_json::from_str(body).ok()?;
    if outcome["resourceType"] != "OperationOutcome" {
        return None;
    }
    let texts: Vec<&str> = outcome["issue"]
        .as_array()?
        .iter()
        .filter_map(|issue| {
            issue["diagnostics"]
                .as_str()
                .or_else(|| issue["details"]["text"].as_str())
        })
        .filter(|text| !text.trim().is_empty())
        .collect();
    if texts.is_empty() {
        return None;
    }
    Some(truncate_chars(&texts.join("; "), ERROR_DETAIL_CHARS))
}

/// `text` cut to at most `max` characters, with an ellipsis when cut.
fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// Renders a reqwest error with its URL passed through [`redact_url`].
///
/// reqwest ends its message with `for url (...)`, query included, and the
/// message reaches FHIRPath callers — including HTTP clients of
/// fhirpath-server and HFS — so a credential in the configured terminology
/// server URL must not ride along (#2149).
fn transport_error_text(error: reqwest::Error) -> String {
    let url = error.url().map(|url| redact_url(url.as_str()));
    let error = error.without_url();
    match url {
        Some(url) => format!("{error} for url ({url})"),
        None => error.to_string(),
    }
}

/// HTTP statuses after which the same request may succeed later: 408, 429 and every 5xx
/// except 501 Not Implemented.
fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 429) || ((500..=599).contains(&status) && status != 501)
}

/// Whether a failed terminology request may succeed if sent again later: a transport failure
/// (timeout, refused or dropped connection, unreadable body) or a transient status. Other
/// 4xx, 501, an invalid request URL and a non-JSON body are deterministic.
pub(crate) fn is_transient(error: &FhirPathError) -> bool {
    match error {
        FhirPathError::NetworkError(_) => true,
        FhirPathError::TerminologyHttpError { status, .. } => is_transient_status(*status),
        _ => false,
    }
}

/// How many redirects one terminology request follows within its own origin.
const MAX_SAME_ORIGIN_REDIRECTS: usize = 10;

/// Whether `target` has the scheme, host and port of `origin`.
fn is_same_origin(origin: &reqwest::Url, target: &reqwest::Url) -> bool {
    origin.origin() == target.origin()
}

/// The redirect policy of [`TerminologyClient::new`]: a redirect is followed only when it
/// stays on the scheme, host and port the request was sent to, at most
/// [`MAX_SAME_ORIGIN_REDIRECTS`] times.
///
/// Any other redirect is not followed. Its 3xx response is handed back as the answer, so
/// the call fails with a [`FhirPathError::TerminologyHttpError`] carrying that status and
/// no request, query or body reaches a host the terminology server named.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let previous = attempt.previous();
        let stays = previous.len() <= MAX_SAME_ORIGIN_REDIRECTS
            && previous
                .first()
                .is_some_and(|first| is_same_origin(first, attempt.url()));
        if stays {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// Terminology client for making requests to a FHIR terminology server
#[derive(Clone)]
pub struct TerminologyClient {
    client: Client,
    base_url: String,
    #[allow(dead_code)]
    fhir_version: FhirVersion,
    /// Largest 2xx response body read, in decoded bytes.
    max_response_bytes: u64,
}

impl TerminologyClient {
    /// These terminology operations only read data, including those sent as POST.
    /// Retry transient gateway/service failures, but preserve transport, parsing and
    /// other HTTP errors. Each attempt retains the configured HTTP client timeout.
    async fn send_with_retry(
        &self,
        request: impl Fn() -> RequestBuilder,
    ) -> FhirPathResult<Response> {
        let mut delays = GATEWAY_RETRY_DELAYS.into_iter();
        loop {
            let response = request().send().await.map_err(|e| {
                if e.is_builder() {
                    FhirPathError::ConfigError(format!(
                        "Invalid terminology request: {}",
                        transport_error_text(e)
                    ))
                } else {
                    FhirPathError::NetworkError(transport_error_text(e))
                }
            })?;
            // Cloudflare uses HTTP 530 for tunnel failures, including error 1033
            // when no healthy cloudflared instance can receive the request.
            if !matches!(response.status().as_u16(), 502 | 503 | 504 | 530) {
                return Ok(response);
            }
            let Some(delay) = delays.next() else {
                return Ok(response);
            };
            tracing::warn!(
                status = %response.status(),
                delay_ms = delay.as_millis(),
                "Retrying terminology request after a transient HTTP failure"
            );
            drop(response);
            tokio::time::sleep(delay).await;
        }
    }

    /// Creates a new terminology client
    ///
    /// # Arguments
    ///
    /// * `base_url` - The base URL of the terminology server
    /// * `fhir_version` - The FHIR version to use for requests
    ///
    /// The request timeout defaults to 30s and can be overridden with
    /// `FHIRPATH_TERMINOLOGY_TIMEOUT` (whole seconds; `0` disables it).
    /// HTTP 502, 503, 504 and 530 responses are retried up to three times with backoff.
    /// The `Retry-After` of a 429, or of a 503 that outlasts those retries, is returned
    /// with the error for the session to honour; the client does not wait for it.
    /// A redirect is followed only within the origin of the request (same scheme, host
    /// and port); any other 3xx is returned as a failed call.
    /// A 2xx response body larger than 64 MiB fails the call instead of being read; the
    /// limit can be overridden with `FHIRPATH_TERMINOLOGY_MAX_RESPONSE_BYTES` (bytes;
    /// `0` disables it). At most 64 KiB of any other response body is read.
    pub fn new(base_url: String, fhir_version: FhirVersion) -> Self {
        let mut builder = Client::builder().redirect(same_origin_redirects());
        if let Some(timeout) = request_timeout() {
            builder = builder.timeout(timeout);
        }
        let client = builder
            .build()
            .expect("failed to build terminology HTTP client");

        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            fhir_version,
            max_response_bytes: max_response_bytes(),
        }
    }

    /// Creates a new terminology client with custom HTTP client
    ///
    /// # Arguments
    ///
    /// * `client` - Custom reqwest client (for authentication, timeouts, etc.)
    /// * `base_url` - The base URL of the terminology server
    /// * `fhir_version` - The FHIR version to use for requests
    ///
    /// The response body limits of [`TerminologyClient::new`] apply to this client too.
    #[allow(dead_code)]
    pub fn with_client(client: Client, base_url: String, fhir_version: FhirVersion) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            fhir_version,
            max_response_bytes: max_response_bytes(),
        }
    }

    /// Expands a ValueSet
    ///
    /// # Arguments
    ///
    /// * `value_set_url` - URL of the ValueSet to expand
    /// * `params` - Additional parameters for the expansion
    pub async fn expand(
        &self,
        value_set_url: &str,
        params: Option<HashMap<String, String>>,
    ) -> RequestResult<Value> {
        let url = format!("{}/ValueSet/$expand", self.base_url);

        // Build query parameters
        let mut query_params = vec![("url".to_string(), value_set_url.to_string())];

        if let Some(params) = params {
            for (key, value) in params {
                query_params.push((key.clone(), value));
            }
        }

        let response = self
            .send_with_retry(|| {
                self.client
                    .get(&url)
                    .query(
                        &query_params
                            .iter()
                            .map(|(k, v)| (k.as_str(), v.as_str()))
                            .collect::<Vec<_>>(),
                    )
                    .header("Accept", "application/fhir+json")
            })
            .await?;

        read_response(
            response,
            "ValueSet expansion failed",
            self.max_response_bytes,
        )
        .await
    }

    /// Looks up details for a code
    ///
    /// # Arguments
    ///
    /// * `system` - The code system
    /// * `code` - The code to look up
    /// * `params` - Additional parameters
    pub async fn lookup(
        &self,
        system: &str,
        code: &str,
        params: Option<HashMap<String, String>>,
    ) -> RequestResult<Value> {
        let url = format!("{}/CodeSystem/$lookup", self.base_url);

        let mut body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {
                    "name": "system",
                    "valueUri": system
                },
                {
                    "name": "code",
                    "valueCode": code
                }
            ]
        });

        // Add additional parameters if provided
        if let Some(params) = params {
            if let Some(parameters) = body.get_mut("parameter").and_then(|p| p.as_array_mut()) {
                for (key, value) in params {
                    parameters.push(json!({
                        "name": key,
                        "valueString": value
                    }));
                }
            }
        }

        let response = self
            .send_with_retry(|| {
                self.client
                    .post(&url)
                    .json(&body)
                    .header("Content-Type", "application/fhir+json")
                    .header("Accept", "application/fhir+json")
            })
            .await?;

        read_response(response, "Code lookup failed", self.max_response_bytes).await
    }

    /// Validates a code against a ValueSet
    ///
    /// # Arguments
    ///
    /// * `value_set_url` - URL of the ValueSet
    /// * `system` - The code system
    /// * `code` - The code to validate
    /// * `display` - Optional display text
    /// * `params` - Additional parameters
    pub async fn validate_vs(
        &self,
        value_set_url: &str,
        system: Option<&str>,
        code: &str,
        display: Option<&str>,
        params: Option<HashMap<String, String>>,
    ) -> RequestResult<Value> {
        let mut parameters = Vec::new();

        // If we have a system, use coding parameter, otherwise use code parameter
        if let Some(system) = system {
            let mut coding = json!({
                "system": system,
                "code": code
            });
            if let Some(display) = display {
                coding["display"] = json!(display);
            }
            parameters.push(json!({
                "name": "coding",
                "valueCoding": coding
            }));
        } else {
            // For codes without system, use the code parameter
            parameters.push(json!({
                "name": "code",
                "valueCode": code
            }));
            // Tell the server to infer the system from the ValueSet
            parameters.push(json!({
                "name": "inferSystem",
                "valueBoolean": true
            }));
            if let Some(display) = display {
                parameters.push(json!({
                    "name": "display",
                    "valueString": display
                }));
            }
        }

        self.post_validate_vs(value_set_url, parameters, params)
            .await
    }

    /// Validates a CodeableConcept against a ValueSet
    ///
    /// # Arguments
    ///
    /// * `value_set_url` - URL of the ValueSet
    /// * `concept` - The CodeableConcept as FHIR JSON
    /// * `params` - Additional parameters
    pub async fn validate_vs_concept(
        &self,
        value_set_url: &str,
        concept: Value,
        params: Option<HashMap<String, String>>,
    ) -> RequestResult<Value> {
        let coded = vec![json!({
            "name": "codeableConcept",
            "valueCodeableConcept": concept
        })];
        self.post_validate_vs(value_set_url, coded, params).await
    }

    /// Posts `ValueSet/$validate-code` for the parameters that carry the coded value
    async fn post_validate_vs(
        &self,
        value_set_url: &str,
        coded: Vec<Value>,
        params: Option<HashMap<String, String>>,
    ) -> RequestResult<Value> {
        let url = format!("{}/ValueSet/$validate-code", self.base_url);

        let mut parameters = vec![json!({
            "name": "url",
            "valueUri": value_set_url
        })];
        parameters.extend(coded);

        // Add additional parameters if provided
        if let Some(params) = params {
            for (key, value) in params {
                parameters.push(json!({
                    "name": key,
                    "valueString": value
                }));
            }
        }

        let body = json!({
            "resourceType": "Parameters",
            "parameter": parameters
        });

        let response = self
            .send_with_retry(|| {
                self.client
                    .post(&url)
                    .json(&body)
                    .header("Content-Type", "application/fhir+json")
                    .header("Accept", "application/fhir+json")
            })
            .await?;

        read_response(
            response,
            "ValueSet validation failed",
            self.max_response_bytes,
        )
        .await
    }

    /// Validates a code against a CodeSystem
    ///
    /// # Arguments
    ///
    /// * `code_system_url` - URL of the CodeSystem
    /// * `code` - The code to validate
    /// * `display` - Optional display text
    /// * `params` - Additional parameters
    pub async fn validate_cs(
        &self,
        code_system_url: &str,
        code: &str,
        display: Option<&str>,
        params: Option<HashMap<String, String>>,
    ) -> RequestResult<Value> {
        let url = format!("{}/CodeSystem/$validate-code", self.base_url);

        let mut parameters = vec![
            json!({
                "name": "url",
                "valueUri": code_system_url
            }),
            json!({
                "name": "code",
                "valueCode": code
            }),
        ];

        if let Some(display) = display {
            parameters.push(json!({
                "name": "display",
                "valueString": display
            }));
        }

        // Add additional parameters if provided
        if let Some(params) = params {
            for (key, value) in params {
                parameters.push(json!({
                    "name": key,
                    "valueString": value
                }));
            }
        }

        let body = json!({
            "resourceType": "Parameters",
            "parameter": parameters
        });

        let response = self
            .send_with_retry(|| {
                self.client
                    .post(&url)
                    .json(&body)
                    .header("Content-Type", "application/fhir+json")
                    .header("Accept", "application/fhir+json")
            })
            .await?;

        read_response(
            response,
            "CodeSystem validation failed",
            self.max_response_bytes,
        )
        .await
    }

    /// Checks if one code subsumes another
    ///
    /// # Arguments
    ///
    /// * `system` - The code system
    /// * `code_a` - First code
    /// * `code_b` - Second code
    /// * `params` - Additional parameters
    pub async fn subsumes(
        &self,
        system: &str,
        code_a: &str,
        code_b: &str,
        params: Option<HashMap<String, String>>,
    ) -> RequestResult<Value> {
        let url = format!("{}/CodeSystem/$subsumes", self.base_url);

        let mut parameters = vec![
            json!({
                "name": "system",
                "valueUri": system
            }),
            json!({
                "name": "codeA",
                "valueCode": code_a
            }),
            json!({
                "name": "codeB",
                "valueCode": code_b
            }),
        ];

        // Add additional parameters if provided
        if let Some(params) = params {
            for (key, value) in params {
                parameters.push(json!({
                    "name": key,
                    "valueString": value
                }));
            }
        }

        let body = json!({
            "resourceType": "Parameters",
            "parameter": parameters
        });

        let response = self
            .send_with_retry(|| {
                self.client
                    .post(&url)
                    .json(&body)
                    .header("Content-Type", "application/fhir+json")
                    .header("Accept", "application/fhir+json")
            })
            .await?;

        read_response(response, "Subsumes check failed", self.max_response_bytes).await
    }

    /// Translates a code using a ConceptMap
    ///
    /// # Arguments
    ///
    /// * `concept_map_url` - URL of the ConceptMap
    /// * `system` - Source system
    /// * `code` - Code to translate
    /// * `target_system` - Optional target system
    /// * `params` - Additional parameters
    pub async fn translate(
        &self,
        concept_map_url: &str,
        system: &str,
        code: &str,
        target_system: Option<&str>,
        params: Option<HashMap<String, String>>,
    ) -> RequestResult<Value> {
        let url = format!("{}/ConceptMap/$translate", self.base_url);

        let body = build_translate_body(concept_map_url, system, code, target_system, params);

        let response = self
            .send_with_retry(|| {
                self.client
                    .post(&url)
                    .json(&body)
                    .header("Content-Type", "application/fhir+json")
                    .header("Accept", "application/fhir+json")
            })
            .await?;

        read_response(response, "Translation failed", self.max_response_bytes).await
    }
}

/// Builds the `Parameters` body for a `ConceptMap/$translate` request.
///
/// Split out from [`TerminologyClient::translate`] so the request shape can be asserted
/// without a network round-trip: the shape is exactly where #287's defect lived, and it
/// failed in a way no test could see (the server's 400 was downgraded to a skip).
///
/// The concept to translate is sent as `code` + `system`, never as a lone `coding`.
/// Terminology servers require `code`/`sourceCode` to be present as a named parameter and
/// reject `coding` on its own with "Missing required parameter: code or sourceCode".
fn build_translate_body(
    concept_map_url: &str,
    system: &str,
    code: &str,
    target_system: Option<&str>,
    params: Option<HashMap<String, String>>,
) -> Value {
    let mut parameters = vec![json!({
        "name": "url",
        "valueUri": concept_map_url
    })];

    // Fall back to a system inferred from the code only when the caller has none: some
    // FHIRPath expressions (e.g. `$this.address.use`) yield a bare code with no system.
    let resolved_system = if !system.is_empty() {
        system
    } else {
        match code {
            "home" | "work" | "temp" | "old" | "billing" => "http://hl7.org/fhir/address-use",
            "male" | "female" | "other" | "unknown" => "http://hl7.org/fhir/administrative-gender",
            _ => "",
        }
    };

    parameters.push(json!({
        "name": "code",
        "valueCode": code
    }));
    if !resolved_system.is_empty() {
        parameters.push(json!({
            "name": "system",
            "valueUri": resolved_system
        }));
    }

    if let Some(target) = target_system {
        parameters.push(json!({
            "name": "targetSystem",
            "valueUri": target
        }));
    }

    if let Some(params) = params {
        for (key, value) in params {
            parameters.push(json!({
                "name": key,
                "valueString": value
            }));
        }
    }

    json!({
        "resourceType": "Parameters",
        "parameter": parameters
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminology_stub::StubServer;

    #[tokio::test]
    async fn transport_error_text_redacts_the_url_query() {
        let error = Client::new()
            .get("http://127.0.0.1:1/r4/ValueSet/$expand?api_key=QUERYSECRET")
            .send()
            .await
            .unwrap_err();
        let text = transport_error_text(error);
        assert!(!text.contains("QUERYSECRET"), "{text}");
        assert!(
            text.contains("127.0.0.1:1/r4/ValueSet/$expand?[redacted]"),
            "{text}"
        );
    }

    async fn call_operation(client: &TerminologyClient, operation: &str) -> RequestResult<Value> {
        match operation {
            "expand" => client.expand("http://example.org/vs", None).await,
            "lookup" => client.lookup("http://example.org/cs", "x", None).await,
            "validate_vs" => {
                client
                    .validate_vs("http://example.org/vs", None, "x", None, None)
                    .await
            }
            "validate_cs" => {
                client
                    .validate_cs("http://example.org/cs", "x", None, None)
                    .await
            }
            "subsumes" => {
                client
                    .subsumes("http://example.org/cs", "x", "y", None)
                    .await
            }
            "translate" => {
                client
                    .translate(
                        "http://example.org/cm",
                        "http://example.org/cs",
                        "x",
                        None,
                        None,
                    )
                    .await
            }
            _ => panic!("unknown test operation: {operation}"),
        }
    }

    async fn stub_responses(statuses: Vec<u16>, body: &str) -> StubServer {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::{Mock, Request, ResponseTemplate};

        let server = StubServer::start().await;
        let calls = AtomicUsize::new(0);
        let body = body.to_owned();
        Mock::given(server.any_path())
            .respond_with(move |_: &Request| {
                let index = calls.fetch_add(1, Ordering::SeqCst).min(statuses.len() - 1);
                ResponseTemplate::new(statuses[index]).set_body_string(body.clone())
            })
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn terminology_retries_transient_gateway_errors_for_all_operations() {
        for operation in [
            "expand",
            "lookup",
            "validate_vs",
            "validate_cs",
            "subsumes",
            "translate",
        ] {
            let body = json!({"resourceType": "Parameters", "parameter": []});
            let server = stub_responses(vec![502, 503, 504, 200], &body.to_string()).await;
            let client = TerminologyClient::new(server.uri(), FhirVersion::R4);

            assert_eq!(
                call_operation(&client, operation).await.unwrap(),
                body,
                "{operation}"
            );
            let requests = server.requests().await;
            assert_eq!(requests.len(), 4, "{operation}");
            for request in &requests[1..] {
                assert_eq!(request.method, requests[0].method);
                assert_eq!(request.url, requests[0].url);
                assert_eq!(request.body, requests[0].body);
                assert_eq!(request.headers, requests[0].headers);
            }
        }
    }

    #[tokio::test]
    async fn terminology_retries_cloudflare_tunnel_errors_for_all_operations() {
        for operation in [
            "expand",
            "lookup",
            "validate_vs",
            "validate_cs",
            "subsumes",
            "translate",
        ] {
            let body = json!({"resourceType": "Parameters", "parameter": []});
            let server = stub_responses(vec![530, 200], &body.to_string()).await;
            let client = TerminologyClient::new(server.uri(), FhirVersion::R4);

            assert_eq!(
                call_operation(&client, operation).await.unwrap(),
                body,
                "{operation}"
            );
            let requests = server.requests().await;
            assert_eq!(requests.len(), 2, "{operation}");
            assert_eq!(requests[1].method, requests[0].method);
            assert_eq!(requests[1].url, requests[0].url);
            assert_eq!(requests[1].body, requests[0].body);
            assert_eq!(requests[1].headers, requests[0].headers);
        }
    }

    #[tokio::test]
    async fn terminology_cloudflare_retry_limit_preserves_final_error() {
        let body = "<html><h1>Error 1033</h1><h2>Cloudflare Tunnel error</h2></html>";
        let server = stub_responses(vec![530], body).await;
        let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
        let error = client
            .expand("http://example.org/vs", None)
            .await
            .unwrap_err()
            .error;
        assert!(
            matches!(&error, FhirPathError::TerminologyHttpError { status: 530, message }
            if message.contains("530") && !message.contains("Cloudflare"))
        );
        assert_eq!(server.requests().await.len(), 4);
    }

    #[tokio::test]
    async fn terminology_retry_limit_preserves_final_error() {
        let server = stub_responses(vec![502, 503, 502, 504], "gateway unavailable").await;
        let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
        let error = client
            .expand("http://example.org/vs", None)
            .await
            .unwrap_err()
            .error;
        assert!(
            matches!(&error, FhirPathError::TerminologyHttpError { status: 504, message }
            if message.contains("504 Gateway Timeout") && !message.contains("gateway unavailable"))
        );
        assert_eq!(server.requests().await.len(), 4);
    }

    #[tokio::test]
    async fn terminology_does_not_retry_other_http_errors() {
        for status in [400, 401, 403, 404, 422, 429, 500] {
            let server = stub_responses(vec![status, 200], "operation failed").await;
            let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
            assert!(matches!(
                client
                    .expand("http://example.org/vs", None)
                    .await
                    .map_err(|e| e.error),
                Err(FhirPathError::TerminologyHttpError { status: s, .. }) if s == status
            ));
            assert_eq!(server.requests().await.len(), 1, "HTTP {status}");
        }
    }

    #[tokio::test]
    async fn terminology_does_not_retry_invalid_success_body() {
        let server = stub_responses(vec![200], "invalid JSON").await;
        let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
        assert!(matches!(
            client
                .expand("http://example.org/vs", None)
                .await
                .map_err(|e| e.error),
            Err(FhirPathError::ParseError(_))
        ));
        assert_eq!(server.requests().await.len(), 1);
    }

    #[test]
    fn retry_after_parses_delta_seconds_and_http_dates() {
        use std::time::UNIX_EPOCH;

        // Wed, 21 Oct 2015 07:28:00 GMT
        let now = UNIX_EPOCH + Duration::from_secs(1_445_412_480);
        assert_eq!(
            httpdate::fmt_http_date(now),
            "Wed, 21 Oct 2015 07:28:00 GMT"
        );

        let at = |value: &str| parse_retry_after(value, now);

        assert_eq!(at("120"), Some(Duration::from_secs(120)));
        assert_eq!(at(" 5 "), Some(Duration::from_secs(5)));
        assert_eq!(at("0"), Some(Duration::ZERO));

        // all three HTTP-date formats RFC 9110 requires a recipient to accept
        for date in [
            "Wed, 21 Oct 2015 07:29:30 GMT",
            "Wednesday, 21-Oct-15 07:29:30 GMT",
            "Wed Oct 21 07:29:30 2015",
        ] {
            assert_eq!(at(date), Some(Duration::from_secs(90)), "{date}");
        }

        // a date in the past is "retry now"
        assert_eq!(at("Wed, 21 Oct 2015 07:27:00 GMT"), Some(Duration::ZERO));

        // too big for a u64 saturates; the session clamps it
        assert_eq!(
            at("99999999999999999999999"),
            Some(Duration::from_secs(u64::MAX))
        );

        for junk in ["", "soon", "-1", "+5", "1.5", "5s"] {
            assert_eq!(at(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn retry_after_is_read_only_for_429_and_503() {
        use reqwest::header::HeaderValue;

        let now = SystemTime::now();
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("7"));
        for status in [429u16, 503] {
            assert_eq!(
                retry_after(StatusCode::from_u16(status).unwrap(), &headers, now),
                Some(Duration::from_secs(7)),
                "HTTP {status}"
            );
        }
        for status in [408u16, 500, 502, 504, 400, 200] {
            assert_eq!(
                retry_after(StatusCode::from_u16(status).unwrap(), &headers, now),
                None,
                "HTTP {status}"
            );
        }
        assert_eq!(
            retry_after(StatusCode::TOO_MANY_REQUESTS, &HeaderMap::new(), now),
            None
        );
    }

    #[tokio::test]
    async fn rate_limited_answers_report_retry_after() {
        use wiremock::{Mock, ResponseTemplate};

        /// Sends one `expand` to a stub answering `status` with `retry_after` (if any), and
        /// returns the error together with the number of requests the stub saw.
        async fn expand_error(status: u16, retry_after: Option<String>) -> (RequestError, usize) {
            let server = StubServer::start().await;
            let mut response = ResponseTemplate::new(status).set_body_string("slow down");
            if let Some(value) = retry_after {
                response = response.insert_header("Retry-After", value.as_str());
            }
            Mock::given(server.any_path())
                .respond_with(response)
                .mount(&server)
                .await;
            let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
            let error = client
                .expand("http://example.org/vs", None)
                .await
                .unwrap_err();
            (error, server.requests().await.len())
        }

        let (error, requests) = expand_error(429, Some("7".into())).await;
        assert!(
            matches!(
                error,
                RequestError {
                    error: FhirPathError::TerminologyHttpError { status: 429, .. },
                    retry_after: Some(d),
                } if d == Duration::from_secs(7)
            ),
            "{error:?}"
        );
        assert_eq!(requests, 1);

        let (error, requests) = expand_error(429, None).await;
        assert!(
            matches!(
                error,
                RequestError {
                    error: FhirPathError::TerminologyHttpError { status: 429, .. },
                    retry_after: None,
                }
            ),
            "{error:?}"
        );
        assert_eq!(requests, 1);

        let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(30));
        let (error, requests) = expand_error(429, Some(date)).await;
        match error.retry_after {
            Some(d) => assert!(
                (Duration::from_secs(28)..=Duration::from_secs(30)).contains(&d),
                "{d:?}"
            ),
            None => panic!("an HTTP-date Retry-After should be read: {error:?}"),
        }
        assert_eq!(requests, 1);

        // only 429 and 503 report a delay
        let (error, requests) = expand_error(500, Some("7".into())).await;
        assert!(
            matches!(
                error,
                RequestError {
                    error: FhirPathError::TerminologyHttpError { status: 500, .. },
                    retry_after: None,
                }
            ),
            "{error:?}"
        );
        assert_eq!(requests, 1);
    }

    #[test]
    fn is_transient_classifies_failures() {
        assert!(is_transient(&FhirPathError::NetworkError("x".into())));
        for status in [408u16, 429, 500, 502, 503, 504, 530] {
            let error = FhirPathError::TerminologyHttpError {
                status,
                message: String::new(),
            };
            assert!(is_transient(&error), "HTTP {status}");
        }
        for status in [400u16, 401, 403, 404, 422, 501] {
            let error = FhirPathError::TerminologyHttpError {
                status,
                message: String::new(),
            };
            assert!(!is_transient(&error), "HTTP {status}");
        }
        assert!(!is_transient(&FhirPathError::ParseError("x".into())));
        assert!(!is_transient(&FhirPathError::ConfigError("x".into())));
        assert!(!is_transient(&FhirPathError::TerminologyError("x".into())));
    }

    #[tokio::test]
    async fn invalid_server_url_is_a_config_error() {
        let client = TerminologyClient::new("not a url".into(), FhirVersion::R4);
        let error = client
            .expand("http://example.org/vs", None)
            .await
            .unwrap_err()
            .error;
        assert!(matches!(error, FhirPathError::ConfigError(_)), "{error:?}");
        assert!(!is_transient(&error));
    }

    #[tokio::test]
    async fn an_error_relays_only_operation_outcome_text_cut_short() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        async fn message_for(body: String, content_type: &str) -> String {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(404).set_body_raw(body, content_type))
                .mount(&server)
                .await;
            let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
            match client
                .expand("http://example.org/vs", None)
                .await
                .unwrap_err()
                .error
            {
                FhirPathError::TerminologyHttpError { status, message } => {
                    assert_eq!(status, 404);
                    message
                }
                other => panic!("expected TerminologyHttpError, got {other:?}"),
            }
        }

        let outcome = serde_json::json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "error", "code": "not-found",
                       "diagnostics": "ValueSet http://example.org/vs not found"}]
        });
        let message = message_for(outcome.to_string(), "application/fhir+json").await;
        assert!(
            message.ends_with(": ValueSet http://example.org/vs not found"),
            "{message}"
        );

        let page = "<html><body>internal-host.corp: stack trace at db.rs:12</body></html>";
        let message = message_for(page.to_string(), "text/html").await;
        assert!(message.ends_with("with status 404 Not Found"), "{message}");
        assert!(!message.contains("internal-host"), "{message}");

        let long = serde_json::json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "error", "code": "processing", "diagnostics": "x".repeat(5000)}]
        });
        let message = message_for(long.to_string(), "application/fhir+json").await;
        assert!(
            message.chars().count() < 600,
            "{} chars",
            message.chars().count()
        );
        assert!(message.ends_with('…'));
    }

    #[tokio::test]
    async fn timeouts_are_transient_network_errors() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;
        let http = Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let client = TerminologyClient::with_client(http, server.uri(), FhirVersion::R4);
        let error = client
            .expand("http://example.org/vs", None)
            .await
            .unwrap_err()
            .error;
        assert!(matches!(error, FhirPathError::NetworkError(_)), "{error:?}");
        assert!(is_transient(&error));
    }

    #[test]
    fn same_origin_needs_the_same_scheme_host_and_port() {
        fn same(a: &str, b: &str) -> bool {
            is_same_origin(
                &reqwest::Url::parse(a).unwrap(),
                &reqwest::Url::parse(b).unwrap(),
            )
        }

        assert!(same("http://tx.example/fhir", "http://tx.example/fhir/"));
        assert!(same("https://tx.example/fhir", "https://tx.example:443/r4"));
        assert!(!same("http://tx.example/fhir", "https://tx.example/fhir"));
        assert!(!same(
            "http://tx.example/fhir",
            "http://tx.example:8080/fhir"
        ));
        assert!(!same("http://tx.example/fhir", "http://other.example/fhir"));
        assert!(!same(
            "http://tx.example/fhir",
            "http://sub.tx.example/fhir"
        ));
    }

    #[tokio::test]
    async fn a_redirect_to_another_origin_is_not_followed() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (status, operation) in [
            (302, "expand"),
            (307, "expand"),
            (307, "lookup"),
            (308, "validate_vs"),
            (307, "validate_cs"),
            (308, "subsumes"),
            (307, "translate"),
        ] {
            let other = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"resourceType": "Parameters", "parameter": []})),
                )
                .mount(&other)
                .await;
            let location = format!("{}/meta", other.uri());
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(
                    ResponseTemplate::new(status).insert_header("Location", location.as_str()),
                )
                .mount(&server)
                .await;

            let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
            let error = call_operation(&client, operation).await.unwrap_err().error;

            match &error {
                FhirPathError::TerminologyHttpError {
                    status: got,
                    message,
                } => {
                    assert_eq!(*got, status, "{operation}");
                    assert!(message.contains(status.to_string().as_str()), "{message}");
                }
                unexpected => {
                    panic!("{operation}: expected TerminologyHttpError, got {unexpected:?}")
                }
            }
            assert!(!is_transient(&error), "{operation}");
            assert_eq!(
                other.received_requests().await.unwrap().len(),
                0,
                "{operation} with {status} reached the redirect target"
            );
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                1,
                "{operation}"
            );
        }
    }

    #[tokio::test]
    async fn a_redirect_within_the_origin_is_followed() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = json!({"resourceType": "ValueSet", "expansion": {"contains": []}});
        let location = format!("{}/new/ValueSet/$expand", server.uri());
        Mock::given(method("GET"))
            .and(path("/old/ValueSet/$expand"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", location.as_str()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/new/ValueSet/$expand"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;

        let client = TerminologyClient::new(format!("{}/old", server.uri()), FhirVersion::R4);

        assert_eq!(
            client.expand("http://example.org/vs", None).await.unwrap(),
            body
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_redirect_loop_within_the_origin_ends_with_the_redirect_status() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let location = format!("{}/ValueSet/$expand", server.uri());
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(302).insert_header("Location", location.as_str()))
            .mount(&server)
            .await;

        let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
        let error = client
            .expand("http://example.org/vs", None)
            .await
            .unwrap_err()
            .error;

        assert!(
            matches!(
                error,
                FhirPathError::TerminologyHttpError { status: 302, .. }
            ),
            "{error:?}"
        );
        let requests = server.received_requests().await.unwrap().len();
        assert!(
            (2..=MAX_SAME_ORIGIN_REDIRECTS + 2).contains(&requests),
            "{requests} requests"
        );
    }

    /// Names of the `Parameters.parameter` entries, in order.
    fn param_names(body: &Value) -> Vec<&str> {
        body["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect()
    }

    fn param<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
        body["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
    }

    /// Regression test for #287. The client used to send the concept as a lone `coding`
    /// parameter, which terminology servers reject with 400 "Missing required parameter:
    /// code or sourceCode" -- so `%terminologies.translate(...)` failed on every call.
    #[test]
    fn test_translate_body_sends_code_and_system_not_coding() {
        let body = build_translate_body(
            "http://hl7.org/fhir/ConceptMap/cm-address-use-v2",
            "http://hl7.org/fhir/address-use",
            "home",
            None,
            None,
        );

        assert!(
            !param_names(&body).contains(&"coding"),
            "must not send a `coding` parameter: servers reject it with \
             'Missing required parameter: code or sourceCode' (#287). Got: {:?}",
            param_names(&body)
        );
        assert_eq!(param(&body, "code").unwrap()["valueCode"], "home");
        assert_eq!(
            param(&body, "system").unwrap()["valueUri"],
            "http://hl7.org/fhir/address-use"
        );
        assert_eq!(
            param(&body, "url").unwrap()["valueUri"],
            "http://hl7.org/fhir/ConceptMap/cm-address-use-v2"
        );
        assert_eq!(body["resourceType"], "Parameters");
    }

    /// txTest03 evaluates `$this.address.use`, which yields a bare code with no system.
    #[test]
    fn test_translate_body_infers_system_for_bare_code() {
        let body = build_translate_body(
            "http://hl7.org/fhir/ConceptMap/cm-address-use-v2",
            "",
            "home",
            None,
            None,
        );

        assert!(!param_names(&body).contains(&"coding"));
        assert_eq!(param(&body, "code").unwrap()["valueCode"], "home");
        assert_eq!(
            param(&body, "system").unwrap()["valueUri"],
            "http://hl7.org/fhir/address-use",
            "a bare 'home' should infer the address-use system"
        );
    }

    /// An unrecognised bare code has no system to infer; `code` alone is still valid,
    /// and is what lets the server infer the system from the ConceptMap itself.
    #[test]
    fn test_translate_body_omits_system_when_not_inferable() {
        let body = build_translate_body("http://example.org/cm", "", "zzz-unknown", None, None);

        assert_eq!(param_names(&body), vec!["url", "code"]);
        assert_eq!(param(&body, "code").unwrap()["valueCode"], "zzz-unknown");
    }

    #[test]
    fn test_translate_body_includes_target_system_and_extra_params() {
        let mut extra = HashMap::new();
        extra.insert("reverse".to_string(), "true".to_string());

        let body = build_translate_body(
            "http://example.org/cm",
            "http://example.org/cs",
            "x",
            Some("http://example.org/target"),
            Some(extra),
        );

        assert_eq!(
            param(&body, "targetSystem").unwrap()["valueUri"],
            "http://example.org/target"
        );
        assert_eq!(param(&body, "reverse").unwrap()["valueString"], "true");
    }

    #[test]
    fn timeout_defaults_to_30s_when_unset_or_unparseable() {
        assert_eq!(parse_request_timeout(None), Some(DEFAULT_REQUEST_TIMEOUT));
        // A typo must not silently remove the timeout that #262 added.
        assert_eq!(
            parse_request_timeout(Some("thirty")),
            Some(DEFAULT_REQUEST_TIMEOUT)
        );
        assert_eq!(
            parse_request_timeout(Some("-5")),
            Some(DEFAULT_REQUEST_TIMEOUT)
        );
    }

    #[test]
    fn timeout_honours_an_explicit_override() {
        assert_eq!(
            parse_request_timeout(Some("120")),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_request_timeout(Some(" 5 ")),
            Some(Duration::from_secs(5)),
            "surrounding whitespace is common in .env files"
        );
    }

    #[test]
    fn timeout_of_zero_disables_it() {
        assert_eq!(parse_request_timeout(Some("0")), None);
    }

    #[test]
    fn test_terminology_client_creation() {
        let client = TerminologyClient::new("https://tx.fhir.org/r4/".to_string(), FhirVersion::R4);
        assert_eq!(client.base_url, "https://tx.fhir.org/r4");
    }

    #[test]
    fn test_base_url_normalization() {
        let client = TerminologyClient::new("https://tx.fhir.org/r4/".to_string(), FhirVersion::R4);
        assert_eq!(client.base_url, "https://tx.fhir.org/r4");

        let client2 = TerminologyClient::new("https://tx.fhir.org/r4".to_string(), FhirVersion::R4);
        assert_eq!(client2.base_url, "https://tx.fhir.org/r4");
    }

    /// Captures the `$translate` request body and returns the parameter names it carries.
    ///
    /// The R5 conformance suite covers this path end-to-end, but it is gated behind
    /// `feature = "R5"` and the coverage job builds without it -- so these tests are
    /// what hold the wire format under default features.
    async fn translate_param_names(system: &str, code: &str) -> Vec<String> {
        use std::sync::{Arc, Mutex};
        use wiremock::matchers::method;
        use wiremock::{Mock, Request, ResponseTemplate};

        let server = StubServer::start().await;
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let captured = Arc::clone(&seen);
        Mock::given(method("POST"))
            .and(server.path("/ConceptMap/$translate"))
            .and(move |req: &Request| {
                if let Ok(body) = serde_json::from_slice::<Value>(&req.body)
                    && let Some(params) = body.get("parameter").and_then(|p| p.as_array())
                {
                    *captured.lock().unwrap() = params
                        .iter()
                        .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
                        .map(str::to_string)
                        .collect();
                }
                true
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "resourceType": "Parameters",
                "parameter": [{ "name": "result", "valueBoolean": true }]
            })))
            .mount(&server)
            .await;

        let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
        client
            .translate(
                "http://hl7.org/fhir/ConceptMap/cm-address-use-v2",
                system,
                code,
                None,
                None,
            )
            .await
            .expect("stub answers 200");

        // Cloned out of the guard so the lock is released with the temporary.
        seen.lock().unwrap().clone()
    }

    /// HTS rejects a lone `coding` with `400 Missing required parameter: code or
    /// sourceCode`, and rejects the R5 `sourceCoding` too (#288). `code` + `system`
    /// is the only form it accepts, so sending `coding` is a regression (#287).
    #[tokio::test]
    async fn translate_sends_code_and_system_not_coding() {
        let names = translate_param_names("http://hl7.org/fhir/address-use", "home").await;

        assert!(names.contains(&"code".to_string()), "got {names:?}");
        assert!(names.contains(&"system".to_string()), "got {names:?}");
        assert!(!names.contains(&"coding".to_string()), "got {names:?}");
        assert!(
            !names.contains(&"sourceCoding".to_string()),
            "got {names:?}"
        );
    }

    /// A bare code carries no system (`Patient.address.use` is the conformance case),
    /// so the client infers one for the FHIR-defined value sets.
    #[tokio::test]
    async fn translate_infers_the_system_for_a_bare_code() {
        let names = translate_param_names("", "home").await;

        assert!(names.contains(&"system".to_string()), "got {names:?}");
        assert!(!names.contains(&"coding".to_string()), "got {names:?}");
    }

    /// An unrecognised bare code has no system to infer; the client omits the
    /// parameter and lets the server resolve it from the ConceptMap's source scope
    /// rather than guessing a wrong one.
    #[tokio::test]
    async fn translate_omits_the_system_when_it_cannot_be_inferred() {
        let names = translate_param_names("", "not-a-known-code").await;

        assert!(names.contains(&"code".to_string()), "got {names:?}");
        assert!(!names.contains(&"system".to_string()), "got {names:?}");
    }

    #[test]
    fn max_response_bytes_parsing_rules() {
        assert_eq!(parse_max_response_bytes(None), DEFAULT_MAX_RESPONSE_BYTES);
        assert_eq!(parse_max_response_bytes(Some("1048576")), 1_048_576);
        assert_eq!(parse_max_response_bytes(Some(" 2048 ")), 2048);
        assert_eq!(parse_max_response_bytes(Some("0")), u64::MAX);
        for raw in ["", "abc", "-1", "1.5", "10MB"] {
            assert_eq!(
                parse_max_response_bytes(Some(raw)),
                DEFAULT_MAX_RESPONSE_BYTES,
                "{raw:?}"
            );
        }
    }

    /// Serves one connection: answers with `status_line` and a chunked body, without a
    /// `Content-Length`, of up to `total` bytes of JSON whitespace. Returns the base URL
    /// and a handle that yields how many body bytes were written before the peer closed
    /// the connection.
    async fn chunked_body_server(
        status_line: &'static str,
        total: usize,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let head = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/fhir+json\r\n\
                 Transfer-Encoding: chunked\r\n\r\n"
            );
            socket.write_all(head.as_bytes()).await.unwrap();

            const CHUNK: usize = 16 * 1024;
            let mut frame = format!("{CHUNK:x}\r\n").into_bytes();
            frame.resize(frame.len() + CHUNK, b' ');
            frame.extend_from_slice(b"\r\n");
            let mut sent = 0;
            while sent < total {
                if socket.write_all(&frame).await.is_err() {
                    return sent;
                }
                sent += CHUNK;
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
            sent
        });
        (uri, handle)
    }

    const STREAMED_BODY_BYTES: usize = 32 * 1024 * 1024;

    #[tokio::test]
    async fn a_success_body_declared_above_the_limit_fails_the_call() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let body = json!({"resourceType": "ValueSet", "expansion": {"contains": []}});
        let length = serde_json::to_vec(&body).unwrap().len() as u64;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;

        let mut client = TerminologyClient::new(server.uri(), FhirVersion::R4);
        client.max_response_bytes = length;
        assert_eq!(
            client.expand("http://example.org/vs", None).await.unwrap(),
            body
        );

        client.max_response_bytes = length - 1;
        for operation in [
            "expand",
            "lookup",
            "validate_vs",
            "validate_cs",
            "subsumes",
            "translate",
        ] {
            let error = call_operation(&client, operation).await.unwrap_err().error;
            match &error {
                FhirPathError::TerminologyError(message) => {
                    assert!(message.contains(MAX_RESPONSE_BYTES_ENV), "{message}");
                    assert!(
                        message.contains((length - 1).to_string().as_str()),
                        "{message}"
                    );
                }
                unexpected => panic!("{operation}: expected TerminologyError, got {unexpected:?}"),
            }
            assert!(!is_transient(&error), "{operation}");
        }
    }

    #[tokio::test]
    async fn a_streamed_success_body_is_dropped_once_it_passes_the_limit() {
        let (uri, served) = chunked_body_server("200 OK", STREAMED_BODY_BYTES).await;
        let mut client = TerminologyClient::new(uri, FhirVersion::R4);
        client.max_response_bytes = 64 * 1024;

        let error = client
            .expand("http://example.org/vs", None)
            .await
            .unwrap_err()
            .error;

        assert!(
            matches!(&error, FhirPathError::TerminologyError(message)
                if message.contains(MAX_RESPONSE_BYTES_ENV)),
            "{error:?}"
        );
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }

    #[tokio::test]
    async fn only_the_start_of_an_error_body_is_read() {
        let (uri, served) = chunked_body_server("400 Bad Request", STREAMED_BODY_BYTES).await;
        let client = TerminologyClient::new(uri, FhirVersion::R4);

        let error = client
            .expand("http://example.org/vs", None)
            .await
            .unwrap_err()
            .error;

        match &error {
            FhirPathError::TerminologyHttpError { status, message } => {
                assert_eq!(*status, 400);
                assert_eq!(
                    message,
                    "ValueSet expansion failed with status 400 Bad Request"
                );
            }
            unexpected => panic!("expected TerminologyHttpError, got {unexpected:?}"),
        }
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }

    #[tokio::test]
    async fn an_error_body_within_the_read_limit_still_explains_the_failure() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "error",
                    "code": "not-found",
                    "diagnostics": "ValueSet not known",
                    "details": {"text": "x".repeat(ERROR_BODY_BYTES / 2)}
                }]
            })))
            .mount(&server)
            .await;

        let client = TerminologyClient::new(server.uri(), FhirVersion::R4);
        let error = client
            .expand("http://example.org/vs", None)
            .await
            .unwrap_err()
            .error;

        assert!(
            matches!(&error, FhirPathError::TerminologyHttpError { status: 404, message }
                if message.ends_with("ValueSet not known")),
            "{error:?}"
        );
    }
}
