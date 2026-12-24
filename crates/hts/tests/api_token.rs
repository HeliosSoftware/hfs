//! `HTS_API_TOKEN` guards the routes that change content, through the full
//! middleware stack `create_app` assembles (#2878). Reads stay open, and
//! without a token every route is open as before.

#![cfg(feature = "sqlite")]

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: &str = "hts-test-token";

fn app(api_token: Option<&str>) -> Router {
    let backend =
        SqliteTerminologyBackend::in_memory().expect("failed to create in-memory HTS backend");
    let config = HtsConfig {
        api_token: api_token.map(str::to_string),
        ..HtsConfig::default()
    };
    helios_hts::server::create_app(&config, AppState::new(backend))
}

const BUNDLE: &str = r#"{"resourceType":"Bundle","type":"collection","entry":[{"resource":{"resourceType":"CodeSystem","id":"tok","url":"http://hts.test/tok","status":"active","content":"complete","concept":[{"code":"a"}]}}]}"#;

fn import(authorization: Option<&str>) -> Request<Body> {
    let mut request = Request::post("/import").header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = authorization {
        request = request.header(header::AUTHORIZATION, value);
    }
    request.body(Body::from(BUNDLE)).unwrap()
}

/// A `$closure` request that initialises closure table `c`.
fn closure(uri: &str, authorization: Option<&str>) -> Request<Body> {
    let mut request = Request::post(uri).header(header::CONTENT_TYPE, "application/fhir+json");
    if let Some(value) = authorization {
        request = request.header(header::AUTHORIZATION, value);
    }
    request
        .body(Body::from(
            r#"{"resourceType":"Parameters","parameter":[{"name":"name","valueString":"c"}]}"#,
        ))
        .unwrap()
}

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

async fn status(router: &Router, request: Request<Body>) -> StatusCode {
    router.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn without_a_token_writes_stay_open() {
    for api_token in [None, Some(""), Some("   ")] {
        let router = app(api_token);
        assert_eq!(status(&router, import(None)).await, StatusCode::OK);
        let delete = Request::delete("/CodeSystem/tok")
            .body(Body::empty())
            .unwrap();
        assert_ne!(status(&router, delete).await, StatusCode::UNAUTHORIZED);
        for uri in ["/$closure", "/ConceptMap/$closure"] {
            assert_eq!(status(&router, closure(uri, None)).await, StatusCode::OK);
        }
    }
}

#[tokio::test]
async fn a_write_without_the_token_is_refused_with_a_bearer_challenge() {
    let router = app(Some(TOKEN));
    for authorization in [
        None,
        Some("Bearer wrong-token"),
        Some("Basic aHRzLXRlc3QtdG9rZW4="),
        Some(TOKEN),
    ] {
        let response = router.clone().oneshot(import(authorization)).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{authorization:?}"
        );
        assert_eq!(
            response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let outcome: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(outcome["resourceType"], "OperationOutcome");
        assert_eq!(outcome["issue"][0]["code"], "login");
        assert!(
            !String::from_utf8_lossy(&body).contains(TOKEN),
            "the token must not be echoed"
        );
    }

    for request in [
        Request::put("/CodeSystem/tok")
            .header(header::CONTENT_TYPE, "application/fhir+json")
            .body(Body::from("{}"))
            .unwrap(),
        Request::delete("/ValueSet/x")
            .header(header::AUTHORIZATION, "Bearer wrong-token")
            .body(Body::empty())
            .unwrap(),
        Request::post("/ConceptMap")
            .header(header::CONTENT_TYPE, "application/fhir+json")
            .body(Body::from("{}"))
            .unwrap(),
        Request::post("/ui/hts/import")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("bundle="))
            .unwrap(),
        // `$closure` maintains a table the server keeps, on both its routes.
        closure("/$closure", None),
        closure("/ConceptMap/$closure", None),
        closure("/ConceptMap/$closure", Some("Bearer wrong-token")),
    ] {
        let target = format!("{} {}", request.method(), request.uri());
        assert_eq!(
            status(&router, request).await,
            StatusCode::UNAUTHORIZED,
            "{target}"
        );
    }
}

#[tokio::test]
async fn a_write_with_the_token_goes_through() {
    let router = app(Some(TOKEN));
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(status(&router, import(Some(&bearer))).await, StatusCode::OK);
    let delete = Request::delete("/CodeSystem/tok")
        .header(header::AUTHORIZATION, format!("bearer  {TOKEN} "))
        .body(Body::empty())
        .unwrap();
    assert_ne!(status(&router, delete).await, StatusCode::UNAUTHORIZED);

    for uri in ["/$closure", "/ConceptMap/$closure"] {
        assert_eq!(
            status(&router, closure(uri, Some(&bearer))).await,
            StatusCode::OK,
            "{uri}"
        );
    }

    // The UI import passes the gate; an empty bundle is answered by the
    // page itself without a call to HTS.
    let ui_import = Request::post("/ui/hts/import")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::from("bundle="))
        .unwrap();
    assert_ne!(status(&router, ui_import).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn reads_and_read_operations_stay_open_with_a_token() {
    let router = app(Some(TOKEN));
    for uri in [
        "/health",
        "/metadata",
        "/CodeSystem",
        "/ValueSet",
        "/ConceptMap",
        "/CodeSystem/$lookup?system=http://hts.test/none&code=a",
        "/ValueSet/$expand?url=http://hts.test/none",
    ] {
        assert_ne!(
            status(&router, get(uri)).await,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }

    let parameters = r#"{"resourceType":"Parameters","parameter":[{"name":"url","valueUri":"http://hts.test/none"}]}"#;
    let batch = r#"{"resourceType":"Bundle","type":"batch","entry":[]}"#;
    for (uri, body) in [
        ("/ValueSet/$expand", parameters),
        ("/ConceptMap/$translate", parameters),
        ("/", batch),
    ] {
        let request = Request::post(uri)
            .header(header::CONTENT_TYPE, "application/fhir+json")
            .body(Body::from(body))
            .unwrap();
        assert_ne!(
            status(&router, request).await,
            StatusCode::UNAUTHORIZED,
            "POST {uri}"
        );
    }

    // Both forms of `$batch-validate-code` are routed, and are read
    // operations: an empty batch is answered without the token.
    let empty = r#"{"resourceType":"Parameters","parameter":[]}"#;
    for uri in [
        "/ValueSet/$batch-validate-code",
        "/CodeSystem/$batch-validate-code",
    ] {
        let request = Request::post(uri)
            .header(header::CONTENT_TYPE, "application/fhir+json")
            .body(Body::from(empty))
            .unwrap();
        assert_eq!(status(&router, request).await, StatusCode::OK, "POST {uri}");
    }
}
