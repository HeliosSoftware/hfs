//! A redirect of a `$bulk-submit` request that carries the file-retrieval
//! token (#3733).
//!
//! `HFS_BULK_SUBMIT_PROVIDER_TENANTS` and `HFS_BULK_SUBMIT_PROVIDER_CLIENTS`
//! are checked for the URL a token is requested for. These tests stand up a
//! mock Data Provider whose paths answer with redirects and verify that the
//! fetcher never sends the token on a redirect hop, for the manifest GET,
//! the size probe and the file GET: a hop within the host that was sent the
//! token is not followed, and a hop to another host goes without the token.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use helios_persistence::core::{FileTokenProvider, SubmitInputFetcher};
use helios_persistence::tenant::TenantId;
use helios_rest::bulk_submit_fetcher::HttpSubmitInputFetcher;
use helios_rest::bulk_submit_oauth::{
    JwtClientCredentialsTokenProvider, ProviderClients, ProviderTenants, TrustedProviders,
};
use serde_json::json;
use tokio::io::AsyncReadExt;

// Test-only PKCS#8 P-384 private key (ES384), the one
// `bulk_submit_provider_destinations.rs` uses. It protects nothing.
const TEST_ES384_PKCS8: &str = "-----BEGIN PRIVATE KEY-----
MIG2AgEAMBAGByqGSM49AgEGBSuBBAAiBIGeMIGbAgEBBDDh4/zIrHrW0+fKypcL
B1a8x4n3Dvci3RzRNgH6YJqqmtBwLd3Irnx9daxwlD/5U7ahZANiAAQKn/bdkrzR
KkRi8EMcS3BFQ2HtRQlxzLdjZjos4eQkZZUpoZt3tOWMUR4rWAvE8g9Rh5Ro9UUE
JR3ki5aX+jyNPExMQbJF0j0KlaKh5y8MEV6vq8GaqVmsrabIn7CeLUA=
-----END PRIVATE KEY-----
";

const TENANT: &str = "t";
/// The client that owns every submission in these tests.
const OWNER: &str = "sub-provider-b";
const NDJSON: &str = "{\"resourceType\":\"Patient\",\"id\":\"p1\"}\n";

/// One request the mock origin received.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    path: String,
    /// Whether the request carried the token HFS obtained.
    token: bool,
}

/// A mock origin: an authorization server under `/oauth`, a manifest at
/// every path ending in `manifest.json`, an NDJSON file at every path
/// ending in `.ndjson`, and a `302` at each path of `redirects`.
struct Origin {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Origin {
    /// `redirects` pairs a path with the `Location` it answers with.
    async fn spawn(redirects: &[(&str, String)]) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let redirects: Arc<Vec<(String, String)>> = Arc::new(
            redirects
                .iter()
                .map(|(path, location)| (path.to_string(), location.clone()))
                .collect(),
        );
        let app = Router::new().fallback({
            let base = base.clone();
            let seen = Arc::clone(&seen);
            move |method: Method, uri: Uri, headers: HeaderMap| {
                let base = base.clone();
                let seen = Arc::clone(&seen);
                let redirects = Arc::clone(&redirects);
                async move {
                    let path = uri.path().to_string();
                    let token = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        == Some("Bearer tok");
                    seen.lock().unwrap().push(Seen {
                        method: method.to_string(),
                        path: path.clone(),
                        token,
                    });
                    answer(&base, &redirects, &path)
                }
            }
        });
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { base, seen }
    }

    fn metadata_url(&self) -> String {
        format!("{}/oauth/.well-known/smart-configuration", self.base)
    }

    /// The requests received outside the authorization server.
    fn data_requests(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| !seen.path.starts_with("/oauth/"))
            .cloned()
            .collect()
    }
}

