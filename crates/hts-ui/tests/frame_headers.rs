//! Every response of the HTS UI router tells the browser which pages may
//! frame it: nobody by default, or the origins the router was built with.

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

/// The content policy every UI response carries next to the framing policy.
const SCRIPT_POLICY: &str = "script-src 'self'; object-src 'none'; base-uri 'none'; \
    style-src 'self' 'unsafe-inline'; font-src 'self'; frame-src 'none'";

fn state() -> Arc<helios_hts_ui::HtsUiState> {
    Arc::new(helios_hts_ui::HtsUiState {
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
    })
}

fn app() -> Router {
    Router::new().nest("/ui", helios_hts_ui::router(state()))
}

fn values(headers: &HeaderMap, name: header::HeaderName) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .map(|value| value.to_str().unwrap().to_string())
        .collect()
}

fn assert_framing_denied(headers: &HeaderMap, what: &str) {
    assert_eq!(
        values(headers, header::CONTENT_SECURITY_POLICY),
        ["frame-ancestors 'none'", SCRIPT_POLICY],
        "{what}"
    );
    assert_eq!(values(headers, header::X_FRAME_OPTIONS), ["DENY"], "{what}");
    assert_sniffing_refused_and_referrer_kept_on_origin(headers, what);
}

fn assert_sniffing_refused_and_referrer_kept_on_origin(headers: &HeaderMap, what: &str) {
    assert_eq!(
        values(headers, header::X_CONTENT_TYPE_OPTIONS),
        ["nosniff"],
        "{what}"
    );
    assert_eq!(
        values(headers, header::REFERRER_POLICY),
        ["same-origin"],
        "{what}"
    );
}

#[tokio::test]
async fn a_full_page_may_not_be_framed() {
    for path in ["/ui/hts", "/ui/hts/import"] {
        let response = app()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_framing_denied(response.headers(), path);
    }
}

#[tokio::test]
async fn an_htmx_fragment_may_not_be_framed() {
    let response = app()
        .oneshot(
            Request::get("/ui/hts/import")
                .header("HX-Request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_framing_denied(response.headers(), "htmx fragment");
}

#[tokio::test]
async fn an_embedded_asset_carries_the_headers_too() {
    let response = app()
        .oneshot(
            Request::get("/ui/hts/assets/app.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_framing_denied(response.headers(), "embedded asset");
}

#[tokio::test]
async fn listed_origins_are_named_and_x_frame_options_is_left_out() {
    let allowed = helios_hts_ui::FrameAncestors::parse("https://portal.example.org")
        .expect("a valid allow-list");
    let app = Router::new().nest(
        "/ui",
        helios_hts_ui::router_with_frame_ancestors(state(), &allowed),
    );
    let response = app
        .oneshot(Request::get("/ui/hts").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        values(response.headers(), header::CONTENT_SECURITY_POLICY),
        ["frame-ancestors https://portal.example.org", SCRIPT_POLICY]
    );
    assert!(response.headers().get(header::X_FRAME_OPTIONS).is_none());
    assert_sniffing_refused_and_referrer_kept_on_origin(response.headers(), "listed origins");
}
