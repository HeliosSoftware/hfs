//! Integration test for the bulk-submit outbound SMART Backend Services client.
//!
//! Stands up a real ephemeral mock IdP (SMART discovery + token endpoint) and
//! verifies that [`JwtClientCredentialsTokenProvider`] discovers the token
//! endpoint, exchanges a `private_key_jwt` client assertion for an access token,
//! and caches it (a second request is served from cache); and that the token
//! only ever travels to the token endpoint's origin or to an origin that
//! `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` names as a destination of that token
//! endpoint.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use std::sync::Mutex;
use std::time::Duration;

use axum::{
    Json, Router,
    routing::{get, post},
};
use helios_persistence::TenantId;
use helios_persistence::core::{FileTokenError, FileTokenProvider};
use helios_rest::bulk_submit_oauth::{
    ClientTimeouts, JwtClientCredentialsTokenProvider, ProviderClients, ProviderTenants,
    TrustedProviders,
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

#[tokio::test]
async fn test_outbound_client_credentials_discovery_and_cache() {
    let token_hits = Arc::new(AtomicUsize::new(0));
    let last_form: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));

    // --- Stand up a mock IdP on an ephemeral port. ---
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let disc_base = base.clone();
    let hits = token_hits.clone();
    let form_capture = last_form.clone();
    let app = Router::new()
        .route(
            "/.well-known/smart-configuration",
            get(move || {
                let disc_base = disc_base.clone();
                async move { Json(json!({ "token_endpoint": format!("{disc_base}/token") })) }
            }),
        )
        .route(
            "/token",
            post(move |body: String| {
                let hits = hits.clone();
                let form_capture = form_capture.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    *form_capture.lock().unwrap() = body;
                    Json(json!({ "access_token": "tok-abc", "expires_in": 300 }))
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // --- Provider acquires + caches a read-scoped token. ---
    let provider = loopback_provider(&[&base]).expect("parse ES384 key");
    let discovery = vec![format!("{base}/.well-known/smart-configuration")];

    let file = format!("{base}/bulk/Patient.ndjson");
    let t1 = provider
        .token(&tenant(), None, &discovery, "system/*.rs", &file)
        .await;
    assert_eq!(t1.as_deref(), Ok("tok-abc"));

    let t2 = provider
        .token(&tenant(), None, &discovery, "system/*.rs", &file)
        .await;
    assert_eq!(t2.as_deref(), Ok("tok-abc"));

    // The second call is served from cache → token endpoint hit exactly once.
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);

    // The posted form carried the client_credentials grant, the requested READ
    // scope (not system/bulk-submit), and a 3-segment private_key_jwt assertion.
    let form = last_form.lock().unwrap().clone();
    let pairs: std::collections::HashMap<_, _> = url::form_urlencoded::parse(form.as_bytes())
        .into_owned()
        .collect();
    assert_eq!(
        pairs.get("grant_type").map(String::as_str),
        Some("client_credentials")
    );
    assert_eq!(pairs.get("scope").map(String::as_str), Some("system/*.rs"));
    assert_eq!(
        pairs.get("client_assertion_type").map(String::as_str),
        Some("urn:ietf:params:oauth:client-assertion-type:jwt-bearer")
    );
    let assertion = pairs
        .get("client_assertion")
        .expect("client_assertion present");
    assert_eq!(
        assertion.split('.').count(),
        3,
        "client_assertion must be a compact JWS (header.payload.signature)"
    );
    // The assertion payload binds iss/sub to the client_id and aud to the token endpoint.
    use base64::Engine;
    let payload_b64 = assertion.split('.').nth(1).unwrap();
    let payload_json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .expect("base64url payload");
    let claims: serde_json::Value = serde_json::from_slice(&payload_json).unwrap();
    assert_eq!(claims["iss"], "client-1");
    assert_eq!(claims["sub"], "client-1");
    assert_eq!(claims["aud"], format!("{base}/token"));
    assert!(claims["jti"].is_string());
}

#[tokio::test]
async fn test_outbound_unparseable_key_rejected() {
    assert!(JwtClientCredentialsTokenProvider::new("c", "not-a-key", "ES384").is_none());
}

/// The tenant every submission in these tests belongs to.
fn tenant() -> TenantId {
    TenantId::new("t")
}

/// [`tenant`] mapped to each of `origins` (`HFS_BULK_SUBMIT_PROVIDER_TENANTS`).
fn mapped(origins: &[&str]) -> ProviderTenants {
    ProviderTenants::parse(origins.iter().map(|origin| format!("{origin}=t")))
        .expect("test origins parse")
}

/// A provider with no trusted origins listed that may reach the loopback test
/// servers, which it would refuse by default, and that may present its
/// identity at `origins` for [`tenant`].
fn loopback_provider(origins: &[&str]) -> Option<Arc<JwtClientCredentialsTokenProvider>> {
    JwtClientCredentialsTokenProvider::new_with(
        "client-1",
        TEST_ES384_PKCS8,
        "ES384",
        TrustedProviders::default().allowing_private_networks(true),
        mapped(origins),
        ProviderClients::default(),
        ClientTimeouts::default(),
    )
}

#[tokio::test]
async fn test_outbound_discovery_failure_returns_none() {
    let provider = loopback_provider(&["http://127.0.0.1:1"]).unwrap();
    // Unreachable metadata URL → no token.
    let discovery = vec!["http://127.0.0.1:1/.well-known/smart-configuration".to_string()];
    let err = provider
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            "http://127.0.0.1:1/manifest.json",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, FileTokenError::Unavailable(ref reason) if reason.contains("metadata GET")),
        "{err}"
    );
}

