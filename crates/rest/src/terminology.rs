//! Terminology service client for HFS/HTS integration.
//!
//! This module provides an async HTTP client for communicating with the
//! Helios Terminology Server (HTS) or any compatible FHIR terminology server.
//! It is used internally by the FHIR search handler to resolve the `:in` and
//! token `:above` / `:below` search modifiers via `POST /ValueSet/$expand`.
//!
//! # Usage
//!
//! Configure the terminology server via the `HFS_TERMINOLOGY_SERVER` environment
//! variable (or `--terminology-server` CLI flag). When set, the search handler
//! will automatically expand the ValueSet of a `:in` modifier, and the
//! subsumption of a token `:above` / `:below` modifier, before querying the
//! storage backend.
//!
//! # Architecture
//!
//! The client is intentionally lightweight — it only implements the subset of FHIR
//! terminology operations required by the REST layer:
//!
//! | Operation | Endpoint | Used by |
//! |-----------|----------|---------|
//! | ValueSet $expand | `POST /ValueSet/$expand` | `:in` and token `:above` / `:below` search modifiers, SQL query ValueSet dependencies |
//! | ConceptMap search | `GET /ConceptMap?url=` | SQL query ConceptMap dependencies |
//! | A client's terminology operation | `GET\|POST /[type]/$[operation]` | `handlers::terminology_operation` (#4230) |

use std::time::Duration;

use helios_persistence::core::bulk_submit_input::redact_urls_in;
use reqwest::Client;
use serde_json::{Value, json};

use crate::response_body::{ReadError, read_limited, read_prefix};

/// Largest 2xx response body the client reads, in bytes after decompression.
const DEFAULT_MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;

/// Environment variable overriding [`DEFAULT_MAX_RESPONSE_BYTES`], in bytes.
const MAX_RESPONSE_BYTES_ENV: &str = "HFS_TERMINOLOGY_MAX_RESPONSE_BYTES";

/// How much of a non-2xx response body is read, in bytes. The rest is not read.
const ERROR_BODY_BYTES: usize = 64 * 1024;

/// Resolves the 2xx response body limit from [`MAX_RESPONSE_BYTES_ENV`].
///
/// Falls back to [`DEFAULT_MAX_RESPONSE_BYTES`] when unset or unparseable.
/// `0` means "no limit".
pub(crate) fn max_response_bytes() -> u64 {
    parse_max_response_bytes(std::env::var(MAX_RESPONSE_BYTES_ENV).ok().as_deref())
}

/// Pure half of [`max_response_bytes`], testable without the process
/// environment.
fn parse_max_response_bytes(raw: Option<&str>) -> u64 {
    match raw.map(|raw| raw.trim().parse::<u64>()) {
        Some(Ok(0)) => u64::MAX,
        Some(Ok(bytes)) => bytes,
        Some(Err(_)) | None => DEFAULT_MAX_RESPONSE_BYTES,
    }
}

/// Reads a 2xx response body of at most `max_bytes` decoded bytes as JSON,
/// failing as soon as the limit is passed rather than after the whole body
/// has been buffered. A `Content-Length` above the limit fails before any
/// byte of the body is read.
pub(crate) async fn read_json(
    response: reqwest::Response,
    max_bytes: u64,
) -> Result<Value, TerminologyError> {
    let body = read_limited(response, max_bytes)
        .await
        .map_err(|e| match e {
            ReadError::TooLarge { limit } => TerminologyError::ResponseTooLarge { limit },
            ReadError::Transfer(e) => TerminologyError::Network(redact_urls_in(&e.to_string())),
        })?;
    serde_json::from_slice(&body).map_err(|e| TerminologyError::Parse(e.to_string()))
}

/// The first [`ERROR_BODY_BYTES`] decoded bytes of a non-2xx response body,
/// as text, or fewer when the body is shorter or the transfer fails. Nothing
/// past them is read.
async fn read_error_body(response: reqwest::Response) -> String {
    let body = read_prefix(response, ERROR_BODY_BYTES).await;
    String::from_utf8_lossy(&body).into_owned()
}

/// Errors that can occur when communicating with a terminology server.
#[derive(Debug, thiserror::Error)]
pub enum TerminologyError {
    /// The HTTP request itself failed (network issue, DNS, timeout).
    #[error("Terminology server request failed: {0}")]
    Network(String),

    /// The server responded with a non-2xx status code.
    #[error("Terminology server returned HTTP {status}{}", detail_suffix(.detail))]
    ServerError {
        /// HTTP status code.
        status: u16,
        /// What the response's OperationOutcome said went wrong, cut to a few
        /// hundred characters; `None` when the body was anything else.
        detail: Option<String>,
        /// Whether the response says the expansion is too large: an
        /// OperationOutcome with an issue whose code is `too-costly` (HTS:
        /// expansion over `HTS_MAX_EXPANSION_SIZE`).
        too_costly: bool,
    },

