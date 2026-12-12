//! Refusal of requests addressed to a host name the server does not answer to.
//!
//! The check itself is [`helios_observability::allowed_hosts`], shared with
//! the other Helios servers; that module describes what it stops and how a
//! request is judged. This module binds it to the HTS settings and to the
//! body HTS answers a refusal with.
//!
//! The allow-list comes from `HTS_ALLOWED_HOSTS` (comma-separated names, `*`
//! for no check). Left empty, the check is in force only when
//! `HTS_SERVER_HOST` is a loopback address, and is off for any other bind.
//! Whenever it is in force, the loopback names (`localhost`, names under
//! `.localhost`, `127.0.0.0/8`, `[::1]`, `[::ffff:127.0.0.1]`) are allowed as
//! well.

use axum::extract::Request;
use axum::http::header;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use helios_observability::allowed_hosts::{self as shared, AllowedHosts};

/// Builds the allow-list from `HTS_SERVER_HOST` and `HTS_ALLOWED_HOSTS`.
pub(crate) fn from_settings(bind_host: &str, allowed_hosts: &str) -> AllowedHosts {
    AllowedHosts::new(bind_host, allowed_hosts, None)
}

fn refusal(reason: shared::Refusal) -> Response {
    let (code, diagnostics) = match reason {
        shared::Refusal::DuplicateHost => {
            ("invalid", "the request carries more than one Host header")
        }
        shared::Refusal::UnknownHost => (
            "forbidden",
            "the request names a host this server does not answer to; list the host in HTS_ALLOWED_HOSTS to allow it",
        ),
    };
    let body = serde_json::json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": code,
            "diagnostics": diagnostics
        }]
    });
    (
        reason.status(),
        [(header::CONTENT_TYPE, "application/fhir+json")],
        body.to_string(),
    )
        .into_response()
}

/// Middleware: refuses a request with more than one `Host` header, or one
/// addressed to a host outside `allowed`.
pub(crate) async fn refuse_unknown_hosts(
    allowed: AllowedHosts,
    request: Request,
    next: Next,
) -> Response {
    shared::refuse_unknown_hosts(allowed, refusal, request, next).await
}
