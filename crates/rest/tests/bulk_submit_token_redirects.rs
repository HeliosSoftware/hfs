//! Redirects of `$bulk-submit` manifest and file fetches that carry the
//! outbound token (#3733).
//!
//! The HTTP client keeps the `Authorization` header on a same-origin
//! redirect, so a provider location mapped by path
//! (`HFS_BULK_SUBMIT_PROVIDER_TENANTS=https://ehr.example/org-b=t`) could
//! redirect a token-bearing request to a path on the same origin that is not
//! mapped to the tenant. The fetcher now follows those redirects itself and
//! asks the token source again for each same-origin hop, so the mapping
//! applies to every URL that receives the token; a hop to another origin is
//! sent without it. Every test runs with private networks allowed and no
//! trusted list.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::Request,
    http::header,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use helios_persistence::TenantId;
use helios_persistence::core::{FileTokenProvider, SubmitInputFetcher};
use helios_rest::bulk_submit_fetcher::HttpSubmitInputFetcher;
use helios_rest::bulk_submit_oauth::{
    JwtClientCredentialsTokenProvider, ProviderClients, ProviderTenants, TrustedProviders,
};
use serde_json::json;
use tokio::io::AsyncReadExt;

// Test-only PKCS#8 P-384 private key (ES384), the one
// `bulk_submit_oauth_redirects.rs` uses. It protects nothing.
const TEST_ES384_PKCS8: &str = "-----BEGIN PRIVATE KEY-----
MIG2AgEAMBAGByqGSM49AgEGBSuBBAAiBIGeMIGbAgEBBDDh4/zIrHrW0+fKypcL
B1a8x4n3Dvci3RzRNgH6YJqqmtBwLd3Irnx9daxwlD/5U7ahZANiAAQKn/bdkrzR
KkRi8EMcS3BFQ2HtRQlxzLdjZjos4eQkZZUpoZt3tOWMUR4rWAvE8g9Rh5Ro9UUE
JR3ki5aX+jyNPExMQbJF0j0KlaKh5y8MEV6vq8GaqVmsrabIn7CeLUA=
-----END PRIVATE KEY-----
";

const PATIENT: &str = "{\"resourceType\":\"Patient\",\"id\":\"p1\"}\n";

/// Each request a mock received: its path and whether it carried a bearer
/// token.
type Seen = Arc<Mutex<Vec<(String, bool)>>>;

fn tenant() -> TenantId {
    TenantId::new("t")
}

async fn bind() -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (listener, origin)
}

/// Serves `app`, recording every request in the returned [`Seen`].
fn serve(listener: tokio::net::TcpListener, app: Router) -> Seen {
    let seen = Seen::default();
    let recorded = seen.clone();
    let app = app.layer(axum::middleware::from_fn(
        move |request: Request, next: axum::middleware::Next| {
            let bearer = request
                .headers()
                .get(header::AUTHORIZATION)
                .is_some_and(|value| value.as_bytes().starts_with(b"Bearer "));
            recorded
                .lock()
                .unwrap()
                .push((request.uri().path().to_string(), bearer));
            next.run(request)
        },
    ));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    seen
}

fn ndjson() -> Response {
    ([(header::CONTENT_TYPE, "application/fhir+ndjson")], PATIENT).into_response()
}

/// A Data Provider on one origin: an authorization server under `/oauth`,
/// and under `/org-b` a file, a file that redirects within `/org-b`, a file
/// that redirects to `/org-a`, a manifest that redirects to `/org-a`, and a
/// file that redirects to `elsewhere`. `/org-a` serves the file and the
/// manifest.
async fn spawn_provider(elsewhere: &str) -> (String, Seen) {
    let (listener, origin) = bind().await;
    let metadata = json!({ "token_endpoint": format!("{origin}/oauth/token") });
    let manifest = json!({
        "transactionTime": "2026-01-01T00:00:00Z",
        "request": format!("{origin}/org-a/$export"),
        "requiresAccessToken": true,
        "output": [{"type": "Patient", "url": format!("{origin}/org-a/Patient.ndjson")}],
        "error": []
    });
    let elsewhere = format!("{elsewhere}/Patient.ndjson");
    let app = Router::new()
        .route(
            "/oauth/.well-known/smart-configuration",
            get(move || {
                let metadata = metadata.clone();
                async move { Json(metadata) }
            }),
        )
        .route(
            "/oauth/token",
            post(|| async { Json(json!({ "access_token": "tok", "expires_in": 300 })) }),
        )
        .route("/org-b/Patient.ndjson", get(|| async { ndjson() }))
        .route(
            "/org-b/moved.ndjson",
            get(|| async { Redirect::temporary("/org-b/Patient.ndjson") }),
        )
        .route(
            "/org-b/to-org-a.ndjson",
            get(|| async { Redirect::to("/org-a/Patient.ndjson") }),
        )
        .route(
            "/org-b/manifest.json",
            get(|| async { Redirect::temporary("/org-a/manifest.json") }),
        )
        .route(
            "/org-b/elsewhere.ndjson",
            get(move || {
                let elsewhere = elsewhere.clone();
                async move { Redirect::temporary(&elsewhere) }
            }),
        )
        .route("/org-a/Patient.ndjson", get(|| async { ndjson() }))
        .route(
            "/org-a/manifest.json",
            get(move || {
                let manifest = manifest.clone();
                async move { Json(manifest) }
            }),
        );
    let seen = serve(listener, app);
    (origin, seen)
}

