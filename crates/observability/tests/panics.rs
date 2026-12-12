//! End-to-end coverage for [`helios_observability::panics::catch_panic`]
//! (#3145): a route that panics on purpose, driven through a real axum router.

use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    middleware::Next,
    response::Response,
    routing::get,
};
use helios_observability::panics::{PANIC_OUTCOME, catch_panic, catch_panic_with_tenant};
use tower::ServiceExt; // for `oneshot`

const PANIC_DETAIL: &str = "secret-handler-detail";

async fn panics_at_once() -> &'static str {
    panic!("{PANIC_DETAIL}")
}

async fn panics_after_yielding() -> &'static str {
    tokio::task::yield_now().await;
    panic!("{PANIC_DETAIL}")
}

fn routes() -> Router {
    Router::new()
        .route("/ok", get(|| async { "ok" }))
        .route("/boom", get(panics_at_once))
        .route("/boom-later", get(panics_after_yielding))
}

fn app() -> Router {
    routes().layer(axum::middleware::from_fn(catch_panic))
}

async fn resolved_tenant(req: axum::extract::Request, next: Next) -> Response {
    catch_panic_with_tenant(req, next, || Some("resolved".to_string())).await
}

async fn call(app: Router, uri: &str, tenant: Option<&str>) -> (StatusCode, String, String) {
    let mut builder = Request::builder().uri(uri);
    if let Some(t) = tenant {
        builder = builder.header("x-tenant-id", t);
    }
    let response = app
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        content_type,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

/// A `MakeWriter` collecting everything the subscriber writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn panic_lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("request handler panicked"))
            .map(str::to_string)
            .collect()
    }
}

/// Makes `tracing` weigh every dispatcher, not only the calling thread's, when
/// it decides whether a callsite is enabled.
///
/// While at most one dispatcher exists, `tracing` registers a new callsite
/// against the default dispatcher of whichever thread hits it first. A test
/// with no subscriber that reaches the panic log first caches it as disabled,
/// and a capturing test running alongside then sees no panic line at all (the
/// Extended CI beta run of 2026-12-12). Two dispatchers, created and kept once
/// per process, keep that shortcut off; each dispatcher created after them
/// rebuilds every callsite's interest.
fn keep_two_dispatchers_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for _ in 0..2 {
            std::mem::forget(tracing::Dispatch::new(
                tracing::subscriber::NoSubscriber::default(),
            ));
        }
    });
}

/// Routes this thread's `ERROR` events into the returned buffer for as long as
/// the guard lives. The tests run on a current-thread runtime, so the
/// middleware logs on this thread.
fn capture_errors() -> (Captured, tracing::subscriber::DefaultGuard) {
    keep_two_dispatchers_registered();
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (captured, tracing::subscriber::set_default(subscriber))
}

#[tokio::test]
async fn a_request_that_does_not_panic_passes_through() {
    let (status, _, body) = call(app(), "/ok", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");
}

#[tokio::test]
async fn a_panic_is_answered_with_500_and_the_fixed_outcome() {
    let (status, content_type, body) = call(app(), "/boom", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(content_type, "application/fhir+json");
    assert_eq!(body, PANIC_OUTCOME);
    assert!(!body.contains(PANIC_DETAIL));
}

#[tokio::test]
async fn a_panic_after_the_handler_yielded_is_caught_too() {
    let (status, _, body) = call(app(), "/boom-later", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, PANIC_OUTCOME);
}

#[test]
fn the_fixed_outcome_is_an_operation_outcome_without_detail() {
    assert!(PANIC_OUTCOME.starts_with(r#"{"resourceType":"OperationOutcome","issue":[{"#));
    assert!(PANIC_OUTCOME.contains(r#""severity":"error""#));
    assert!(PANIC_OUTCOME.contains(r#""code":"exception""#));
}

#[tokio::test]
async fn the_panic_is_logged_once_with_method_path_and_header_tenant() {
    let (captured, _guard) = capture_errors();

    let (status, _, _) = call(app(), "/boom?secret=query", Some("acme")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    let lines = captured.panic_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("method=GET"), "{lines:?}");
    assert!(lines[0].contains("path=/boom "), "{lines:?}");
    assert!(lines[0].contains("tenant=acme"), "{lines:?}");
    assert!(!lines[0].contains("secret=query"), "{lines:?}");
}

#[tokio::test]
async fn a_resolved_tenant_takes_precedence_over_the_header() {
    let (captured, _guard) = capture_errors();
    let app = routes().layer(axum::middleware::from_fn(resolved_tenant));

    let (status, _, _) = call(app, "/boom", Some("acme")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    let lines = captured.panic_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("tenant=resolved"), "{lines:?}");
}

#[tokio::test]
async fn an_outer_layer_sees_the_500() {
    let seen = Arc::new(Mutex::new(None));
    let recorder = seen.clone();
    let app = app().layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: Next| {
            let recorder = recorder.clone();
            async move {
                let response = next.run(req).await;
                *recorder.lock().unwrap() = Some(response.status());
                response
            }
        },
    ));

    let (status, _, _) = call(app, "/boom", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        *seen.lock().unwrap(),
        Some(StatusCode::INTERNAL_SERVER_ERROR)
    );
}
