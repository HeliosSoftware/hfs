use std::collections::HashMap;
use std::time::Duration;

use jsonwebtoken::DecodingKey;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::config::redact_url;
use crate::error::AuthError;
use crate::response_body::{ReadError, read_limited};

/// Largest JWKS document read, in bytes. A larger one fails the fetch.
const MAX_JWKS_BYTES: u64 = 1024 * 1024;

/// Response from a JWKS endpoint.
pub struct JwksResponse {
    /// Decoding keys indexed by key ID (`kid`).
    pub keys: HashMap<String, DecodingKey>,
    /// Cache duration parsed from HTTP `Cache-Control: max-age=N`.
    pub max_age: Option<Duration>,
}

/// A single JWK from a JWKS endpoint.
#[derive(Debug, Deserialize)]
struct Jwk {
    kid: Option<String>,
    kty: String,
    #[serde(rename = "use")]
    key_use: Option<String>,
    #[allow(dead_code)]
    alg: Option<String>,
    // RSA fields
    n: Option<String>,
    e: Option<String>,
    // EC fields
    crv: Option<String>,
    x: Option<String>,
    y: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwksDocument {
    keys: Vec<Jwk>,
}

/// Fetches and parses JWKS documents from HTTP endpoints.
#[derive(Clone)]
pub struct JwksFetcher {
    client: reqwest::Client,
}

impl JwksFetcher {
    /// Create a new JWKS fetcher with a shared HTTP client.
    ///
    /// The client follows no redirect: a 3xx from the JWKS endpoint fails the
    /// fetch, so signing keys are read only from the configured URL.
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .expect("Failed to build HTTP client");
        Self { client }
    }

    /// Fetch and parse a JWKS document from the given URL.
    ///
    /// A document larger than 1 MiB fails the fetch and is not read past that
    /// size.
    pub async fn fetch(&self, url: &str) -> Result<JwksResponse, AuthError> {
        debug!(url = %redact_url(url), "Fetching JWKS");

        let response = self
            .client
            .get(url)
            .send()
            .await
            // `without_url`: reqwest's error text would repeat the URL whole (#2149).
            .map_err(|e| {
                AuthError::JwksFetchError(format!("HTTP request failed: {}", e.without_url()))
            })?;

        if !response.status().is_success() {
            return Err(AuthError::JwksFetchError(format!(
                "JWKS endpoint returned status {}",
                response.status()
            )));
        }

        // Parse Cache-Control max-age
        let max_age = response
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_max_age);

        let body = read_limited(response, MAX_JWKS_BYTES).await.map_err(|e| {
            AuthError::JwksFetchError(match e {
                ReadError::TooLarge { limit } => {
                    format!("JWKS document is larger than the {limit}-byte limit")
                }
                ReadError::Transfer(e) => {
                    format!("Failed to read JWKS document: {}", e.without_url())
                }
            })
        })?;
        let doc: JwksDocument = serde_json::from_slice(&body)
            .map_err(|e| AuthError::JwksFetchError(format!("Failed to parse JWKS JSON: {e}")))?;

        let mut keys = HashMap::new();
        for jwk in doc.keys {
            // Only include signing keys (use=sig or unspecified)
            if let Some(ref key_use) = jwk.key_use {
                if key_use != "sig" {
                    continue;
                }
            }

            let kid = match jwk.kid {
                Some(ref kid) => kid.clone(),
                None => {
                    warn!("Skipping JWK without kid");
                    continue;
                }
            };

            match build_decoding_key(&jwk) {
                Ok(key) => {
                    debug!(kid = %kid, kty = %jwk.kty, "Loaded JWK");
                    keys.insert(kid, key);
                }
                Err(e) => {
                    warn!(kid = %kid, error = %e, "Failed to parse JWK, skipping");
                }
            }
        }

        debug!(key_count = keys.len(), "JWKS fetch complete");
        Ok(JwksResponse { keys, max_age })
    }
}

impl Default for JwksFetcher {
    fn default() -> Self {
        Self::new()
    }
}

