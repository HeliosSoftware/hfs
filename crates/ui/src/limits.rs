//! Bounds on what one UI request may cost the process: how long it may take
//! to answer, and how many CPU-heavy renders run at once.
//!
//! The UI routes are added to the finished FHIR router, outside its timeout
//! layer, so the bounds the REST routes get from `helios-rest` are applied
//! here instead.

use axum::{
    extract::Request,
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::future::Future;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The request timeout a process that never installs one runs with: the
/// default of `HFS_REQUEST_TIMEOUT`.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Added to the installed request timeout. Most pages wait on a call to the
/// server's own FHIR API, which that API bounds with the same timeout; the
/// margin lets the page render that call's own failure.
const REQUEST_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// How long a request waits for a CPU permit before it is turned away.
const CPU_PERMIT_WAIT: Duration = Duration::from_secs(2);

/// The `Retry-After` of a request turned away for want of a CPU permit.
const CPU_RETRY_AFTER_SECS: &str = "2";

static REQUEST_TIMEOUT: RwLock<Option<Duration>> = RwLock::new(None);

/// Install (or replace) the process-wide request timeout the UI routes answer
/// within. The server passes its own `HFS_REQUEST_TIMEOUT`; the UI adds a few
/// seconds so a page can report a FHIR call that hit the same limit. Called
/// once from the server's startup before the UI is mounted; the most recent
/// call wins. A process that never installs one runs with 30 seconds.
pub fn set_request_timeout(timeout: Duration) {
    match REQUEST_TIMEOUT.write() {
        Ok(mut guard) => *guard = Some(timeout),
        Err(poisoned) => *poisoned.into_inner() = Some(timeout),
    }
}

fn installed_request_timeout() -> Option<Duration> {
    REQUEST_TIMEOUT.read().ok().and_then(|guard| *guard)
}

/// The time a UI route has to answer, given the installed request timeout.
fn deadline_for(installed: Option<Duration>) -> Duration {
    installed
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT)
        .saturating_add(REQUEST_TIMEOUT_GRACE)
}

/// Whether a route's work is expected to outlast the request timeout and
/// must not be cut short by it. Purging a tenant removes every resource it
/// holds inside the request.
fn outlives_request_timeout(method: &Method, path: &str) -> bool {
    *method == Method::DELETE && path.starts_with("/ui/tenants/")
}

/// Answers `504 Gateway Timeout` when a UI route has not produced its
/// response within the request timeout. Only the wait for the response head
/// is bounded: a body streamed afterwards (a download) is not cut short.
pub(crate) async fn enforce_request_timeout(request: Request, next: Next) -> Response {
    if outlives_request_timeout(request.method(), request.uri().path()) {
        return next.run(request).await;
    }
    answer_within(deadline_for(installed_request_timeout()), next.run(request)).await
}

async fn answer_within(limit: Duration, response: impl Future<Output = Response>) -> Response {
    match tokio::time::timeout(limit, response).await {
        Ok(response) => response,
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "The server took too long to answer this request.",
        )
            .into_response(),
    }
}

/// How many CPU-heavy renders may run at once on a host with `cores` cores:
/// half of them, and at least one.
fn cpu_pool_size(cores: usize) -> usize {
    (cores / 2).max(1)
}

fn cpu_pool() -> &'static Arc<Semaphore> {
    static POOL: OnceLock<Arc<Semaphore>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        Arc::new(Semaphore::new(cpu_pool_size(cores)))
    })
}

/// A permit from the process-wide pool shared by the UI's caller-sized CPU
/// work (history diff, editor render, JSON preview), or `None` when none
/// came free within two seconds. The work runs for as long as the permit is
/// held, so a permit moved into a blocking task is released when that task
/// ends, not when its request does.
pub(crate) async fn cpu_permit() -> Option<OwnedSemaphorePermit> {
    permit_from(cpu_pool(), CPU_PERMIT_WAIT).await
}

async fn permit_from(pool: &Arc<Semaphore>, wait: Duration) -> Option<OwnedSemaphorePermit> {
    tokio::time::timeout(wait, Arc::clone(pool).acquire_owned())
        .await
        .ok()
        .and_then(Result::ok)
}

/// The answer to a request that could not get a CPU permit: `503` with
/// `Retry-After`.
pub(crate) fn busy() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::RETRY_AFTER, CPU_RETRY_AFTER_SECS),
        ],
        "The server is busy rendering other requests. Try again shortly.",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deadline_is_the_installed_timeout_plus_the_grace() {
        assert_eq!(deadline_for(None), Duration::from_secs(35));
        assert_eq!(
            deadline_for(Some(Duration::from_secs(300))),
            Duration::from_secs(305)
        );
        assert_eq!(deadline_for(Some(Duration::MAX)), Duration::MAX);
    }

    #[test]
    fn only_the_tenant_delete_outlives_the_timeout() {
        assert!(outlives_request_timeout(
            &Method::DELETE,
            "/ui/tenants/acme"
        ));
        assert!(!outlives_request_timeout(&Method::GET, "/ui/tenants/rows"));
        assert!(!outlives_request_timeout(&Method::POST, "/ui/tenants"));
        assert!(!outlives_request_timeout(&Method::POST, "/ui/history/diff"));
        assert!(!outlives_request_timeout(&Method::DELETE, "/ui/editor"));
    }

    #[tokio::test]
    async fn a_response_in_time_passes_through() {
        let response = answer_within(Duration::from_secs(30), async {
            (StatusCode::CREATED, "done").into_response()
        })
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn a_response_that_never_comes_is_answered_504() {
        let response = answer_within(
            Duration::from_millis(20),
            std::future::pending::<Response>(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
    }

    #[test]
    fn the_cpu_pool_is_half_the_cores_and_never_empty() {
        assert_eq!(cpu_pool_size(0), 1);
        assert_eq!(cpu_pool_size(1), 1);
        assert_eq!(cpu_pool_size(2), 1);
        assert_eq!(cpu_pool_size(8), 4);
        assert_eq!(cpu_pool_size(33), 16);
    }

    #[tokio::test]
    async fn an_exhausted_pool_turns_the_request_away_until_a_permit_is_back() {
        let pool = Arc::new(Semaphore::new(1));
        let held = permit_from(&pool, Duration::from_millis(20))
            .await
            .expect("the first request gets the only permit");

        assert!(
            permit_from(&pool, Duration::from_millis(20))
                .await
                .is_none()
        );

        drop(held);
        assert!(
            permit_from(&pool, Duration::from_millis(20))
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_permit_moved_into_a_blocking_task_is_held_until_the_task_ends() {
        let pool = Arc::new(Semaphore::new(1));
        let permit = permit_from(&pool, Duration::from_millis(20))
            .await
            .expect("the pool starts with one permit");
        let (release, released) = std::sync::mpsc::channel::<()>();

        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _ = released.recv();
        });

        assert!(
            permit_from(&pool, Duration::from_millis(20))
                .await
                .is_none()
        );
        release.send(()).expect("the task is still waiting");
        task.await.expect("the task ends cleanly");
        assert!(
            permit_from(&pool, Duration::from_millis(20))
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn the_shared_pool_hands_out_a_permit() {
        assert!(cpu_permit().await.is_some());
    }

    #[test]
    fn a_turned_away_request_is_told_when_to_retry() {
        let response = busy();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "2");
    }
}