    /// A 2xx response body was larger than the configured limit and was not
    /// read in full.
    #[error(
        "Terminology server response is larger than the {limit}-byte limit (HFS_TERMINOLOGY_MAX_RESPONSE_BYTES)"
    )]
    ResponseTooLarge {
        /// The limit, in decoded bytes.
        limit: u64,
    },

    /// The response body could not be parsed as expected.
    #[error("Failed to parse terminology server response: {0}")]
    Parse(String),
}

/// How much of a failed response's body the error carries, in characters.
const ERROR_DETAIL_CHARS: usize = 500;

/// How much of a failed response's body the debug log carries, in characters.
const LOGGED_ERROR_BODY_CHARS: usize = 2048;

fn detail_suffix(detail: &Option<String>) -> String {
    match detail {
        Some(detail) => format!(": {detail}"),
        None => String::new(),
    }
}

/// Turns a non-2xx terminology response into a [`TerminologyError::ServerError`].
///
/// The error reaches HFS clients (`$sqlquery-run` answers with it), so it
/// carries the status and, for an OperationOutcome body, the text of its
/// issues. Any other body is written to the debug log only, truncated.
/// Only the first [`ERROR_BODY_BYTES`] of the body are read.
async fn server_error(response: reqwest::Response) -> TerminologyError {
    let status = response.status().as_u16();
    let body = read_error_body(response).await;
    tracing::debug!(
        status,
        body = %truncate_chars(&body, LOGGED_ERROR_BODY_CHARS),
        "terminology server returned an error response"
    );
    server_error_from_body(status, &body)
}

/// The [`TerminologyError::ServerError`] for a non-2xx response with `status`
/// and `body`, the part of the response body that was read (at most
/// [`ERROR_BODY_BYTES`]). What the error keeps of the body is read here; the
/// body itself is not kept.
pub(crate) fn server_error_from_body(status: u16, body: &str) -> TerminologyError {
    TerminologyError::ServerError {
        status,
        detail: operation_outcome_text(body),
        too_costly: is_too_costly(body),
    }
}

/// Whether a terminology server's error response says the expansion is too
/// large: a JSON body with an issue whose code is `too-costly`. A bare mention
/// of `too-costly` — say, in a ValueSet URL echoed by a `404` — does not count.
/// Nor does a response longer than [`ERROR_BODY_BYTES`]: `body` is then cut
/// short and is not JSON.
fn is_too_costly(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|json| {
        json["issue"].as_array().is_some_and(|issues| {
            issues
                .iter()
                .any(|issue| issue["code"].as_str() == Some("too-costly"))
        })
    })
}

/// The `diagnostics` (else `details.text`) of each issue of an
/// OperationOutcome `body`, joined and cut to [`ERROR_DETAIL_CHARS`].
/// `None` for any other body (an HTML error page, a proxy's message, a stack
/// trace) and for an OperationOutcome with no such text.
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
pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// How many redirects one terminology request follows within its own origin.
const MAX_SAME_ORIGIN_REDIRECTS: usize = 10;

/// Whether `target` has the scheme, host and port of `origin`.
fn is_same_origin(origin: &reqwest::Url, target: &reqwest::Url) -> bool {
    origin.origin() == target.origin()
}

/// The redirect policy of the terminology clients: a redirect is followed
/// only when it stays on the scheme, host and port the request was sent to,
/// at most [`MAX_SAME_ORIGIN_REDIRECTS`] times.
///
/// Any other redirect is not followed. Its 3xx response is handed back as the
/// answer, so the call fails like any other non-2xx status and no request,
/// query or body reaches a host the terminology server named (#3639).
pub(crate) fn same_origin_redirects() -> reqwest::redirect::Policy {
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

/// The inputs of a terminology operation forwarded for a client.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ForwardedInputs {
    /// Sent as the query of a `GET`.
    Query(Vec<(String, String)>),
    /// Sent as the `parameter` array of a `POST`ed `Parameters`.
    Parameters(Vec<Value>),
}

/// Why a forwarded operation has no answer.
#[derive(Debug)]
pub(crate) enum ForwardError {
    /// The terminology server answered with a non-2xx status. `body` is what
    /// was read of the response, at most [`ERROR_BODY_BYTES`].
    Answered { status: u16, body: String },
    /// There is no usable answer.
    Failed(TerminologyError),
}

/// A single expanded code from a FHIR ValueSet expansion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedCode {
    /// Code system URL (e.g. `http://snomed.info/sct`). May be empty.
    pub system: String,
    /// The code value (e.g. `73211009`).
    pub code: String,
    /// Optional human-readable display text.
    pub display: Option<String>,
}

