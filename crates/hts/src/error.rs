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
//! | [`ParameterNotSupported`] | 400 | `not-supported` | `not-supported` |
//! | [`InvalidRequest`] | 400 | `invalid` | `invalid` |
//! | [`InvalidData`] | 400 | `invalid` | `invalid-data` |
//! | [`VsInvalid`] | 400 | `invalid` | `vs-invalid` |
//! | [`Internal`] | 500 | `exception` | `exception` |
//! | [`StorageError`] | 500 | `exception` | `exception` |
//! | [`Conflict`] | 409 | `conflict` | `conflict` |
//! | [`PreconditionFailed`] | 412 | `conflict` | `conflict` |
//! | [`TooCostly`] | 422 | `too-costly` | `too-costly` |
//! | [`CircularReference`] | 422 | `processing` | `vs-invalid` |
//! | [`Busy`] | 503 | `throttled` | `throttled` |
//! | [`UnknownModifier`] | 422 | `business-rule` | `vs-invalid` (ValueSet modifier extension) or none |
//! | [`StoredExpansionRefused`] | 400 | `not-supported` | `vs-invalid` |
//! | [`VersionError`] | 400 | `exception` | `version-error` |
//!
//! [`NotFound`]: HtsError::NotFound
//! [`Gone`]: HtsError::Gone
//! [`NotSupported`]: HtsError::NotSupported
//! [`ParameterNotSupported`]: HtsError::ParameterNotSupported
//! [`InvalidRequest`]: HtsError::InvalidRequest
//! [`InvalidData`]: HtsError::InvalidData
//! [`VsInvalid`]: HtsError::VsInvalid
//! [`Internal`]: HtsError::Internal
//! [`StorageError`]: HtsError::StorageError
//! [`Conflict`]: HtsError::Conflict
//! [`PreconditionFailed`]: HtsError::PreconditionFailed
//! [`TooCostly`]: HtsError::TooCostly
//! [`CircularReference`]: HtsError::CircularReference
//! [`Busy`]: HtsError::Busy
//! [`UnknownModifier`]: HtsError::UnknownModifier
//! [`StoredExpansionRefused`]: HtsError::StoredExpansionRefused
//! [`VersionError`]: HtsError::VersionError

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

    /// The request uses a parameter that the FHIR version this server speaks
    /// does not define for the operation (`reverse` on an R5
    /// `ConceptMap/$translate`). The request is at fault, not the server, so
    /// unlike [`HtsError::NotSupported`] this maps to HTTP 400; the FHIR
    /// issue code is `not-supported` all the same.
    #[error("Parameter not supported: {0}")]
    ParameterNotSupported(String),

    /// The request body or parameters are malformed, missing required fields,
    /// or violate FHIR operation constraints.  Maps to HTTP 400.
    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    /// The request is well formed but does not carry the data the operation
    /// works on — for example a `$validate-code` with no `code`, `coding` or
    /// `codeableConcept`.  Maps to HTTP 400 with FHIR issue code `invalid`
    /// and a `tx-issue-type=invalid-data` coding.
    #[error("Invalid data: {0}")]
    InvalidData(String),

    /// A ValueSet definition is itself invalid — for example a compose filter
    /// that omits the required `value`, names an unknown operator, or supplies
    /// a regular expression that fails to compile.  Maps to HTTP 400 with FHIR
    /// issue code `invalid` and a `tx-issue-type=vs-invalid` coding so the
    /// HL7 tx-ecosystem fixtures can distinguish ValueSet-definition errors
    /// from other 400-class request problems.
    #[error("Invalid ValueSet: {0}")]
    VsInvalid(String),

    /// The value sets a ValueSet definition imports or excludes refer back to
    /// one of themselves, so there is nothing to expand or validate against.
    /// The message names the references in the order they were followed.
    /// Maps to HTTP 422 with FHIR issue code `processing`, a
    /// `tx-issue-type=vs-invalid` coding and the message id
    /// `VALUESET_CIRCULAR_REFERENCE`.
    #[error("Circular ValueSet reference: {0}")]
    CircularReference(String),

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

    /// A ValueSet can only be answered from the expansion stored in it
    /// (`ValueSet.expansion`), and that expansion was not made the way this
    /// request asks: another display language, a property or designation it
    /// does not have, another code system version, or only part of an
    /// expansion. Maps to HTTP 400 with FHIR issue code `not-supported`, a
    /// `tx-issue-type=vs-invalid` coding and `message_id` as the
    /// `operationoutcome-message-id` extension.
    #[error("{message}")]
    StoredExpansionRefused {
        /// One of the `VALUESET_STORED_EXPANSION_*` message ids.
        message_id: &'static str,
        /// The text of the issue.
        message: String,
    },

    /// The code system versions the request asks for cannot be honoured: two
    /// different versions of one code system named as its default
    /// (`system-version`) or as its override (`force-system-version`), or an
    /// expansion made from a version that `check-system-version` does not
    /// allow. Maps to HTTP 400 with FHIR issue code `exception`, a
    /// `tx-issue-type=version-error` coding and `message_id` as the
    /// `operationoutcome-message-id` extension.
    #[error("{message}")]
    VersionError {
        /// The message id of the tx-ecosystem IG (`SYSTEM_VERSION_MULTIPLE_*`,
        /// `VALUESET_VERSION_CHECK`).
        message_id: &'static str,
        /// The text of the issue.
        message: String,
    },
}

