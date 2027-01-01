//! Handler for `POST /` — standard FHIR batch/transaction endpoint.
//!
//! Accepts a FHIR Bundle with `type` of `"batch"` or `"transaction"` and
//! dispatches each `entry` to the matching operation handler.  Each entry's
//! result is collected into a `batch-response` Bundle.
//!
//! # Supported entry operations (MVP)
//!
//! | `entry.request.url`            | Dispatched to             |
//! |-------------------------------|---------------------------|
//! | `CodeSystem/$validate-code`   | `process_validate_code`    |
//! | `ValueSet/$validate-code`     | `process_vs_validate_code` |
//! | `ConceptMap/$translate`       | `process_translate`        |
//!
//! Unsupported operations return a `400` entry-level OperationOutcome without
//! failing the overall batch.
//!
//! # Limits
//!
//! A Bundle may carry at most [`MAX_BATCH_ENTRIES`] entries.  A larger Bundle
//! is refused as a whole with `422` / `too-costly` before any entry runs, so
//! one request cannot ask for an unbounded number of entries.  The entries of
//! the answer may hold [`MAX_BATCH_RESPONSE_BYTES`] between them; past that the
//! whole Bundle is refused the same way and the remaining entries do not run.
//!
//! At most [`BATCH_SLOTS`] batches run at once, `$batch-validate-code`
//! included; another one waits for a slot, before its body is parsed, and is
//! then refused with `503` / `throttled` (see [`BatchBody`]).  While
//! [`BATCH_WAITERS_PER_SLOT`] batches wait for each slot, another one is refused
//! at once.  The loop yields to the runtime at least once per
//! [`TIME_SLICE`] of entries, so the request timeout can end it.
//!
//! # FHIR specification
//! <https://hl7.org/fhir/http.html#transaction>

use std::time::{Duration, Instant};

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{FromRequest, RawQuery, Request, State, rejection::JsonRejection},
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;

use crate::error::HtsError;
use crate::state::AppState;
use crate::traits::TerminologyBackend;

use super::expand::inject_accept_language;
use super::format::{
    ResponseFormat, append_json_within, fhir_respond, json_bytes, json_text_response,
    negotiate_format,
};
use super::params::extract_parameter_array;
use super::translate::process_translate;
use super::validate_code::{process_validate_code, process_vs_validate_code};

/// Most `entry` elements one `POST /` batch or transaction Bundle may carry.
///
/// Every entry produces a response entry, even one that fails before any
/// backend call.  [`MAX_BATCH_RESPONSE_BYTES`] bounds what they add up to.
pub const MAX_BATCH_ENTRIES: usize = 1000;

/// Most bytes the entries of one batch answer (`POST /` or
/// `$batch-validate-code`) may take, as compact JSON.
///
/// A `$validate-code` result is about 1 KiB, so a full batch of
/// [`MAX_BATCH_ENTRIES`] stays far below it.
pub const MAX_BATCH_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// How many batches (`POST /` and `$batch-validate-code` together) may run at
/// once, unless `HTS_BATCH_SLOTS` says otherwise.
///
/// One batch runs up to a thousand operations and holds all their results, so
/// the slots bound what the batches being computed hold between them: 16 times
/// [`MAX_BATCH_RESPONSE_BYTES`] of results. The slot is given back when the
/// answer is ready, so an answer being sent is not counted: each one holds up
/// to [`MAX_BATCH_RESPONSE_BYTES`] more until its client has read it. With 4
/// slots, 16 clients that send batches of 500 ValueSet validations had a third
/// or more of them refused.
pub const BATCH_SLOTS: usize = 16;

/// The largest number `HTS_BATCH_SLOTS` accepts.
pub const MAX_BATCH_SLOTS: u32 = 256;

/// How many batches may wait for each batch slot.
///
/// A waiting batch holds its body, up to the body limit, so this bounds what
/// the ones that wait hold between them.
pub const BATCH_WAITERS_PER_SLOT: usize = 4;

/// The JSON body of a batch request, `POST /` or `$batch-validate-code`, and
/// the batch slot it was parsed in.
///
/// The slot is taken once the body has arrived, so that a slow upload does not
/// keep it from other batches, and before the body is parsed, which takes
/// several times its size in memory. For the same reason a batch counts as
/// waiting ([`BATCH_WAITERS_PER_SLOT`]) only once its body has arrived. Keep
/// `slot` until the answer is computed.
pub struct BatchBody {
    pub(crate) body: Value,
    pub(crate) slot: OwnedSemaphorePermit,
}

impl<B: TerminologyBackend> FromRequest<AppState<B>> for BatchBody {
    type Rejection = Response;

