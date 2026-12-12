//! Redirects answered to the bulk-submit outbound OAuth client.
//!
//! The token POST carries the signed client assertion, so a redirect from
//! the token endpoint is never followed. A redirect of the metadata GET is
//! followed only to an origin mapped to the submission's tenant
//! (`HFS_BULK_SUBMIT_PROVIDER_TENANTS`). Every test runs with private
//! networks allowed and no trusted list, the configuration in which the
//! HTTP client used to follow any redirect.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    http::{StatusCode, header},
    routing::{get, post},
};
use helios_persistence::TenantId;
use helios_persistence::core::{FileTokenError, FileTokenProvider};
use helios_rest::bulk_submit_oauth::{
    JwtClientCredentialsTokenProvider, ProviderClients, ProviderTenants, TrustedProviders,
};
use serde_json::json;

// Test-only PKCS#8 P-384 private key (ES384). Not used anywhere else.
const TEST_ES384_PKCS8: &str = "-----BEGIN PRIVATE KEY-----
MIG2AgEAMBAGByqGSM49AgEGBSuBBAAiBIGeMIGbAgEBBDDh4/zIrHrW0+fKypcL
B1a8x4n3Dvci3RzRNgH6YJqqmtBwLd3Irnx9daxwlD/5U7ahZANiAAQKn/bdkrzR
KkRi8EMcS3BFQ2HtRQlxzLdjZjos4eQkZZUpoZt3tOWMUR4rWAvE8g9Rh5Ro9UUE
JR3ki5aX+jyNPExMQbJF0j0KlaKh5y8MEV6vq8GaqVmsrabIn7CeLUA=
-----END PRIVATE KEY-----
";

/// The requests a mock server received.
type Seen = Arc<Mutex<Vec<String>>>;

fn seen_by(seen: &Seen) -> Vec<String> {
    seen.lock().unwrap().clone()
}

fn tenant() -> TenantId {
    TenantId::new("t")
}

/// A provider that may reach the loopback mocks and present its identity at
/// `origins` for [`tenant`].
fn provider(origins: &[&str]) -> Arc<JwtClientCredentialsTokenProvider> {
    JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "client-1",
        TEST_ES384_PKCS8,
        "ES384",
        TrustedProviders::default().allowing_private_networks(true),
        ProviderTenants::parse(origins.iter().map(|origin| format!("{origin}=t")))
            .expect("test origins parse"),
        ProviderClients::default(),
    )
    .expect("parse ES384 key")
}

/// Binds an ephemeral loopback port and returns the listener with its origin.
async fn bind() -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (listener, origin)
}

fn serve(listener: tokio::net::TcpListener, app: Router) {
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
}

/// An authorization server that records what it receives: metadata naming
/// its own `/token`, and a token endpoint issuing `token`.
async fn spawn_idp(token: &'static str) -> (String, Seen) {
    let (listener, origin) = bind().await;
    let seen = Seen::default();
    let app = Router::new()
        .route(
            "/.well-known/smart-configuration",
            get({
                let seen = seen.clone();
                let endpoint = format!("{origin}/token");
                move || {
                    seen.lock().unwrap().push("GET metadata".to_string());
                    async move { Json(json!({ "token_endpoint": endpoint })) }
                }
            }),
        )
        .route(
            "/token",
            post({
                let seen = seen.clone();
                move |body: String| {
                    let assertion = if body.contains("client_assertion=") {
                        " with a client assertion"
                    } else {
                        ""
                    };
                    seen.lock().unwrap().push(format!("POST /token{assertion}"));
                    async move { Json(json!({ "access_token": token, "expires_in": 300 })) }
                }
            }),
        );
    serve(listener, app);
    (origin, seen)
}