/// Another origin serving the file to anyone.
async fn spawn_storage() -> (String, Seen) {
    let (listener, origin) = bind().await;
    let app = Router::new().route("/Patient.ndjson", get(|| async { ndjson() }));
    let seen = serve(listener, app);
    (origin, seen)
}

/// A fetcher whose token source maps `/oauth` and `/org-b` of `origin` to
/// [`tenant`], and `/org-a` to no tenant.
fn fetcher(origin: &str) -> HttpSubmitInputFetcher {
    let trusted = TrustedProviders::default().allowing_private_networks(true);
    let tokens = JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "hfs-client",
        TEST_ES384_PKCS8,
        "ES384",
        trusted.clone(),
        ProviderTenants::parse([format!("{origin}/oauth=t"), format!("{origin}/org-b=t")])
            .expect("tenants parse"),
        ProviderClients::default(),
    )
    .expect("parse ES384 key");
    HttpSubmitInputFetcher::new(
        Some(tokens as Arc<dyn FileTokenProvider>),
        "system/*.rs".to_string(),
    )
    .with_trusted_providers(trusted)
}

fn metadata_urls(origin: &str) -> Vec<String> {
    vec![format!("{origin}/oauth/.well-known/smart-configuration")]
}

/// Opens `path` on `origin` with a token, returning the body or the error.
async fn open(
    fetcher: &HttpSubmitInputFetcher,
    origin: &str,
    path: &str,
) -> Result<String, String> {
    let (mut reader, _) = fetcher
        .open_file_stream(
            &tenant(),
            None,
            &format!("{origin}{path}"),
            &[],
            true,
            &metadata_urls(origin),
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
    let mut body = String::new();
    reader
        .read_to_string(&mut body)
        .await
        .map_err(|e| e.to_string())?;
    Ok(body)
}

fn org_a_requests(seen: &Seen) -> Vec<(String, bool)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.starts_with("/org-a"))
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_file_redirect_to_a_path_not_mapped_to_the_tenant_is_not_followed() {
    let (storage, _) = spawn_storage().await;
    let (origin, seen) = spawn_provider(&storage).await;
    let fetcher = fetcher(&origin);

    let err = open(&fetcher, &origin, "/org-b/to-org-a.ndjson")
        .await
        .expect_err("the redirect to /org-a is refused");
    assert!(err.contains("HFS_BULK_SUBMIT_PROVIDER_TENANTS"), "{err}");
    assert!(
        org_a_requests(&seen).is_empty(),
        "nothing under /org-a is requested: {:?}",
        org_a_requests(&seen)
    );
}

#[tokio::test]
async fn a_manifest_redirect_to_a_path_not_mapped_to_the_tenant_is_not_followed() {
    let (storage, _) = spawn_storage().await;
    let (origin, seen) = spawn_provider(&storage).await;
    let fetcher = fetcher(&origin);

    let err = fetcher
        .fetch_manifest(
            &tenant(),
            None,
            &format!("{origin}/org-b/manifest.json"),
            &[],
            &metadata_urls(&origin),
            None,
        )
        .await
        .expect_err("the redirect to /org-a is refused")
        .to_string();
    assert!(err.contains("HFS_BULK_SUBMIT_PROVIDER_TENANTS"), "{err}");
    assert!(
        org_a_requests(&seen).is_empty(),
        "{:?}",
        org_a_requests(&seen)
    );
}