impl ExpandedCode {
    /// Formats the code as `system|code` if a system is present, or just `code`.
    ///
    /// This is the format expected by FHIR token search parameters.
    pub fn as_token(&self) -> String {
        if self.system.is_empty() {
            self.code.clone()
        } else {
            format!("{}|{}", self.system, self.code)
        }
    }
}

/// Async HTTP client for FHIR terminology server operations.
///
/// Used by the HFS REST layer to expand ValueSets when processing the `:in`
/// and token `:above` / `:below` search modifiers. Targets the Helios Terminology Server (HTS)
/// by default but is compatible with any FHIR R4+ terminology server.
#[derive(Clone)]
pub struct TerminologyServiceClient {
    client: Client,
    /// Base URL of the terminology server (no trailing slash).
    base_url: String,
    /// Largest 2xx response body read, in decoded bytes.
    max_response_bytes: u64,
}

impl TerminologyServiceClient {
    /// Creates a new client targeting the given base URL.
    ///
    /// Trailing slashes in `base_url` are trimmed automatically.
    /// A 10-second timeout is applied to all requests, with a short connect
    /// timeout so an unreachable server fails fast: a failed search expansion
    /// then promptly answers `503` under `Prefer: handling=strict`, or drops
    /// the parameter with an outcome entry under lenient handling (#3466).
    ///
    /// The client bypasses any proxy environment: the terminology server is a
    /// configured internal endpoint, and routing it through an egress proxy
    /// turns "connection refused in milliseconds" into a multi-minute hang on
    /// runners whose `no_proxy` uses CIDR ranges reqwest cannot parse. The
    /// previous silent `unwrap_or_default()` fallback could also discard the
    /// timeouts entirely; a client build failure is a startup-visible
    /// misconfiguration, not something to paper over.
    ///
    /// A 2xx response body larger than 64 MiB fails the call with
    /// [`TerminologyError::ResponseTooLarge`] instead of being read; the limit
    /// can be overridden with `HFS_TERMINOLOGY_MAX_RESPONSE_BYTES` (bytes; `0`
    /// disables it). At most 64 KiB of any other response body is read.
    ///
    /// A redirect is followed only within the origin of the request (same
    /// scheme, host and port); any other 3xx is returned as a
    /// [`TerminologyError::ServerError`] with that status.
    pub fn new(base_url: String) -> Self {
        Self::with_timeout(base_url, Duration::from_secs(10))
    }

    /// The client for operations forwarded on behalf of a client (#4230): as
    /// [`new`](Self::new), but a request may take 30 seconds, because the
    /// caller asked for the operation itself and a large expansion is slow.
    pub(crate) fn for_forwarding(base_url: String) -> Self {
        Self::with_timeout(base_url, Duration::from_secs(30))
    }

