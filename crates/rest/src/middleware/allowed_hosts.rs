//! Refusal of requests addressed to a host name the server does not answer to.
//!
//! The check itself is [`helios_observability::allowed_hosts`], shared with
//! the other Helios servers; that module describes what it stops and how a
//! request is judged. This module binds it to the HFS settings and to the
//! body HFS answers a refusal with.
//!
//! The allow-list comes from `HFS_ALLOWED_HOSTS` (comma-separated names, `*`
//! for no check). Left empty, the check is in force only when
//! `HFS_SERVER_HOST` is a loopback address, and is off for any other bind.
//! Whenever it is in force, the loopback names (`localhost`, names under
//! `.localhost`, `127.0.0.0/8`, `[::1]`, `[::ffff:127.0.0.1]`) and the host of
//! `HFS_BASE_URL` are allowed as well.

use axum::Router;
use axum::extract::Request;
use axum::http::header;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use helios_observability::allowed_hosts as shared;

use crate::config::ServerConfig;

/// The host names requests may be addressed to, or no restriction.
#[derive(Debug, Clone)]
pub struct AllowedHosts(shared::AllowedHosts);

impl AllowedHosts {
    /// The allow-list `HFS_ALLOWED_HOSTS`, `HFS_SERVER_HOST` and
    /// `HFS_BASE_URL` describe.
    pub fn from_config(config: &ServerConfig) -> Self {
        Self::new(&config.host, &config.allowed_hosts, Some(&config.base_url))
    }

    /// Builds the allow-list from the bind host, the configured list and the
    /// public base URL.
    ///
    /// `*` anywhere in `allowed_hosts` lifts the restriction. An empty list
    /// restricts a loopback `bind_host` to the loopback names and the host of
    /// `base_url`, and leaves any other bind unrestricted.
    pub fn new(bind_host: &str, allowed_hosts: &str, base_url: Option<&str>) -> Self {
        Self(shared::AllowedHosts::new(
            bind_host,
            allowed_hosts,
            base_url,
        ))
    }

    /// Whether any host name is refused.
    pub fn is_enforced(&self) -> bool {
        self.0.is_enforced()
    }

    /// Whether a request addressed to `host` (a `Host` header value, with or
    /// without a port) is accepted.
    pub fn allows(&self, host: &str) -> bool {
        self.0.allows(host)
    }
}

fn refusal(reason: shared::Refusal) -> Response {
    let (code, diagnostics) = match reason {
        shared::Refusal::DuplicateHost => {
            ("invalid", "the request carries more than one Host header")
        }
        shared::Refusal::UnknownHost => (
            "forbidden",
            "the request names a host this server does not answer to; list the host in HFS_ALLOWED_HOSTS to allow it",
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
pub async fn refuse_unknown_hosts(allowed: AllowedHosts, request: Request, next: Next) -> Response {
    shared::refuse_unknown_hosts(allowed.0, refusal, request, next).await
}

/// Wraps every route of `router` in [`refuse_unknown_hosts`].
pub fn guard(router: Router, allowed: AllowedHosts) -> Router {
    shared::guard(router, allowed.0, refusal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configured_base_url_host_is_answered_on_a_loopback_bind() {
        let config = ServerConfig {
            base_url: "https://fhir.example/base".to_string(),
            ..ServerConfig::default()
        };
        let allowed = AllowedHosts::from_config(&config);
        assert!(allowed.is_enforced());
        assert!(allowed.allows("FHIR.example:443"));
        assert!(allowed.allows("localhost:8080"));
        assert!(!allowed.allows("rebind.attacker.example:8080"));
    }
}