#[tokio::test]
async fn the_size_probe_does_not_follow_a_redirect_with_the_token() {
    let (storage, _) = spawn_storage().await;
    let (origin, seen) = spawn_provider(&storage).await;
    let fetcher = fetcher(&origin);

    let size = fetcher
        .file_size(
            &tenant(),
            None,
            &format!("{origin}/org-b/to-org-a.ndjson"),
            &[],
            true,
            &metadata_urls(&origin),
        )
        .await
        .expect("the probe is best-effort");
    assert_eq!(size, None);
    assert!(
        org_a_requests(&seen).is_empty(),
        "{:?}",
        org_a_requests(&seen)
    );
}

#[tokio::test]
async fn a_file_redirect_within_the_mapped_path_is_followed_with_the_token() {
    let (storage, _) = spawn_storage().await;
    let (origin, seen) = spawn_provider(&storage).await;
    let fetcher = fetcher(&origin);

    let body = open(&fetcher, &origin, "/org-b/moved.ndjson")
        .await
        .expect("the hop within /org-b is followed");
    assert_eq!(body, PATIENT);
    let requests = seen.lock().unwrap().clone();
    assert!(
        requests.contains(&("/org-b/moved.ndjson".to_string(), true))
            && requests.contains(&("/org-b/Patient.ndjson".to_string(), true)),
        "both hops carry the token: {requests:?}"
    );
}

#[tokio::test]
async fn a_file_redirect_to_another_origin_is_followed_without_the_token() {
    let (storage, storage_seen) = spawn_storage().await;
    let (origin, _) = spawn_provider(&storage).await;
    let fetcher = fetcher(&origin);

    let body = open(&fetcher, &origin, "/org-b/elsewhere.ndjson")
        .await
        .expect("the hop to another origin is followed");
    assert_eq!(body, PATIENT);
    let fetched: Vec<_> = storage_seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path == "/Patient.ndjson")
        .cloned()
        .collect();
    assert_eq!(
        fetched,
        [("/Patient.ndjson".to_string(), false)],
        "the other origin gets no token"
    );
}

#[tokio::test]
async fn a_file_without_a_token_still_follows_redirects_on_the_client() {
    let (storage, _) = spawn_storage().await;
    let (origin, seen) = spawn_provider(&storage).await;
    let fetcher = fetcher(&origin);

    let (mut reader, _) = fetcher
        .open_file_stream(
            &tenant(),
            None,
            &format!("{origin}/org-b/to-org-a.ndjson"),
            &[],
            false,
            &[],
            None,
        )
        .await
        .expect("an anonymous fetch follows the redirect");
    let mut body = String::new();
    reader.read_to_string(&mut body).await.unwrap();
    assert_eq!(body, PATIENT);
    assert_eq!(
        org_a_requests(&seen),
        [("/org-a/Patient.ndjson".to_string(), false)]
    );
}

/// With the tenant mapped to the whole origin and `/org-a` restricted to
/// another client (`HFS_BULK_SUBMIT_PROVIDER_CLIENTS`), a same-origin
/// redirect to `/org-a` of a submission owned by an unlisted client is not
/// followed: the client list applies to the hop as well.
#[tokio::test]
async fn a_file_redirect_to_a_path_restricted_to_another_client_is_not_followed() {
    let (storage, _) = spawn_storage().await;
    let (origin, seen) = spawn_provider(&storage).await;
    let trusted = TrustedProviders::default().allowing_private_networks(true);
    let tokens = JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "hfs-client",
        TEST_ES384_PKCS8,
        "ES384",
        trusted.clone(),
        ProviderTenants::parse([format!("{origin}=t")]).expect("tenants parse"),
        ProviderClients::parse([format!("{origin}/org-a=client-a")]).expect("clients parse"),
    )
    .expect("parse ES384 key");
    let fetcher = HttpSubmitInputFetcher::new(
        Some(tokens as Arc<dyn FileTokenProvider>),
        "system/*.rs".to_string(),
    )
    .with_trusted_providers(trusted);

    let err = match fetcher
        .open_file_stream(
            &tenant(),
            Some("client-b"),
            &format!("{origin}/org-b/to-org-a.ndjson"),
            &[],
            true,
            &metadata_urls(&origin),
            None,
        )
        .await
    {
        Ok(_) => panic!("the redirect to /org-a is refused"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("HFS_BULK_SUBMIT_PROVIDER_CLIENTS"), "{err}");
    assert!(
        org_a_requests(&seen).is_empty(),
        "{:?}",
        org_a_requests(&seen)
    );
}
