//! Answers a request whose handler panicked with `500` and an
//! OperationOutcome instead of a closed connection (#3145).
//!
//! The catching itself is
//! [`helios_observability::panics::catch_panic_with_tenant`]; this wrapper
//! supplies the tenant the request resolved to. The tenant is resolved inside
//! the handler (header, URL prefix or token claim), so it is read from the
//! [`AuditTenant`] slot the tenant extractor fills. The audit middleware
//! normally provides that slot; when it is not installed, this middleware
//! provides one.

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use helios_audit::AuditTenant;

/// Axum middleware (`axum::middleware::from_fn`) that converts a panic in the
/// wrapped routes into a `500` OperationOutcome and logs it with the request's
/// method, path and resolved tenant.
///
/// It sits inside the audit middleware, so the audit event and every outer
/// layer see an ordinary `500`.
pub async fn catch_handler_panic(mut request: Request, next: Next) -> Response {
    let slot = match request.extensions().get::<AuditTenant>() {
        Some(slot) => slot.clone(),
        None => {
            let slot = AuditTenant::default();
            request.extensions_mut().insert(slot.clone());
            slot
        }
    };
    helios_observability::panics::catch_panic_with_tenant(request, next, move || {
        slot.get().map(str::to_owned)
    })
    .await
}