    fn with_timeout(base_url: String, timeout: Duration) -> Self {
        let client = Client::builder()
            .redirect(same_origin_redirects())
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(2))
            .no_proxy()
            .build()
            .expect("terminology HTTP client");

        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            max_response_bytes: max_response_bytes(),
        }
    }

    /// Returns the configured base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Expands a ValueSet by URL and returns the codes in its expansion.
    ///
    /// Sends `POST {base_url}/ValueSet/$expand` with a FHIR Parameters body
    /// containing the ValueSet URL. Parses the `expansion.contains` array in
    /// the response and returns it as a `Vec<ExpandedCode>`; an expansion
    /// that omits `contains` is empty (see [`extract_expansion_codes`]).
    ///
    /// # Errors
    ///
    /// Returns a [`TerminologyError`] if:
    /// - The HTTP request fails (network error, timeout)
    /// - The server returns a non-2xx status
    /// - The response body is larger than the configured limit
    /// - The response is not a FHIR ValueSet with an `expansion`
    pub async fn expand_value_set(
        &self,
        value_set_url: &str,
    ) -> Result<Vec<ExpandedCode>, TerminologyError> {
        let endpoint = format!("{}/ValueSet/$expand", self.base_url);

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {
                    "name": "url",
                    "valueUri": value_set_url
                }
            ]
        });

        let response = self
            .client
            .post(&endpoint)
            .json(&body)
            .header("Content-Type", "application/fhir+json")
            .header("Accept", "application/fhir+json")
            .send()
            .await
            .map_err(|e| TerminologyError::Network(redact_urls_in(&e.to_string())))?;

        if !response.status().is_success() {
            return Err(server_error(response).await);
        }

        let value = read_json(response, self.max_response_bytes).await?;

        extract_expansion_codes(&value)
    }

    /// Expands the concepts subsumed by (or subsuming) a code, via an inline
    /// ValueSet `$expand` with a filter.
    ///
    /// - `op = "is-a"` returns the code and all its descendants (for `:below`).
    /// - `op = "generalizes"` returns the code and all its ancestors (for `:above`).
    ///
    /// Both include the code itself, per FHIR subsumption-testing semantics.
    pub async fn expand_subsumption(
        &self,
        system: &str,
        code: &str,
        op: &str,
    ) -> Result<Vec<ExpandedCode>, TerminologyError> {
        let endpoint = format!("{}/ValueSet/$expand", self.base_url);

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{
                "name": "valueSet",
                "resource": {
                    "resourceType": "ValueSet",
                    "compose": {
                        "include": [{
                            "system": system,
                            "filter": [{ "property": "concept", "op": op, "value": code }]
                        }]
                    }
                }
            }]
        });

        let response = self
            .client
            .post(&endpoint)
            .json(&body)
            .header("Content-Type", "application/fhir+json")
            .header("Accept", "application/fhir+json")
            .send()
            .await
            .map_err(|e| TerminologyError::Network(redact_urls_in(&e.to_string())))?;

        if !response.status().is_success() {
            return Err(server_error(response).await);
        }

        let value = read_json(response, self.max_response_bytes).await?;

        extract_expansion_codes(&value)
    }

    /// Fetches one page of a ValueSet expansion as the raw expanded ValueSet:
    /// `POST {base_url}/ValueSet/$expand` with `url`, `offset` and `count`.
    ///
    /// Returns `Ok(None)` when the server answers `404` (it knows no value set
    /// at `value_set_url`). Used by SQL-on-FHIR terminology relations (#1824),
    /// which need nesting, `abstract`, `version` and `inactive` intact.
    pub async fn expand_value_set_page(
        &self,
        value_set_url: &str,
        offset: usize,
        count: usize,
    ) -> Result<Option<Value>, TerminologyError> {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": value_set_url},
                {"name": "offset", "valueInteger": offset},
                {"name": "count", "valueInteger": count}
            ]
        });
        let request = self
            .client
            .post(format!("{}/ValueSet/$expand", self.base_url))
            .json(&body)
            .header("Content-Type", "application/fhir+json");
        self.send_optional(request).await
    }

    /// Looks up a ConceptMap by canonical (`url`, or `url|version`) with
    /// `GET {base_url}/ConceptMap?url=…[&version=…]`.
    ///
    /// Returns `Ok(None)` when no map matches, and the first match otherwise
    /// (a server holding several versions of an unversioned canonical decides
    /// the order).
    pub async fn find_concept_map(
        &self,
        canonical: &str,
    ) -> Result<Option<Value>, TerminologyError> {
        let (url, version) = match canonical.split_once('|') {
            Some((url, version)) => (url, Some(version)),
            None => (canonical, None),
        };
        let mut query = vec![("url", url)];
        if let Some(version) = version {
            query.push(("version", version));
        }
        let request = self
            .client
            .get(format!("{}/ConceptMap", self.base_url))
            .query(&query);
        let Some(bundle) = self.send_optional(request).await? else {
            return Ok(None);
        };
        Ok(bundle
            .get("entry")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.get("resource"))
            .find(|r| r.get("resourceType").and_then(Value::as_str) == Some("ConceptMap"))
            .cloned())
    }

    /// Sends a client's operation to `{base_url}/{path}` and returns the
    /// resource it answers with.
    ///
    /// Only the inputs and `accept_language` are sent: the caller's
    /// credentials and other headers stay here.
    pub(crate) async fn forward(
        &self,
        path: &str,
        inputs: &ForwardedInputs,
        accept_language: Option<&str>,
    ) -> Result<Value, ForwardError> {
        let endpoint = format!("{}/{path}", self.base_url);
        let mut request = match inputs {
            ForwardedInputs::Query(pairs) => self.client.get(&endpoint).query(pairs),
            ForwardedInputs::Parameters(parameters) => {
                let mut body = json!({ "resourceType": "Parameters" });
                // FHIR allows no empty array.
                if !parameters.is_empty() {
                    body["parameter"] = json!(parameters);
                }
                self.client
                    .post(&endpoint)
                    .header("Content-Type", "application/fhir+json")
                    .json(&body)
            }
        }
        .header("Accept", "application/fhir+json");
        if let Some(language) = accept_language {
            request = request.header("Accept-Language", language);
        }
        let response = request.send().await.map_err(|e| {
            ForwardError::Failed(TerminologyError::Network(redact_urls_in(&e.to_string())))
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(ForwardError::Answered {
                status: status.as_u16(),
                body: read_error_body(response).await,
            });
        }
        read_json(response, self.max_response_bytes)
            .await
            .map_err(ForwardError::Failed)
    }

    /// Sends `request` expecting a FHIR JSON body; `404` becomes `Ok(None)`.
    async fn send_optional(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<Option<Value>, TerminologyError> {
        let response = request
            .header("Accept", "application/fhir+json")
            .send()
            .await
            .map_err(|e| TerminologyError::Network(redact_urls_in(&e.to_string())))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(server_error(response).await);
        }
        read_json(response, self.max_response_bytes).await.map(Some)
    }
}