// ---- destination policy --------------------------------------------------

/// A mock IdP whose metadata names `token_endpoint` (its own `/token` when
/// `None`). Returns its origin and the metadata/token hit counters.
async fn spawn_idp(token_endpoint: Option<String>) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata_hits = Arc::new(AtomicUsize::new(0));
    let token_hits = Arc::new(AtomicUsize::new(0));
    let endpoint = token_endpoint.unwrap_or_else(|| format!("{base}/token"));
    let app = Router::new()
        .route(
            "/.well-known/smart-configuration",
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
            "/token",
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

/// An origin nobody listens on, distinct from every mock IdP by its port.
async fn other_origin() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// A provider trusting `trusted` that may present its identity at `origins`
/// for [`tenant`].
fn provider(trusted: &[&str], origins: &[&str]) -> Arc<JwtClientCredentialsTokenProvider> {
    JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "client-1",
        TEST_ES384_PKCS8,
        "ES384",
        TrustedProviders::parse(trusted)
            .expect("test origins parse")
            .allowing_private_networks(true),
        mapped(origins),
        ProviderClients::default(),
    )
    .expect("parse ES384 key")
}

#[tokio::test]
async fn token_travels_to_the_token_endpoints_origin() {
    let (idp, _, token_hits) = spawn_idp(None).await;
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];
    let token = provider(&[], &[&idp])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{idp}/bulk/manifest.json"),
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn token_is_withheld_from_a_destination_on_another_origin() {
    let (idp, metadata_hits, token_hits) = spawn_idp(None).await;
    let elsewhere = other_origin().await;
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];
    let err = provider(&[], &[&idp])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{elsewhere}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UntrustedDestination {
            destination: elsewhere.clone(),
            token_origin: idp.clone(),
        }
    );
    assert!(err.to_string().contains(&elsewhere), "{err}");
    // Discovery ran, but no client assertion was spent on a token nobody may receive.
    assert_eq!(metadata_hits.load(Ordering::SeqCst), 1);
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_destination_named_for_the_provider_may_receive_the_token() {
    let (idp, _, token_hits) = spawn_idp(None).await;
    let files = other_origin().await;
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];
    let entry = format!("{idp}=>{files}");
    let provider = provider(&[&entry], &[&idp, &files]);

    let token = provider
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{files}/bulk/Patient.ndjson"),
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);

    // The list extends the destinations; it does not drop the endpoint's own origin.
    let token = provider
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{idp}/bulk/manifest.json"),
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));

    // And an origin outside it is still refused.
    let stranger = other_origin().await;
    let err = provider
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{stranger}/bulk/Patient.ndjson"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, FileTokenError::UntrustedDestination { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn one_providers_token_is_withheld_from_another_providers_destinations() {
    let (idp_a, _, token_hits_a) = spawn_idp(None).await;
    let (idp_b, _, token_hits_b) = spawn_idp(None).await;
    let files_b = other_origin().await;
    let entry_b = format!("{idp_b}=>{files_b}");
    let provider = provider(&[&idp_a, &entry_b], &[&idp_a, &idp_b, &files_b]);
    let discovery_a = vec![format!("{idp_a}/.well-known/smart-configuration")];
    let discovery_b = vec![format!("{idp_b}/.well-known/smart-configuration")];

    // Both of B's origins are listed, and A is mapped to the tenant: A's
    // token still does not go to either.
    for destination in [&files_b, &idp_b] {
        let err = provider
            .token(
                &tenant(),
                None,
                &discovery_a,
                "system/*.rs",
                &format!("{destination}/bulk/Patient.ndjson"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err,
            FileTokenError::UntrustedDestination {
                destination: destination.clone(),
                token_origin: idp_a.clone(),
            }
        );
        assert!(
            err.to_string().contains(&format!("{idp_a}=>{destination}")),
            "{err}"
        );
    }
    assert_eq!(
        token_hits_a.load(Ordering::SeqCst),
        0,
        "no client assertion is spent on a token nobody may receive"
    );

    // B's own token reaches B's destination, and not A.
    let token = provider
        .token(
            &tenant(),
            None,
            &discovery_b,
            "system/*.rs",
            &format!("{files_b}/bulk/Patient.ndjson"),
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));
    assert_eq!(token_hits_b.load(Ordering::SeqCst), 1);
    let err = provider
        .token(
            &tenant(),
            None,
            &discovery_b,
            "system/*.rs",
            &format!("{idp_a}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UntrustedDestination {
            destination: idp_a.clone(),
            token_origin: idp_b.clone(),
        }
    );
}

