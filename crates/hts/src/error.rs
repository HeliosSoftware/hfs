//! Error types for the Helios Terminology Server.
//!
//! All fallible operations in HTS return [`HtsError`].  The [`IntoResponse`]
//! implementation converts each variant to the appropriate HTTP status code and
//! a FHIR `OperationOutcome` response body, so handlers can propagate errors
//! with the `?` operator without any extra mapping.
//!
//! ## HTTP mapping
//!
//! | Variant | HTTP status | FHIR issue code | tx-issue-type |
//! |---------|-------------|-----------------|---------------|
//! | [`NotFound`] | 404 | `not-found` | `not-found` |
//! | [`Gone`] | 410 | `deleted` | `not-found` |
//! | [`NotSupported`] | 501 | `not-supported` | `not-supported` |
//! | [`InvalidRequest`] | 400 | `invalid` | `invalid` |
//! | [`VsInvalid`] | 400 | `invalid` | `vs-invalid` |
//! | [`Internal`] | 500 | `exception` | `exception` |
//! | [`StorageError`] | 500 | `exception` | `exception` |
//! | [`Conflict`] | 409 | `conflict` | `conflict` |
//! | [`PreconditionFailed`] | 412 | `conflict` | `conflict` |
//! | [`TooCostly`] | 422 | `too-costly` | `too-costly` |
//! | [`Busy`] | 503 | `throttled` | `throttled` |
//! | [`UnknownModifier`] | 422 | `business-rule` | `vs-invalid` (ValueSet modifier extension) or none |
//!
//! [`NotFound`]: HtsError::NotFound
//! [`Gone`]: HtsError::Gone
//! [`NotSupported`]: HtsError::NotSupported
//! [`InvalidRequest`]: HtsError::InvalidRequest
//! [`VsInvalid`]: HtsError::VsInvalid
//! [`Internal`]: HtsError::Internal
//! [`StorageError`]: HtsError::StorageError
//! [`Conflict`]: HtsError::Conflict
//! [`PreconditionFailed`]: HtsError::PreconditionFailed
//! [`TooCostly`]: HtsError::TooCostly
//! [`Busy`]: HtsError::Busy
//! [`UnknownModifier`]: HtsError::UnknownModifier

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
};
use serde_json::json;
use thiserror::Error;

/// All errors that the HTS service can produce.
///
/// Each variant carries a human-readable diagnostic message. For every
/// variant except [`HtsError::Internal`] and [`HtsError::StorageError`] that
/// message is embedded verbatim in the
/// `OperationOutcome.issue[0].diagnostics` field of the HTTP response. The
/// two server-fault variants are answered with [`SERVER_FAULT_MESSAGE`] and
/// their message is written to the server log instead. See the module-level
/// documentation for the HTTP status code each variant maps to.
#[derive(Debug, Clone, Error)]
#[allow(dead_code)]
pub enum HtsError {
    /// A requested resource (CodeSystem, ValueSet, ConceptMap, or concept) does
    /// not exist in the store.  Maps to HTTP 404.
    #[error("Resource not found: {0}")]
    NotFound(String),

    /// The requested history revision records deletion. Maps to HTTP 410.
    #[error("Resource version deleted: {0}")]
    Gone(String),

    /// The operation or parameter is valid FHIR but is not implemented by this
    /// server (e.g., SNOMED post-coordination expressions).  Maps to HTTP 501.
    #[error("Operation not supported: {0}")]
    NotSupported(String),

    /// The request body or parameters are malformed, missing required fields,
    /// or violate FHIR operation constraints.  Maps to HTTP 400.
    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    /// A ValueSet definition is itself invalid — for example a compose filter
    /// that omits the required `value`, names an unknown operator, or supplies
    /// a regular expression that fails to compile.  Maps to HTTP 400 with FHIR
    /// issue code `invalid` and a `tx-issue-type=vs-invalid` coding so the
    /// HL7 tx-ecosystem fixtures can distinguish ValueSet-definition errors
    /// from other 400-class request problems.
    #[error("Invalid ValueSet: {0}")]
    VsInvalid(String),

    /// An unexpected server-side error that is not attributable to the caller.
    /// Maps to HTTP 500.
    #[error("Internal error: {0}")]
    Internal(String),

    /// A database or connection-pool error.  Maps to HTTP 500.
    #[error("Storage error: {0}")]
    StorageError(String),

