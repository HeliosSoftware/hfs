//! Optional shared bearer token for the routes that change HTS content
//! (#2878).
//!
//! When `HTS_API_TOKEN` is set, a request that writes needs
//! `Authorization: Bearer <token>`: every `PUT`, `DELETE` and `PATCH`, and
//! the `POST`s that create a resource, import a Bundle (`/import` and the
//! UI's `/ui/hts/import`) or maintain a closure table (`$closure`, at
//! `/$closure` and `/ConceptMap/$closure`: the tables are kept by the
//! server). Reads and the other operations sent by `POST` stay open, the
//! `POST /` batch included, as they store nothing. Without the token, or with
//! an empty one, nothing changes.

use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

/// The configured token, kept only as its SHA-256 digest.
#[derive(Clone)]
pub(crate) struct ApiToken([u8; 32]);

impl ApiToken {
    /// The token of `HTS_API_TOKEN`, or `None` when it is unset or blank.
    pub(crate) fn from_config(value: Option<&str>) -> Option<Self> {
        let value = value.map(str::trim).filter(|v| !v.is_empty())?;
        Some(Self(Sha256::digest(value.as_bytes()).into()))
    }

    /// Whether `headers` carry `Authorization: Bearer <token>` with this
    /// token. The digests are compared in constant time, so neither the
    /// content nor the length of the token leaks through timing.
    fn admits(&self, headers: &HeaderMap) -> bool {
        let Some(presented) = bearer(headers) else {
            return false;
        };
        let digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        digest
            .iter()
            .zip(self.0.iter())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

/// Whether `method` on `path` changes what HTS stores.
pub(crate) fn needs_token(method: &Method, path: &str) -> bool {
    match *method {
        Method::PUT | Method::DELETE | Method::PATCH => true,
        Method::POST => matches!(
            path.trim_end_matches('/'),
            "/import"
                | "/CodeSystem"
                | "/ValueSet"
                | "/ConceptMap"
                | "/$closure"
                | "/ConceptMap/$closure"
                | "/ui/hts/import"
        ),
        _ => false,
    }
}

/// Middleware: answers `401` to a write that does not carry the token.
pub(crate) async fn require_for_writes(token: ApiToken, request: Request, next: Next) -> Response {
    if needs_token(request.method(), request.uri().path()) && !token.admits(request.headers()) {
        return unauthorized();
    }
    next.run(request).await
}

fn unauthorized() -> Response {
    let body = serde_json::json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "login",
            "diagnostics": "this request changes terminology content and needs Authorization: Bearer with the token set in HTS_API_TOKEN"
        }]
    });
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer")),
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            ),
        ],
        body.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(value: &'static str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert(header::AUTHORIZATION, HeaderValue::from_static(value));
        map
    }

    #[test]
    fn a_blank_token_is_not_configured() {
        assert!(ApiToken::from_config(None).is_none());
        assert!(ApiToken::from_config(Some("")).is_none());
        assert!(ApiToken::from_config(Some("  ")).is_none());
    }

    #[test]
    fn only_the_bearer_token_itself_is_admitted() {
        let token = ApiToken::from_config(Some("s3cret\n")).unwrap();
        assert!(token.admits(&auth("Bearer s3cret")));
        assert!(token.admits(&auth("bearer  s3cret ")));
        assert!(!token.admits(&auth("Bearer s3cre")));
        assert!(!token.admits(&auth("Bearer s3cretX")));
        assert!(!token.admits(&auth("Basic s3cret")));
        assert!(!token.admits(&auth("Bearer ")));
        assert!(!token.admits(&auth("s3cret")));
        assert!(!token.admits(&HeaderMap::new()));
    }

    #[test]
    fn writes_need_the_token_and_reads_do_not() {
        for (method, path) in [
            (Method::POST, "/import"),
            (Method::POST, "/CodeSystem"),
            (Method::POST, "/ValueSet/"),
            (Method::POST, "/ConceptMap"),
            (Method::POST, "/$closure"),
            (Method::POST, "/ConceptMap/$closure"),
            (Method::POST, "/ConceptMap/$closure/"),
            (Method::POST, "/ui/hts/import"),
            (Method::PUT, "/CodeSystem/x"),
            (Method::DELETE, "/ValueSet/x"),
            (Method::PATCH, "/ConceptMap/x"),
        ] {
            assert!(needs_token(&method, path), "{method} {path}");
        }
        for (method, path) in [
            (Method::POST, "/"),
            (Method::POST, "/ValueSet/$expand"),
            (Method::POST, "/CodeSystem/$validate-code"),
            (Method::POST, "/ValueSet/$batch-validate-code"),
            (Method::POST, "/CodeSystem/$batch-validate-code"),
            (Method::POST, "/ConceptMap/$translate"),
            (Method::GET, "/CodeSystem"),
            (Method::GET, "/ui/hts/import"),
            (Method::GET, "/metrics"),
            (Method::OPTIONS, "/CodeSystem/x"),
        ] {
            assert!(!needs_token(&method, path), "{method} {path}");
        }
    }
}
