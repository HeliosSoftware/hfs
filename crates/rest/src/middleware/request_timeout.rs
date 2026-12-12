//! Logs a request that ran into `HFS_REQUEST_TIMEOUT` (#3915).
//!
//! The timeout layer answers such a request `408` and drops its handler
//! future, and it logs nothing. A write already committed, or a composite
//! sync task already started, keeps going, but the server log showed no sign
//! of the request at all. A transaction that waited on a stalled Elasticsearch
//! for the whole timeout looked like a request the server never received.
//!
//! This middleware sits just outside the timeout layer. When the layer
//! answered `408` because the time ran out, it logs a warning with the method,
//! the path and how long the request ran. It logs the path only, not the query
//! string, for the same reason the request span leaves it out (#2149).

use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use tracing::warn;

/// Axum middleware (`axum::middleware::from_fn_with_state`, with the
/// configured request timeout as its state) that logs a request the timeout
/// layer inside it answered with `408`.
///
/// A `408` that a handler returns itself, before the timeout elapsed, is not
/// logged here: the elapsed-time check tells the two apart.
pub async fn log_request_timeout(
    State(timeout): State<Duration>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let started = Instant::now();
    let response = next.run(request).await;
    let elapsed = started.elapsed();
    if timed_out(response.status(), elapsed, timeout) {
        warn!(
            %method,
            %path,
            elapsed_ms = elapsed.as_millis() as u64,
            timeout_secs = timeout.as_secs(),
            "request ran past HFS_REQUEST_TIMEOUT and was answered 408; work it already started may still complete"
        );
    }
    response
}

/// Whether a response is the timeout layer's own `408`.
fn timed_out(status: StatusCode, elapsed: Duration, timeout: Duration) -> bool {
    status == StatusCode::REQUEST_TIMEOUT && elapsed >= timeout
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use std::io::Write;
    use std::sync::{Arc, Mutex, OnceLock};
    use tower::{ServiceBuilder, ServiceExt};
    use tower_http::timeout::TimeoutLayer;

    #[derive(Clone)]
    struct Writer(Arc<Mutex<Vec<u8>>>);
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn app(timeout: Duration) -> Router {
        Router::new()
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    "done"
                }),
            )
            .route("/fast", get(|| async { "ok" }))
            .route("/own-408", get(|| async { StatusCode::REQUEST_TIMEOUT }))
            .layer(
                ServiceBuilder::new()
                    .layer(axum::middleware::from_fn_with_state(
                        timeout,
                        log_request_timeout,
                    ))
                    .layer(TimeoutLayer::with_status_code(
                        StatusCode::REQUEST_TIMEOUT,
                        timeout,
                    )),
            )
    }

    /// The status `uri` gets from `app`, and what was logged meanwhile. The
    /// test runtime is current-thread, so the thread-local subscriber sees
    /// every event the request emits.
    async fn request(app: Router, uri: &str) -> (StatusCode, String) {
        // Keep more than one dispatcher alive so a callsite's cached interest
        // stays "sometimes" and the scoped subscriber below is asked, as in
        // `dispatch_env_tenant_share_clamp_is_logged`.
        static PINS: OnceLock<[tracing::Dispatch; 2]> = OnceLock::new();
        PINS.get_or_init(|| {
            [
                tracing::Dispatch::new(tracing_subscriber::registry()),
                tracing::Dispatch::new(tracing_subscriber::registry()),
            ]
        });
        let output = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&output);
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || Writer(Arc::clone(&captured)))
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let status = app
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status();
        drop(guard);
        let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        (status, logs)
    }

    #[tokio::test]
    async fn a_request_past_the_timeout_is_logged_with_its_method_and_path() {
        let (status, logs) = request(app(Duration::from_millis(50)), "/slow?secret=1").await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert!(logs.contains("ran past HFS_REQUEST_TIMEOUT"), "{logs}");
        assert!(logs.contains("method=GET"), "{logs}");
        assert!(logs.contains("path=/slow"), "{logs}");
        assert!(
            !logs.contains("secret"),
            "the query string must stay out of the log: {logs}"
        );
    }

    #[tokio::test]
    async fn a_request_within_the_timeout_is_not_logged() {
        let (status, logs) = request(app(Duration::from_secs(5)), "/fast").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!logs.contains("HFS_REQUEST_TIMEOUT"), "{logs}");
    }

    #[tokio::test]
    async fn a_handlers_own_408_is_not_taken_for_a_timeout() {
        let (status, logs) = request(app(Duration::from_secs(5)), "/own-408").await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert!(!logs.contains("HFS_REQUEST_TIMEOUT"), "{logs}");
    }
}