    /// The selected resource changed while the mutation acquired its locks.
    /// The caller may read the current resource and retry. Maps to HTTP 409.
    #[error("Resource conflict: {0}")]
    Conflict(String),

    /// An optimistic-concurrency conflict: the `If-Match` version does not
    /// match the stored version.  Maps to HTTP 412.
    #[error("Precondition failed: {0}")]
    PreconditionFailed(String),

    /// The requested expansion would exceed the server's configured size limit
    /// (`HTS_MAX_EXPANSION_SIZE`).  Maps to HTTP 422 with FHIR issue code
    /// `too-costly`, per the FHIR `$expand` specification.
    #[error("Expansion too costly: {0}")]
    TooCostly(String),

    /// The server is already running as much of this kind of work as it
    /// allows at once. The caller may retry. Maps to HTTP 503 with a
    /// `Retry-After` header and FHIR issue code `throttled`.
    #[error("Server busy: {0}")]
    Busy(String),

    /// The operation would use a resource that carries a modifier extension
    /// or implicit rules this server does not understand (see
    /// [`crate::modifiers`]). Carries the finding and its message. Maps to
    /// HTTP 422 with FHIR issue code `business-rule`.
    #[error("{1}")]
    UnknownModifier(Box<crate::modifiers::Refusal>, String),
}

/// The text a response carries in place of the message of an
/// [`HtsError::Internal`] or [`HtsError::StorageError`].
pub const SERVER_FAULT_MESSAGE: &str = "The server could not complete the request because of an internal error. \
     The detail was written to the server log.";

/// The `Retry-After` value, in seconds, sent with [`HtsError::Busy`].
pub const BUSY_RETRY_AFTER_SECS: u64 = 5;

impl HtsError {
    /// Whether this is a server-side fault whose message must not reach a
    /// client: it can carry database driver or connection-pool text.
    pub fn is_server_fault(&self) -> bool {
        matches!(self, HtsError::Internal(_) | HtsError::StorageError(_))
    }

    /// The message to put in a response body.
    ///
    /// [`SERVER_FAULT_MESSAGE`] for a server fault, the variant's own message
    /// otherwise.
    pub fn client_message(&self) -> &str {
        match self {
            HtsError::Internal(_) | HtsError::StorageError(_) => SERVER_FAULT_MESSAGE,
            HtsError::NotFound(msg)
            | HtsError::Gone(msg)
            | HtsError::NotSupported(msg)
            | HtsError::InvalidRequest(msg)
            | HtsError::VsInvalid(msg)
            | HtsError::Conflict(msg)
            | HtsError::PreconditionFailed(msg)
            | HtsError::TooCostly(msg)
            | HtsError::Busy(msg)
            | HtsError::UnknownModifier(_, msg) => msg,
        }
    }

    /// Writes the withheld message of a server fault to the log at `error`.
    ///
    /// Does nothing for the other variants. The event is recorded inside the
    /// current request span, which names the method and path.
    pub fn log_server_fault(&self) {
        if self.is_server_fault() {
            tracing::error!(error = %self, "HTS request failed with a server fault");
        }
    }

    /// The `too-costly` error for an expansion of `total` codes over `limit`.
    ///
    /// `subject` names what was expanded (`"ValueSet expansion"`,
    /// `"Implicit ValueSet expansion"`). The limit in force is
    /// `HTS_MAX_EXPANSION_SIZE` unless the request moved it with the
    /// `X-TOO-COSTLY-THRESHOLD` header, which can raise it no further than
    /// `HTS_MAX_EXPANSION_SIZE_CEILING`, so the message names both settings.
    pub fn expansion_too_costly(subject: &str, total: impl std::fmt::Display, limit: u32) -> Self {
        HtsError::TooCostly(format!(
            "{subject} contains {total} codes which exceeds the server limit of {limit} \
             (HTS_MAX_EXPANSION_SIZE; the X-TOO-COSTLY-THRESHOLD header can move it \
             for one request, up to HTS_MAX_EXPANSION_SIZE_CEILING)"
        ))
    }
}

