//! A metadata redirect followed through a proxy.
//!
//! With `HTTP_PROXY` set the proxy resolves host names, so HFS resolves a
//! name itself before handing a request for it to the proxy. That holds for
//! a hop of the metadata GET as for the `oauthMetadataUrl`: a redirect to a
//! mapped origin whose name resolves only to loopback is not requested.
//!
//! This is the only test in the binary because it sets the process
//! environment.

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    http::{StatusCode, Uri, header},
    response::IntoResponse,
};
use helios_persistence::TenantId;
use helios_persistence::core::{FileTokenError, FileTokenProvider};
use helios_rest::bulk_submit_oauth::{
    JwtClientCredentialsTokenProvider, ProviderClients, ProviderTenants, TrustedProviders,
};

// Test-only PKCS#8 P-384 private key (ES384). Not used anywhere else.
const TEST_ES384_PKCS8: &str = "-----BEGIN PRIVATE KEY-----
MIG2AgEAMBAGByqGSM49AgEGBSuBBAAiBIGeMIGbAgEBBDDh4/zIrHrW0+fKypcL
B1a8x4n3Dvci3RzRNgH6YJqqmtBwLd3Irnx9daxwlD/5U7ahZANiAAQKn/bdkrzR
KkRi8EMcS3BFQ2HtRQlxzLdjZjos4eQkZZUpoZt3tOWMUR4rWAvE8g9Rh5Ro9UUE
JR3ki5aX+jyNPExMQbJF0j0KlaKh5y8MEV6vq8GaqVmsrabIn7CeLUA=
-----END PRIVATE KEY-----
";

/// The front origin does not resolve here, so it is left to the proxy.
const FRONT: &str = "http://provider-front.invalid";
/// The redirect target resolves only to loopback.
const INWARD: &str = "http://localhost:9";

#[tokio::test]
async fn through_a_proxy_a_metadata_redirect_to_a_name_that_resolves_inward_is_not_requested() {
    // A forward proxy that records the URLs it is asked for and answers the
    // front origin's metadata with a redirect to the inward name.
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback({
        let asked = asked.clone();
        move |uri: Uri| {
            let uri = uri.to_string();
            asked.lock().unwrap().push(uri.clone());
            async move {
                if uri == format!("{FRONT}/metadata") {
                    let location = format!("{INWARD}/.well-known/smart-configuration");
                    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        }
    });
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // SAFETY: no other test shares this binary, and nothing else reads or
    // writes the environment while these run.
    unsafe {
        for name in ["HTTP_PROXY", "http_proxy"] {
            std::env::set_var(name, &proxy);
        }
        for name in ["NO_PROXY", "no_proxy"] {
            std::env::remove_var(name);
        }
    }

    // No trusted list and private networks not allowed: the address rules
    // are in force.
    let trusted = TrustedProviders::default();
    assert!(trusted.names_are_resolved_by_a_proxy());
    let provider = JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "client-1",
        TEST_ES384_PKCS8,
        "ES384",
        trusted,
        ProviderTenants::parse([format!("{FRONT}=t"), format!("{INWARD}=t")])
            .expect("test origins parse"),
        ProviderClients::default(),
    )
    .expect("parse ES384 key");

    let err = provider
        .token(
            &TenantId::new("t"),
            None,
            &[format!("{FRONT}/metadata")],
            "system/*.rs",
            &format!("{FRONT}/bulk/manifest.json"),
        )
        .await
        .expect_err("the redirect is not followed");

    assert!(
        matches!(&err, FileTokenError::Unavailable(reason) if reason.contains("redirected to a URL that")),
        "{err:?}"
    );
    let asked = asked.lock().unwrap().clone();
    assert!(
        asked.contains(&format!("{FRONT}/metadata")),
        "the metadata GET went through the proxy: {asked:?}"
    );
    assert!(
        !asked.iter().any(|uri| uri.contains("localhost")),
        "the proxy was asked for the inward name: {asked:?}"
    );
}