fn answer(base: &str, redirects: &[(String, String)], path: &str) -> Response {
    if let Some((_, location)) = redirects.iter().find(|(from, _)| from == path) {
        return (StatusCode::FOUND, [(header::LOCATION, location.clone())]).into_response();
    }
    if path == "/oauth/.well-known/smart-configuration" {
        return axum::Json(json!({ "token_endpoint": format!("{base}/oauth/token") }))
            .into_response();
    }
    if path == "/oauth/token" {
        return axum::Json(json!({ "access_token": "tok", "expires_in": 300 })).into_response();
    }
    if path.ends_with("manifest.json") {
        return axum::Json(json!({
            "transactionTime": "2026-01-01T00:00:00Z",
            "request": format!("{base}/$export"),
            "requiresAccessToken": true,
            "output": [],
            "error": []
        }))
        .into_response();
    }
    if path.ends_with(".ndjson") {
        return ([(header::CONTENT_TYPE, "application/fhir+ndjson")], NDJSON).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

fn seen(method: &str, path: &str, token: bool) -> Seen {
    Seen {
        method: method.to_string(),
        path: path.to_string(),
        token,
    }
}

/// A fetcher with outbound OAuth that trusts `origins`, so that a failure
/// reads with its detail.
fn fetcher(origins: &[&str], tenants: &[String], clients: &[String]) -> HttpSubmitInputFetcher {
    let trusted = || TrustedProviders::parse(origins).expect("origins parse");
    let tokens = JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "hfs-client",
        TEST_ES384_PKCS8,
        "ES384",
        trusted(),
        ProviderTenants::parse(tenants).expect("tenants parse"),
        ProviderClients::parse(clients).expect("clients parse"),
    )
    .expect("parse ES384 key");
    HttpSubmitInputFetcher::new(
        Some(tokens as Arc<dyn FileTokenProvider>),
        "system/*.rs".to_string(),
    )
    .with_trusted_providers(trusted())
}

/// The two settings that admit `/org-b` and refuse `/org-a` on one origin:
/// a path-level tenant mapping, and an origin-wide tenant mapping narrowed
/// by a client list. Each is `(name, tenants, clients)`.
fn path_level_settings(base: &str) -> Vec<(&'static str, Vec<String>, Vec<String>)> {
    vec![
        (
            "HFS_BULK_SUBMIT_PROVIDER_TENANTS",
            vec![
                format!("{base}/oauth={TENANT}"),
                format!("{base}/org-b={TENANT}"),
            ],
            Vec::new(),
        ),
        (
            "HFS_BULK_SUBMIT_PROVIDER_CLIENTS",
            vec![format!("{base}={TENANT}")],
            vec![format!("{base}/org-a=sub-provider-a")],
        ),
    ]
}

/// Opens a file and reads it whole, or returns the error text.
async fn read_file(
    fetcher: &HttpSubmitInputFetcher,
    url: &str,
    requires_access_token: bool,
    discovery: &[String],
) -> Result<String, String> {
    let opened = fetcher
        .open_file_stream(
            &TenantId::new(TENANT),
            Some(OWNER),
            url,
            &[],
            requires_access_token,
            discovery,
            None,
        )
        .await;
    let mut reader = match opened {
        Ok((reader, _)) => reader,
        Err(e) => return Err(e.to_string()),
    };
    let mut body = String::new();
    reader
        .read_to_string(&mut body)
        .await
        .map_err(|e| e.to_string())?;
    Ok(body)
}

fn assert_names_the_redirect(err: &str) {
    assert!(err.contains("redirect"), "{err}");
    assert!(err.contains("access token"), "{err}");
}

#[tokio::test]
async fn a_manifest_get_with_a_token_is_not_redirected_past_the_mapping() {
    let origin =
        Origin::spawn(&[("/org-b/manifest.json", "/org-a/manifest.json".to_string())]).await;
    for (setting, tenants, clients) in path_level_settings(&origin.base) {
        origin.seen.lock().unwrap().clear();
        let fetcher = fetcher(&[&origin.base], &tenants, &clients);
        let discovery = vec![origin.metadata_url()];
        let tenant = TenantId::new(TENANT);

        // The refused location is refused when it is named directly.
        let direct = fetcher
            .fetch_manifest(
                &tenant,
                Some(OWNER),
                &format!("{}/org-a/manifest.json", origin.base),
                &[],
                &discovery,
                None,
            )
            .await
            .expect_err("the location is not admitted")
            .to_string();
        assert!(direct.contains(setting), "{direct}");

        let err = fetcher
            .fetch_manifest(
                &tenant,
                Some(OWNER),
                &format!("{}/org-b/manifest.json", origin.base),
                &[],
                &discovery,
                None,
            )
            .await
            .expect_err("the redirect is not followed")
            .to_string();
        assert_names_the_redirect(&err);
        assert_eq!(
            origin.data_requests(),
            [seen("GET", "/org-b/manifest.json", true)],
            "{setting}"
        );
    }
}

#[tokio::test]
async fn a_size_probe_with_a_token_is_not_redirected_past_the_mapping() {
    let origin =
        Origin::spawn(&[("/org-b/Patient.ndjson", "/org-a/Patient.ndjson".to_string())]).await;
    for (setting, tenants, clients) in path_level_settings(&origin.base) {
        origin.seen.lock().unwrap().clear();
        let fetcher = fetcher(&[&origin.base], &tenants, &clients);

        let size = fetcher
            .file_size(
                &TenantId::new(TENANT),
                Some(OWNER),
                &format!("{}/org-b/Patient.ndjson", origin.base),
                &[],
                true,
                &[origin.metadata_url()],
            )
            .await
            .expect("the probe is best-effort");
        assert_eq!(size, None, "{setting}");
        assert_eq!(
            origin.data_requests(),
            [seen("HEAD", "/org-b/Patient.ndjson", true)],
            "{setting}"
        );
    }
}

#[tokio::test]
async fn a_file_get_with_a_token_is_not_redirected_past_the_mapping() {
    let origin =
        Origin::spawn(&[("/org-b/Patient.ndjson", "/org-a/Patient.ndjson".to_string())]).await;
    for (setting, tenants, clients) in path_level_settings(&origin.base) {
        origin.seen.lock().unwrap().clear();
        let fetcher = fetcher(&[&origin.base], &tenants, &clients);

        let err = read_file(
            &fetcher,
            &format!("{}/org-b/Patient.ndjson", origin.base),
            true,
            &[origin.metadata_url()],
        )
        .await
        .expect_err("the redirect is not followed");
        assert_names_the_redirect(&err);
        assert_eq!(
            origin.data_requests(),
            [seen("GET", "/org-b/Patient.ndjson", true)],
            "{setting}"
        );
    }
}

/// A hop to another origin is followed, and the client sends it without
/// the token.
#[tokio::test]
async fn a_redirect_to_another_origin_is_followed_without_the_token() {
    let storage = Origin::spawn(&[]).await;
    let origin = Origin::spawn(&[(
        "/org-b/Patient.ndjson",
        format!("{}/files/Patient.ndjson", storage.base),
    )])
    .await;
    let fetcher = fetcher(
        &[&origin.base, &storage.base],
        &[format!("{}={TENANT}", origin.base)],
        &[],
    );

    let body = read_file(
        &fetcher,
        &format!("{}/org-b/Patient.ndjson", origin.base),
        true,
        &[origin.metadata_url()],
    )
    .await
    .expect("the file is read from the other origin");
    assert_eq!(body, NDJSON);
    assert_eq!(
        origin.data_requests(),
        [seen("GET", "/org-b/Patient.ndjson", true)]
    );
    assert_eq!(
        storage.data_requests(),
        [seen("GET", "/files/Patient.ndjson", false)]
    );
}

/// The client decides each hop from the headers of the first request, so a
/// second hop within the other origin would carry the token again. It is
/// not followed.
#[tokio::test]
async fn a_redirect_within_another_origin_does_not_get_the_token() {
    let storage = Origin::spawn(&[("/moved.ndjson", "/files/Patient.ndjson".to_string())]).await;
    let origin = Origin::spawn(&[(
        "/org-b/Patient.ndjson",
        format!("{}/moved.ndjson", storage.base),
    )])
    .await;
    let fetcher = fetcher(
        &[&origin.base, &storage.base],
        &[format!("{}={TENANT}", origin.base)],
        &[],
    );

    let err = read_file(
        &fetcher,
        &format!("{}/org-b/Patient.ndjson", origin.base),
        true,
        &[origin.metadata_url()],
    )
    .await
    .expect_err("the second hop is not followed");
    assert_names_the_redirect(&err);
    assert_eq!(
        storage.data_requests(),
        [seen("GET", "/moved.ndjson", false)]
    );
}

/// A request without a token carries no HFS identity and follows a
/// redirect within its origin as before.
#[tokio::test]
async fn a_request_without_a_token_follows_a_redirect_within_its_origin() {
    let origin =
        Origin::spawn(&[("/org-b/Patient.ndjson", "/org-a/Patient.ndjson".to_string())]).await;
    let fetcher = fetcher(
        &[&origin.base],
        &[format!("{}/org-b={TENANT}", origin.base)],
        &[],
    );
    let url = format!("{}/org-b/Patient.ndjson", origin.base);

    let body = read_file(&fetcher, &url, false, &[])
        .await
        .expect("the redirect is followed");
    assert_eq!(body, NDJSON);
    fetcher
        .file_size(&TenantId::new(TENANT), Some(OWNER), &url, &[], false, &[])
        .await
        .expect("the probe is best-effort");
    assert_eq!(
        origin.data_requests(),
        [
            seen("GET", "/org-b/Patient.ndjson", false),
            seen("GET", "/org-a/Patient.ndjson", false),
            seen("HEAD", "/org-b/Patient.ndjson", false),
            seen("HEAD", "/org-a/Patient.ndjson", false),
        ]
    );
}