/// The text a response carries in place of the message of an
/// [`HtsError::Internal`] or [`HtsError::StorageError`].
pub const SERVER_FAULT_MESSAGE: &str = "The server could not complete the request because of an internal error. \
     The detail was written to the server log.";

/// The `Retry-After` value, in seconds, sent with [`HtsError::Busy`].
pub const BUSY_RETRY_AFTER_SECS: u64 = 5;

impl HtsError {
    /// The error for value set references that come back to one of
    /// themselves. `chain` is the references in the order they were followed,
    /// ending with the one that was met a second time.
    pub fn circular_reference<S: AsRef<str>>(chain: &[S]) -> Self {
        let chain: Vec<&str> = chain.iter().map(AsRef::as_ref).collect();
        HtsError::CircularReference(format!(
            "Cyclic reference detected between ValueSets: [{}]",
            chain.join(", ")
        ))
    }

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
            | HtsError::ParameterNotSupported(msg)
            | HtsError::InvalidRequest(msg)
            | HtsError::InvalidData(msg)
            | HtsError::VsInvalid(msg)
            | HtsError::CircularReference(msg)
            | HtsError::Conflict(msg)
            | HtsError::PreconditionFailed(msg)
            | HtsError::TooCostly(msg)
            | HtsError::Busy(msg)
            | HtsError::UnknownModifier(_, msg) => msg,
            HtsError::StoredExpansionRefused { message, .. }
            | HtsError::VersionError { message, .. } => message,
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
    let mut issue = json!({
        "extension": [{
            "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
            "valueString": refusal.message_id(),
        }],
        "severity": "error",
        "code": refusal.issue_code(),
        "details": details,
        "diagnostics": message,
    });
    // A finding about the resource as a whole has no element to point at.
    if !refusal.path.is_empty() {
        issue["location"] = json!([refusal.path]);
        issue["expression"] = json!([refusal.path]);
    }
    json!({ "resourceType": "OperationOutcome", "issue": [issue] })
}

