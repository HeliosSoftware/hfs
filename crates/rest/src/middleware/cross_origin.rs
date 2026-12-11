//! Refusal of writes that a page on another origin sends to a server with
//! authentication off.
//!
//! With authentication off nothing identifies the caller, and a browser
//! sends a `POST` with no `Content-Type` from any page without a preflight.
//! CORS defaults to `*` with the write methods allowed, so a preflighted
//! `PUT`, `PATCH` or `DELETE` from any page is admitted too. Any site a user
//! visits could therefore write to a server that user's browser can reach,
//! an intranet or `localhost` one included.
//!
//! A state-changing request is refused with `403` when the browser says it
//! came from another origin ([`helios_auth::is_cross_origin`]):
//! `Sec-Fetch-Site` other than `same-origin` or `none`, or, without that
//! header, an `Origin` that names neither the request's `Host` nor the
//! server's public base URL. An origin listed in `HFS_CORS_ORIGINS`
//! (anything but `*`) is the operator's choice and stays allowed. A request
//! without `Sec-Fetch-Site` and `Origin` did not come from a browser page
//! and is not affected, nor is any read, the read operations sent by `POST`
//! included.
//!
//! FHIR defines two operations for `GET` that are not reads: the Bulk Data
//! kick-off (`$export`) creates a job, and `$get-ws-binding-token` issues a
//! token against a per-subscription limit. The `Prefer` header the kick-off
//! needs forces a preflight, but the default CORS configuration answers that
//! preflight for any origin. Both are refused like a write (#3663).
//!
//! A refusal is logged at `warn` and, when audit is on and the path is not
//! excluded from it, recorded as an AuditEvent with outcome `8` that carries
//! the request's `Origin` and `Sec-Fetch-Site` (#3476).

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

use tracing::warn;

use crate::config::ServerConfig;

/// The final path segments of the `POST` routes that only read: search by
/// `POST` and the operations that return data without storing any.
const READ_POST_SEGMENTS: &[&str] = &[
    "_search",
    "$everything",
    "$meta",
    "$nl-search",
    "$sql-run",
    "$validate",
];

/// The final path segments of the `GET` routes that change state: the Bulk
/// Data kick-off and the WebSocket binding-token operation. A `GET` route
/// that stores, deletes or starts something belongs here.
const STATE_CHANGING_GET_SEGMENTS: &[&str] = &["$export", "$get-ws-binding-token"];

/// What the cross-origin write check needs from the server configuration.
#[derive(Clone)]
pub struct CrossOriginState {
    allowed_origins: Arc<Vec<String>>,
    public_base_url: Arc<str>,
    audit: Option<Arc<helios_audit::AuditMiddlewareState>>,
}

impl CrossOriginState {
    /// The explicitly listed origins of `HFS_CORS_ORIGINS`, normalised to
    /// lowercase with no trailing `/`, and the public base URL. `*`, or CORS
    /// off, lists no origin.
    pub fn from_config(config: &ServerConfig) -> Self {
        let allowed_origins = if !config.enable_cors || config.cors_origins.trim() == "*" {
            Vec::new()
        } else {
            config
                .cors_origins
                .split(',')
                .map(normalise_origin)
                .filter(|origin| !origin.is_empty() && origin != "*")
                .collect()
        };
        Self {
            allowed_origins: Arc::new(allowed_origins),
            public_base_url: Arc::from(config.base_url.as_str()),
            audit: None,
        }
    }

    /// Records each refusal through `audit`, when audit is on.
    pub fn with_audit(mut self, audit: Option<Arc<helios_audit::AuditMiddlewareState>>) -> Self {
        self.audit = audit;
        self
    }

    fn lists(&self, origin: &str) -> bool {
        let origin = normalise_origin(origin);
        self.allowed_origins.contains(&origin)
    }
}

