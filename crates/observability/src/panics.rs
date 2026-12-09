//! Answers a request whose handler panicked with `500` instead of letting the
//! panic close the connection (#3145).
//!
//! A panic that unwinds out of a handler reaches the HTTP connection task,
//! which drops the connection without writing a status line. [`catch_panic`]
//! stops the unwind at the middleware, logs it once with the request's method,
//! path and tenant, and answers with a fixed OperationOutcome that carries no
//! detail of the panic.
//!
//! ```rust,ignore
//! let app = my_router()
//!     .layer(axum::middleware::from_fn(helios_observability::panics::catch_panic))
//!     .layer(axum::middleware::from_fn(helios_observability::middleware::track));
//! ```
//!
//! Layers added after it (outside it) see an ordinary `500` response, so place
//! it inside the metrics, trace and audit layers. A panic raised while a
//! response body is streaming, after the status line was sent, is outside its
//! reach, as is anything that aborts the process (stack overflow, allocation
//! failure, `panic = "abort"`).

use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::{StatusCode, header};

/// Body of the `500` answered for a panicked handler.
pub const PANIC_OUTCOME: &str = r#"{"resourceType":"OperationOutcome","issue":[{"severity":"error","code":"exception","diagnostics":"An internal error occurred while processing the request."}]}"#;

/// Tower/axum middleware (`axum::middleware::from_fn`) that turns a panic in
/// the wrapped service into a `500` OperationOutcome.
///
/// The tenant in the log line is the `X-Tenant-ID` header, empty when absent.
pub async fn catch_panic(req: Request, next: Next) -> Response {
    catch_panic_with_tenant(req, next, || None).await
}

/// [`catch_panic`] for a server that resolves the tenant itself.
///
/// `tenant` is called only after a panic, to name the tenant the request had
/// resolved to by then; when it returns `None` the `X-Tenant-ID` header is
/// logged instead.
pub async fn catch_panic_with_tenant<F>(req: Request, next: Next, tenant: F) -> Response
where
    F: FnOnce() -> Option<String> + Send,
{
    let method = req.method().clone();
    let uri = req.uri().clone();
    let header_tenant = req.headers().get("x-tenant-id").cloned();

    let guarded = CatchUnwind {
        inner: Box::pin(next.run(req)),
    };
    match guarded.await {
        Ok(response) => response,
        Err(payload) => {
            let tenant = tenant()
                .or_else(|| {
                    header_tenant
                        .as_ref()
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            tracing::error!(
                method = %method,
                path = %uri.path(),
                tenant = %tenant,
                panic = %panic_message(&*payload),
                "request handler panicked"
            );
            panic_response()
        }
    }
}

/// The `500` answered for a panicked handler: [`PANIC_OUTCOME`] as
/// `application/fhir+json`.
pub fn panic_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "application/fhir+json")],
        PANIC_OUTCOME,
    )
        .into_response()
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else {
        "panic payload is not a string"
    }
}

/// Polls `inner` under `catch_unwind`, resolving to the panic payload if a
/// poll unwinds. The inner future is not polled again after that.
struct CatchUnwind<F> {
    inner: Pin<Box<F>>,
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = self.inner.as_mut();
        match std::panic::catch_unwind(AssertUnwindSafe(|| inner.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::panic_message;

    #[test]
    fn panic_message_reads_both_string_payloads() {
        let owned = std::panic::catch_unwind(|| panic!("owned {}", 1)).unwrap_err();
        assert_eq!(panic_message(&*owned), "owned 1");

        let borrowed = std::panic::catch_unwind(|| panic!("borrowed")).unwrap_err();
        assert_eq!(panic_message(&*borrowed), "borrowed");

        let other = std::panic::catch_unwind(|| std::panic::panic_any(7_u8)).unwrap_err();
        assert_eq!(panic_message(&*other), "panic payload is not a string");
    }
}
