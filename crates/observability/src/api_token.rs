//! Optional shared bearer token for a standalone server that has no other
//! caller authentication (#3144).
//!
//! A server that is given a token answers `401` to every request that does not
//! carry `Authorization: Bearer <token>`, except on the paths it leaves open.
//! A server given no token, or an empty one, is open as before.

use std::fmt;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use http::{HeaderMap, HeaderValue, StatusCode, header};

const UNAUTHORIZED_BODY: &str = r#"{"resourceType":"OperationOutcome","issue":[{"severity":"error","code":"login","details":{"text":"this server needs Authorization: Bearer with its API token"}}]}"#;

/// The configured token. `Debug` does not print it.
#[derive(Clone)]
pub struct ApiToken(Arc<str>);

impl fmt::Debug for ApiToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiToken(<redacted>)")
    }
}

impl ApiToken {
    /// The token in `value`, or `None` when it is unset or blank. Surrounding
    /// whitespace, such as the newline of a mounted secret, is not part of it.
    pub fn from_config(value: Option<&str>) -> Option<Self> {
        let value = value.map(str::trim).filter(|v| !v.is_empty())?;
        Some(Self(Arc::from(value)))
    }

    /// Whether `headers` carry `Authorization: Bearer <token>` with this token.
    pub fn admits(&self, headers: &HeaderMap) -> bool {
        bearer(headers).is_some_and(|presented| fixed_time_eq(self.0.as_bytes(), presented))
    }
}

fn bearer(headers: &HeaderMap) -> Option<&[u8]> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token.as_bytes())
}

/// Compares in a time that depends only on the length of `expected`, so the
/// content of the token does not leak through timing.
fn fixed_time_eq(expected: &[u8], presented: &[u8]) -> bool {
    let mut diff = expected.len() ^ presented.len();
    for (i, byte) in expected.iter().enumerate() {
        diff |= usize::from(byte ^ presented.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

/// Middleware: answers `401` with `WWW-Authenticate: Bearer` and an
/// OperationOutcome to a request without the token, unless its path is one of
/// `open_paths`.
///
/// ```rust,ignore
/// let router = match ApiToken::from_config(config.api_token.as_deref()) {
///     Some(token) => router.layer(axum::middleware::from_fn(move |request, next| {
///         api_token::require(token.clone(), &["/health"], request, next)
///     })),
///     None => router,
/// };
/// ```
pub async fn require(
    token: ApiToken,
    open_paths: &'static [&'static str],
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if open_paths.iter().any(|open| *open == path) || token.admits(request.headers()) {
        return next.run(request).await;
    }
    unauthorized()
}

fn unauthorized() -> Response {
    let mut response = Response::new(Body::from(UNAUTHORIZED_BODY));
    *response.status_mut() = StatusCode::UNAUTHORIZED;
    let headers = response.headers_mut();
    headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/fhir+json"),
    );
    response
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
        assert!(ApiToken::from_config(Some(" \n")).is_none());
    }

    #[test]
    fn only_the_bearer_token_itself_is_admitted() {
        let token = ApiToken::from_config(Some("s3cret\n")).unwrap();
        assert!(token.admits(&auth("Bearer s3cret")));
        assert!(token.admits(&auth("bearer  s3cret ")));
        assert!(!token.admits(&auth("Bearer s3cre")));
        assert!(!token.admits(&auth("Bearer s3cretX")));
        assert!(!token.admits(&auth("Bearer S3CRET")));
        assert!(!token.admits(&auth("Basic s3cret")));
        assert!(!token.admits(&auth("Bearer ")));
        assert!(!token.admits(&auth("s3cret")));
        assert!(!token.admits(&HeaderMap::new()));
    }

    #[test]
    fn debug_does_not_print_the_token() {
        let token = ApiToken::from_config(Some("TOKEN-SECRET")).unwrap();
        assert!(!format!("{token:?}").contains("SECRET"));
    }

    #[test]
    fn fixed_time_eq_compares_whole_values() {
        assert!(fixed_time_eq(b"abc", b"abc"));
        assert!(!fixed_time_eq(b"abc", b"abd"));
        assert!(!fixed_time_eq(b"abc", b"ab"));
        assert!(!fixed_time_eq(b"abc", b"abcd"));
        assert!(!fixed_time_eq(b"abc", b""));
    }
}