/// Extracts `ExpandedCode` entries from a FHIR ValueSet resource with expansion.
///
/// Expects the standard FHIR structure:
/// ```json
/// { "resourceType": "ValueSet",
///   "expansion": { "contains": [{ "system": "...", "code": "...", "display": "..." }] } }
/// ```
///
/// FHIR lets an empty expansion omit `contains` (`{"expansion": {"total": 0}}`),
/// and some terminology servers do, so an `expansion` without `contains` is an
/// empty expansion — `Ok(vec![])`, which the search turns into a filter that
/// matches nothing — not a failure (#3466). It stays a [`TerminologyError::Parse`]
/// when the body is not a ValueSet, has no `expansion` object, has a
/// `contains` that is not an array, or omits `contains` while its `total` says
/// codes exist: reading that last one as empty would silently narrow the
/// search to nothing.
fn extract_expansion_codes(value: &Value) -> Result<Vec<ExpandedCode>, TerminologyError> {
    if value.get("resourceType").and_then(Value::as_str) != Some("ValueSet") {
        return Err(TerminologyError::Parse(
            "ValueSet expansion response is not a ValueSet".to_string(),
        ));
    }
    let expansion = value
        .get("expansion")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            TerminologyError::Parse("ValueSet expansion response is missing /expansion".to_string())
        })?;
    let contains: &[Value] = match expansion.get("contains") {
        Some(contains) => contains.as_array().ok_or_else(|| {
            TerminologyError::Parse(
                "ValueSet expansion response has a /expansion/contains that is not an array"
                    .to_string(),
            )
        })?,
        None => match expansion.get("total").and_then(Value::as_u64) {
            Some(total) if total > 0 => {
                return Err(TerminologyError::Parse(format!(
                    "ValueSet expansion response has no /expansion/contains but a total of \
                     {total}"
                )));
            }
            _ => &[],
        },
    };

    let mut codes = Vec::with_capacity(contains.len());

    for entry in contains {
        let code = entry
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if code.is_empty() {
            continue;
        }

        let system = entry
            .get("system")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let display = entry
            .get("display")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        codes.push(ExpandedCode {
            system,
            code,
            display,
        });
    }

    Ok(codes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ─── extract_expansion_codes ────────────────────────────────────────────

    #[test]
    fn test_extract_two_codes() {
        let response = json!({
            "resourceType": "ValueSet",
            "expansion": {
                "total": 2,
                "contains": [
                    {"system": "http://example.org/cs", "code": "A", "display": "Alpha"},
                    {"system": "http://example.org/cs", "code": "B", "display": "Beta"}
                ]
            }
        });

        let codes = extract_expansion_codes(&response).unwrap();
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0].code, "A");
        assert_eq!(codes[0].system, "http://example.org/cs");
        assert_eq!(codes[0].display, Some("Alpha".to_string()));
        assert_eq!(codes[1].code, "B");
        assert_eq!(codes[1].display, Some("Beta".to_string()));
    }

    #[test]
    fn test_extract_empty_expansion() {
        let response = json!({
            "resourceType": "ValueSet",
            "expansion": {
                "total": 0,
                "contains": []
            }
        });

        let codes = extract_expansion_codes(&response).unwrap();
        assert!(codes.is_empty());
    }

    #[test]
    fn test_extract_missing_expansion() {
        let response = json!({"resourceType": "ValueSet"});
        let result = extract_expansion_codes(&response);
        assert!(matches!(result, Err(TerminologyError::Parse(_))));
    }

    /// FHIR lets an empty expansion omit `contains`; other terminology servers
    /// do, and that is an empty expansion, not a failure (#3466).
    #[test]
    fn test_extract_empty_expansion_without_contains() {
        let response = json!({"resourceType": "ValueSet", "expansion": {"total": 0}});
        assert_eq!(extract_expansion_codes(&response).unwrap(), vec![]);

        // No `total` either: still an expansion with nothing in it.
        let response = json!({
            "resourceType": "ValueSet",
            "expansion": {"timestamp": "2026-01-01T00:00:00Z"}
        });
        assert_eq!(extract_expansion_codes(&response).unwrap(), vec![]);
    }

    /// A `total` that says codes exist with no `contains` to carry them is not
    /// an empty expansion: reading it as one would narrow the search to nothing.
    #[test]
    fn test_extract_positive_total_without_contains_is_parse_error() {
        let response = json!({"resourceType": "ValueSet", "expansion": {"total": 3}});
        let result = extract_expansion_codes(&response);
        assert!(
            matches!(result, Err(TerminologyError::Parse(_))),
            "{result:?}"
        );
    }

    /// Anything that is not a ValueSet with an `expansion` object stays a parse
    /// error, whatever else it carries.
    #[test]
    fn test_extract_non_expansion_bodies_are_parse_errors() {
        for body in [
            json!({"resourceType": "OperationOutcome", "issue": []}),
            json!({"expansion": {"contains": [{"code": "A"}]}}),
            json!({"resourceType": "ValueSet", "expansion": "none"}),
            json!({"resourceType": "ValueSet", "expansion": {"contains": {"code": "A"}}}),
            json!([]),
            json!("ValueSet"),
        ] {
            let result = extract_expansion_codes(&body);
            assert!(
                matches!(result, Err(TerminologyError::Parse(_))),
                "{body} -> {result:?}"
            );
        }
    }

    #[test]
    fn test_extract_skips_empty_codes() {
        let response = json!({
            "resourceType": "ValueSet",
            "expansion": {
                "contains": [
                    {"system": "http://example.org/cs", "code": ""},
                    {"system": "http://example.org/cs", "code": "X"}
                ]
            }
        });

        let codes = extract_expansion_codes(&response).unwrap();
        assert_eq!(codes.len(), 1);
        assert_eq!(codes[0].code, "X");
    }

    #[test]
    fn test_extract_no_system() {
        let response = json!({
            "resourceType": "ValueSet",
            "expansion": {
                "contains": [{"code": "Z"}]
            }
        });

        let codes = extract_expansion_codes(&response).unwrap();
        assert_eq!(codes.len(), 1);
        assert_eq!(codes[0].code, "Z");
        assert_eq!(codes[0].system, "");
    }

    // ─── ExpandedCode::as_token ─────────────────────────────────────────────

    #[test]
    fn test_as_token_with_system() {
        let c = ExpandedCode {
            system: "http://snomed.info/sct".to_string(),
            code: "73211009".to_string(),
            display: None,
        };
        assert_eq!(c.as_token(), "http://snomed.info/sct|73211009");
    }

    #[test]
    fn test_as_token_without_system() {
        let c = ExpandedCode {
            system: String::new(),
            code: "active".to_string(),
            display: None,
        };
        assert_eq!(c.as_token(), "active");
    }

    // ─── TerminologyServiceClient ────────────────────────────────────────────

    #[test]
    fn test_client_trims_trailing_slash() {
        let client = TerminologyServiceClient::new("http://localhost:8090/".to_string());
        assert_eq!(client.base_url(), "http://localhost:8090");
    }

    #[test]
    fn test_client_no_trailing_slash() {
        let client = TerminologyServiceClient::new("http://localhost:8090".to_string());
        assert_eq!(client.base_url(), "http://localhost:8090");
    }

    /// A request error names the URL it failed on; the configured base URL's
    /// query must not come along with it (#2149).
    #[tokio::test]
    async fn test_network_error_omits_the_url_query() {
        // Port 1 on loopback refuses the connection immediately.
        let client =
            TerminologyServiceClient::new("http://127.0.0.1:1?token=QUERY-SECRET".to_string());
        let err = client
            .expand_value_set("http://hl7.org/fhir/ValueSet/administrative-gender")
            .await
            .expect_err("nothing listens on port 1");
        let message = err.to_string();
        assert!(matches!(err, TerminologyError::Network(_)), "{message}");
        assert!(!message.contains("SECRET"), "query leaked: {message}");
        // reqwest names the URL; it is still there, redacted.
        assert!(message.contains("127.0.0.1:1"), "{message}");
    }

    // ─── error responses ────────────────────────────────────────────────────

    /// One error per client method, each from a stub answering every request
    /// with `502` and `body`.
    async fn server_errors_for(body: String, content_type: &str) -> Vec<TerminologyError> {
        use wiremock::matchers::any;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(502).set_body_raw(body, content_type))
            .mount(&server)
            .await;
        let client = TerminologyServiceClient::new(server.uri());
        let value_set = "http://example.org/ValueSet/vs";
        vec![
            client
                .expand_value_set(value_set)
                .await
                .expect_err("expand_value_set"),
            client
                .expand_subsumption("http://example.org/cs", "A", "is-a")
                .await
                .expect_err("expand_subsumption"),
            client
                .expand_value_set_page(value_set, 0, 10)
                .await
                .expect_err("expand_value_set_page"),
            client
                .find_concept_map("http://example.org/ConceptMap/cm|1")
                .await
                .expect_err("find_concept_map"),
        ]
    }

    #[tokio::test]
    async fn test_server_error_does_not_relay_a_non_fhir_body() {
        let page = "<html><body>internal-host.corp: stack trace at db.rs:12</body></html>";
        for err in server_errors_for(page.to_string(), "text/html").await {
            let message = err.to_string();
            assert!(
                matches!(
                    err,
                    TerminologyError::ServerError {
                        status: 502,
                        detail: None,
                        too_costly: false
                    }
                ),
                "{message}"
            );
            assert_eq!(message, "Terminology server returned HTTP 502");
        }

        let other = json!({"error": "upstream internal-host.corp refused"});
        for err in server_errors_for(other.to_string(), "application/json").await {
            assert_eq!(err.to_string(), "Terminology server returned HTTP 502");
        }
    }

    #[tokio::test]
    async fn test_server_error_relays_operation_outcome_text_cut_short() {
        let outcome = json!({
            "resourceType": "OperationOutcome",
            "issue": [
                {"severity": "error", "code": "not-found",
                 "diagnostics": "ValueSet http://example.org/ValueSet/vs not found"},
                {"severity": "error", "code": "processing",
                 "details": {"text": "expansion failed"}}
            ]
        });
        for err in server_errors_for(outcome.to_string(), "application/fhir+json").await {
            assert_eq!(
                err.to_string(),
                "Terminology server returned HTTP 502: \
                 ValueSet http://example.org/ValueSet/vs not found; expansion failed"
            );
        }

        let long = json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "error", "code": "processing", "diagnostics": "x".repeat(5000)}]
        });
        for err in server_errors_for(long.to_string(), "application/fhir+json").await {
            let message = err.to_string();
            assert!(
                message.chars().count() < 600,
                "{} chars",
                message.chars().count()
            );
            assert!(message.ends_with('…'), "{message}");
        }
    }

    #[test]
    fn test_operation_outcome_text_ignores_other_bodies() {
        let text = |body: Value| operation_outcome_text(&body.to_string());
        assert_eq!(operation_outcome_text(""), None);
        assert_eq!(operation_outcome_text("<html>oops</html>"), None);
        assert_eq!(
            text(json!({"resourceType": "Bundle", "issue": [{"diagnostics": "x"}]})),
            None
        );
        assert_eq!(
            text(json!({"resourceType": "OperationOutcome", "issue": [{"diagnostics": "  "}]})),
            None
        );
        assert_eq!(
            text(json!({"resourceType": "OperationOutcome", "issue": [{"diagnostics": "boom"}]})),
            Some("boom".to_string())
        );
    }

    /// Every client method reports a `too-costly` OperationOutcome as such,
    /// and only by its issue code.
    #[tokio::test]
    async fn test_server_error_flags_a_too_costly_outcome() {
        let too_costly = json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "error", "code": "too-costly",
                       "diagnostics": "expansion has more than 1000 codes"}]
        });
        for err in server_errors_for(too_costly.to_string(), "application/fhir+json").await {
            assert!(
                matches!(
                    err,
                    TerminologyError::ServerError {
                        status: 502,
                        too_costly: true,
                        ..
                    }
                ),
                "{err}"
            );
        }

        let not_found = json!({
            "resourceType": "OperationOutcome",
            "issue": [{"severity": "error", "code": "not-found",
                       "diagnostics": "ValueSet http://example.org/too-costly not found"}]
        });
        for err in server_errors_for(not_found.to_string(), "application/fhir+json").await {
            assert!(
                matches!(
                    err,
                    TerminologyError::ServerError {
                        too_costly: false,
                        ..
                    }
                ),
                "{err}"
            );
        }
        assert!(!is_too_costly(""));
        assert!(!is_too_costly(r#"<html>"code":"too-costly"</html>"#));
    }

    #[test]
    fn test_truncate_chars_cuts_on_a_character_boundary() {
        assert_eq!(truncate_chars("añb", 5), "añb");
        assert_eq!(truncate_chars("añb", 2), "añ…");
    }

    // ─── response body limits ───────────────────────────────────────────────

    #[test]
    fn test_max_response_bytes_parsing_rules() {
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

    /// Serves one connection: answers with `status_line` and a chunked body,
    /// without a `Content-Length`, of up to `total` bytes of JSON whitespace.
    /// Returns the base URL and a handle that yields how many body bytes were
    /// written before the peer closed the connection.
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
    async fn test_success_body_declared_above_the_limit_fails_the_call() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let expansion = json!({
            "resourceType": "ValueSet",
            "expansion": {"contains": [{"system": "http://s", "code": "a"}]}
        });
        let length = serde_json::to_vec(&expansion).unwrap().len() as u64;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(expansion.clone()))
            .mount(&server)
            .await;

        let mut client = TerminologyServiceClient::new(server.uri());
        client.max_response_bytes = length;
        let codes = client.expand_value_set("http://vs").await.unwrap();
        assert_eq!(codes.len(), 1);

        client.max_response_bytes = length - 1;
        let too_large = |result: Option<TerminologyError>| {
            let err = result.expect("the body is above the limit");
            assert!(
                matches!(err, TerminologyError::ResponseTooLarge { limit } if limit == length - 1),
                "{err}"
            );
            assert!(err.to_string().contains(MAX_RESPONSE_BYTES_ENV), "{err}");
        };
        too_large(client.expand_value_set("http://vs").await.err());
        too_large(
            client
                .expand_subsumption("http://s", "a", "is-a")
                .await
                .err(),
        );
        too_large(client.expand_value_set_page("http://vs", 0, 10).await.err());
        too_large(client.find_concept_map("http://cm").await.err());
    }

    #[tokio::test]
    async fn test_streamed_success_body_is_dropped_once_it_passes_the_limit() {
        let (uri, served) = chunked_body_server("200 OK", STREAMED_BODY_BYTES).await;
        let mut client = TerminologyServiceClient::new(uri);
        client.max_response_bytes = 64 * 1024;

        let err = client
            .find_concept_map("http://cm")
            .await
            .expect_err("the body is above the limit");

        assert!(
            matches!(err, TerminologyError::ResponseTooLarge { limit: 65536 }),
            "{err}"
        );
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }

    #[tokio::test]
    async fn test_only_the_start_of_an_error_body_is_read() {
        let (uri, served) =
            chunked_body_server("500 Internal Server Error", STREAMED_BODY_BYTES).await;
        let client = TerminologyServiceClient::new(uri);

        let err = client
            .find_concept_map("http://cm")
            .await
            .expect_err("the server answered 500");

        assert!(
            matches!(
                err,
                TerminologyError::ServerError {
                    status: 500,
                    detail: None,
                    too_costly: false
                }
            ),
            "{err}"
        );
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }

    #[tokio::test]
    async fn test_error_body_past_the_read_limit_is_not_relayed() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let outcome = |padding: usize| {
            json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "error",
                    "code": "too-costly",
                    "diagnostics": "boom",
                    "details": {"text": "x".repeat(padding)}
                }]
            })
        };
        for (padding, detail) in [
            (ERROR_BODY_BYTES / 2, Some("boom".to_string())),
            (2 * ERROR_BODY_BYTES, None),
        ] {
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(ResponseTemplate::new(422).set_body_json(outcome(padding)))
                .mount(&server)
                .await;

            let client = TerminologyServiceClient::new(server.uri());
            let err = client
                .expand_value_set("http://vs")
                .await
                .expect_err("the server answered 422");

            match err {
                TerminologyError::ServerError {
                    status,
                    detail: got,
                    too_costly,
                } => {
                    assert_eq!(status, 422);
                    // Past the read limit the body is cut short: neither its
                    // text nor its `too-costly` code is taken from it.
                    assert_eq!(too_costly, detail.is_some(), "padding {padding}");
                    assert_eq!(got, detail, "padding {padding}");
                }
                other => panic!("expected ServerError, got {other}"),
            }
        }
    }

    /// A server answering every request with `status` and a `Location` on
    /// `other`, and `other` itself, which answers 200 with an expansion.
    async fn redirect_to_another_origin(
        status: u16,
    ) -> (wiremock::MockServer, wiremock::MockServer) {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let other = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resourceType": "ValueSet",
                "expansion": {"contains": [{"system": "http://s", "code": "a"}]}
            })))
            .mount(&other)
            .await;
        let location = format!("{}/elsewhere", other.uri());
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(status).insert_header("Location", location.as_str()),
            )
            .mount(&server)
            .await;
        (server, other)
    }

    #[tokio::test]
    async fn test_redirect_to_another_origin_is_not_followed() {
        for status in [302u16, 307, 308] {
            let (server, other) = redirect_to_another_origin(status).await;
            let client = TerminologyServiceClient::new(server.uri());

            let refused = |result: Option<TerminologyError>| {
                let err = result.expect("the redirect is not followed");
                assert!(
                    matches!(
                        err,
                        TerminologyError::ServerError { status: got, detail: None, too_costly: false }
                            if got == status
                    ),
                    "{err}"
                );
                assert!(err.to_string().contains(&format!("HTTP {status}")), "{err}");
            };
            refused(client.expand_value_set("http://vs").await.err());
            refused(
                client
                    .expand_subsumption("http://s", "a", "is-a")
                    .await
                    .err(),
            );
            refused(client.expand_value_set_page("http://vs", 0, 10).await.err());
            refused(client.find_concept_map("http://cm").await.err());

            assert_eq!(
                other.received_requests().await.unwrap().len(),
                0,
                "a {status} reached the redirect target"
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 4);
        }
    }

    #[tokio::test]
    async fn test_redirect_within_the_origin_is_followed() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let location = format!("{}/new/ValueSet/$expand", server.uri());
        Mock::given(method("POST"))
            .and(path("/old/ValueSet/$expand"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", location.as_str()))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/new/ValueSet/$expand"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resourceType": "ValueSet",
                "expansion": {"contains": [{"system": "http://s", "code": "a"}]}
            })))
            .mount(&server)
            .await;

        let client = TerminologyServiceClient::new(format!("{}/old", server.uri()));
        let codes = client.expand_value_set("http://vs").await.unwrap();

        assert_eq!(codes.len(), 1);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[test]
    fn test_same_origin_needs_the_same_scheme_host_and_port() {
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
    }
}