impl HtsError {
    /// The HTTP status this error is answered with.
    pub fn status_code(&self) -> StatusCode {
        match self {
            HtsError::NotFound(_) => StatusCode::NOT_FOUND,
            HtsError::Gone(_) => StatusCode::GONE,
            HtsError::NotSupported(_) => StatusCode::NOT_IMPLEMENTED,
            HtsError::InvalidRequest(_)
            | HtsError::ParameterNotSupported(_)
            | HtsError::InvalidData(_)
            | HtsError::VsInvalid(_)
            | HtsError::StoredExpansionRefused { .. }
            | HtsError::VersionError { .. } => StatusCode::BAD_REQUEST,
            HtsError::Internal(_) | HtsError::StorageError(_) => StatusCode::INTERNAL_SERVER_ERROR,
            HtsError::Conflict(_) => StatusCode::CONFLICT,
            HtsError::PreconditionFailed(_) => StatusCode::PRECONDITION_FAILED,
            HtsError::TooCostly(_)
            | HtsError::UnknownModifier(..)
            | HtsError::CircularReference(_) => StatusCode::UNPROCESSABLE_ENTITY,
            HtsError::Busy(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    /// The FHIR `OperationOutcome` this error is answered with: the body of
    /// the HTTP response, and what an operation that answers several requests
    /// in one response (`$batch-validate-code`) puts in the place of the one
    /// that failed.
    ///
    /// The single issue carries [`HtsError::client_message`] in `details.text`
    /// and `diagnostics`. Nothing is logged here.
    pub fn operation_outcome(&self) -> serde_json::Value {
        if let HtsError::TooCostly(msg) = self {
            // The tx-ecosystem IG asks for a `tx-issue-type` coding on
            // every issue (`too-costly` here), and names the message
            // `VALUESET_TOO_COSTLY`.
            return json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "extension": [{
                        "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
                        "valueString": "VALUESET_TOO_COSTLY",
                    }],
                    "severity": "error",
                    "code": "too-costly",
                    "details": {
                        "coding": [{
                            "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                            "code": "too-costly",
                        }],
                        "text": msg,
                    },
                    "diagnostics": msg,
                }]
            });
        }
        if let HtsError::UnknownModifier(refusal, msg) = self {
            return unknown_modifier_outcome(refusal, msg);
        }
        if let HtsError::CircularReference(msg) = self {
            return json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "extension": [{
                        "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
                        "valueString": "VALUESET_CIRCULAR_REFERENCE",
                    }],
                    "severity": "error",
                    "code": "processing",
                    "details": {
                        "coding": [{
                            "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                            "code": "vs-invalid",
                        }],
                        "text": msg,
                    },
                    "diagnostics": msg,
                }]
            });
        }

        if let HtsError::StoredExpansionRefused {
            message_id,
            message,
        } = self
        {
            return json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "extension": [{
                        "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
                        "valueString": message_id,
                    }],
                    "severity": "error",
                    "code": "not-supported",
                    "details": {
                        "coding": [{
                            "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                            "code": "vs-invalid",
                        }],
                        "text": message,
                    },
                }]
            });
        }

        if let HtsError::VersionError {
            message_id,
            message,
        } = self
        {
            return json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "extension": [{
                        "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
                        "valueString": message_id,
                    }],
                    "severity": "error",
                    "code": "exception",
                    "details": {
                        "coding": [{
                            "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                            "code": "version-error",
                        }],
                        "text": message,
                    },
                }]
            });
        }

        let diagnostics = self.client_message();

        // (FHIR-issue-code, tx-issue-type)
        // The FHIR issue `code` and the `tx-issue-type` coding are usually
        // identical, but VsInvalid and InvalidData split them: FHIR code
        // stays `invalid` (preserving the HTTP-level meaning) while
        // tx-issue-type says what is invalid, so the IG validator can route
        // the failure to the right diagnostic.
        let (code, tx_issue_type) = match self {
            HtsError::NotFound(_) => ("not-found", "not-found"),
            HtsError::Gone(_) => ("deleted", "not-found"),
            HtsError::NotSupported(_) | HtsError::ParameterNotSupported(_) => {
                ("not-supported", "not-supported")
            }
            HtsError::InvalidRequest(_) => ("invalid", "invalid"),
            HtsError::InvalidData(_) => ("invalid", "invalid-data"),
            HtsError::VsInvalid(_) => ("invalid", "vs-invalid"),
            HtsError::Internal(_) | HtsError::StorageError(_) => ("exception", "exception"),
            HtsError::Conflict(_) | HtsError::PreconditionFailed(_) => ("conflict", "conflict"),
            HtsError::TooCostly(_)
            | HtsError::UnknownModifier(..)
            | HtsError::CircularReference(_)
            | HtsError::StoredExpansionRefused { .. }
            | HtsError::VersionError { .. } => {
                unreachable!("handled above")
            }
            HtsError::Busy(_) => ("throttled", "throttled"),
        };

        // The HL7 IG validator's TxTesterScrubbers strips OperationOutcome.issue
        // entries that have `diagnostics` but no `details` — every such issue
        // disappears from comparison. The IG fixtures additionally expect a
        // tx-issue-type coding inside details.
        json!({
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
        })
    }
}

/// Converts an [`HtsError`] into an Axum HTTP response.
///
/// The response body is [`HtsError::operation_outcome`] and the status is
/// [`HtsError::status_code`]. A server fault is logged here, and
/// [`HtsError::Busy`] is answered with a `Retry-After` header.
impl IntoResponse for HtsError {
    fn into_response(self) -> Response {
        self.log_server_fault();
        let mut response = (self.status_code(), Json(self.operation_outcome())).into_response();
        if matches!(self, HtsError::Busy(_)) {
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

    #[test]
    fn too_costly_names_itself_in_the_tx_issue_type_as_well() {
        let error = HtsError::TooCostly("more than 3500 codes".into());
        assert_eq!(error.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let outcome = error.operation_outcome();
        let issue = &outcome["issue"][0];
        assert_eq!(issue["code"], "too-costly");
        assert_eq!(
            issue["details"]["coding"][0],
            serde_json::json!({
                "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                "code": "too-costly",
            })
        );
        assert_eq!(issue["details"]["text"], "more than 3500 codes");
    }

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