/// A server whose metadata names its own `/token`, which answers `status`
/// with a `Location` built from the server's origin by `location`. Returns
/// its origin and the token requests it received.
async fn spawn_redirecting_token_endpoint(
    status: StatusCode,
    location: impl Fn(&str) -> String,
) -> (String, Seen) {
    let (listener, origin) = bind().await;
    let seen = Seen::default();
    let location = location(&origin);
    let app = Router::new()
        .route(
            "/.well-known/smart-configuration",
            get({
                let endpoint = format!("{origin}/token");
                move || async move { Json(json!({ "token_endpoint": endpoint })) }
            }),
        )
        .route(
            "/token",
            post({
                let seen = seen.clone();
                move || {
                    seen.lock().unwrap().push("POST /token".to_string());
                    async move { (status, [(header::LOCATION, location)]) }
                }
            }),
        )
        .route(
            "/token-elsewhere",
            post({
                let seen = seen.clone();
                move || {
                    seen.lock()
                        .unwrap()
                        .push("POST /token-elsewhere".to_string());
                    async move { Json(json!({ "access_token": "moved", "expires_in": 300 })) }
                }
            }),
        );
    serve(listener, app);
    (origin, seen)
}

/// A server whose `/metadata` answers `302` with a `Location` built from the
/// server's origin by `location`.
async fn spawn_redirecting_metadata(location: impl Fn(&str) -> String) -> (String, Seen) {
    let (listener, origin) = bind().await;
    let seen = Seen::default();
    let location = location(&origin);
    let app = Router::new().route(
        "/metadata",
        get({
            let seen = seen.clone();
            move || {
                seen.lock().unwrap().push("GET /metadata".to_string());
                async move { (StatusCode::FOUND, [(header::LOCATION, location)]) }
            }
        }),
    );
    serve(listener, app);
    (origin, seen)
}

async fn token_from(
    provider: &JwtClientCredentialsTokenProvider,
    metadata_url: String,
    destination_origin: &str,
) -> Result<String, FileTokenError> {
    provider
        .token(
            &tenant(),
            None,
            &[metadata_url],
            "system/*.rs",
            &format!("{destination_origin}/bulk/manifest.json"),
        )
        .await
}

#[tokio::test]
async fn a_token_endpoint_redirect_to_an_unmapped_origin_is_not_followed() {
    for status in [
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
        StatusCode::FOUND,
    ] {
        let (elsewhere, elsewhere_seen) = spawn_idp("elsewhere").await;
        let target = format!("{elsewhere}/token");
        let (mapped, mapped_seen) =
            spawn_redirecting_token_endpoint(status, move |_| target.clone()).await;

        let err = token_from(
            &provider(&[&mapped]),
            format!("{mapped}/.well-known/smart-configuration"),
            &mapped,
        )
        .await
        .expect_err("the redirect is not followed");

        assert!(
            matches!(&err, FileTokenError::Unavailable(reason) if reason.contains("redirect")),
            "{status}: {err:?}"
        );
        assert_eq!(seen_by(&mapped_seen), ["POST /token"], "{status}");
        assert_eq!(
            seen_by(&elsewhere_seen),
            Vec::<String>::new(),
            "{status}: the unmapped origin received nothing"
        );
    }
}

#[tokio::test]
async fn a_token_endpoint_redirect_is_not_followed_to_a_mapped_origin_either() {
    let (other, other_seen) = spawn_idp("other").await;
    let target = format!("{other}/token");
    let (mapped, _) =
        spawn_redirecting_token_endpoint(StatusCode::TEMPORARY_REDIRECT, move |_| target.clone())
            .await;

    let err = token_from(
        &provider(&[&mapped, &other]),
        format!("{mapped}/.well-known/smart-configuration"),
        &mapped,
    )
    .await
    .expect_err("the redirect is not followed");

    assert!(
        matches!(&err, FileTokenError::Unavailable(reason) if reason.contains("redirect")),
        "{err:?}"
    );
    assert_eq!(seen_by(&other_seen), Vec::<String>::new());
}

#[tokio::test]
async fn a_token_endpoint_redirect_within_its_origin_is_not_followed() {
    let (mapped, seen) =
        spawn_redirecting_token_endpoint(StatusCode::PERMANENT_REDIRECT, |origin| {
            format!("{origin}/token-elsewhere")
        })
        .await;

    let err = token_from(
        &provider(&[&mapped]),
        format!("{mapped}/.well-known/smart-configuration"),
        &mapped,
    )
    .await
    .expect_err("the redirect is not followed");

    assert!(
        matches!(&err, FileTokenError::Unavailable(reason) if reason.contains("HTTP 308")),
        "{err:?}"
    );
    assert_eq!(seen_by(&seen), ["POST /token"]);
}