#[tokio::test]
async fn a_bare_listed_origin_receives_no_other_origins_token() {
    let (idp, _, token_hits) = spawn_idp(None).await;
    let files = other_origin().await;
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];
    let err = provider(&[&idp, &files], &[&idp])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{files}/bulk/Patient.ndjson"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UntrustedDestination {
            destination: files.clone(),
            token_origin: idp.clone(),
        }
    );
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_configured_list_refuses_an_unlisted_metadata_url_before_discovery() {
    let (idp, metadata_hits, token_hits) = spawn_idp(None).await;
    let trusted = other_origin().await;
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];
    let err = provider(&[&trusted], &[&idp])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{trusted}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UntrustedProvider {
            origin: idp.clone()
        }
    );
    assert!(
        err.to_string()
            .contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS"),
        "{err}"
    );
    assert_eq!(metadata_hits.load(Ordering::SeqCst), 0);
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_configured_list_refuses_an_unlisted_token_endpoint() {
    // The listed metadata host hands discovery to a token endpoint outside the list.
    let (real_idp, _, real_token_hits) = spawn_idp(None).await;
    let (front, front_metadata_hits, _) = spawn_idp(Some(format!("{real_idp}/token"))).await;
    let discovery = vec![format!("{front}/.well-known/smart-configuration")];
    let err = provider(&[&front], &[&front, &real_idp])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{front}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UntrustedProvider {
            origin: real_idp.clone()
        }
    );
    assert_eq!(front_metadata_hits.load(Ordering::SeqCst), 1);
    assert_eq!(real_token_hits.load(Ordering::SeqCst), 0);
}

