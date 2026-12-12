//! With an allow-list installed, the UI names the origins that may frame it
//! instead of refusing every frame. Kept in its own test binary because the
//! framing policy is process-wide — `frame_headers_http.rs` asserts the
//! default and must not see this one.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;

fn app() -> Router {
    helios_ui::set_frame_ancestors(
        helios_ui::FrameAncestors::parse("self, https://portal.example.org")
            .expect("a valid allow-list"),
    );
    helios_ui::mount_with_conformance_source(
        Router::new(),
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

#[tokio::test]
async fn listed_origins_are_named_on_pages_and_fragments() {
    let app = app();
    for htmx in [false, true] {
        let mut request = Request::get("/ui/status");
        if htmx {
            request = request.header("HX-Request", "true");
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let policies: Vec<String> = response
            .headers()
            .get_all(header::CONTENT_SECURITY_POLICY)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            policies,
            [
                "frame-ancestors 'self' https://portal.example.org",
                "script-src 'self'; object-src 'none'; base-uri 'none'; \
                 style-src 'self' 'unsafe-inline'; font-src 'self'; frame-src 'none'"
            ],
            "htmx: {htmx}"
        );
        assert!(
            response.headers().get(header::X_FRAME_OPTIONS).is_none(),
            "X-Frame-Options cannot name another origin, so it is left out"
        );
        assert_eq!(
            response.headers().get(header::X_CONTENT_TYPE_OPTIONS),
            Some(&axum::http::HeaderValue::from_static("nosniff")),
            "htmx: {htmx}"
        );
        assert_eq!(
            response.headers().get(header::REFERRER_POLICY),
            Some(&axum::http::HeaderValue::from_static("same-origin")),
            "htmx: {htmx}"
        );
    }
}