    async fn from_request(request: Request, state: &AppState<B>) -> Result<Self, Response> {
        let (parts, body) = request.into_parts();
        // `Json` checks the content type first: asked without the body, it
        // refuses a wrong one before the upload and the wait for a slot.
        let headers_only = Request::from_parts(parts.clone(), Body::empty());
        if let Err(wrong @ JsonRejection::MissingJsonContentType(_)) =
            Json::<Value>::from_request(headers_only, state).await
        {
            return Err(wrong.into_response());
        }
        let bytes = Bytes::from_request(Request::from_parts(parts, body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        let slot = state
            .batch_slots()
            .acquire()
            .await
            .map_err(IntoResponse::into_response)?;
        let Json(body) = Json::from_bytes(&bytes).map_err(IntoResponse::into_response)?;
        Ok(Self { body, slot })
    }
}

/// How long the loop of a batch may answer entries before it gives control
/// back to the runtime.
const TIME_SLICE: Duration = Duration::from_millis(1);

/// Lets the request timeout, or a client that goes away, end a loop whose
/// entries never wait. A yield costs more than a cheap entry, so there is one
/// per [`TIME_SLICE`] and not one per entry.
#[derive(Default)]
pub(crate) struct TimeSlice {
    /// When the slice began; `None` before the first entry.
    started: Option<Instant>,
}

impl TimeSlice {
    /// Call before each entry: yields when the slice is used up.
    pub(crate) async fn next_entry(&mut self) {
        match self.started {
            Some(started) if started.elapsed() < TIME_SLICE => return,
            Some(_) => tokio::task::yield_now().await,
            None => {}
        }
        self.started = Some(Instant::now());
    }
}

/// The answer to a batch, built entry by entry. The entries hold at most
/// [`MAX_BATCH_RESPONSE_BYTES`] between them.
pub(crate) struct ResponseEntries {
    /// How many entries the answer will have.
    expected: usize,
    /// What the entries take as compact JSON, without the commas.
    bytes: usize,
    answer: Answer,
}

enum Answer {
    /// The text up to the last entry, and what follows the entries.
    Json { text: Vec<u8>, tail: String },
    /// The XML is made from the whole resource, whose `list` the entries are.
    Xml {
        envelope: Value,
        list: &'static str,
        entries: Vec<Value>,
    },
}

impl ResponseEntries {
    /// The answer is `envelope` with the entries in its `list`, which is an
    /// empty array and the only one in `envelope`.
    pub(crate) fn new(
        format: ResponseFormat,
        envelope: Value,
        list: &'static str,
        expected: usize,
    ) -> Self {
        let answer = match format {
            ResponseFormat::Json => {
                // Split where the entries go, whatever the order of the keys.
                let text = envelope.to_string();
                let (head, tail) = text.split_once("[]").expect("an empty list");
                Answer::Json {
                    text: format!("{head}[").into_bytes(),
                    tail: format!("]{tail}"),
                }
            }
            ResponseFormat::Xml => Answer::Xml {
                envelope,
                list,
                entries: Vec::with_capacity(expected),
            },
        };
        Self {
            expected,
            bytes: 0,
            answer,
        }
    }

    /// Adds `entry`, or refuses the whole batch with [`HtsError::TooCostly`]
    /// when the entries would pass the limit.
    pub(crate) fn push(&mut self, entry: Value) -> Result<(), HtsError> {
        let room = MAX_BATCH_RESPONSE_BYTES - self.bytes;
        let first = self.bytes == 0;
        let written = match &mut self.answer {
            Answer::Json { text, tail } => {
                if !first {
                    text.push(b',');
                }
                let written = append_json_within(text, &entry, room)?;
                if let (true, Some(bytes)) = (first, written) {
                    // The entries of a batch tend to be of one size.
                    let others = self.expected.saturating_sub(1).saturating_mul(bytes + 1);
                    text.reserve(others.min(room) + tail.len());
                }
                written
            }
            Answer::Xml { entries, .. } => {
                let bytes = json_bytes(&entry);
                entries.push(entry);
                (bytes <= room).then_some(bytes)
            }
        };
        let Some(written) = written else {
            return Err(HtsError::TooCostly(format!(
                "The batch answers with more than {MAX_BATCH_RESPONSE_BYTES} bytes; \
                 split it into several smaller batches"
            )));
        };
        self.bytes += written;
        Ok(())
    }

    pub(crate) fn into_response(self) -> Response {
        match self.answer {
            Answer::Json { mut text, tail } => {
                text.extend_from_slice(tail.as_bytes());
                json_text_response(text)
            }
            Answer::Xml {
                mut envelope,
                list,
                entries,
            } => {
                envelope[list] = Value::Array(entries);
                fhir_respond(envelope, ResponseFormat::Xml)
            }
        }
    }
}

/// What `answer` gives when it is polled once, or `None` when it gave control
/// back, which is where a timeout or a cancellation ends it. Tokio's own
/// budget is off, so only the code under test can give control back.
#[cfg(test)]
pub(crate) fn one_poll<T>(answer: impl Future<Output = T>) -> Option<T> {
    futures::FutureExt::now_or_never(tokio::task::unconstrained(answer))
}

/// Checks that two answers have the same status, headers and bytes.
/// `Content-Length`, which the router adds, is left out.
#[cfg(test)]
pub(crate) async fn assert_same_response(mut answer: Response, expected: Response) {
    answer.headers_mut().remove(header::CONTENT_LENGTH);
    assert_eq!(answer.status(), expected.status());
    assert_eq!(answer.headers(), expected.headers());
    let text = async |response: Response| {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        String::from_utf8(bytes.unwrap().to_vec()).unwrap()
    };
    assert_eq!(text(answer).await, text(expected).await);
}

// ── Entry dispatch ─────────────────────────────────────────────────────────────

/// Dispatch a single batch entry to the appropriate operation.
///
/// Returns `Ok(response_body)` on success or `Err(HtsError)` on failure.
/// Both outcomes are captured as entry-level results in the batch response —
/// neither aborts the remaining entries.  The `Accept-Language` of the batch
/// request applies to the operations whose own endpoint honours it.
async fn dispatch_entry<B: TerminologyBackend>(
    state: &AppState<B>,
    headers: &HeaderMap,
    url: &str,
    resource: &Value,
) -> Result<Value, HtsError> {
    // Before the entry's parameters are copied.
    if matches!(url, "CodeSystem/$validate-code" | "ValueSet/$validate-code") {
        if let Some(parameters) = resource.get("parameter").and_then(Value::as_array) {
            super::params::ensure_codeable_concept_within_limit(parameters)?;
        }
    }
    let mut params = extract_parameter_array(resource)?;
    match url {
        "CodeSystem/$validate-code" => {
            inject_accept_language(headers, &mut params);
            super::on_request_state!(state, &params, |st| process_validate_code(st, params).await)
        }
        "ValueSet/$validate-code" => {
            inject_accept_language(headers, &mut params);
            super::on_request_state!(state, &params, |st| process_vs_validate_code(st, params)
                .await)
        }
        "ConceptMap/$translate" => process_translate(state, params).await,
        other => Err(HtsError::InvalidRequest(format!(
            "Unsupported batch operation: {other}. \
             Supported: CodeSystem/$validate-code, ValueSet/$validate-code, ConceptMap/$translate"
        ))),
    }
}

/// The `batch-response` entry of a failed request entry: the status and the
/// OperationOutcome the operation's own endpoint would answer with.
fn error_entry(e: &HtsError) -> Value {
    e.log_server_fault();
    json!({
        "resource": e.to_outcome(),
        "response": { "status": e.status().as_str() }
    })
}

// ── Handler ────────────────────────────────────────────────────────────────────

/// `POST /` — FHIR batch / transaction endpoint.
///
/// Each `entry` is dispatched independently.  Errors in individual entries do
/// **not** abort processing of subsequent entries — they are recorded as
/// `response.status: "4xx"` entries in the `batch-response` Bundle.
///
/// A Bundle with more than [`MAX_BATCH_ENTRIES`] entries is refused with
/// [`HtsError::TooCostly`] before any entry is dispatched, and one whose
/// answer passes [`MAX_BATCH_RESPONSE_BYTES`] when it does.
pub async fn batch_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    BatchBody { body, slot: _slot }: BatchBody,
) -> Result<Response, HtsError> {
    // ── Validate the outer Bundle ─────────────────────────────────────────────
    let rt = body["resourceType"].as_str().unwrap_or("");
    if rt != "Bundle" {
        return Err(HtsError::InvalidRequest(format!(
            "Expected resourceType 'Bundle', got '{rt}'"
        )));
    }

    let bundle_type = body["type"].as_str().unwrap_or("");
    if bundle_type != "batch" && bundle_type != "transaction" {
        return Err(HtsError::InvalidRequest(format!(
            "Bundle type must be 'batch' or 'transaction', got '{bundle_type}'"
        )));
    }

    // ── Process entries ───────────────────────────────────────────────────────
    let entries: &[Value] = match body.get("entry") {
        None => &[],
        Some(Value::Array(entries)) => entries,
        Some(_) => {
            return Err(HtsError::InvalidRequest(
                "Bundle.entry must be an array".into(),
            ));
        }
    };
    if entries.len() > MAX_BATCH_ENTRIES {
        return Err(HtsError::TooCostly(format!(
            "Batch accepts at most {MAX_BATCH_ENTRIES} entries per request, got {}",
            entries.len()
        )));
    }
    // For the whole Bundle, before the first entry runs: the codings of the
    // CodeableConcepts of its `$validate-code` entries, counted in place.
    super::params::ensure_request_codings_within_limit(
        entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry["request"]["url"].as_str(),
                    Some("CodeSystem/$validate-code" | "ValueSet/$validate-code")
                )
            })
            .filter_map(|entry| entry["resource"]["parameter"].as_array())
            .map(Vec::as_slice),
    )?;
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let envelope = json!({
        "resourceType": "Bundle",
        "type": "batch-response",
        "entry": []
    });
    let mut response_entries = ResponseEntries::new(format, envelope, "entry", entries.len());
    let mut slice = TimeSlice::default();

    for entry in entries {
        slice.next_entry().await;
        let url = entry["request"]["url"].as_str().unwrap_or("");
        let resource = entry.get("resource").unwrap_or(&Value::Null);

        let response_entry = match dispatch_entry(&state, &headers, url, resource).await {
            Ok(resp_body) => json!({
                "resource": resp_body,
                "response": { "status": "200" }
            }),
            Err(e) => error_entry(&e),
        };
        response_entries.push(response_entry)?;
    }

    Ok(response_entries.into_response())
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::DefaultBodyLimit, routing::post};
    use tower::ServiceExt;

    use super::super::batch_validate::vs_batch_validate_handler;
    use super::super::validate_code::{
        get_vs_validate_by_id, validate_code_handler, vs_validate_by_id_post,
        vs_validate_code_handler,
    };
    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::state::AppState;

    #[test]
    fn deleted_revision_and_server_errors_keep_distinct_batch_outcomes() {
        for (error, status, code) in [
            (
                HtsError::Gone("CodeSystem/example/_history/2".into()),
                "410",
                "deleted",
            ),
            (
                HtsError::Internal("unexpected failure".into()),
                "500",
                "exception",
            ),
            (
                HtsError::StorageError("connection lost".into()),
                "500",
                "exception",
            ),
        ] {
            let entry = error_entry(&error);
            assert_eq!(entry["response"]["status"], status);
            let outcome = &entry["resource"];
            assert_eq!(outcome["resourceType"], "OperationOutcome");
            assert_eq!(outcome["issue"][0]["severity"], "error");
            assert_eq!(outcome["issue"][0]["code"], code);
            assert!(outcome["issue"][0]["diagnostics"].is_string());
        }
    }

    #[test]
    fn server_faults_do_not_put_their_message_in_a_batch_entry() {
        for error in [
            HtsError::Internal("JSON serialization failed: key must be a string".into()),
            HtsError::StorageError("Pool error: unable to open database file hts.db".into()),
        ] {
            let outcome = error_entry(&error)["resource"].take();
            assert_eq!(outcome["issue"][0]["code"], "exception");
            assert_eq!(
                outcome["issue"][0]["diagnostics"],
                crate::error::SERVER_FAULT_MESSAGE
            );
            let text = outcome.to_string();
            assert!(!text.contains("Pool error"));
            assert!(!text.contains("hts.db"));
            assert!(!text.contains("serialization"));
        }

        let outcome =
            error_entry(&HtsError::InvalidRequest("missing 'code'".into()))["resource"].take();
        assert_eq!(outcome["issue"][0]["code"], "invalid");
        assert_eq!(outcome["issue"][0]["diagnostics"], "missing 'code'");
    }

    fn make_app() -> Router {
        app_of(make_state())
    }

    fn app_of(state: AppState<SqliteTerminologyBackend>) -> Router {
        Router::new()
            .route("/", post(batch_handler::<SqliteTerminologyBackend>))
            .route(
                "/CodeSystem/$validate-code",
                post(validate_code_handler::<SqliteTerminologyBackend>),
            )
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .route(
                "/ValueSet/{id}/$validate-code",
                post(vs_validate_by_id_post::<SqliteTerminologyBackend>)
                    .get(get_vs_validate_by_id::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    fn make_state() -> AppState<SqliteTerminologyBackend> {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs1', 'http://example.org/cs', '1.0', 'Test CS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs1', 'A', 'Alpha'),
                        (2, 'cs1', 'B', 'Beta');

                 INSERT INTO value_sets
                     (id, url, name, status, compose_json, created_at, updated_at)
                 VALUES ('vs1', 'http://example.org/vs', 'TestVS', 'active',
                         '{\"include\":[{\"system\":\"http://example.org/cs\",\"concept\":[{\"code\":\"A\"}]}]}',
                         '2024-01-01', '2024-01-01');

                 INSERT INTO value_sets
                     (id, url, name, status, compose_json, resource_json, created_at, updated_at)
                 VALUES ('vs-loop', 'http://example.org/vs-loop', 'LoopVS', 'active',
                         '{\"include\":[{\"system\":\"http://example.org/cs\"}],\"exclude\":[{\"valueSet\":[\"http://example.org/vs-loop\"]}]}',
                         '{\"resourceType\":\"ValueSet\",\"id\":\"vs-loop\",\"url\":\"http://example.org/vs-loop\",\"status\":\"active\",\"compose\":{\"include\":[{\"system\":\"http://example.org/cs\"}],\"exclude\":[{\"valueSet\":[\"http://example.org/vs-loop\"]}]}}',
                         '2024-01-01', '2024-01-01');

                 INSERT INTO concept_maps
                     (id, url, name, status, source_uri, target_uri, created_at, resource_json)
                 VALUES ('cm1', 'http://example.org/cm', 'TestCM', 'active',
                         'http://example.org/cs', 'http://example.org/cs2',
                         '2024-01-01', '{\"resourceType\":\"ConceptMap\"}');

                 INSERT INTO concept_map_elements
                     (id, map_id, source_system, source_code, target_system, target_code, equivalence)
                 VALUES (1, 'cm1', 'http://example.org/cs', 'A',
                         'http://example.org/cs2', 'A2', 'equivalent');",
            )
            .unwrap();
        }
        AppState::new(backend)
    }

    async fn post_json(app: Router, body: Value) -> axum::response::Response {
        post_to(app, "/", body).await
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

    // ── Happy path ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn batch_all_valid_entries_returns_200_entries() {
        let app = make_app();
        let body = json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {
                    "resource": {
                        "resourceType": "Parameters",
                        "parameter": [
                            {"name": "url", "valueUri": "http://example.org/cs"},
                            {"name": "code", "valueCode": "A"}
                        ]
                    },
                    "request": {"method": "POST", "url": "CodeSystem/$validate-code"}
                },
                {
                    "resource": {
                        "resourceType": "Parameters",
                        "parameter": [
                            {"name": "url", "valueUri": "http://example.org/vs"},
                            {"name": "code", "valueCode": "A"},
                            {"name": "inferSystem", "valueBoolean": true}
                        ]
                    },
                    "request": {"method": "POST", "url": "ValueSet/$validate-code"}
                },
                {
                    "resource": {
                        "resourceType": "Parameters",
                        "parameter": [
                            {"name": "url", "valueUri": "http://example.org/cm"},
                            {"name": "code", "valueCode": "A"}
                        ]
                    },
                    "request": {"method": "POST", "url": "ConceptMap/$translate"}
                }
            ]
        });

        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "Bundle");
        assert_eq!(json["type"], "batch-response");

        let entries = json["entry"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        for e in entries {
            assert_eq!(
                e["response"]["status"], "200",
                "expected 200 for entry: {e}"
            );
        }
    }

    #[tokio::test]
    async fn batch_invalid_entry_returns_400_others_succeed() {
        let app = make_app();
        let body = json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {
                    "resource": {
                        "resourceType": "Parameters",
                        "parameter": [
                            {"name": "url", "valueUri": "http://example.org/cs"},
                            {"name": "code", "valueCode": "A"}
                        ]
                    },
                    "request": {"method": "POST", "url": "CodeSystem/$validate-code"}
                },
                {
                    "resource": {
                        "resourceType": "Parameters",
                        "parameter": []
                    },
                    "request": {"method": "POST", "url": "CodeSystem/$validate-code"}
                },
                {
                    "resource": {
                        "resourceType": "Parameters",
                        "parameter": [
                            {"name": "url", "valueUri": "http://example.org/vs"},
                            {"name": "code", "valueCode": "A"},
                            {"name": "inferSystem", "valueBoolean": true}
                        ]
                    },
                    "request": {"method": "POST", "url": "ValueSet/$validate-code"}
                }
            ]
        });

        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let entries = json["entry"].as_array().unwrap();
        assert_eq!(entries.len(), 3);

        // First entry: valid → 200
        assert_eq!(entries[0]["response"]["status"], "200");

        // Second entry: missing required params → 400
        assert_eq!(entries[1]["response"]["status"], "400");
        assert_eq!(
            entries[1]["resource"]["resourceType"], "OperationOutcome",
            "error entry should have OperationOutcome resource"
        );

        // Third entry: valid → 200
        assert_eq!(entries[2]["response"]["status"], "200");
    }

    // ── Unsupported operation ──────────────────────────────────────────────────

    #[tokio::test]
    async fn batch_unsupported_url_returns_400_entry() {
        let app = make_app();
        let body = json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [{
                "resource": {"resourceType": "Parameters", "parameter": []},
                "request": {"method": "POST", "url": "CodeSystem/$lookup"}
            }]
        });

        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let entries = json["entry"].as_array().unwrap();
        assert_eq!(entries[0]["response"]["status"], "400");
    }

    // ── Empty batch ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn batch_empty_entries_returns_empty_response_bundle() {
        let app = make_app();
        let body = json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": []
        });

        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["type"], "batch-response");
        assert_eq!(json["entry"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn batch_missing_entry_field_treated_as_empty() {
        let app = make_app();
        let body = json!({"resourceType": "Bundle", "type": "batch"});

        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["type"], "batch-response");
    }

    // ── Response size, slots, timeout, language ───────────────────────────────

    /// A `$validate-code` whose answer repeats a code of `len` bytes.
    fn echo_entry(len: usize) -> Value {
        json!({
            "resource": {
                "resourceType": "Parameters",
                "parameter": [
                    {"name": "url", "valueUri": "http://example.org/cs"},
                    {"name": "code", "valueCode": "Z".repeat(len)}
                ]
            },
            "request": {"method": "POST", "url": "CodeSystem/$validate-code"}
        })
    }

    #[tokio::test]
    async fn a_batch_whose_answer_passes_the_byte_limit_is_too_costly() {
        let entry = echo_entry(crate::operations::params::MAX_SCALAR_PARAM_BYTES);
        // The server's own body limit is above axum's default.
        let app = make_app().layer(DefaultBodyLimit::disable());
        let one = json!({"resourceType": "Bundle", "type": "batch", "entry": [entry.clone()]});
        let resp = post_json(app.clone(), one).await;
        assert_eq!(resp.status(), 200);
        let entry_bytes = json_bytes(&body_json(resp).await["entry"][0]);

        let fits = MAX_BATCH_RESPONSE_BYTES / entry_bytes;
        assert!(fits < MAX_BATCH_ENTRIES, "{entry_bytes} bytes per entry");
        for (n, status) in [(fits, 200), (fits + 1, 422)] {
            let body =
                json!({"resourceType": "Bundle", "type": "batch", "entry": vec![entry.clone(); n]});
            let resp = post_json(app.clone(), body).await;
            assert_eq!(resp.status(), status, "{n} entries");
            if status == 422 {
                let json = body_json(resp).await;
                assert_eq!(json["resourceType"], "OperationOutcome", "{json}");
                assert_eq!(json["issue"][0]["code"], "too-costly", "{json}");
                assert!(!json.to_string().contains("VALUESET_TOO_COSTLY"), "{json}");
            }
        }
    }

    #[tokio::test]
    async fn a_batch_is_refused_while_every_slot_is_taken() {
        let state = make_state().with_batch_slots(1, Duration::from_millis(20));
        let held = state.batch_slots().acquire().await.unwrap();

        let resp = post_json(app_of(state.clone()), valid_bundle(1)).await;
        assert_eq!(resp.status(), 503);
        assert!(resp.headers().contains_key(header::RETRY_AFTER));
        assert_eq!(body_json(resp).await["issue"][0]["code"], "throttled");

        drop(held);
        let resp = post_json(app_of(state), valid_bundle(1)).await;
        assert_eq!(resp.status(), 200);
    }

    /// The slot covers what is expensive, parsing and answering, not the
    /// upload or a request that its headers already refuse.
    #[tokio::test]
    async fn a_batch_takes_its_slot_between_the_upload_and_the_parsing() {
        const ROUTES: [&str; 2] = ["/", "/ValueSet/$batch-validate-code"];
        const JSON: &str = "application/fhir+json";
        let state = make_state().with_batch_slots(1, Duration::from_millis(20));
        let app = app_of(state.clone())
            .merge(
                Router::new()
                    .route(
                        ROUTES[1],
                        post(vs_batch_validate_handler::<SqliteTerminologyBackend>),
                    )
                    .with_state(state.clone()),
            )
            .layer(DefaultBodyLimit::max(100));
        let send = |uri: &str, content_type: &str, body: Body| {
            let request = Request::post(uri)
                .header(header::CONTENT_TYPE, content_type)
                .body(body)
                .unwrap();
            app.clone().oneshot(request)
        };
        let status = async |uri: &str, content_type: &str, body: &str| {
            let resp = send(uri, content_type, body.to_owned().into()).await;
            let resp = resp.unwrap();
            let retry = resp.headers().contains_key(header::RETRY_AFTER);
            assert_eq!(retry, resp.status() == 503);
            resp.status().as_u16()
        };
        for uri in ROUTES {
            // One upload that never ends.
            let started = std::sync::Arc::new(tokio::sync::Notify::new());
            let reading = started.clone();
            let stalled = Body::from_stream(futures::stream::once(async move {
                reading.notify_one();
                std::future::pending::<Result<&str, std::io::Error>>().await
            }));
            let upload = tokio::spawn(send(uri, JSON, stalled));
            started.notified().await;
            assert_eq!(status(uri, JSON, "{}").await, 400, "answered meanwhile");
            assert!(!upload.is_finished());

            let held = state.batch_slots().acquire().await.unwrap();
            assert_eq!(status(uri, JSON, "{}").await, 503);
            assert_eq!(status(uri, JSON, "{").await, 503, "not parsed yet");
            assert_eq!(status(uri, "application/xml", "<a/>").await, 415);
            assert_eq!(status(uri, JSON, &" ".repeat(101)).await, 413);
            drop(held);
            assert_eq!(status(uri, JSON, "{").await, 400);
            assert!(state.batch_slots().try_acquire().is_some(), "given back");
            upload.abort();
        }
    }

    /// Batches past the ones that may wait are refused without waiting;
    /// uploads that never end are not among the ones that wait.
    #[tokio::test]
    async fn a_batch_is_refused_at_once_when_too_many_wait() {
        let state = make_state().with_batch_slots(1, Duration::from_secs(600));
        let app = app_of(state.clone());
        let mut uploads = Vec::new();
        for _ in 0..2 * BATCH_WAITERS_PER_SLOT {
            let started = std::sync::Arc::new(tokio::sync::Notify::new());
            let reading = started.clone();
            let stalled = Body::from_stream(futures::stream::once(async move {
                reading.notify_one();
                std::future::pending::<Result<&str, std::io::Error>>().await
            }));
            let request = Request::post("/")
                .header(header::CONTENT_TYPE, "application/fhir+json")
                .body(stalled)
                .unwrap();
            uploads.push(tokio::spawn(app.clone().oneshot(request)));
            started.notified().await;
        }

        let held = state.batch_slots().acquire().await.unwrap();
        let waiting: Vec<_> = (0..BATCH_WAITERS_PER_SLOT)
            .map(|_| tokio::spawn(post_json(app.clone(), bundle_of("batch", 1))))
            .collect();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(waiting.iter().all(|batch| !batch.is_finished()));

        let refused = post_json(app.clone(), bundle_of("batch", 1));
        let refused = tokio::time::timeout(Duration::from_secs(60), refused).await;
        let refused = refused.expect("refused without waiting");
        assert_eq!(refused.status(), 503);
        assert!(refused.headers().contains_key(header::RETRY_AFTER));

        drop(held);
        for batch in waiting {
            assert_eq!(batch.await.unwrap().status(), 200);
        }
        assert!(uploads.iter().all(|upload| !upload.is_finished()));
        uploads.iter().for_each(|upload| upload.abort());
    }

    #[tokio::test]
    async fn a_time_slice_yields_only_when_it_is_used_up() {
        let slice = |started| TimeSlice { started };
        let now = Instant::now();
        assert!(one_poll(slice(None).next_entry()).is_some(), "first entry");
        // `elapsed` is zero until the slice begins.
        let mut fresh = slice(Some(now + Duration::from_secs(3600)));
        assert!(one_poll(fresh.next_entry()).is_some());

        let mut used_up = slice(now.checked_sub(TIME_SLICE));
        assert!(used_up.started.is_some());
        assert!(one_poll(used_up.next_entry()).is_none());
        used_up.next_entry().await;
        assert!(used_up.started >= Some(now), "a new slice begins");
    }

    /// Everything around the loop, and one entry, is answered in one poll. A
    /// full batch of that entry takes several time slices (its answer is over
    /// 4 MB), so it is not: only the loop can have given control back.
    #[tokio::test]
    async fn a_timeout_ends_a_batch_of_entries_that_never_wait() {
        let app = make_app();
        let entry = json!({
            "resource": {"resourceType": "Parameters", "parameter": []},
            "request": {"method": "POST", "url": "x".repeat(2048)}
        });
        let post = |n| {
            let entries = vec![entry.clone(); n];
            let body = json!({"resourceType": "Bundle", "type": "batch", "entry": entries});
            post_json(app.clone().layer(DefaultBodyLimit::disable()), body)
        };
        for n in [0, 1] {
            let answer = one_poll(post(n));
            assert_eq!(answer.expect("no wait outside the loop").status(), 200);
        }
        assert!(one_poll(post(MAX_BATCH_ENTRIES)).is_none());
        assert_eq!(post(MAX_BATCH_ENTRIES).await.status(), 200);
    }

    /// The bytes of the entries count, not the commas between them.
    #[test]
    fn the_answer_holds_exactly_the_byte_limit() {
        for format in [ResponseFormat::Json, ResponseFormat::Xml] {
            let new = || ResponseEntries::new(format, json!({"entry": []}), "entry", 3);
            // Two bytes of each entry are its quotes.
            let text = |bytes: usize| Value::from("x".repeat(bytes - 2));
            let half = MAX_BATCH_RESPONSE_BYTES / 2;

            let mut full = new();
            full.push(text(half)).unwrap();
            full.push(text(half)).unwrap();
            assert!(matches!(full.push(json!(1)), Err(HtsError::TooCostly(_))));

            let mut over = new();
            over.push(text(half)).unwrap();
            let refused = over.push(text(half + 1)).unwrap_err();
            assert!(refused.to_string().contains("more than 8388608 bytes"));
        }
    }

    /// The answer, status, headers and bytes, is the one of the whole Bundle
    /// built as a value.
    #[tokio::test]
    async fn the_answer_is_the_serialized_bundle() {
        let state = make_state();
        let operation = |url: &str, parameter: Value| {
            json!({
                "resource": {"resourceType": "Parameters", "parameter": parameter},
                "request": {"method": "POST", "url": url}
            })
        };
        let cs = |code: &str| {
            operation(
                "CodeSystem/$validate-code",
                json!([
                    {"name": "url", "valueUri": "http://example.org/cs"},
                    {"name": "code", "valueCode": code}
                ]),
            )
        };
        let translate = json!([
            {"name": "url", "valueUri": "http://example.org/cm"},
            {"name": "code", "valueCode": "A"}
        ]);
        let mixed = vec![
            cs("A"),
            json!({}),
            cs("no \"such\" \\ code\u{1} é 漢 []"),
            operation("ConceptMap/$translate", translate),
            operation("CodeSystem/$lookup", json!([])),
            cs("B"),
        ];
        for entries in [vec![], vec![json!({})], mixed] {
            let mut expected = Vec::new();
            for entry in &entries {
                let url = entry["request"]["url"].as_str().unwrap_or("");
                let answer =
                    dispatch_entry(&state, &HeaderMap::new(), url, &entry["resource"]).await;
                expected.push(match answer {
                    Ok(body) => json!({"resource": body, "response": {"status": "200"}}),
                    Err(e) => error_entry(&e),
                });
            }
            let ok = expected.iter().filter(|e| e["response"]["status"] == "200");
            assert_eq!(ok.count(), if entries.len() > 1 { 4 } else { 0 });
            let expected = json!({
                "resourceType": "Bundle", "type": "batch-response", "entry": expected
            });
            let body = json!({"resourceType": "Bundle", "type": "batch", "entry": entries});
            for (uri, format) in [
                ("/", ResponseFormat::Json),
                ("/?_format=xml", ResponseFormat::Xml),
            ] {
                let answer = post_to(app_of(state.clone()), uri, body.clone()).await;
                assert_same_response(answer, fhir_respond(expected.clone(), format)).await;
            }
        }
    }

    #[tokio::test]
    async fn batch_entries_honour_accept_language() {
        let state = make_state();
        state
            .backend()
            .pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO concept_designations (concept_id, language, value)
                 VALUES (1, 'de', 'Alfa');",
            )
            .unwrap();
        for (operation, url) in [
            ("CodeSystem/$validate-code", "http://example.org/cs"),
            ("ValueSet/$validate-code", "http://example.org/vs"),
        ] {
            let resource = json!({"resourceType": "Parameters", "parameter": [
                {"name": "url", "valueUri": url},
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "A"}
            ]});
            let bundle = json!({"resourceType": "Bundle", "type": "batch", "entry": [{
                "resource": resource.clone(),
                "request": {"method": "POST", "url": operation}
            }]});
            let mut answers = Vec::new();
            for (uri, body) in [(format!("/{operation}"), resource), ("/".into(), bundle)] {
                let request = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/fhir+json")
                    .header("accept-language", "de")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let resp = app_of(state.clone()).oneshot(request).await.unwrap();
                assert_eq!(resp.status(), 200);
                answers.push(body_json(resp).await);
            }
            let direct = &answers[0];
            assert!(direct.to_string().contains("Alfa"), "{direct}");
            assert_eq!(&answers[1]["entry"][0]["resource"], direct, "{operation}");
        }
    }

    // ── Validation errors ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn non_bundle_resource_returns_400() {
        let app = make_app();
        let body = json!({"resourceType": "Parameters", "parameter": []});

        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn wrong_bundle_type_returns_400() {
        let app = make_app();
        let body = json!({"resourceType": "Bundle", "type": "searchset", "entry": []});

        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 400);
    }

    // ── Entry-count cap ────────────────────────────────────────────────────────

    /// A Bundle of `n` cheap entries; each fails on its own with a 400.
    fn bundle_of(bundle_type: &str, n: usize) -> Value {
        json!({
            "resourceType": "Bundle",
            "type": bundle_type,
            "entry": vec![json!({}); n]
        })
    }

    #[tokio::test]
    async fn batch_at_the_entry_cap_is_served() {
        let resp = post_json(make_app(), bundle_of("batch", MAX_BATCH_ENTRIES)).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["type"], "batch-response");
        let entries = json["entry"].as_array().unwrap();
        assert_eq!(entries.len(), MAX_BATCH_ENTRIES);
        assert_eq!(entries[0]["response"]["status"], "400");
    }

    #[tokio::test]
    async fn batch_past_the_entry_cap_is_too_costly() {
        for bundle_type in ["batch", "transaction"] {
            let body = bundle_of(bundle_type, MAX_BATCH_ENTRIES + 1);
            let resp = post_json(make_app(), body).await;
            assert_eq!(resp.status(), 422, "{bundle_type}");

            let json = body_json(resp).await;
            assert_eq!(json["resourceType"], "OperationOutcome", "{json}");
            assert_eq!(json["issue"][0]["code"], "too-costly", "{json}");
            let diagnostics = json["issue"][0]["diagnostics"].as_str().unwrap();
            assert!(
                diagnostics.contains(&format!("at most {MAX_BATCH_ENTRIES} entries")),
                "{diagnostics}"
            );
            assert!(
                diagnostics.contains(&format!("got {}", MAX_BATCH_ENTRIES + 1)),
                "{diagnostics}"
            );
        }
    }

    /// A Bundle of `n` `$validate-code` entries that all succeed.
    fn valid_bundle(n: usize) -> Value {
        json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": vec![
                json!({
                    "resource": {
                        "resourceType": "Parameters",
                        "parameter": [
                            {"name": "url", "valueUri": "http://example.org/cs"},
                            {"name": "code", "valueCode": "A"}
                        ]
                    },
                    "request": {"method": "POST", "url": "CodeSystem/$validate-code"}
                });
                n
            ]
        })
    }

    #[tokio::test]
    async fn a_full_batch_of_valid_entries_succeeds() {
        let resp = post_json(make_app(), valid_bundle(MAX_BATCH_ENTRIES)).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let entries = json["entry"].as_array().unwrap();
        assert_eq!(entries.len(), MAX_BATCH_ENTRIES);
        for entry in entries {
            assert_eq!(entry["response"]["status"], "200", "{entry}");
            let result = entry["resource"]["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == "result")
                .unwrap();
            assert_eq!(result["valueBoolean"], true, "{entry}");
        }
    }

    /// A successful `$validate-code` leaves its response in the handler cache,
    /// so an empty cache shows that none of the refused entries ran.
    #[tokio::test]
    async fn no_entry_runs_when_the_batch_is_past_the_cap() {
        let state = make_state();
        let cached = || state.cs_validate_code_handler_cache.read().unwrap().len();

        let resp = post_json(app_of(state.clone()), valid_bundle(MAX_BATCH_ENTRIES + 1)).await;
        assert_eq!(resp.status(), 422);
        assert_eq!(cached(), 0, "an entry ran");

        let resp = post_json(app_of(state.clone()), valid_bundle(1)).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(cached(), 1, "an entry that runs is visible in the cache");
    }

    #[tokio::test]
    async fn the_entry_cap_does_not_claim_a_value_set_expansion() {
        let resp = post_json(make_app(), bundle_of("batch", MAX_BATCH_ENTRIES + 1)).await;
        let json = body_json(resp).await;
        assert!(!json.to_string().contains("VALUESET_TOO_COSTLY"), "{json}");
    }

    #[tokio::test]
    async fn an_entry_element_that_is_not_an_array_is_a_400() {
        for entry in [json!({"request": {}}), json!("x"), json!(1), Value::Null] {
            let body = json!({"resourceType": "Bundle", "type": "batch", "entry": entry});
            let resp = post_json(make_app(), body).await;
            assert_eq!(resp.status(), 400, "{entry}");
            let json = body_json(resp).await;
            assert_eq!(json["issue"][0]["code"], "invalid", "{json}");
        }
    }

    // ── Same answer as the direct endpoints ───────────────────────────────────

    /// Posts `parameter` to `operation` directly and as a batch entry, checks
    /// that both give the same status and body, and returns them.
    async fn direct_and_batch(operation: &str, parameter: Value) -> (u16, Value) {
        let resource = json!({"resourceType": "Parameters", "parameter": parameter});
        let direct = post_to(make_app(), &format!("/{operation}"), resource.clone()).await;
        let status = direct.status();
        let direct = body_json(direct).await;

        let batch = post_json(
            make_app(),
            json!({
                "resourceType": "Bundle",
                "type": "batch",
                "entry": [{
                    "resource": resource,
                    "request": {"method": "POST", "url": operation}
                }]
            }),
        )
        .await;
        assert_eq!(batch.status(), 200);
        let entry = body_json(batch).await["entry"][0].take();
        assert_eq!(entry["response"]["status"], status.as_str(), "{entry}");
        assert_eq!(entry["resource"], direct);
        (status.as_u16(), direct)
    }

    #[tokio::test]
    async fn a_malformed_display_language_is_answered_the_same_everywhere() {
        for (operation, url) in [
            ("CodeSystem/$validate-code", "http://example.org/cs"),
            ("ValueSet/$validate-code", "http://example.org/vs"),
        ] {
            let (status, outcome) = direct_and_batch(
                operation,
                json!([
                    {"name": "url", "valueUri": url},
                    {"name": "code", "valueCode": "A"},
                    {"name": "system", "valueUri": "http://example.org/cs"},
                    {"name": "displayLanguage", "valueCode": "de-"}
                ]),
            )
            .await;
            assert_eq!(status, 400, "{outcome}");
            let issue = &outcome["issue"][0];
            assert_eq!(issue["code"], "processing", "{outcome}");
            assert_eq!(issue["details"]["text"], "Invalid displayLanguage: 'de-'");
            assert!(!outcome.to_string().contains("__"), "{outcome}");
        }
    }

    #[tokio::test]
    async fn a_cyclic_value_set_is_answered_the_same_everywhere() {
        let code = json!([
            {"name": "code", "valueCode": "A"},
            {"name": "system", "valueUri": "http://example.org/cs"}
        ]);
        let mut with_url = code.clone();
        with_url
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "url", "valueUri": "http://example.org/vs-loop"}));
        let (status, direct) = direct_and_batch("ValueSet/$validate-code", with_url).await;
        assert_eq!(status, 422, "{direct}");
        assert_eq!(direct["issue"][0]["code"], "processing", "{direct}");
        assert_eq!(
            direct["issue"][0]["extension"][0]["valueString"], "VALUESET_CIRCULAR_REFERENCE",
            "{direct}"
        );

        let by_id = post_to(
            make_app(),
            "/ValueSet/vs-loop/$validate-code",
            json!({"resourceType": "Parameters", "parameter": code}),
        )
        .await;
        assert_eq!(by_id.status(), 422);
        assert_eq!(body_json(by_id).await, direct);
    }

    #[tokio::test]
    async fn the_instance_endpoints_render_a_malformed_display_language() {
        let post = post_to(
            make_app(),
            "/ValueSet/vs-loop/$validate-code",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "code", "valueCode": "A"},
                {"name": "displayLanguage", "valueCode": "de-"}
            ]}),
        )
        .await;
        let get = make_app()
            .oneshot(
                Request::builder()
                    .uri("/ValueSet/vs-loop/$validate-code?code=A&displayLanguage=de-")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        for response in [post, get] {
            assert_eq!(response.status(), 400);
            let json = body_json(response).await;
            assert_eq!(json["issue"][0]["code"], "processing", "{json}");
            assert_eq!(
                json["issue"][0]["details"]["text"], "Invalid displayLanguage: 'de-'",
                "{json}"
            );
        }
    }

    // ── transaction type also accepted ────────────────────────────────────────

    #[tokio::test]
    async fn transaction_type_bundle_accepted() {
        let app = make_app();
        let body = json!({
            "resourceType": "Bundle",
            "type": "transaction",
            "entry": [{
                "resource": {
                    "resourceType": "Parameters",
                    "parameter": [
                        {"name": "url", "valueUri": "http://example.org/cs"},
                        {"name": "code", "valueCode": "A"}
                    ]
                },
                "request": {"method": "POST", "url": "CodeSystem/$validate-code"}
            }]
        });

        let resp = post_json(app, body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["type"], "batch-response");
    }
}
