//! Integration tests for the destinations of the bulk-submit outbound token.
//!
//! `HFS_BULK_SUBMIT_PROVIDER_TENANTS` maps a tenant to the locations HFS may
//! use its client identity for. These tests stand up a mock authorization
//! server and verify that [`JwtClientCredentialsTokenProvider`] attaches a
//! token only to a request at a location mapped to the submission's tenant:
//! a tenant mapped to an authorization server that other providers share
//! gets no token for their data, whether those providers sit on another
//! origin or under another path of the same one.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Json, Router,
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

/// A mock authorization server: metadata at `metadata_path` naming its own
/// `token_path`. Returns its origin and the metadata/token hit counters.
async fn spawn_idp(
    metadata_path: &'static str,
    token_path: &'static str,
) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata_hits = Arc::new(AtomicUsize::new(0));
    let token_hits = Arc::new(AtomicUsize::new(0));
    let endpoint = format!("{base}{token_path}");
    let app = Router::new()
        .route(
            metadata_path,
            get({
                let hits = metadata_hits.clone();
                move || {
                    let endpoint = endpoint.clone();
                    hits.fetch_add(1, Ordering::SeqCst);
                    async move { Json(json!({ "token_endpoint": endpoint })) }
                }
            }),
        )
        .route(
            token_path,
            post({
                let hits = token_hits.clone();
                move || {
                    hits.fetch_add(1, Ordering::SeqCst);
                    async move { Json(json!({ "access_token": "tok", "expires_in": 300 })) }
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, metadata_hits, token_hits)
}

/// An origin nobody listens on, distinct from the mock server by its port.
async fn other_origin() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// A provider trusting `trusted` with the given `location=tenants` mapping.
fn provider(trusted: &[&str], mapping: &[String]) -> Arc<JwtClientCredentialsTokenProvider> {
    JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "client-1",
        TEST_ES384_PKCS8,
        "ES384",
        TrustedProviders::parse(trusted)
            .expect("test origins parse")
            .allowing_private_networks(true),
        ProviderTenants::parse(mapping).expect("test mapping parses"),
        ProviderClients::default(),
    )
    .expect("parse ES384 key")
}

fn unbound(origin: &str, tenant: &str) -> FileTokenError {
    FileTokenError::UnboundProvider {
        origin: origin.to_string(),
        tenant: tenant.to_string(),
    }
}

/// The reported case: one authorization server issues tokens for the
/// providers of two tenants, both origins are trusted, and the data of
/// tenant `ty`'s provider is on its own origin.
#[tokio::test]
async fn a_shared_authorization_server_does_not_open_another_tenants_data_origin() {
    let (idp, metadata_hits, token_hits) =
        spawn_idp("/.well-known/smart-configuration", "/token").await;
    let data = other_origin().await;
    let provider = provider(
        &[&format!("{idp}=>{data}")],
        &[format!("{idp}=tx|ty"), format!("{data}=ty")],
    );
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];

    for destination in [
        format!("{data}/bulk/manifest.json"),
        format!("{data}/bulk/Patient.ndjson?sig=1"),
    ] {
        let err = provider
            .token(
                &TenantId::new("tx"),
                None,
                &discovery,
                "system/*.rs",
                &destination,
            )
            .await
            .unwrap_err();
        assert_eq!(err, unbound(&data, "tx"), "{destination}");
        assert!(
            err.to_string().contains("HFS_BULK_SUBMIT_PROVIDER_TENANTS"),
            "{err}"
        );
    }
    assert_eq!(
        token_hits.load(Ordering::SeqCst),
        0,
        "no client assertion is spent on a token the tenant may not use there"
    );
    assert_eq!(metadata_hits.load(Ordering::SeqCst), 2);

    let token = provider
        .token(
            &TenantId::new("ty"),
            None,
            &discovery,
            "system/*.rs",
            &format!("{data}/bulk/manifest.json"),
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);

    // A token cached for `ty` does not serve `tx` at that destination.
    let err = provider
        .token(
            &TenantId::new("tx"),
            None,
            &discovery,
            "system/*.rs",
            &format!("{data}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(err, unbound(&data, "tx"));
}

/// A tenant with a cached token for its own provider gets none for another
/// tenant's destination afterwards.
#[tokio::test]
async fn a_cached_token_is_not_attached_to_an_unmapped_destination() {
    let (idp, _, token_hits) = spawn_idp("/.well-known/smart-configuration", "/token").await;
    let data = other_origin().await;
    let provider = provider(
        &[&format!("{idp}=>{data}")],
        &[format!("{idp}=tx|ty"), format!("{data}=ty")],
    );
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];
    let tx = TenantId::new("tx");

    let token = provider
        .token(
            &tx,
            None,
            &discovery,
            "system/*.rs",
            &format!("{idp}/bulk/manifest.json"),
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);

    let err = provider
        .token(
            &tx,
            None,
            &discovery,
            "system/*.rs",
            &format!("{data}/bulk/Patient.ndjson"),
        )
        .await
        .unwrap_err();
    assert_eq!(err, unbound(&data, "tx"));
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);
}

