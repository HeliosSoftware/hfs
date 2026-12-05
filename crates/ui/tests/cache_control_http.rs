//! The caching policy of the mounted UI router: pages and htmx fragments are
//! `no-store`, so the browser cannot show one again without asking the
//! server; the embedded assets keep their revalidating `no-cache`; and the
//! FHIR API behind the UI is left to set its own.
//!
//! No login is installed in this process. The session gate's own responses
//! are covered in `cache_control_login_http.rs`.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    routing::get,
};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn app_with_fhir(fhir: Router) -> Router {
    helios_ui::mount_with_conformance_source(
        fhir,
        "9.9.9",
        Some(std::path::PathBuf::from("../../data")),
        helios_ui::NlSearch {
            enabled: true,
            configured: true,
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

fn app() -> Router {
    app_with_fhir(Router::new())
}

fn cache_control(response: &axum::response::Response) -> Option<String> {
    let values: Vec<_> = response
        .headers()
        .get_all(header::CACHE_CONTROL)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert!(
        values.len() <= 1,
        "one Cache-Control at most, got {values:?}"
    );
    values.into_iter().next()
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn full_pages_are_not_stored_by_the_browser() {
    for path in ["/ui", "/ui/status", "/ui/search-parameters?base=Patient"] {
        let response = app()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            cache_control(&response).as_deref(),
            Some("no-store"),
            "{path}"
        );
        let html = body_text(response).await;
        assert!(html.contains("<!doctype html>"), "{path} is a full page");
    }
}

#[tokio::test]
async fn the_resource_list_is_not_stored_by_the_browser() {
    let response = app()
        .oneshot(
            Request::get("/ui/resources?type=Patient")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cache_control(&response).as_deref(), Some("no-store"));
}

#[tokio::test]
async fn htmx_fragments_are_not_stored_by_the_browser() {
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
    assert_eq!(cache_control(&response).as_deref(), Some("no-store"));
    let html = body_text(response).await;
    assert!(!html.contains("<html"), "fragment, not a full page");
}

#[tokio::test]
async fn an_unknown_ui_path_is_not_stored_either() {
    let response = app()
        .oneshot(
            Request::get("/ui/no-such-page")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(cache_control(&response).as_deref(), Some("no-store"));
}

#[tokio::test]
async fn embedded_assets_keep_their_revalidating_policy() {
    for asset in ["/ui/assets/app.css", "/ui/assets/htmx.min.js"] {
        let response = app()
            .oneshot(Request::get(asset).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{asset}");
        assert_eq!(
            cache_control(&response).as_deref(),
            Some("no-cache"),
            "{asset}"
        );
    }
}

#[tokio::test]
async fn fhir_responses_behind_the_ui_keep_their_own_policy() {
    let fhir = Router::new()
        .route("/Patient", get(|| async { "fhir handled" }))
        .route(
            "/Observation",
            get(|| async { ([(header::CACHE_CONTROL, "no-cache")], "fhir handled") }),
        );
    let app = app_with_fhir(fhir);

    let response = app
        .clone()
        .oneshot(Request::get("/Patient").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cache_control(&response), None);

    let response = app
        .oneshot(Request::get("/Observation").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cache_control(&response).as_deref(), Some("no-cache"));
}
