//! Every response of the UI router tells the browser that no page may frame
//! it. Kept in its own test binary because the framing policy is
//! process-wide: `frame_headers_allowed_http.rs` installs an allow-list, and
//! must not leak into these assertions.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::get;
use axum::{Json, Router};
use tower::ServiceExt;

/// The content policy every UI response carries next to the framing policy.
const SCRIPT_POLICY: &str = "script-src 'self'; object-src 'none'; base-uri 'none'; \
    style-src 'self' 'unsafe-inline'; font-src 'self'; frame-src 'none'";

fn app() -> Router {
    let fhir = Router::new().route(
        "/Patient",
        get(|| async { Json(serde_json::json!({ "resourceType": "Bundle" })) }),
    );
    helios_ui::mount_with_conformance_source(
        fhir,
        "9.9.9",
        Some(std::path::PathBuf::from("../../data")),
        helios_ui::NlSearch {
            enabled: false,
            configured: false,
            model: "test-model".to_string(),
        },
        None,
        None,
        "default".to_string(),
        std::sync::Arc::new(helios_ui::StaticConformanceSource::from_data_dir(
            std::path::Path::new("../../data"),
        )),
        helios_fhir::FhirVersion::R4,
        None,
        "http://localhost:8080".to_string(),
        None,
    )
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
    let response = app()
        .oneshot(Request::get("/ui/status").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_framing_denied(response.headers(), "full page");
}

#[tokio::test]
async fn an_htmx_fragment_may_not_be_framed() {
    let response = app()
        .oneshot(
            Request::get("/ui/status")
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
            Request::get("/ui/assets/app.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_framing_denied(response.headers(), "embedded asset");
}

#[tokio::test]
async fn the_not_found_page_and_refused_writes_carry_the_policy_too() {
    let app = app();
    let missing = app
        .clone()
        .oneshot(
            Request::get("/ui/no-such-page")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_framing_denied(missing.headers(), "not-found page");

    let refused = app
        .oneshot(
            Request::post("/ui/no-such-page")
                .header("Sec-Fetch-Site", "cross-site")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_framing_denied(refused.headers(), "cross-site refusal");
}

#[tokio::test]
async fn the_fhir_api_is_left_without_framing_headers() {
    let response = app()
        .oneshot(Request::get("/Patient").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .is_none()
    );
    assert!(response.headers().get(header::X_FRAME_OPTIONS).is_none());
    assert!(
        response
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .is_none()
    );
    assert!(response.headers().get(header::REFERRER_POLICY).is_none());
}