/// Providers hosted on one origin and separated by path, with no trusted
/// list: the token endpoint's own origin always qualifies as a destination,
/// so only the path prefix tells the tenants apart.
#[tokio::test]
async fn providers_sharing_one_origin_are_told_apart_by_path() {
    let (host, _, token_hits) =
        spawn_idp("/oauth/.well-known/smart-configuration", "/oauth/token").await;
    let provider = provider(
        &[],
        &[
            format!("{host}/oauth=tx|ty"),
            format!("{host}/org-a=tx"),
            format!("{host}/org-b=ty"),
        ],
    );
    let discovery = vec![format!("{host}/oauth/.well-known/smart-configuration")];
    let tx = TenantId::new("tx");

    for destination in [
        format!("{host}/org-b/bulk/manifest.json"),
        format!("{host}/org-a/../org-b/bulk/manifest.json"),
        format!("{host}/org-a/..%2Forg-b/bulk/manifest.json"),
        format!("{host}/org-a-archive/manifest.json"),
        format!("{host}/manifest.json"),
    ] {
        let err = provider
            .token(&tx, None, &discovery, "system/*.rs", &destination)
            .await
            .unwrap_err();
        assert_eq!(err, unbound(&host, "tx"), "{destination}");
    }
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);

    let token = provider
        .token(
            &tx,
            None,
            &discovery,
            "system/*.rs",
            &format!("{host}/org-a/bulk/manifest.json"),
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));

    let token = provider
        .token(
            &TenantId::new("ty"),
            None,
            &discovery,
            "system/*.rs",
            &format!("{host}/org-b/bulk/manifest.json"),
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));
}

/// Two realms of one identity provider mapped to different tenants: the
/// metadata URL of the other realm is refused before any request.
#[tokio::test]
async fn a_metadata_url_under_another_tenants_path_is_refused_before_discovery() {
    let (host, metadata_hits, token_hits) = spawn_idp(
        "/realms/b/.well-known/smart-configuration",
        "/realms/b/token",
    )
    .await;
    let provider = provider(
        &[],
        &[format!("{host}/realms/a=tx"), format!("{host}/realms/b=ty")],
    );
    let discovery = vec![format!("{host}/realms/b/.well-known/smart-configuration")];

    let err = provider
        .token(
            &TenantId::new("tx"),
            None,
            &discovery,
            "system/*.rs",
            &format!("{host}/realms/a/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(err, unbound(&host, "tx"));
    assert_eq!(metadata_hits.load(Ordering::SeqCst), 0);
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);
}

/// Metadata under the tenant's path that names a token endpoint under
/// another tenant's path gets no client assertion.
#[tokio::test]
async fn a_token_endpoint_under_another_tenants_path_gets_no_client_assertion() {
    let (host, metadata_hits, token_hits) = spawn_idp(
        "/realms/a/.well-known/smart-configuration",
        "/realms/b/token",
    )
    .await;
    let provider = provider(
        &[],
        &[format!("{host}/realms/a=tx"), format!("{host}/realms/b=ty")],
    );
    let discovery = vec![format!("{host}/realms/a/.well-known/smart-configuration")];

    let err = provider
        .token(
            &TenantId::new("tx"),
            None,
            &discovery,
            "system/*.rs",
            &format!("{host}/realms/a/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(err, unbound(&host, "tx"));
    assert_eq!(metadata_hits.load(Ordering::SeqCst), 1);
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);
}