fn build_decoding_key(jwk: &Jwk) -> Result<DecodingKey, AuthError> {
    match jwk.kty.as_str() {
        "RSA" => {
            let n = jwk
                .n
                .as_ref()
                .ok_or_else(|| AuthError::JwksFetchError("RSA JWK missing 'n'".to_string()))?;
            let e = jwk
                .e
                .as_ref()
                .ok_or_else(|| AuthError::JwksFetchError("RSA JWK missing 'e'".to_string()))?;
            DecodingKey::from_rsa_components(n, e)
                .map_err(|e| AuthError::JwksFetchError(format!("Invalid RSA key: {}", e)))
        }
        "EC" => {
            let x = jwk
                .x
                .as_ref()
                .ok_or_else(|| AuthError::JwksFetchError("EC JWK missing 'x'".to_string()))?;
            let y = jwk
                .y
                .as_ref()
                .ok_or_else(|| AuthError::JwksFetchError("EC JWK missing 'y'".to_string()))?;
            let crv = jwk.crv.as_deref().unwrap_or("P-256");
            DecodingKey::from_ec_components(x, y).map_err(|e| {
                AuthError::JwksFetchError(format!("Invalid EC key (crv={}): {}", crv, e))
            })
        }
        other => Err(AuthError::JwksFetchError(format!(
            "Unsupported key type: {}",
            other
        ))),
    }
}

/// Parse `max-age=N` from a Cache-Control header value.
fn parse_max_age(cache_control: &str) -> Option<Duration> {
    for directive in cache_control.split(',') {
        let directive = directive.trim();
        if let Some(val) = directive.strip_prefix("max-age=") {
            if let Ok(secs) = val.trim().parse::<u64>() {
                return Some(Duration::from_secs(secs));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_max_age() {
        assert_eq!(
            parse_max_age("max-age=3600"),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(
            parse_max_age("public, max-age=86400, must-revalidate"),
            Some(Duration::from_secs(86400))
        );
        assert_eq!(parse_max_age("no-cache"), None);
        assert_eq!(parse_max_age(""), None);
    }

    fn fetch_error(result: Result<JwksResponse, AuthError>) -> String {
        match result {
            Err(AuthError::JwksFetchError(message)) => message,
            Err(unexpected) => panic!("expected JwksFetchError, got {unexpected:?}"),
            Ok(_) => panic!("the fetch succeeded"),
        }
    }

    #[tokio::test]
    async fn a_document_declared_above_the_limit_fails_the_fetch() {
        use crate::response_body::test_support::padded;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let limit = MAX_JWKS_BYTES as usize;
        for (length, accepted) in [(limit, true), (limit + 1, false)] {
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    padded(&serde_json::json!({"keys": []}), length),
                    "application/json",
                ))
                .mount(&server)
                .await;

            let result = JwksFetcher::new()
                .fetch(&format!("{}/jwks", server.uri()))
                .await;

            if accepted {
                assert!(result.is_ok(), "a document at the limit is read");
            } else {
                let message = fetch_error(result);
                assert!(
                    message.contains(&format!("larger than the {limit}-byte limit")),
                    "{message}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_streamed_document_is_dropped_once_it_passes_the_limit() {
        use crate::response_body::test_support::chunked_body_server;

        const STREAMED_BODY_BYTES: usize = 32 * 1024 * 1024;
        let (uri, served) = chunked_body_server("200 OK", STREAMED_BODY_BYTES).await;

        let message = fetch_error(JwksFetcher::new().fetch(&format!("{uri}/jwks")).await);

        assert!(
            message.contains(&format!("larger than the {MAX_JWKS_BYTES}-byte limit")),
            "{message}"
        );
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [301u16, 302, 307, 308] {
            let other = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"keys": []})),
                )
                .mount(&other)
                .await;
            let location = format!("{}/jwks", other.uri());
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(
                    ResponseTemplate::new(status).insert_header("Location", location.as_str()),
                )
                .mount(&server)
                .await;

            let result = JwksFetcher::new()
                .fetch(&format!("{}/jwks", server.uri()))
                .await;

            match result {
                Err(AuthError::JwksFetchError(message)) => {
                    assert!(message.contains(&status.to_string()), "{message}");
                }
                Err(unexpected) => panic!("expected JwksFetchError, got {unexpected:?}"),
                Ok(_) => panic!("a {status} was followed"),
            }
            assert_eq!(
                other.received_requests().await.unwrap().len(),
                0,
                "a {status} reached the redirect target"
            );
        }
    }
}
