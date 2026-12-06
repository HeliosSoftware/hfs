//! The caching policy of the mounted HTS UI router: pages and htmx fragments
//! are `no-store`, so the browser cannot show one again without asking the
//! server, while the embedded assets stay cacheable.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

/// Mounted at `/ui` as the `hts` binary does, against a closed loopback port
/// so upstream fetches fail fast and every page renders its degraded state.
fn app() -> Router {
    let state = Arc::new(helios_hts_ui::HtsUiState {
        fhir_version: "R4",
        version: "9.9.9-test",
        upstream: helios_hts_ui::UpstreamClient::new_with_timeouts(
            "http://127.0.0.1:1",
            Duration::from_millis(250),
            Duration::from_millis(100),
        )
        .expect("closed loopback URL always parses"),
        bundled_data_bytes: None,
        metrics_ring: Default::default(),
    });
    Router::new().nest("/ui", helios_hts_ui::router(state))
}

fn cache_control(response: &axum::response::Response) -> Option<&str> {
    response
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().unwrap())
}

#[tokio::test]
async fn a_full_page_is_not_stored_by_the_browser() {
    let response = app()
        .oneshot(Request::get("/ui/hts").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cache_control(&response), Some("no-store"));
}

#[tokio::test]
async fn an_htmx_fragment_is_not_stored_by_the_browser() {
    let response = app()
        .oneshot(
            Request::get("/ui/hts/home/cards?window=1h&series=4xx")
                .header("HX-Request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cache_control(&response), Some("no-store"));
}

#[tokio::test]
async fn a_redirect_between_pages_is_not_stored_by_the_browser() {
    let response = app()
        .oneshot(Request::get("/ui/hts/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(cache_control(&response), Some("no-store"));
}

#[tokio::test]
async fn embedded_assets_stay_cacheable() {
    let response = app()
        .oneshot(
            Request::get("/ui/hts/assets/htmx.min.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let policy = cache_control(&response).unwrap_or_default();
    assert!(
        !policy.contains("no-store"),
        "assets must stay cacheable, got {policy:?}"
    );
}