// ---- destination-only origins (#3632) -------------------------------------

#[tokio::test]
async fn a_destination_only_origin_is_refused_as_the_metadata_origin_before_discovery() {
    // The file host answers like an authorization server; the list names it
    // only as a destination of another origin's tokens.
    let (files, metadata_hits, token_hits) = spawn_idp(None).await;
    let auth = other_origin().await;
    let entry = format!("{auth}=>{files}");
    let discovery = vec![format!("{files}/.well-known/smart-configuration")];
    let err = provider(&[&entry], &[&auth, &files])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{files}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UntrustedProvider {
            origin: files.clone()
        }
    );
    assert_eq!(metadata_hits.load(Ordering::SeqCst), 0);
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_destination_only_origin_is_refused_as_the_token_endpoint() {
    // The provider's metadata names a token endpoint on its file host.
    let (files, _, files_token_hits) = spawn_idp(None).await;
    let (auth, auth_metadata_hits, _) = spawn_idp(Some(format!("{files}/token"))).await;
    let entry = format!("{auth}=>{files}");
    let discovery = vec![format!("{auth}/.well-known/smart-configuration")];
    let destination = format!("{files}/bulk/Patient.ndjson");

    let err = provider(&[&entry], &[&auth, &files])
        .token(&tenant(), None, &discovery, "system/*.rs", &destination)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UntrustedProvider {
            origin: files.clone()
        }
    );
    assert_eq!(auth_metadata_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        files_token_hits.load(Ordering::SeqCst),
        0,
        "no client assertion is presented to a file host"
    );

    // Listed bare as well, the same origin is a provider.
    let token = provider(&[&entry, &files], &[&auth, &files])
        .token(&tenant(), None, &discovery, "system/*.rs", &destination)
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));
    assert_eq!(files_token_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_metadata_redirect_to_a_destination_only_origin_is_not_followed() {
    use axum::http::{StatusCode, header};

    let (files, files_metadata_hits, files_token_hits) = spawn_idp(None).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth = format!("http://{}", listener.local_addr().unwrap());
    let location = format!("{files}/.well-known/smart-configuration");
    let app = Router::new().route(
        "/metadata",
        get(move || {
            let location = location.clone();
            async move { (StatusCode::FOUND, [(header::LOCATION, location)]) }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let entry = format!("{auth}=>{files}");
    let discovery = vec![format!("{auth}/metadata")];
    let err = provider(&[&entry], &[&auth, &files])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{files}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, FileTokenError::Unavailable(reason)
            if reason.contains("was redirected") && reason.contains("only as a destination")),
        "{err:?}"
    );
    assert_eq!(files_metadata_hits.load(Ordering::SeqCst), 0);
    assert_eq!(files_token_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_metadata_document_cannot_redirect_a_token_to_its_own_host() {
    // The attack: metadata on the submitter's host names a token endpoint
    // where HFS is a registered client, and the manifest lives on that host.
    let (real_idp, _, real_token_hits) = spawn_idp(None).await;
    let (attacker, _, _) = spawn_idp(Some(format!("{real_idp}/token"))).await;
    let discovery = vec![format!("{attacker}/.well-known/smart-configuration")];
    let err = provider(&[], &[&attacker, &real_idp])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{attacker}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UntrustedDestination {
            destination: attacker.clone(),
            token_origin: real_idp.clone(),
        }
    );
    assert_eq!(real_token_hits.load(Ordering::SeqCst), 0);
}

// ---- provider-to-tenant mapping (HFS_BULK_SUBMIT_PROVIDER_TENANTS) --------

#[tokio::test]
async fn a_provider_not_mapped_to_the_tenant_is_refused_before_discovery() {
    let (idp, metadata_hits, token_hits) = spawn_idp(None).await;
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];
    let destination = format!("{idp}/bulk/manifest.json");

    for (label, provider) in [
        ("no mapping", provider(&[], &[])),
        ("mapped to another tenant", {
            JwtClientCredentialsTokenProvider::new_with_trusted_providers(
                "client-1",
                TEST_ES384_PKCS8,
                "ES384",
                TrustedProviders::default().allowing_private_networks(true),
                ProviderTenants::parse([format!("{idp}=other")]).unwrap(),
                ProviderClients::default(),
            )
            .unwrap()
        }),
    ] {
        let err = provider
            .token(&tenant(), None, &discovery, "system/*.rs", &destination)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            FileTokenError::UnboundProvider {
                origin: idp.clone(),
                tenant: "t".to_string(),
            },
            "{label}"
        );
        assert!(
            err.to_string().contains("HFS_BULK_SUBMIT_PROVIDER_TENANTS"),
            "{label}: {err}"
        );
    }
    assert_eq!(metadata_hits.load(Ordering::SeqCst), 0);
    assert_eq!(token_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unmapped_token_endpoint_gets_no_client_assertion() {
    // The mapped metadata host names a token endpoint on another origin that
    // is not mapped to the tenant.
    let (real_idp, _, real_token_hits) = spawn_idp(None).await;
    let (front, front_metadata_hits, _) = spawn_idp(Some(format!("{real_idp}/token"))).await;
    let discovery = vec![format!("{front}/.well-known/smart-configuration")];
    let err = provider(&[], &[&front])
        .token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{real_idp}/bulk/manifest.json"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FileTokenError::UnboundProvider {
            origin: real_idp.clone(),
            tenant: "t".to_string(),
        }
    );
    assert_eq!(front_metadata_hits.load(Ordering::SeqCst), 1);
    assert_eq!(real_token_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_token_is_cached_per_tenant() {
    let (idp, _, token_hits) = spawn_idp(None).await;
    let provider = JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "client-1",
        TEST_ES384_PKCS8,
        "ES384",
        TrustedProviders::default().allowing_private_networks(true),
        ProviderTenants::parse([format!("{idp}=t|u")]).unwrap(),
        ProviderClients::default(),
    )
    .unwrap();
    let discovery = vec![format!("{idp}/.well-known/smart-configuration")];
    let destination = format!("{idp}/bulk/manifest.json");
    let token = |tenant: &'static str| {
        let provider = provider.clone();
        let discovery = discovery.clone();
        let destination = destination.clone();
        async move {
            provider
                .token(
                    &TenantId::new(tenant),
                    None,
                    &discovery,
                    "system/*.rs",
                    &destination,
                )
                .await
        }
    };

    assert_eq!(token("t").await.as_deref(), Ok("tok"));
    assert_eq!(token("t").await.as_deref(), Ok("tok"));
    assert_eq!(
        token_hits.load(Ordering::SeqCst),
        1,
        "served from t's cache"
    );
    assert_eq!(token("u").await.as_deref(), Ok("tok"));
    assert_eq!(
        token_hits.load(Ordering::SeqCst),
        2,
        "u does not get the token obtained for t"
    );
}

// ---- bounds on what the provider sends back -------------------------------

#[tokio::test]
async fn a_huge_expires_in_is_bounded_not_a_panic() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let disc_base = base.clone();
    let app = Router::new()
        .route(
            "/.well-known/smart-configuration",
            get(move || {
                let disc_base = disc_base.clone();
                async move { Json(json!({ "token_endpoint": format!("{disc_base}/token") })) }
            }),
        )
        .route(
            "/token",
            post(|| async { Json(json!({ "access_token": "tok-max", "expires_in": u64::MAX })) }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let provider = loopback_provider(&[&base]).expect("parse ES384 key");
    let discovery = vec![format!("{base}/.well-known/smart-configuration")];
    let destination = format!("{base}/file.ndjson");
    assert_eq!(
        provider
            .token(&tenant(), None, &discovery, "system/*.rs", &destination)
            .await
            .ok()
            .as_deref(),
        Some("tok-max")
    );
    // And it is cached like any other token.
    assert_eq!(
        provider
            .token(&tenant(), None, &discovery, "system/*.rs", &destination)
            .await
            .ok()
            .as_deref(),
        Some("tok-max")
    );
}

#[tokio::test]
async fn a_provider_that_never_answers_is_given_up_on() {
    // Accepts connections and never writes a byte.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            held.push(socket);
        }
    });

    let provider = JwtClientCredentialsTokenProvider::new_with(
        "client-1",
        TEST_ES384_PKCS8,
        "ES384",
        TrustedProviders::default().allowing_private_networks(true),
        mapped(&[&base]),
        ProviderClients::default(),
        ClientTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_secs(1),
            total: Duration::from_secs(1),
        },
    )
    .expect("parse ES384 key");
    let discovery = vec![format!("{base}/.well-known/smart-configuration")];
    let started = std::time::Instant::now();
    let token = tokio::time::timeout(
        Duration::from_secs(10),
        provider.token(
            &tenant(),
            None,
            &discovery,
            "system/*.rs",
            &format!("{base}/file.ndjson"),
        ),
    )
    .await
    .expect("the request is bounded by the client timeouts, not by this test");
    assert!(token.is_err());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "gave up after {:?}",
        started.elapsed()
    );
}

