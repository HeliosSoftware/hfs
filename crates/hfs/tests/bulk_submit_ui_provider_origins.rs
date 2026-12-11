//! The Import page signs a client assertion only for a provider origin of
//! `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` (#3632).
//!
//! The list is parsed in `helios-rest` and the Import page lives in
//! `helios-ui`; only this crate sees both, so the check drives the origins
//! the server hands to the UI at startup (`TrustedProviders::providers`)
//! through the UI's "test authentication" route.
//!
//! One test: the origins the UI trusts are process-wide.

#![cfg(all(feature = "ui", feature = "sqlite"))]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_rest::bulk_submit_oauth::TrustedProviders;
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// A stand-in token endpoint that counts the requests it receives. Returns
/// its origin and the counter.
async fn counting_token_endpoint() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/token",
        axum::routing::post({
            let hits = Arc::clone(&hits);
            move || {
                hits.fetch_add(1, Ordering::SeqCst);
                async move { axum::Json(json!({ "access_token": "tok" })) }
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), hits)
}

/// The fragment the "test authentication" route answers for `token_url`.
async fn test_auth(ui: &Router, token_url: &str) -> String {
    let response = ui
        .clone()
        .oneshot(
            Request::post("/ui/bulk-import/test-auth")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "client_id=alice&token_url={}",
                    percent_encode(token_url)
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn the_import_page_refuses_a_token_url_at_a_destination_only_origin() {
    let backend = Arc::new({
        let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
        backend.init_schema().expect("init schema");
        backend
    });
    let ui = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        None,
        helios_ui::NlSearch::default(),
        None,
        Some(backend.clone()),
        "default".to_string(),
        Arc::new(helios_ui::StaticConformanceSource::empty()),
        FhirVersion::default_enabled(),
        None,
        "http://localhost:9".to_string(),
        Some(backend),
    );

    let (files, files_hits) = counting_token_endpoint().await;
    let auth = "https://auth.example";
    let trusted = TrustedProviders::parse([format!("{auth}=>{files}")]).expect("entry parses");
    assert!(trusted.contains(&files), "the file host is fetched from");
    helios_ui::set_bulk_submit_trusted_providers(trusted.providers());

    let html = test_auth(&ui, &format!("{files}/token")).await;
    assert!(
        html.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS"),
        "a destination-only origin is refused: {html}"
    );
    assert_eq!(
        files_hits.load(Ordering::SeqCst),
        0,
        "nothing was sent to the file host"
    );

    // Listed bare as well, the same origin is a provider: the list no longer
    // refuses it, whatever the signing step then answers.
    let trusted =
        TrustedProviders::parse([format!("{auth}=>{files}"), files.clone()]).expect("entries");
    helios_ui::set_bulk_submit_trusted_providers(trusted.providers());
    let html = test_auth(&ui, &format!("{files}/token")).await;
    assert!(
        !html.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS"),
        "a provider origin passes the list: {html}"
    );
}