/// The OperationOutcome for [`HtsError::UnknownModifier`], in the shape the
/// tx-ecosystem IG's `modifiers` and `implicit-rules` suites expect: issue
/// code `business-rule`, the message id, the path of the element as
/// `location` and `expression`, and a tx-issue-type coding only where
/// [`crate::modifiers::Refusal::tx_issue_type`] has one.
pub(crate) fn unknown_modifier_outcome(
    refusal: &crate::modifiers::Refusal,
    message: &str,
) -> serde_json::Value {
    let mut details = json!({ "text": message });
    if let Some(code) = refusal.tx_issue_type() {
        details["coding"] = json!([{
            "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
            "code": code,
        }]);
    }
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "extension": [{
                "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
                "valueString": refusal.message_id(),
            }],
            "severity": "error",
            "code": "business-rule",
            "details": details,
            "diagnostics": message,
            "location": [refusal.path],
            "expression": [refusal.path],
        }]
    })
}

/// Converts an [`HtsError`] into an Axum HTTP response.
///
/// The response body is always a FHIR `OperationOutcome` JSON object with a
/// single issue entry whose `diagnostics` field carries
/// [`HtsError::client_message`]. A server fault is logged here.
/// [`HtsError::TooCostly`] is handled first because it has a distinct FHIR
/// issue code (`too-costly`) and HTTP status (422) that differ from the
/// generic 500 path.
impl IntoResponse for HtsError {
    fn into_response(self) -> Response {
        // `TooCostly` has its own tuple so we can't borrow `self` for the
        // diagnostics string in the same `match`; handle it separately.
        if let HtsError::TooCostly(ref msg) = self {
            // The IG `big/expand-no-limit-outcome` fixture expects:
            //   - `extension` with `operationoutcome-message-id` =
            //     `VALUESET_TOO_COSTLY` (optional for tx.fhir.org)
            //   - `details.text` only (no `details.coding`)
            //   - `diagnostics` carrying the same message (optional in fixture)
            // Other servers (e.g. tx.fhir.org) don't emit the message-id
            // extension, but the IG marks it `$optional$ : "!tx.fhir.org"` so
            // including it is fine for everyone else.
            let body = json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "extension": [{
                        "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
                        "valueString": "VALUESET_TOO_COSTLY",
                    }],
                    "severity": "error",
                    "code": "too-costly",
                    "details": {
                        "text": msg,
                    },
                    "diagnostics": msg,
                }]
            });
            return (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response();
        }
        if let HtsError::UnknownModifier(ref refusal, ref msg) = self {
            let body = unknown_modifier_outcome(refusal, msg);
            return (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response();
        }

        self.log_server_fault();
        let diagnostics = self.client_message();
        let retry_after = matches!(self, HtsError::Busy(_));

        // (status, FHIR-issue-code, tx-issue-type)
        // The FHIR issue `code` and the `tx-issue-type` coding are usually
        // identical, but VsInvalid splits them: FHIR code stays `invalid`
        // (preserving the HTTP-level meaning) while tx-issue-type signals
        // `vs-invalid` so the IG validator can route the failure to a
        // ValueSet-definition diagnostic.
        let (status, code, tx_issue_type) = match &self {
            HtsError::NotFound(_) => (StatusCode::NOT_FOUND, "not-found", "not-found"),
            HtsError::Gone(_) => (StatusCode::GONE, "deleted", "not-found"),
            HtsError::NotSupported(_) => (
                StatusCode::NOT_IMPLEMENTED,
                "not-supported",
                "not-supported",
            ),
            HtsError::InvalidRequest(_) => (StatusCode::BAD_REQUEST, "invalid", "invalid"),
            HtsError::VsInvalid(_) => (StatusCode::BAD_REQUEST, "invalid", "vs-invalid"),
            HtsError::Internal(_) | HtsError::StorageError(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "exception", "exception")
            }
            HtsError::Conflict(_) => (StatusCode::CONFLICT, "conflict", "conflict"),
            HtsError::PreconditionFailed(_) => {
                (StatusCode::PRECONDITION_FAILED, "conflict", "conflict")
            }
            HtsError::TooCostly(_) | HtsError::UnknownModifier(..) => {
                unreachable!("handled above")
            }
            HtsError::Busy(_) => (StatusCode::SERVICE_UNAVAILABLE, "throttled", "throttled"),
        };

        // The HL7 IG validator's TxTesterScrubbers strips OperationOutcome.issue
        // entries that have `diagnostics` but no `details` — every such issue
        // disappears from comparison. The IG fixtures additionally expect a
        // tx-issue-type coding inside details.
        let body = json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": code,
                "details": {
                    "coding": [{
                        "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                        "code": tx_issue_type,
                    }],
                    "text": diagnostics,
                },
                "diagnostics": diagnostics,
            }]
        });

        let mut response = (status, Json(body)).into_response();
        if retry_after {
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(BUSY_RETRY_AFTER_SECS));
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[tokio::test]
    async fn busy_is_a_503_with_retry_after_and_a_throttled_outcome() {
        let response = HtsError::Busy("too many expansions".into()).into_response();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("5")
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        let outcome: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");
        assert_eq!(outcome["resourceType"], "OperationOutcome");
        assert_eq!(outcome["issue"][0]["code"], "throttled");
        assert_eq!(outcome["issue"][0]["diagnostics"], "too many expansions");
    }

    async fn outcome(error: HtsError) -> (StatusCode, Value) {
        let response = error.into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn server_faults_answer_the_fixed_message() {
        for error in [
            HtsError::StorageError(
                "Pool error: timed out waiting for connection: unable to open database file \
                 /var/lib/hts/terminology.db"
                    .into(),
            ),
            HtsError::StorageError(
                "error connecting to server: password authentication failed for user \"hts\""
                    .into(),
            ),
            HtsError::Internal("JSON serialization failed: key must be a string".into()),
        ] {
            let (status, body) = outcome(error).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            let issue = &body["issue"][0];
            assert_eq!(issue["severity"], "error");
            assert_eq!(issue["code"], "exception");
            assert_eq!(issue["details"]["coding"][0]["code"], "exception");
            assert_eq!(issue["details"]["text"], SERVER_FAULT_MESSAGE);
            assert_eq!(issue["diagnostics"], SERVER_FAULT_MESSAGE);
            let text = body.to_string();
            for leaked in ["Pool error", "terminology.db", "password", "serialization"] {
                assert!(!text.contains(leaked), "{leaked} reached the response");
            }
        }
    }

    #[tokio::test]
    async fn client_errors_keep_their_own_message() {
        for (error, status, code) in [
            (
                HtsError::NotFound("CodeSystem/missing".into()),
                StatusCode::NOT_FOUND,
                "not-found",
            ),
            (
                HtsError::Gone("CodeSystem/example/_history/2".into()),
                StatusCode::GONE,
                "deleted",
            ),
            (
                HtsError::NotSupported("post-coordination".into()),
                StatusCode::NOT_IMPLEMENTED,
                "not-supported",
            ),
            (
                HtsError::InvalidRequest("missing 'code'".into()),
                StatusCode::BAD_REQUEST,
                "invalid",
            ),
            (
                HtsError::VsInvalid("filter has no value".into()),
                StatusCode::BAD_REQUEST,
                "invalid",
            ),
            (
                HtsError::Conflict("resource changed".into()),
                StatusCode::CONFLICT,
                "conflict",
            ),
            (
                HtsError::PreconditionFailed("version mismatch".into()),
                StatusCode::PRECONDITION_FAILED,
                "conflict",
            ),
            (
                HtsError::TooCostly("too many codes".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
                "too-costly",
            ),
        ] {
            let message = error.client_message().to_string();
            assert!(!error.is_server_fault());
            let (got, body) = outcome(error).await;
            assert_eq!(got, status);
            assert_eq!(body["issue"][0]["code"], code);
            assert_eq!(body["issue"][0]["diagnostics"], message.as_str());
            assert_eq!(body["issue"][0]["details"]["text"], message.as_str());
            assert_ne!(message, SERVER_FAULT_MESSAGE);
        }
    }

    #[test]
    fn client_message_withholds_only_server_faults() {
        let storage = HtsError::StorageError("connection lost".into());
        assert!(storage.is_server_fault());
        assert_eq!(storage.client_message(), SERVER_FAULT_MESSAGE);
        assert_eq!(storage.to_string(), "Storage error: connection lost");

        let internal = HtsError::Internal("unexpected failure".into());
        assert!(internal.is_server_fault());
        assert_eq!(internal.client_message(), SERVER_FAULT_MESSAGE);
        assert_eq!(internal.to_string(), "Internal error: unexpected failure");

        assert_eq!(
            HtsError::InvalidRequest("missing 'code'".into()).client_message(),
            "missing 'code'"
        );
    }
}