/// With a list configured, a listed origin cannot hand the metadata GET or
/// the token POST, whose body is the signed client assertion, to an unlisted
/// origin by redirecting it.
#[tokio::test]
async fn a_configured_list_confines_the_oauth_clients_redirects() {
    use axum::http::{StatusCode, header};

    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unlisted = format!("http://{}", listener.local_addr().unwrap());
    let unlisted_app = Router::new()
        .route(
            "/meta",
            get({
                let seen = seen.clone();
                move || {
                    seen.lock().unwrap().push("GET /meta".to_string());
                    let token_endpoint = "http://unused.example/token";
                    async move { Json(json!({ "token_endpoint": token_endpoint })) }
                }
            }),
        )
        .route(
            "/token",
            post({
                let seen = seen.clone();
                move |body: String| {
                    seen.lock().unwrap().push(format!("POST /token {body}"));
                    async move { Json(json!({ "access_token": "elsewhere", "expires_in": 300 })) }
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, unlisted_app).await.unwrap();
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listed = format!("http://{}", listener.local_addr().unwrap());
    let listed_app = Router::new()
        .route(
            "/.well-known/smart-configuration",
            get({
                let token_endpoint = format!("{listed}/token");
                move || async move { Json(json!({ "token_endpoint": token_endpoint })) }
            }),
        )
        .route(
            "/token",
            post({
                let to = format!("{unlisted}/token");
                move || async move { (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, to)]) }
            }),
        )
        .route(
            "/redirecting-metadata",
            get({
                let to = format!("{unlisted}/meta");
                move || async move { (StatusCode::FOUND, [(header::LOCATION, to)]) }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, listed_app).await.unwrap();
    });

    let provider = provider(&[&listed], &[&listed]);
    let destination = format!("{listed}/bulk/file.ndjson");

    let err = provider
        .token(
            &tenant(),
            None,
            &[format!("{listed}/redirecting-metadata")],
            "system/*.rs",
            &destination,
        )
        .await
        .expect_err("the metadata redirect is not followed");
    assert!(matches!(err, FileTokenError::Unavailable(_)), "{err:?}");

    let err = provider
        .token(
            &tenant(),
            None,
            &[format!("{listed}/.well-known/smart-configuration")],
            "system/*.rs",
            &destination,
        )
        .await
        .expect_err("the token redirect is not followed");
    assert!(matches!(err, FileTokenError::Unavailable(_)), "{err:?}");

    assert_eq!(
        *seen.lock().unwrap(),
        Vec::<String>::new(),
        "the unlisted origin received nothing"
    );
}