fn normalise_origin(origin: &str) -> String {
    origin.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Whether `method` on `path` can change what the server stores. Every
/// method that is not safe, except a `POST` to a search or read operation,
/// and a `GET` or `HEAD` to one of [`STATE_CHANGING_GET_SEGMENTS`]. The path
/// may carry a tenant prefix: only its last segment is read.
pub(crate) fn is_state_changing(method: &Method, path: &str) -> bool {
    let last_segment = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if *method == Method::GET || *method == Method::HEAD {
        return STATE_CHANGING_GET_SEGMENTS.contains(&last_segment);
    }
    if method.is_safe() {
        return false;
    }
    if *method != Method::POST {
        return true;
    }
    !READ_POST_SEGMENTS.contains(&last_segment)
}

/// Whether the browser says this request came from another origin that is
/// not listed.
pub(crate) fn is_foreign(headers: &HeaderMap, state: &CrossOriginState) -> bool {
    let listed = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|origin| state.lists(origin));
    !listed && helios_auth::is_cross_origin(headers, &state.public_base_url)
}

/// Middleware: answers `403` with an OperationOutcome to a state-changing
/// request [`is_foreign`] judges foreign, before any handler runs.
pub async fn refuse_foreign_writes(
    State(state): State<CrossOriginState>,
    request: Request,
    next: Next,
) -> Response {
    if is_state_changing(request.method(), request.uri().path())
        && is_foreign(request.headers(), &state)
    {
        let origin = helios_auth::RequestOrigin::from_headers(request.headers());
        let path = request.uri().path();
        let method = request.method().as_str();
        warn!(
            path = %path,
            method = %method,
            origin = origin.origin.as_deref().unwrap_or(""),
            sec_fetch_site = origin.sec_fetch_site.as_deref().unwrap_or(""),
            "Write refused: cross-origin request while authentication is off"
        );
        if let Some(audit) = &state.audit
            && !audit.exclusion_filter.is_excluded(path, method)
        {
            crate::audit::record_cross_origin_refusal(
                audit.sink.as_ref(),
                &audit.config.source_observer,
                &origin,
                None,
            )
            .await;
        }
        let body = serde_json::json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": "forbidden",
                "diagnostics": "a write from another origin is refused while authentication is off; list the origin in HFS_CORS_ORIGINS to allow it"
            }]
        });
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "application/fhir+json")],
            body.to_string(),
        )
            .into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    }

    fn state(enable_cors: bool, cors_origins: &str, base_url: &str) -> CrossOriginState {
        CrossOriginState::from_config(&ServerConfig {
            enable_cors,
            cors_origins: cors_origins.to_string(),
            base_url: base_url.to_string(),
            ..ServerConfig::for_testing()
        })
    }

    #[test]
    fn every_unsafe_method_is_state_changing_except_the_read_posts() {
        for (method, path) in [
            (Method::POST, "/"),
            (Method::POST, "/Patient"),
            (Method::POST, "/Patient/"),
            (Method::POST, "/acme/Patient"),
            (Method::POST, "/$bulk-submit"),
            (Method::POST, "/$reindex"),
            (Method::POST, "/$export"),
            (Method::POST, "/$sql-export"),
            (Method::POST, "/Patient/$purge"),
            (Method::POST, "/Patient/1/$meta-add"),
            (Method::POST, "/Patient/1/$meta-delete"),
            (Method::POST, "/admin/tenants"),
            (Method::PUT, "/Patient/1"),
            (Method::PUT, "/Patient/_search"),
            (Method::PATCH, "/Patient/1"),
            (Method::DELETE, "/Patient/1"),
            (Method::DELETE, "/Patient/1/$purge"),
            (Method::GET, "/$export"),
            (Method::GET, "/Patient/$export"),
            (Method::GET, "/Group/1/$export"),
            (Method::GET, "/acme/$export"),
            (Method::GET, "/acme/Group/1/$export/"),
            (Method::HEAD, "/$export"),
            (Method::GET, "/Subscription/1/$get-ws-binding-token"),
            (Method::HEAD, "/acme/Subscription/1/$get-ws-binding-token"),
        ] {
            assert!(is_state_changing(&method, path), "{method} {path}");
        }
        for (method, path) in [
            (Method::POST, "/_search"),
            (Method::POST, "/Patient/_search"),
            (Method::POST, "/Patient/_search/"),
            (Method::POST, "/acme/Patient/_search"),
            (Method::POST, "/Patient/$validate"),
            (Method::POST, "/Patient/1/$validate"),
            (Method::POST, "/Patient/1/$meta"),
            (Method::POST, "/Patient/1/$everything"),
            (Method::POST, "/$nl-search"),
            (Method::POST, "/$sql-run"),
            (Method::GET, "/Patient"),
            (Method::HEAD, "/Patient/1"),
            (Method::OPTIONS, "/Patient/1"),
            (Method::OPTIONS, "/$export"),
            (Method::GET, "/export-status/1"),
            (Method::GET, "/export-file/1/0"),
            (Method::GET, "/Subscription/1/$status"),
            (Method::GET, "/Subscription/1/$events"),
            (Method::GET, "/$sql-run"),
            (Method::GET, "/Patient/1/$everything"),
            (Method::GET, "/Patient/1/$validate"),
            (Method::GET, "/Patient/1/$meta"),
        ] {
            assert!(!is_state_changing(&method, path), "{method} {path}");
        }
    }

    #[test]
    fn a_foreign_origin_is_refused_unless_it_is_this_origin() {
        let none = state(true, "*", "http://localhost:8080");
        assert!(is_foreign(
            &headers(&[("sec-fetch-site", "cross-site")]),
            &none
        ));
        assert!(is_foreign(
            &headers(&[("sec-fetch-site", "same-site")]),
            &none
        ));
        assert!(!is_foreign(
            &headers(&[("sec-fetch-site", "same-origin")]),
            &none
        ));
        assert!(!is_foreign(&headers(&[("sec-fetch-site", "none")]), &none));
        assert!(is_foreign(
            &headers(&[("origin", "https://evil.example"), ("host", "hfs.example")]),
            &none
        ));
        assert!(is_foreign(
            &headers(&[("origin", "null"), ("host", "hfs.example")]),
            &none
        ));
        assert!(!is_foreign(
            &headers(&[("origin", "https://hfs.example"), ("host", "hfs.example")]),
            &none
        ));
        assert!(!is_foreign(&headers(&[]), &none));
        assert!(!is_foreign(&headers(&[("host", "hfs.example")]), &none));
    }

    #[test]
    fn the_public_base_url_is_this_origin_behind_a_proxy() {
        let proxied = state(true, "*", "https://fhir.example.org");
        assert!(!is_foreign(
            &headers(&[
                ("origin", "https://fhir.example.org"),
                ("host", "hfs.internal:8080")
            ]),
            &proxied
        ));
        assert!(is_foreign(
            &headers(&[
                ("origin", "https://other.example.org"),
                ("host", "hfs.internal:8080")
            ]),
            &proxied
        ));
    }

    #[test]
    fn only_explicitly_listed_origins_are_allowed() {
        let listed = state(
            true,
            "https://app.example/, https://b.example",
            "http://localhost:8080",
        );
        assert!(!is_foreign(
            &headers(&[
                ("origin", "https://APP.example"),
                ("sec-fetch-site", "cross-site")
            ]),
            &listed
        ));
        assert!(!is_foreign(
            &headers(&[("origin", "https://b.example"), ("host", "hfs.example")]),
            &listed
        ));
        assert!(is_foreign(
            &headers(&[
                ("origin", "https://evil.example"),
                ("sec-fetch-site", "cross-site")
            ]),
            &listed
        ));

        assert!(
            state(true, "*", "http://localhost:8080")
                .allowed_origins
                .is_empty()
        );
        assert!(
            !state(true, "https://app.example, *", "http://localhost:8080")
                .allowed_origins
                .iter()
                .any(|origin| origin == "*")
        );
        assert!(
            state(false, "https://app.example", "http://localhost:8080")
                .allowed_origins
                .is_empty()
        );
    }
}
