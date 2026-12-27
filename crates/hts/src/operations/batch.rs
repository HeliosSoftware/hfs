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
//! # FHIR specification
//! <https://hl7.org/fhir/http.html#transaction>

use axum::{
    Json,
    extract::{RawQuery, State},
    http::{HeaderMap, header},
    response::Response,
};
use serde_json::{Value, json};

use crate::error::HtsError;
use crate::state::AppState;
use crate::traits::TerminologyBackend;

use super::format::{fhir_respond, negotiate_format};
use super::params::extract_parameter_array;
use super::translate::process_translate;
use super::validate_code::{process_validate_code, process_vs_validate_code};

// ── Error helpers ──────────────────────────────────────────────────────────────

/// HTTP status code (as a numeric string) for a given `HtsError`.
fn error_status(e: &HtsError) -> &'static str {
    match e {
        HtsError::NotFound(_) => "404",
        HtsError::Gone(_) => "410",
        HtsError::NotSupported(_) => "501",
        HtsError::InvalidRequest(_)
        | HtsError::ParameterNotSupported(_)
        | HtsError::InvalidData(_)
        | HtsError::VsInvalid(_)
        | HtsError::StoredExpansionRefused { .. }
        | HtsError::VersionError { .. } => "400",
        HtsError::Internal(_) | HtsError::StorageError(_) => "500",
        HtsError::Conflict(_) => "409",
        HtsError::PreconditionFailed(_) => "412",
        HtsError::TooCostly(_) | HtsError::UnknownModifier(..) | HtsError::CircularReference(_) => {
            "422"
        }
        HtsError::Busy(_) => "503",
    }
}

/// Build a FHIR OperationOutcome JSON value from an `HtsError`.
///
/// `diagnostics` is [`HtsError::client_message`], so a server fault carries
/// the fixed sentence and its own message goes to the log.
fn error_to_outcome(e: &HtsError) -> Value {
    e.log_server_fault();
    if let HtsError::UnknownModifier(refusal, message) = e {
        return crate::error::unknown_modifier_outcome(refusal, message);
    }
    let diagnostics = e.client_message();
    let code = match e {
        HtsError::NotFound(_) => "not-found",
        HtsError::Gone(_) => "deleted",
        HtsError::NotSupported(_)
        | HtsError::ParameterNotSupported(_)
        | HtsError::StoredExpansionRefused { .. } => "not-supported",
        // VsInvalid maps to FHIR issue code `invalid` (same as InvalidRequest)
        // but carries a distinct `tx-issue-type=vs-invalid` coding in the
        // top-level error response (see `HtsError::into_response`). Inside a
        // batch entry the fine-grained tx-issue-type is not surfaced; the
        // entry-level `invalid` code is sufficient for batch reporting.
        HtsError::InvalidRequest(_) | HtsError::InvalidData(_) | HtsError::VsInvalid(_) => {
            "invalid"
        }
        HtsError::Internal(_) | HtsError::StorageError(_) | HtsError::VersionError { .. } => {
            "exception"
        }
        HtsError::Conflict(_) | HtsError::PreconditionFailed(_) => "conflict",
        HtsError::TooCostly(_) => "too-costly",
        HtsError::Busy(_) => "throttled",
        HtsError::UnknownModifier(..) => "business-rule",
        HtsError::CircularReference(_) => "processing",
    };
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{"severity": "error", "code": code, "diagnostics": diagnostics}]
    })
}

// ── Entry dispatch ─────────────────────────────────────────────────────────────

/// Dispatch a single batch entry to the appropriate operation.
///
/// Returns `Ok(response_body)` on success or `Err(HtsError)` on failure.
/// Both outcomes are captured as entry-level results in the batch response —
/// neither aborts the remaining entries.
async fn dispatch_entry<B: TerminologyBackend>(
    state: &AppState<B>,
    url: &str,
    resource: &Value,
) -> Result<Value, HtsError> {
    // Before the entry's parameters are copied.
    if matches!(url, "CodeSystem/$validate-code" | "ValueSet/$validate-code") {
        if let Some(parameters) = resource.get("parameter").and_then(Value::as_array) {
            super::params::ensure_codeable_concept_within_limit(parameters)?;
        }
    }
    let params = extract_parameter_array(resource)?;
    match url {
        "CodeSystem/$validate-code" => process_validate_code(state, params).await,
        "ValueSet/$validate-code" => process_vs_validate_code(state, params).await,
        "ConceptMap/$translate" => process_translate(state, params).await,
        other => Err(HtsError::InvalidRequest(format!(
            "Unsupported batch operation: {other}. \
             Supported: CodeSystem/$validate-code, ValueSet/$validate-code, ConceptMap/$translate"
        ))),
    }
}

// ── Handler ────────────────────────────────────────────────────────────────────

/// `POST /` — FHIR batch / transaction endpoint.
///
/// Each `entry` is dispatched independently.  Errors in individual entries do
/// **not** abort processing of subsequent entries — they are recorded as
/// `response.status: "4xx"` entries in the `batch-response` Bundle.
pub async fn batch_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Json(body): Json<Value>,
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
    let entries = body["entry"].as_array().map_or(&[][..], Vec::as_slice);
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
    let mut response_entries: Vec<Value> = Vec::with_capacity(entries.len());

    for entry in entries {
        let url = entry["request"]["url"].as_str().unwrap_or("");

        let response_entry = match dispatch_entry(&state, url, &entry["resource"]).await {
            Ok(resp_body) => json!({
                "resource": resp_body,
                "response": { "status": "200" }
            }),
            Err(e) => json!({
                "resource": error_to_outcome(&e),
                "response": { "status": error_status(&e) }
            }),
        };
        response_entries.push(response_entry);
    }

    // ── Build batch-response Bundle ───────────────────────────────────────────
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    Ok(fhir_respond(
        json!({
            "resourceType": "Bundle",
            "type": "batch-response",
            "entry": response_entries
        }),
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
            assert_eq!(error_status(&error), status);
            let outcome = error_to_outcome(&error);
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
            let outcome = error_to_outcome(&error);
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

        let outcome = error_to_outcome(&HtsError::InvalidRequest("missing 'code'".into()));
        assert_eq!(outcome["issue"][0]["code"], "invalid");
        assert_eq!(outcome["issue"][0]["diagnostics"], "missing 'code'");
    }

    fn make_app() -> Router {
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
        let state = AppState::new(backend);
        Router::new()
            .route("/", post(batch_handler::<SqliteTerminologyBackend>))
            .with_state(state)
    }

    async fn post_json(app: Router, body: Value) -> axum::response::Response {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/")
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