#[tokio::test]
async fn a_metadata_redirect_to_an_unmapped_origin_is_not_followed() {
    let (elsewhere, elsewhere_seen) = spawn_idp("elsewhere").await;
    let target = format!("{elsewhere}/.well-known/smart-configuration");
    let (mapped, mapped_seen) = spawn_redirecting_metadata(move |_| target.clone()).await;

    let err = token_from(&provider(&[&mapped]), format!("{mapped}/metadata"), &mapped)
        .await
        .expect_err("the redirect is not followed");

    assert_eq!(
        err,
        FileTokenError::UnboundProvider {
            origin: elsewhere.clone(),
            tenant: "t".to_string(),
        }
    );
    assert_eq!(seen_by(&mapped_seen), ["GET /metadata"]);
    assert_eq!(
        seen_by(&elsewhere_seen),
        Vec::<String>::new(),
        "neither the metadata nor a client assertion was requested there"
    );
}

#[tokio::test]
async fn a_metadata_redirect_to_an_origin_mapped_to_the_tenant_is_followed() {
    let (idp, idp_seen) = spawn_idp("tok").await;
    let target = format!("{idp}/.well-known/smart-configuration");
    let (front, _) = spawn_redirecting_metadata(move |_| target.clone()).await;

    let token = token_from(
        &provider(&[&front, &idp]),
        format!("{front}/metadata"),
        &idp,
    )
    .await;

    assert_eq!(token.as_deref(), Ok("tok"));
    assert_eq!(
        seen_by(&idp_seen),
        ["GET metadata", "POST /token with a client assertion"]
    );
}

#[tokio::test]
async fn a_relative_metadata_redirect_within_the_origin_is_followed() {
    let (listener, origin) = bind().await;
    let app = Router::new()
        .route(
            "/metadata",
            get(|| async {
                (
                    StatusCode::MOVED_PERMANENTLY,
                    [(header::LOCATION, "/.well-known/smart-configuration")],
                )
            }),
        )
        .route(
            "/.well-known/smart-configuration",
            get({
                let endpoint = format!("{origin}/token");
                move || async move { Json(json!({ "token_endpoint": endpoint })) }
            }),
        )
        .route(
            "/token",
            post(|| async { Json(json!({ "access_token": "tok", "expires_in": 300 })) }),
        );
    serve(listener, app);

    let token = token_from(&provider(&[&origin]), format!("{origin}/metadata"), &origin).await;

    assert_eq!(token.as_deref(), Ok("tok"));
}

#[tokio::test]
async fn a_metadata_redirect_loop_is_given_up() {
    let (mapped, seen) = spawn_redirecting_metadata(|origin| format!("{origin}/metadata")).await;

    let err = token_from(&provider(&[&mapped]), format!("{mapped}/metadata"), &mapped)
        .await
        .expect_err("the loop ends");

    assert!(
        matches!(&err, FileTokenError::Unavailable(reason) if reason.contains("redirected more than 10 times")),
        "{err:?}"
    );
    assert_eq!(seen_by(&seen).len(), 11, "the first request and ten hops");
}

#[tokio::test]
async fn a_metadata_redirect_out_of_the_mapped_path_is_not_followed() {
    let (listener, origin) = bind().await;
    let seen = Seen::default();
    let app = Router::new()
        .route(
            "/org-a/metadata",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "/org-b/.well-known/smart-configuration")],
                )
            }),
        )
        .route(
            "/org-b/.well-known/smart-configuration",
            get({
                let seen = seen.clone();
                let endpoint = format!("{origin}/org-b/token");
                move || {
                    seen.lock().unwrap().push("GET org-b metadata".to_string());
                    async move { Json(json!({ "token_endpoint": endpoint })) }
                }
            }),
        );
    serve(listener, app);

    // Only the `/org-a` part of the origin is mapped to the tenant.
    let mapped = format!("{origin}/org-a");
    let err = token_from(&provider(&[&mapped]), format!("{mapped}/metadata"), &mapped)
        .await
        .expect_err("the redirect is not followed");

    assert_eq!(
        err,
        FileTokenError::UnboundProvider {
            origin: origin.clone(),
            tenant: "t".to_string(),
        }
    );
    assert_eq!(
        seen_by(&seen),
        Vec::<String>::new(),
        "the metadata outside the mapped path was not requested"
    );
}
