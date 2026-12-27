//! Authentication and authorization middleware.
//!
//! Two middleware layers work together:
//!
//! 1. [`auth_middleware`] — Validates Bearer tokens and injects [`Principal`]
//!    into request extensions. Returns 401 for invalid/missing tokens.
//!
//! 2. [`authz_middleware`] — Checks the [`Principal`]'s SMART scopes against
//!    the requested FHIR operation. Returns 403 for insufficient scopes.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::{ConnectInfo, MatchedPath, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use helios_audit::{AuditAction, AuditEventBuilder, AuditSink, DenialRecorded, ExclusionFilter};

use crate::audit::AttributeToPrincipal;
use crate::error::{ForbiddenReason, RestError};
use crate::extractors::{TrustedProxies, client_addr};
use helios_auth::{
    AccessScope, AuthConfig, AuthError, AuthProvider, FhirOperation, Principal, SmartPermissions,
    SmartScopePolicy,
};
use helios_fhir::FhirVersion;
use tracing::{debug, error, warn};

use crate::middleware::tenant_prefix::extract_tenant_from_path;
use crate::routing::requirements::{self, PatientAccess, RouteRequirement};

/// Shared state for the auth middleware layers.
pub struct AuthMiddlewareState {
    /// The token validation provider.
    pub provider: Arc<dyn AuthProvider>,
    /// Auth configuration.
    pub config: Arc<AuthConfig>,
    /// Audit event sink.
    pub audit_sink: Arc<dyn AuditSink>,
    /// Source observer reference for audit events.
    pub audit_source_observer: String,
    /// Exclusion filter for audit events.
    pub audit_exclusion_filter: ExclusionFilter,
    /// Whether URL-path tenant routing (`url_path`/`both`) is enabled.
    ///
    /// When set, the tenant prefix is stripped from the request path *inside*
    /// the FHIR router, which runs downstream of the authorization layer — so
    /// `authz_middleware` sees the un-stripped `/{tenant}/{type}/{id}` path and
    /// must strip the leading tenant segment itself before classifying the
    /// operation. In `header_only` mode this is `false` and the path is used
    /// verbatim.
    pub tenant_url_routing: bool,
    /// Browser login sessions for the web UI (issue #1449). When set, a
    /// request that carries the UI session cookie and **no** `Authorization`
    /// header has the session's access token injected as its bearer before
    /// validation, so the pages' own browser-originated FHIR calls are
    /// authenticated with no change to the validation, scope or audit path.
    /// `None` when the interactive login is not configured.
    pub sessions: Option<Arc<helios_auth::SessionStore>>,
    /// The server's public base URL (`HFS_BASE_URL`). Behind a reverse proxy
    /// that rewrites `Host`, a browser's `Origin` names this, not `Host`, so
    /// the session cookie's same-origin check accepts either.
    pub public_base_url: String,
    /// The reverse proxies in front of the server (`HFS_TRUSTED_PROXIES`). A
    /// failed authentication on a connection from one of them is counted
    /// under, and reported with, the client address in its `X-Forwarded-For`
    /// (#3774). Empty trusts no forwarding header.
    pub trusted_proxies: TrustedProxies,
}

/// Paths that are exempt from authentication.
const EXEMPT_PATHS: &[&str] = &[
    "/metadata",
    "/health",
    "/_liveness",
    "/_readiness",
    "/.well-known/smart-configuration",
    "/.well-known/bulk-submit-jwks.json",
    "/$versions",
];

/// Check if a request path is exempt from authentication.
///
/// Only exact matches are allowed to prevent path traversal bypasses
/// (e.g., `/Patient/metadata` must NOT be treated as exempt).
fn is_exempt_path(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    EXEMPT_PATHS.contains(&path)
}

/// The span over which one peer's failed authentications are counted.
const FAILED_AUTH_WINDOW: Duration = Duration::from_secs(60);

/// Failed authentications from one peer that are logged and audited in full
/// per [`FAILED_AUTH_WINDOW`]. The rest of the window's failures are counted
/// and reported as one summary.
const FAILED_AUTH_REPORTED_PER_WINDOW: u32 = 10;

/// Most peers tracked at once. Past it, a peer not yet tracked shares the
/// [`FAILED_AUTH_OVERFLOW_SOURCE`] budget, so inventing source addresses
/// neither grows the map nor buys a fresh budget each.
const FAILED_AUTH_MAX_PEERS: usize = 4096;

/// An IPv6 peer is tracked by its network of this many bits, as a client is
/// normally given at least that much and can send from any address in it.
const FAILED_AUTH_IPV6_PREFIX: u8 = 64;

/// How often a full map is scanned for peers whose window has closed.
const FAILED_AUTH_PRUNE_INTERVAL: Duration = Duration::from_secs(1);

/// How often the counts of closed windows are written out when their source
/// has not failed again. A count is written at most this long after its
/// window closes.
const FAILED_AUTH_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

/// The source a failure is counted under when the map is full.
const FAILED_AUTH_OVERFLOW_SOURCE: &str = "other peers";

/// The source a failure is counted under when the server records no peer
/// address for the request.
const FAILED_AUTH_UNKNOWN_SOURCE: &str = "unknown peer";

/// What the summary names as the source of counts whose own sources were
/// dropped from a full map.
const FAILED_AUTH_EVICTED_SOURCE: &str = "peers that are no longer tracked";

/// One source's failed authentications in its current window.
struct PeerFailures {
    window_start: Instant,
    reported: u32,
    suppressed: u64,
}

/// What to do about one failed authentication.
#[derive(Debug, PartialEq, Eq)]
struct FailureReport {
    /// What the failure was counted under: the peer address (an IPv6 one as
    /// its network), or one of the shared sources.
    source: String,
    /// Whether this failure is logged and audited in full.
    report: bool,
    /// Whether this is the first failure of the window left unreported.
    suppression_starts: bool,
    /// Failures from this source left unreported in its previous window.
    suppressed_earlier: u64,
    /// Failures left unreported from sources that are no longer tracked.
    suppressed_evicted: u64,
}

/// Failed authentications from one source that were counted, not reported
/// one by one, and are due one summary.
#[derive(Debug, PartialEq, Eq)]
struct SuppressedFailures {
    source: String,
    count: u64,
}

/// Bounds the log lines and audit records failed authentication produces.
///
/// Each source gets [`FAILED_AUTH_REPORTED_PER_WINDOW`] full reports per
/// [`FAILED_AUTH_WINDOW`]; further failures are only counted. The count is
/// handed out once, by whichever comes first: the source's first failure
/// after the window closes, [`take_closed`](Self::take_closed) at a time
/// past the window, or [`take_all`](Self::take_all). The count of a source
/// dropped from a full map goes to the next reported failure from any source
/// or to either of the two methods.
struct FailedAuthThrottle {
    peers: HashMap<String, PeerFailures>,
    evicted_suppressed: u64,
    last_prune: Option<Instant>,
}

impl FailedAuthThrottle {
    fn new() -> Self {
        Self {
            peers: HashMap::new(),
            evicted_suppressed: 0,
            last_prune: None,
        }
    }

    /// Counts one failed authentication from `peer` at `now`.
    fn note(&mut self, peer: Option<IpAddr>, now: Instant) -> FailureReport {
        let mut source = match peer {
            Some(ip) => {
                crate::extractors::rate_limit_network(ip, FAILED_AUTH_IPV6_PREFIX).to_string()
            }
            None => FAILED_AUTH_UNKNOWN_SOURCE.to_string(),
        };
        if self.peers.len() >= FAILED_AUTH_MAX_PEERS && !self.peers.contains_key(&source) {
            if self
                .last_prune
                .is_none_or(|at| now.duration_since(at) >= FAILED_AUTH_PRUNE_INTERVAL)
            {
                self.prune(now);
            }
            if self.peers.len() >= FAILED_AUTH_MAX_PEERS {
                source = FAILED_AUTH_OVERFLOW_SOURCE.to_string();
            }
        }

        let failures = self.peers.entry(source.clone()).or_insert(PeerFailures {
            window_start: now,
            reported: 0,
            suppressed: 0,
        });
        let mut suppressed_earlier = 0;
        if now.duration_since(failures.window_start) >= FAILED_AUTH_WINDOW {
            suppressed_earlier = failures.suppressed;
            *failures = PeerFailures {
                window_start: now,
                reported: 0,
                suppressed: 0,
            };
        }

        if failures.reported < FAILED_AUTH_REPORTED_PER_WINDOW {
            failures.reported += 1;
            FailureReport {
                source,
                report: true,
                suppression_starts: false,
                suppressed_earlier,
                suppressed_evicted: std::mem::take(&mut self.evicted_suppressed),
            }
        } else {
            failures.suppressed = failures.suppressed.saturating_add(1);
            FailureReport {
                source,
                report: false,
                suppression_starts: failures.suppressed == 1,
                suppressed_earlier: 0,
                suppressed_evicted: 0,
            }
        }
    }

    /// Drops the sources whose window has closed, keeping the count of the
    /// failures they left unreported.
    fn prune(&mut self, now: Instant) {
        let mut evicted: u64 = 0;
        self.peers.retain(|_, failures| {
            let open = now.duration_since(failures.window_start) < FAILED_AUTH_WINDOW;
            if !open {
                evicted = evicted.saturating_add(failures.suppressed);
            }
            open
        });
        self.evicted_suppressed = self.evicted_suppressed.saturating_add(evicted);
        self.last_prune = Some(now);
    }

    /// Takes the counts left unreported by the windows that have closed at
    /// `now`, one per source and ordered by source, then the count of the
    /// sources that are no longer tracked.
    ///
    /// The sources whose window has closed are dropped, so their next failure
    /// opens a new window and carries no earlier count.
    fn take_closed(&mut self, now: Instant) -> Vec<SuppressedFailures> {
        let mut pending = Vec::new();
        self.peers.retain(|source, failures| {
            let open = now.duration_since(failures.window_start) < FAILED_AUTH_WINDOW;
            if !open && failures.suppressed > 0 {
                pending.push(SuppressedFailures {
                    source: source.clone(),
                    count: failures.suppressed,
                });
            }
            open
        });
        pending.sort_by(|a, b| a.source.cmp(&b.source));
        self.push_evicted(&mut pending);
        pending
    }

    /// Takes every count left unreported so far, whether or not its window
    /// has closed, in the order of [`take_closed`](Self::take_closed).
    ///
    /// A source whose window is still open stays tracked with its budget
    /// spent and its count at zero.
    fn take_all(&mut self) -> Vec<SuppressedFailures> {
        let mut pending = Vec::new();
        for (source, failures) in &mut self.peers {
            let count = std::mem::take(&mut failures.suppressed);
            if count > 0 {
                pending.push(SuppressedFailures {
                    source: source.clone(),
                    count,
                });
            }
        }
        pending.sort_by(|a, b| a.source.cmp(&b.source));
        self.push_evicted(&mut pending);
        pending
    }

    fn push_evicted(&mut self, pending: &mut Vec<SuppressedFailures>) {
        let count = std::mem::take(&mut self.evicted_suppressed);
        if count > 0 {
            pending.push(SuppressedFailures {
                source: FAILED_AUTH_EVICTED_SOURCE.to_string(),
                count,
            });
        }
    }
}

/// The failed-authentication counts, shared by every route the auth
/// middleware guards.
static FAILED_AUTH: LazyLock<Mutex<FailedAuthThrottle>> =
    LazyLock::new(|| Mutex::new(FailedAuthThrottle::new()));

/// The time the failed-authentication windows are measured on: the runtime's
/// clock, so a test can drive the windows with paused time.
fn failed_auth_now() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// What a request refused for its origin adds to its failure report (#3183).
struct OriginRefusal<'a> {
    /// The `Origin` and `Sec-Fetch-Site` the request declared.
    origin: &'a helios_auth::RequestOrigin,
    /// The owner of the session the request's cookie names, when this node
    /// holds such a session.
    user: Option<&'a helios_auth::SessionPrincipal>,
}

/// Logs and audits one failed authentication, within the peer's budget.
///
/// `peer` is the address the request is attributed to: the TCP peer, or the
/// client a trusted proxy forwarded the request for (`HFS_TRUSTED_PROXIES`).
///
/// The first [`FAILED_AUTH_REPORTED_PER_WINDOW`] failures from a peer in a
/// [`FAILED_AUTH_WINDOW`] each write an AuditEvent with outcome `8` (unless
/// the path is excluded from auditing) and, for anything but a missing
/// header, a `warn!` line. Later ones in the window are counted and logged
/// at `debug!`; the first of them also writes one `warn!` line and one
/// AuditEvent saying that counting has started (#3501). The count is reported
/// as one summary line and one summary AuditEvent once the window has closed:
/// with the peer's next failure, by the task
/// [`spawn_failed_auth_summary_flush`] starts, or at shutdown by
/// [`flush_failed_auth_summaries`], whichever comes first.
///
/// Neither the notice nor the summary is about one request, so both are
/// written whatever path the counted failures were for.
///
/// A session cookie refused for the request's origin (`refusal`) is a failure
/// like any other and draws on the same budget: a request needs no credential
/// to be refused that way. When it is reported, its line and its event carry
/// the declared origin and the session's user.
async fn report_auth_failure(
    auth_state: &AuthMiddlewareState,
    peer: Option<IpAddr>,
    path: &str,
    method: &str,
    err: &AuthError,
    refusal: Option<&OriginRefusal<'_>>,
) {
    let report = FAILED_AUTH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .note(peer, failed_auth_now());

    let sink: &dyn AuditSink = &*auth_state.audit_sink;
    let observer = auth_state.audit_source_observer.as_str();
    if report.suppressed_earlier > 0 {
        record_suppressed_failures(sink, observer, report.suppressed_earlier, &report.source).await;
    }
    if report.suppressed_evicted > 0 {
        record_suppressed_failures(
            sink,
            observer,
            report.suppressed_evicted,
            FAILED_AUTH_EVICTED_SOURCE,
        )
        .await;
    }

    if !report.report {
        if report.suppression_starts {
            warn!(
                peer = %report.source,
                window_secs = FAILED_AUTH_WINDOW.as_secs(),
                "Repeated authentication failures: further ones from this peer are counted, \
                 not logged or audited one by one, until the window closes"
            );
            let event = AuditEventBuilder::new(observer)
                .action(AuditAction::Execute)
                .outcome("8")
                .outcome_desc(format!(
                    "More than {FAILED_AUTH_REPORTED_PER_WINDOW} failed authentications from {} \
                     within {} seconds: further ones in this window are counted, not recorded \
                     individually",
                    report.source,
                    FAILED_AUTH_WINDOW.as_secs()
                ))
                .build();
            sink.record(event).await;
        }
        debug!(error = %err, path = %path, peer = %report.source, "Authentication failed");
        return;
    }

    if let Some(refusal) = refusal {
        warn!(
            path = %path,
            method = %method,
            origin = refusal.origin.origin.as_deref().unwrap_or(""),
            sec_fetch_site = refusal.origin.sec_fetch_site.as_deref().unwrap_or(""),
            sub = refusal.user.map(|u| u.subject.as_str()).unwrap_or(""),
            "Session cookie refused: cross-origin request"
        );
        if !auth_state.audit_exclusion_filter.is_excluded(path, method) {
            crate::audit::record_cross_origin_refusal(
                auth_state.audit_sink.as_ref(),
                &auth_state.audit_source_observer,
                refusal.origin,
                refusal.user,
            )
            .await;
        }
        return;
    }

    if !matches!(err, AuthError::MissingToken) {
        warn!(error = %err, path = %path, "Authentication failed");
    }
    if !auth_state.audit_exclusion_filter.is_excluded(path, method) {
        let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
            .action(AuditAction::Execute)
            .outcome("8")
            .outcome_desc(err.to_string())
            .build();
        auth_state.audit_sink.record(event).await;
    }
}

/// Writes the one log line and the one AuditEvent that stand for `count`
/// failed authentications from `source` that were not reported one by one.
async fn record_suppressed_failures(
    sink: &dyn AuditSink,
    source_observer: &str,
    count: u64,
    source: &str,
) {
    warn!(
        count,
        peer = %source,
        "Authentication failures that were not logged or audited one by one"
    );
    let event = AuditEventBuilder::new(source_observer)
        .action(AuditAction::Execute)
        .outcome("8")
        .outcome_desc(format!(
            "{count} further failed authentications from {source} were not recorded individually"
        ))
        .build();
    sink.record(event).await;
}

/// Writes the summary of every count in `throttle` whose window has closed
/// at `now`.
async fn flush_closed_failed_auth_windows(
    throttle: &Mutex<FailedAuthThrottle>,
    sink: &dyn AuditSink,
    source_observer: &str,
    now: Instant,
) {
    let pending = throttle
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take_closed(now);
    for SuppressedFailures { source, count } in pending {
        record_suppressed_failures(sink, source_observer, count, &source).await;
    }
}

/// Writes the summary of every failed authentication counted so far and not
/// yet reported, whether or not its window has closed (#3501).
///
/// For graceful shutdown, before the audit sink's final flush: the counts
/// live in this process only. Does nothing when no failure is pending.
pub async fn flush_failed_auth_summaries(sink: &dyn AuditSink, source_observer: &str) {
    let pending = FAILED_AUTH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take_all();
    for SuppressedFailures { source, count } in pending {
        record_suppressed_failures(sink, source_observer, count, &source).await;
    }
}

/// Starts the task that writes the summary of a peer's counted failed
/// authentications once its window has closed, when the peer has not failed
/// again by then (#3501). A summary is written within 10 seconds of its
/// window closing, to `auth_state`'s audit sink, once per source per window.
///
/// The task holds `auth_state` weakly and ends once it is dropped; it ends
/// with the runtime otherwise. A panic in it is logged and the task
/// restarted. Call it once per process, and only when the audit sink keeps
/// what it is given. Does nothing outside a Tokio runtime.
pub fn spawn_failed_auth_summary_flush(auth_state: &Arc<AuthMiddlewareState>) {
    if tokio::runtime::Handle::try_current().is_err() {
        warn!(
            "No Tokio runtime available; counted authentication failures are summarised only \
             with the same peer's next failure"
        );
        return;
    }
    drop(tokio::spawn(supervise_failed_auth_flush(
        LazyLock::force(&FAILED_AUTH),
        Arc::downgrade(auth_state),
        FAILED_AUTH_FLUSH_INTERVAL,
    )));
}

/// Runs [`run_failed_auth_flush`] as a worker task and restarts it, after
/// `interval`, when it panics. Stops when the worker returns or is cancelled,
/// or when `auth_state` is gone by restart time.
async fn supervise_failed_auth_flush(
    throttle: &'static Mutex<FailedAuthThrottle>,
    auth_state: Weak<AuthMiddlewareState>,
    interval: Duration,
) {
    loop {
        let mut worker = crate::dashboard::AbortOnDrop(tokio::spawn(run_failed_auth_flush(
            throttle,
            auth_state.clone(),
            interval,
        )));
        let error = match (&mut worker.0).await {
            Ok(()) => return,
            Err(error) if error.is_cancelled() => return,
            Err(error) => error,
        };
        let message = match error.try_into_panic() {
            Ok(payload) => crate::dashboard::panic_message(payload.as_ref()),
            Err(error) => error.to_string(),
        };
        error!(
            panic = %message,
            restart_in_ms = interval.as_millis() as u64,
            "Failed-authentication summary flush panicked; restarting it"
        );
        tokio::time::sleep(interval).await;
        if auth_state.strong_count() == 0 {
            return;
        }
    }
}

/// The loop body: every `interval`, writes the summaries of the windows that
/// have closed. Returns once `auth_state` is gone.
async fn run_failed_auth_flush(
    throttle: &'static Mutex<FailedAuthThrottle>,
    auth_state: Weak<AuthMiddlewareState>,
    interval: Duration,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let Some(auth_state) = auth_state.upgrade() else {
            return;
        };
        flush_closed_failed_auth_windows(
            throttle,
            &*auth_state.audit_sink,
            &auth_state.audit_source_observer,
            failed_auth_now(),
        )
        .await;
    }
}

/// What a request's web-UI session cookie amounts to (issue #1449).
enum SessionBearer {
    /// The bearer the session stands for.
    Bearer(String),
    /// No usable session: none is configured, the request carries no session
    /// cookie, or the session's access token has expired and could not be
    /// refreshed, which drops the session.
    NoSession,
    /// The request carries a session cookie but came from another origin, a
    /// sibling subdomain included, so the cookie was not looked at as a
    /// credential. Holds the owner of the session the cookie names, when
    /// this node holds such a session.
    RefusedForOrigin(Option<helios_auth::SessionPrincipal>),
}

/// Resolves the session cookie of a request that sent no `Authorization`.
///
/// The cookie stands in for a bearer only when the request comes from this
/// origin ([`helios_auth::is_cross_origin`]), whatever its method: a read
/// from another origin runs searches as the user and keeps the session
/// alive just as a write would.
async fn session_bearer(
    auth_state: &AuthMiddlewareState,
    headers: &axum::http::HeaderMap,
) -> SessionBearer {
    let Some(sessions) = auth_state.sessions.as_ref() else {
        return SessionBearer::NoSession;
    };
    let Some(session_id) = helios_auth::cookie_value(headers, sessions.config().session_cookie())
    else {
        return SessionBearer::NoSession;
    };
    if helios_auth::is_cross_origin(headers, &auth_state.public_base_url) {
        return SessionBearer::RefusedForOrigin(
            sessions.get(&session_id).map(|session| session.principal),
        );
    }
    match sessions.access_token(&session_id).await {
        helios_auth::AccessOutcome::Token(token) => {
            SessionBearer::Bearer(format!("Bearer {token}"))
        }
        helios_auth::AccessOutcome::NoSession => SessionBearer::NoSession,
    }
}

/// Authentication middleware.
///
/// Validates the `Authorization: Bearer <token>` header using the configured
/// [`AuthProvider`]. On success, inserts a [`Principal`] into request extensions.
/// On failure, returns a 401 Unauthorized response with an OperationOutcome.
///
/// Exempt paths (health, metadata, SMART discovery) bypass authentication.
pub async fn auth_middleware(
    State(auth_state): State<Arc<AuthMiddlewareState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let method = request.method().to_string();
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| {
            client_addr(addr.ip(), request.headers(), &auth_state.trusted_proxies)
        });

    // Skip auth for exempt paths
    if is_exempt_path(&path) {
        debug!(path = %path, "Exempt path, skipping authentication");
        return next.run(request).await;
    }

    // Extract Authorization header
    let auth_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // A browser signed in through the web UI carries a session cookie, not a
    // bearer (#1449). Turn a valid session into the bearer it stands for and
    // let the normal validation below run on it. Only when the request sent no
    // `Authorization` of its own — an explicit bearer always wins — and never
    // for a request from another origin, so no other origin can ride the
    // cookie.
    let auth_header = match auth_header {
        Some(h) => Some(h),
        None => match session_bearer(&auth_state, request.headers()).await {
            SessionBearer::Bearer(bearer) => {
                if let Ok(value) = bearer.parse() {
                    request.headers_mut().insert(header::AUTHORIZATION, value);
                }
                Some(bearer)
            }
            SessionBearer::NoSession => None,
            SessionBearer::RefusedForOrigin(user) => {
                let origin = helios_auth::RequestOrigin::from_headers(request.headers());
                report_auth_failure(
                    &auth_state,
                    peer,
                    &path,
                    &method,
                    &AuthError::CrossOriginRefused,
                    Some(&OriginRefusal {
                        origin: &origin,
                        user: user.as_ref(),
                    }),
                )
                .await;
                return unauthorized_response(&AuthError::CrossOriginRefused.to_string());
            }
        },
    };

    let auth_header = match auth_header {
        Some(h) => h,
        None => {
            report_auth_failure(
                &auth_state,
                peer,
                &path,
                &method,
                &AuthError::MissingToken,
                None,
            )
            .await;
            return unauthorized_response("Missing Authorization header");
        }
    };

    // Validate token
    match auth_state.provider.authenticate(&auth_header).await {
        Ok(principal) => {
            debug!(
                sub = %principal.subject(),
                iss = %principal.issuer(),
                "Authentication successful"
            );
            if !auth_state
                .audit_exclusion_filter
                .is_excluded(&path, &method)
            {
                let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
                    .action(AuditAction::Execute)
                    .outcome("0")
                    .principal(&principal)
                    .build();
                auth_state.audit_sink.record(event).await;
            }
            request
                .extensions_mut()
                .insert(crate::audit::audit_agent(&principal));
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(err) => {
            report_auth_failure(&auth_state, peer, &path, &method, &err, None).await;
            unauthorized_response(&err.to_string())
        }
    }
}

/// Authorization middleware.
///
/// Checks the [`Principal`]'s SMART scopes against the requested FHIR operation
/// and resource type. Returns 403 Forbidden if the principal lacks sufficient scopes.
///
/// The grant's [`AccessScope`] is stored in the request extensions for the
/// handlers. When it is [`AccessScope::PatientCompartment`] — the operation is
/// granted only by a `patient/` scope — the request is confined to the launch
/// patient's compartment (#1618): the route must be one declared as confined
/// ([`patient_compartment_check`]), and the handlers then filter
/// searches and check instance payloads through
/// [`crate::patient_compartment::PatientCompartment`]. A token whose resource
/// scopes are all `patient/` scopes is also refused every endpoint this layer
/// does not classify, except the root batch endpoint whose handler authorizes
/// each entry itself.
///
/// A request granted here can still be refused by its handler, on a scope
/// check of its own (a conditional write without `search`, a payload outside
/// the launch patient's compartment). When the response to a granted request
/// is a `403`, a denial event (outcome `8`) is recorded after the grant, with
/// the handler's reason, so the trail does not end on "Granted".
///
/// An operation this layer does not classify is authorized by its handler
/// alone (`$reindex`, `$bulk-submit`, system `$export`, `$purge`, the job
/// routes), and no grant is recorded for it. When such a handler answers
/// `403` with a reason, one denial event (outcome `8`) is recorded here,
/// naming the caller, the method and path, and the reason (#3500) — unless
/// the refusal was already recorded: by the audit middleware, which marks the
/// response [`DenialRecorded`], or by the handler itself (the SQL-on-FHIR
/// operations audit their own scope decision). A path excluded from auditing
/// records nothing.
///
/// If no [`Principal`] is present in extensions (exempt path or auth disabled),
/// the request passes through.
pub async fn authz_middleware(
    State(auth_state): State<Arc<AuthMiddlewareState>>,
    mut request: Request,
    next: Next,
) -> Response {
    // If no principal, pass through (exempt path or auth disabled)
    let principal = match request.extensions().get::<Principal>() {
        Some(p) => p.clone(),
        None => return next.run(request).await,
    };

    let path = request.uri().path().to_string();
    let method = request.method().clone();

    // What the request needs is what its route declares. Under URL-path
    // tenant routing the tenant prefix has not been stripped yet (that
    // happens downstream, inside the FHIR router), so strip it here first.
    let routed = routed_path(&path, auth_state.tenant_url_routing);
    let matched_route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string());
    let classified = classify(matched_route.as_deref(), &path, &routed, method.as_str());
    let mut granted = None;
    match classified {
        Classified::Operation(resource_type, operation) => {
            match SmartScopePolicy::check(&principal, &resource_type, operation) {
                Ok(scope) => {
                    if let AccessScope::PatientCompartment { patient_id } = &scope
                        && let Err(reason) = patient_compartment_check(
                            matched_route.as_deref(),
                            &path,
                            &routed,
                            method.as_str(),
                            patient_id,
                        )
                    {
                        warn!(
                            sub = %principal.subject(),
                            resource_type = %resource_type,
                            operation = %operation,
                            "Authorization denied: not available under a patient/ scope"
                        );
                        let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
                            .action(AuditAction::Execute)
                            .outcome("8")
                            .outcome_desc(format!(
                                "Forbidden: {operation} on {resource_type} under a patient/ scope"
                            ))
                            .principal(&principal)
                            .resource(&resource_type, "")
                            .build();
                        auth_state.audit_sink.record(event).await;
                        return forbidden_response(&reason);
                    }
                    debug!(
                        sub = %principal.subject(),
                        resource_type = %resource_type,
                        operation = %operation,
                        access = ?scope,
                        "Authorization granted"
                    );
                    let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
                        .action(AuditAction::Execute)
                        .outcome("0")
                        .outcome_desc(format!("Granted: {operation} on {resource_type}"))
                        .principal(&principal)
                        .resource(&resource_type, "")
                        .build();
                    auth_state.audit_sink.record(event).await;
                    request.extensions_mut().insert(scope);
                    granted = Some((resource_type, operation));
                }
                Err(err) => {
                    warn!(
                        sub = %principal.subject(),
                        resource_type = %resource_type,
                        operation = %operation,
                        "Authorization denied"
                    );
                    let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
                        .action(AuditAction::Execute)
                        .outcome("8")
                        .outcome_desc(format!("Forbidden: {operation} on {resource_type}"))
                        .principal(&principal)
                        .resource(&resource_type, "")
                        .build();
                    auth_state.audit_sink.record(event).await;
                    return forbidden_response(&err.to_string());
                }
            }
        }
        // An endpoint this layer does not classify (system history, system
        // `$export`, `$bulk-submit`, the console, …) is either unauthorized
        // here or authorizes itself in its handler. None of them can be
        // confined to a patient compartment, so a token that holds nothing
        // but `patient/` scopes is refused all of them — except the root
        // batch/transaction endpoint, whose handler judges every entry.
        Classified::Unclassified {
            admits_patient_scope: false,
        } if principal.scopes.is_patient_only() => {
            warn!(
                sub = %principal.subject(),
                path = %path,
                "Authorization denied: endpoint not available under a patient/ scope"
            );
            let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
                .action(AuditAction::Execute)
                .outcome("8")
                .outcome_desc(format!("Forbidden: {path} under a patient/ scope"))
                .principal(&principal)
                .build();
            auth_state.audit_sink.record(event).await;
            return forbidden_response(PATIENT_SCOPE_ENDPOINT_REFUSED);
        }
        Classified::Unclassified { .. } => {}
    }

    let (response, recorded_by_handler) =
        crate::audit::tracking_handler_denials(next.run(request)).await;
    if response.status() != StatusCode::FORBIDDEN {
        return response;
    }
    let reason = response
        .extensions()
        .get::<ForbiddenReason>()
        .map(ForbiddenReason::capped);
    if let Some((resource_type, operation)) = granted {
        let outcome_desc = handler_denial_desc(operation, &resource_type, reason.as_deref());
        warn!(
            sub = %principal.subject(),
            resource_type = %resource_type,
            operation = %operation,
            "Authorization denied by the handler after the scope grant"
        );
        let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
            .action(AuditAction::Execute)
            .outcome("8")
            .outcome_desc(outcome_desc)
            .principal(&principal)
            .resource(&resource_type, "")
            .build();
        auth_state.audit_sink.record(event).await;
    } else if let Some(reason) = reason
        && !recorded_by_handler
        && response.extensions().get::<DenialRecorded>().is_none()
        && !auth_state
            .audit_exclusion_filter
            .is_excluded(&path, method.as_str())
    {
        warn!(
            sub = %principal.subject(),
            method = %method,
            path = %path,
            "Authorization denied by the handler"
        );
        let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
            .action(AuditAction::Execute)
            .outcome("8")
            .outcome_desc(unclassified_denial_desc(method.as_str(), &path, &reason))
            .principal(&principal)
            .build();
        auth_state.audit_sink.record(event).await;
    }
    response
}

/// The outcome description of the denial recorded when a handler answers
/// `403` to a request this layer did not classify: the method and path, as
/// there is no resource type to name, then the handler's reason.
fn unclassified_denial_desc(method: &str, path: &str, reason: &str) -> String {
    format!("Forbidden: {method} {path}: {reason}")
}

/// The outcome description of the denial recorded when a handler answers
/// `403` to a request this layer granted: the operation and type the grant
/// named, then the handler's reason when the response carries one.
fn handler_denial_desc(
    operation: FhirOperation,
    resource_type: &str,
    reason: Option<&str>,
) -> String {
    match reason {
        Some(reason) => format!("Forbidden: {operation} on {resource_type}: {reason}"),
        None => format!("Forbidden: {operation} on {resource_type}"),
    }
}

/// The refusal for an endpoint a `patient/` scope cannot reach.
const PATIENT_SCOPE_ENDPOINT_REFUSED: &str = "This endpoint is not available under a patient/ scope: it cannot be confined to the launch patient's compartment";

/// Whether an unclassified path may proceed for a token holding only
/// `patient/` scopes: the root batch/transaction endpoint only, whose handler
/// authorizes each entry itself.
fn patient_only_unclassified_path_allowed(routed_path: &str) -> bool {
    let segments: Vec<&str> = routed_path.split('/').filter(|s| !s.is_empty()).collect();
    // A `Patient/$export` job is confined to the launch patient when it is
    // started, and its handlers admit a patient-only token only as the
    // job's owner under that same launch patient.
    segments.is_empty() || is_bulk_export_job_route(&segments)
}

/// `GET|DELETE /export-status/{job}` and `GET /export-file/{job}/{part}`: the
/// poll, cancel and download routes of a `$export` job.
fn is_bulk_export_job_route(segments: &[&str]) -> bool {
    matches!(segments, ["export-status", _] | ["export-file", _, _])
}

/// The asynchronous job routes: `$export`'s status and file routes,
/// `$sql-export`'s `/export/{job}/status|result|{file}`, and `$bulk-submit`'s
/// status and file routes. Their segments are not resource types, so the
/// middleware does not judge them as resource operations; each handler admits
/// the principal that started the job, or a wildcard reader (`$export`,
/// `$sql-export`) or a `system/bulk-submit` holder (`$bulk-submit`).
fn is_handler_authorized_job_route(segments: &[&str]) -> bool {
    is_bulk_export_job_route(segments)
        || matches!(
            segments,
            ["export", _, _] | ["bulk-submit-status", _] | ["bulk-submit-file", _, _]
        )
}

/// The `403` text for something a compartment-confined grant may not do.
fn patient_scope_refusal(what: &str) -> String {
    format!(
        "{what} is not available under a patient/ scope: it cannot be confined to the launch patient's compartment"
    )
}

/// Authorizes one operation a Bundle entry invokes as this layer authorizes
/// the direct request, from what the operation's route declares (#868).
///
/// `path` is the path the FHIR router would be handed. The error is the `403`
/// the direct request gets, with `context` naming the entry. A route that runs
/// no scope check here is authorized by its handler, which a Bundle entry does
/// not go through, so it is refused.
pub(crate) fn authorize_entry_operation(
    principal: &Principal,
    method: &str,
    path: &str,
    context: &str,
) -> Result<(), RestError> {
    let forbidden = |message: String| RestError::Forbidden {
        message: format!("{message} ({context})"),
    };
    let Classified::Operation(resource_type, operation) = classify(None, path, path, method) else {
        return Err(forbidden(format!(
            "{method} {path} is not available in a Bundle entry"
        )));
    };
    match SmartScopePolicy::check(principal, &resource_type, operation) {
        Ok(AccessScope::Unrestricted) => Ok(()),
        Ok(AccessScope::PatientCompartment { patient_id }) => {
            patient_compartment_check(None, path, path, method, &patient_id).map_err(forbidden)
        }
        Err(_) => Err(forbidden(format!(
            "Insufficient scope for {operation} on {resource_type}"
        ))),
    }
}

/// Whether a compartment-confined grant may proceed with a request (#1618):
/// only where the handler confines itself to the launch patient's
/// compartment. Anything else is refused with the reason returned.
///
/// The decision is the [`PatientAccess`] the request's route declares
/// (#3788), read with the segments that route binds. The route is resolved as
/// in [`classify`]. A request no declared route serves keeps the decision of
/// [`unrouted_patient_compartment_check`].
///
/// Allowed:
/// - `GET|HEAD /{type}` and `POST /{type}/_search` (the search is filtered to
///   the compartment), `POST /{type}` (the payload is checked);
/// - `GET|HEAD|PUT|PATCH|DELETE /{type}/{id}` and `GET /{type}/{id}/_history`,
///   `GET /{type}/{id}/_history/{vid}` (the stored payload is checked);
/// - `GET /Patient/{launch}/{type}` and `/Patient/{launch}/*` compartment
///   searches, and `Patient/{launch}/$everything`, for the launch patient only;
/// - type-level `Patient/$everything` and `Patient/$export`, which narrow to the
///   launch patient themselves.
///
/// Refused: type and system history, the history deletes, conditional
/// (type-level) update, patch and delete, another patient's or another
/// compartment's searches and `$everything`, `Group/{id}/$export`, and every
/// other `$`-operation.
fn patient_compartment_check(
    matched_route: Option<&str>,
    path: &str,
    routed: &str,
    method: &str,
    patient_id: &str,
) -> Result<(), String> {
    let (route, dispatched) = dispatched_route(matched_route, path, routed);
    if let Some(pattern) = route
        && let Some(requirement) = requirements::requirement(pattern, method)
        && let Some(access) = requirement.patient_access()
    {
        return declared_patient_access(pattern, access, dispatched, routed, patient_id);
    }
    unrouted_patient_compartment_check(routed, method, patient_id)
}

/// [`patient_compartment_check`] for a path handed to the FHIR router.
#[cfg(test)]
fn patient_compartment_path_check(
    routed_path: &str,
    method: &str,
    patient_id: &str,
) -> Result<(), String> {
    patient_compartment_check(None, routed_path, routed_path, method, patient_id)
}

/// The decision a declared route states for a compartment-confined grant.
///
/// `dispatched` is the path `pattern` matched; `routed` is the path named in
/// a refusal. A parameter the access names but the route does not bind is
/// refused.
fn declared_patient_access(
    pattern: &str,
    access: PatientAccess,
    dispatched: &str,
    routed: &str,
    patient_id: &str,
) -> Result<(), String> {
    let refuse = |what: &str| -> Result<(), String> { Err(patient_scope_refusal(what)) };
    let bound = |parameter: &str| requirements::bound_segment(pattern, dispatched, parameter);
    // A `$` or `_` name where a route binds an id or a type is an operation
    // or a control path that no route serves.
    let admit = |segment: &str| {
        if segment.starts_with('$') {
            refuse(&format!("the {segment} operation"))
        } else if segment.starts_with('_') {
            refuse(routed)
        } else {
            Ok(())
        }
    };
    match access {
        PatientAccess::Confined => Ok(()),
        PatientAccess::Refused(what) => refuse(what),
        PatientAccess::ConfinedInstance => match bound(requirements::ID_PARAMETER) {
            Some(id) => admit(id),
            None => refuse(routed),
        },
        PatientAccess::LaunchPatient(otherwise) => {
            if bound(requirements::ID_PARAMETER) == Some(patient_id) {
                Ok(())
            } else {
                refuse(otherwise)
            }
        }
        PatientAccess::LaunchPatientCompartment => {
            let Some(target) = bound(requirements::TARGET_TYPE_PARAMETER) else {
                return refuse(routed);
            };
            admit(target)?;
            if bound(requirements::COMPARTMENT_TYPE_PARAMETER) == Some("Patient")
                && bound(requirements::COMPARTMENT_ID_PARAMETER) == Some(patient_id)
            {
                Ok(())
            } else {
                refuse("a search in another compartment")
            }
        }
    }
}

/// The compartment-confined decision for a request that no declared route
/// serves: a path the router answers `404`, a method it answers `405`, or a
/// route outside the FHIR router. Nothing here decides a request that reaches
/// a FHIR handler; this is the decision by path shape those requests had
/// before routes declared their [`PatientAccess`], kept so that they are
/// refused or passed on exactly as before.
fn unrouted_patient_compartment_check(
    routed_path: &str,
    method: &str,
    patient_id: &str,
) -> Result<(), String> {
    let segments: Vec<&str> = routed_path.split('/').filter(|s| !s.is_empty()).collect();
    let refuse = |what: &str| Err(patient_scope_refusal(what));
    let is_control = |s: &str| s.starts_with('_') || s.starts_with('$');
    match segments.as_slice() {
        ["_history"] => refuse("system-level history"),
        [_type] => match method {
            "GET" | "HEAD" | "POST" => Ok(()),
            _ => refuse("a conditional update, patch or delete"),
        },
        [_type, "_search"] => Ok(()),
        [_type, "_history"] => refuse("type-level history"),
        ["Patient", "$everything"] | ["Patient", "$export"] => Ok(()),
        [_type, op] if op.starts_with('$') => refuse(&format!("the {op} operation")),
        [_type, second] if is_control(second) => refuse(routed_path),
        [_type, _id] => Ok(()),
        [_type, _id, "_history"] => match method {
            "GET" | "HEAD" => Ok(()),
            _ => refuse("deleting a resource's history"),
        },
        ["Patient", id, "$everything"] if *id == patient_id => Ok(()),
        [_type, _id, op] if op.starts_with('$') => refuse(&format!("the {op} operation")),
        [_type, _id, third] if third.starts_with('_') => refuse(routed_path),
        ["Patient", id, _target] if *id == patient_id => Ok(()),
        [_compartment, _id, _target] => refuse("a search in another compartment"),
        [_type, _id, "_history", _vid] => match method {
            "GET" | "HEAD" => Ok(()),
            _ => refuse("deleting a version of a resource"),
        },
        _ => refuse(routed_path),
    }
}

/// Authorization middleware for the console's **cross-tenant** admin endpoints
/// (`/console/metrics/tenants`, `/console/metrics/traffic`).
///
/// These surface data spanning every tenant — the full tenant roster and sizes,
/// server-wide traffic — so, unlike the per-tenant console endpoints, they must
/// not be reachable by ordinary user- or patient-context tokens. This layer
/// requires a **system-context, all-resource** scope carrying the permission
/// bit the request's method implies (see [`admin_tier_permission`]): `system/*.r`
/// to look, `system/*.c` to register a tenant, `system/*.d` to deregister or
/// purge one. Anything less is rejected `403`.
///
/// A token that carries a tenant claim is rejected `403` on every method,
/// whatever its scopes: the claim confines it to one tenant on the FHIR routes,
/// so it is not a cross-tenant administrator (#2673). Only a token without a
/// tenant claim reaches the scope check.
///
/// Consistent with [`authz_middleware`], if no [`Principal`] is present (auth
/// disabled server-wide, or an exempt path) the request passes through, so this
/// tier stays open in the same dev-mode configurations as every other route.
pub async fn admin_authz_middleware(
    State(auth_state): State<Arc<AuthMiddlewareState>>,
    request: Request,
    next: Next,
) -> Response {
    // If no principal, pass through (auth disabled). Matches authz_middleware.
    let principal = match request.extensions().get::<Principal>() {
        Some(p) => p.clone(),
        None => return next.run(request).await,
    };

    let path = request.uri().path().to_string();
    let method = request.method().clone();
    let (permission, letter) = admin_tier_permission(&method);

    // A token bound to a tenant by its claim is not a cross-tenant
    // administrator, whatever scopes it holds: the FHIR routes confine it to
    // its own tenant, and this tier lists, registers and purges every tenant.
    // The test is the tenant extractor's: only an empty claim counts as no
    // claim. A blank or unparseable one is refused on the FHIR routes, so it
    // is refused here too rather than read as a system token.
    if let Some(tenant) = principal.tenant_id().filter(|t| !t.is_empty()) {
        warn!(
            sub = %principal.subject(),
            tenant = %tenant,
            method = %method,
            path = %path,
            "Console admin authorization denied: token is bound to a tenant"
        );
        let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
            .action(AuditAction::Execute)
            .outcome("8")
            .outcome_desc(format!(
                "Forbidden: console admin access to {method} {path} refused for a token bound to tenant {tenant}"
            ))
            .principal(&principal)
            .build();
        auth_state.audit_sink.record(event).await;
        return forbidden_response(
            "A token bound to a tenant cannot use the cross-tenant admin API; use a \
             system-level token that carries no tenant claim",
        );
    }

    if principal.scopes.has_system_scope(permission) {
        debug!(
            sub = %principal.subject(),
            method = %method,
            path = %path,
            "Console admin authorization granted"
        );
        let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
            .action(AuditAction::Execute)
            .outcome("0")
            .outcome_desc(format!("Granted: console admin access to {method} {path}"))
            .principal(&principal)
            .build();
        auth_state.audit_sink.record(event).await;
        next.run(request).await
    } else {
        warn!(
            sub = %principal.subject(),
            method = %method,
            path = %path,
            "Console admin authorization denied: system-level scope with `{letter}` required"
        );
        let event = AuditEventBuilder::new(&auth_state.audit_source_observer)
            .action(AuditAction::Execute)
            .outcome("8")
            .outcome_desc(format!(
                "Forbidden: console admin access to {method} {path} requires a system-level scope with `{letter}`"
            ))
            .principal(&principal)
            .build();
        auth_state.audit_sink.record(event).await;
        forbidden_response(&format!(
            "This endpoint requires a system-level scope with the `{letter}` permission (system/*.{letter})"
        ))
    }
}

/// The `system/*` permission bit the admin tier demands for a method, with
/// its SMART letter for the refusal: `r` to look (GET, HEAD, OPTIONS), `c` to
/// register (POST), `u` to change (PUT, PATCH), `d` to deregister or purge
/// (DELETE). No admin route mounts any other method; one that appeared would
/// be held to the delete bit rather than admitted on a read.
fn admin_tier_permission(method: &axum::http::Method) -> (SmartPermissions, &'static str) {
    use axum::http::Method;
    match *method {
        Method::GET | Method::HEAD | Method::OPTIONS => (SmartPermissions::READ, "r"),
        Method::POST => (SmartPermissions::CREATE, "c"),
        Method::PUT | Method::PATCH => (SmartPermissions::UPDATE, "u"),
        _ => (SmartPermissions::DELETE, "d"),
    }
}

/// Classify the FHIR operation for authorization, accounting for URL-path
/// tenant routing.
///
/// When `tenant_url_routing` is set (routing mode `url_path`/`both`), the
/// request path still carries its `/{tenant}` prefix at this layer — the router
/// strips it further downstream. Left in place, that leading segment shifts
/// every other segment right, so `/{tenant}/Patient/123` would resolve to the
/// compartment-search route and be authorized as `Search` on type `123`, and
/// `/{tenant}/Patient` as `Read`/`Create` on type `{tenant}` — the wrong
/// resource type entirely.
///
/// We therefore classify the tenant-stripped path, reusing the exact same
/// [`extract_tenant_from_path`] logic the router uses (so reserved paths and
/// real FHIR resource types are never mistaken for tenants).
///
/// In `header_only` mode `tenant_url_routing` is `false` and the raw path is
/// used verbatim, leaving behaviour byte-for-byte unchanged.
#[cfg(test)]
fn extract_operation_for_routing(
    path: &str,
    method: &str,
    tenant_url_routing: bool,
) -> Option<(String, FhirOperation)> {
    extract_operation(&routed_path(path, tenant_url_routing), method)
}

/// The path the FHIR router will dispatch to: the request path with its
/// URL-path tenant prefix stripped, when that routing mode is on.
///
/// The prefix is stripped BEFORE classifying, with the router's own
/// [`extract_tenant_from_path`], so the route resolved here is the one the
/// FHIR router dispatches to: `/_x/Patient/123`, where `_x` is a valid,
/// non-reserved tenant, is a read of `Patient/123`, not a compartment search
/// under a type named `_x`. `extract_tenant_from_path` returns `None` for
/// reserved first segments (real FHIR resource types, `metadata`, `_history`,
/// `console`, …), whose paths are classified as received.
fn routed_path(path: &str, tenant_url_routing: bool) -> String {
    if tenant_url_routing
        && let Some((_tenant, remaining)) =
            extract_tenant_from_path(path, &FhirVersion::default_enabled())
    {
        return remaining;
    }
    path.to_string()
}

/// Operations that are read-shaped regardless of HTTP method: both
/// `GET /{type}/$op` and `POST /{type}/{id}/$op` (and their instance-level
/// equivalents) return data and must be authorized as `FhirOperation::Read`,
/// never as the method-based fallthrough (`POST` → `Create`) would produce.
///
/// This MUST stay a narrow, explicit allowlist — add an operation only after
/// confirming it is read-only and needs no scope of its own. A destructive or
/// write-shaped `$`-operation (e.g. `$bulk-submit`, a genuine write) belongs
/// with the handler-authorized route shapes in `unrouted_operation` instead,
/// with its own handler-level check.
///
/// Only [`unrouted_operation`] reads this list. What a served route requires
/// is declared in [`requirements`].
///
/// `$export` (Bulk Data) is read-shaped: type-level `/{type}/$export` and
/// Group-instance `/Group/{id}/$export` return the exported data and are
/// authorized as a Read of the first-segment type, exactly as their `GET`
/// forms already are, so kicking one off with `POST` needs the same read scope,
/// not a write one (#1123). System-level `/$export` is `$`-first and so is
/// already method-agnostic (handled by the system-path guard below).
const READ_SHAPED_OPERATIONS: &[&str] = &["$everything", "$export", "$meta"];

/// Operations that write the resource they are invoked on: `POST
/// /{type}/{id}/$meta-add` and `$meta-delete` change its `meta` and store a new
/// version, so they are authorized as `FhirOperation::Update` of the
/// first-segment type, exactly as a `PUT` of that resource is — not as the
/// `POST` → `Create` fallthrough would classify them.
const UPDATE_SHAPED_OPERATIONS: &[&str] = &["$meta-add", "$meta-delete"];

/// What the authorization layer does with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Classified {
    /// Check the principal's scopes for this operation on this resource type.
    Operation(String, FhirOperation),
    /// Run no scope check: the route is public, its handler authorizes the
    /// caller itself, or nothing serves the request. A token holding only
    /// `patient/` scopes is refused unless `admits_patient_scope`.
    Unclassified { admits_patient_scope: bool },
}

/// What a request needs, read from the route it is dispatched to (#3464).
///
/// `matched_route` is the template axum recorded when this layer runs behind
/// the router's own matching; `path` is the request path as received. Where
/// the layer runs ahead of the FHIR router — under URL-path tenant routing,
/// before the tenant prefix is stripped — there is no such template, and
/// `routed`, the path the FHIR router will be handed, is resolved through the
/// same matcher over the same routes.
///
/// A route outside [`requirements`] (the console tier), a declared route that
/// does not serve the method (`405`) and a path no route matches (`404`) keep
/// the classification of [`unrouted_operation`].
fn classify(matched_route: Option<&str>, path: &str, routed: &str, method: &str) -> Classified {
    let (route, dispatched) = dispatched_route(matched_route, path, routed);
    if let Some(pattern) = route
        && let Some(requirement) = requirements::requirement(pattern, method)
        && let Some(classified) = declared(pattern, requirement, dispatched)
    {
        return classified;
    }
    match unrouted_operation(routed, method) {
        Some((resource_type, operation)) => Classified::Operation(resource_type, operation),
        None => Classified::Unclassified {
            admits_patient_scope: patient_only_unclassified_path_allowed(routed),
        },
    }
}

/// The declared route a request is dispatched to, with the path that route
/// matched: the matched template and the request path behind the router, the
/// resolved route and the tenant-stripped path ahead of it.
fn dispatched_route<'p>(
    matched_route: Option<&str>,
    path: &'p str,
    routed: &'p str,
) -> (Option<&'static str>, &'p str) {
    match matched_route {
        Some(template) => (requirements::declared_route(template), path),
        None => (requirements::route_for_path(routed), routed),
    }
}

/// The classification a declared route asks for. The resource type is the
/// segment the route binds as its type parameter, or the type the route names.
fn declared(pattern: &str, requirement: RouteRequirement, dispatched: &str) -> Option<Classified> {
    let bound = |parameter: &str| {
        requirements::bound_segment(pattern, dispatched, parameter).map(str::to_string)
    };
    Some(match requirement {
        RouteRequirement::Handler => Classified::Unclassified {
            admits_patient_scope: false,
        },
        RouteRequirement::Public | RouteRequirement::HandlerAdmitsPatientScope => {
            Classified::Unclassified {
                admits_patient_scope: true,
            }
        }
        RouteRequirement::OnType(resource_type, operation, _) => {
            Classified::Operation(resource_type.to_string(), operation)
        }
        RouteRequirement::OnPathType(operation, _) => {
            Classified::Operation(bound(requirements::RESOURCE_TYPE_PARAMETER)?, operation)
        }
        RouteRequirement::OnCompartmentTarget(operation, _) => {
            Classified::Operation(bound(requirements::TARGET_TYPE_PARAMETER)?, operation)
        }
    })
}

/// The resource type and operation the authorization layer checks for a path
/// handed to the FHIR router, when it checks one.
#[cfg(test)]
fn extract_operation(path: &str, method: &str) -> Option<(String, FhirOperation)> {
    match classify(None, path, path, method) {
        Classified::Operation(resource_type, operation) => Some((resource_type, operation)),
        Classified::Unclassified { .. } => None,
    }
}

/// The resource type and operation of a request that no declared route
/// serves: a path the router answers `404`, a method it answers `405`, or a
/// route outside the FHIR router. Nothing here decides a request that reaches
/// a FHIR handler; this is the classification by path shape those requests
/// had before routes declared their requirement, kept so that they are
/// refused or passed on exactly as before.
///
/// Returns `None` for system-level operations (batch, `$`-operations) where
/// per-resource-type authorization doesn't apply. Type and system history are
/// a `Search` (system history on the all-resource type `*`); instance history
/// and vread are a `Read`.
fn unrouted_operation(path: &str, method: &str) -> Option<(String, FhirOperation)> {
    // Split path segments, filtering empty
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    if segments.is_empty() {
        // POST / (batch/transaction) — authorization deferred to batch handler
        return None;
    }

    let first = segments[0];

    // The management console (`/console/metrics/*`) is not a FHIR resource
    // operation — mapping it onto a FHIR resource type here would authorize it
    // against a bogus type (e.g. Search on "tenants"), which is meaningless and,
    // worse, admits any wildcard-search token. Its cross-tenant admin routes are
    // gated separately by `admin_authz_middleware`. Scoped narrowly to the
    // `console/metrics` namespace so it cannot shadow a tenant named "console"
    // under URL-path tenant routing (where authz sees the un-stripped path).
    if first == "console" && segments.get(1) == Some(&"metrics") {
        return None;
    }

    // System history spans every resource type, so it is a Search on the
    // all-resource type `*` (SMART App Launch 2.2 puts system and type history
    // under `s`, #2980): only a wildcard-type scope (`user/*.s`, `system/*.s`)
    // grants it, and a `patient/` wildcard is refused by
    // `patient_compartment_check` because the handler cannot confine it.
    if first == "_history" && segments.len() == 1 {
        return Some(("*".to_string(), FhirOperation::Search));
    }

    // Other system-level paths. The ones that read or change data authorize
    // themselves in their handlers: `$export` and `$bulk-submit` check their
    // own scopes, `$reindex` the `system/reindex` operation scope, and
    // `$sql-run` / `$sql-export` require a Search grant on every resource
    // type the resolved subject reads (`handlers::sof::authz`).
    if first.starts_with('_') || first.starts_with('$') || first == "metadata" || first == "health"
    {
        return None;
    }

    if is_handler_authorized_job_route(&segments) {
        return None;
    }

    // The first segment is the resource type (or tenant — handled by prefix stripping)
    let resource_type = first.to_string();

    // Type- and instance-scoped `$purge` / `$reindex` carry their own scope
    // semantics that do not map onto the HTTP method (`check_purge_scope` /
    // `check_reindex_scope` in `handlers::purge` / `handlers::reindex`), and
    // adding a shape below **removes** the middleware's authorization check
    // for it. POST /Patient/$purge is a
    // destructive delete, not a Create, and gating it as a Create would both
    // over-restrict a least-privilege token and label the audit trail
    // "Granted: Create on Patient" for what is really a purge. Their handlers
    // enforce the `system/purge` / `system/reindex` operation scopes themselves,
    // so authorization is deferred to them — the same "defer to handler" pattern
    // batch and $export already use.
    //
    // This MUST stay an explicit allowlist. Returning None for *any* $-suffixed
    // path would silently remove the only authorization check from the
    // type- and instance-level operations that run no handler-level scope
    // check of their own (the subscription operations among them).
    //
    // The match is on the route shape, not on the segment text: only
    // `/{type}/$purge`, `/{type}/$reindex` and `/{type}/{id}/$purge` are
    // routed to those handlers (the system-level forms are `$`-first and
    // declined below). A path that carries one of these names where a
    // resource id or version id goes (`/{type}/$reindex-status`,
    // `/{type}/{id}/_history/$purge`) is dispatched to the ordinary instance
    // handlers, which check nothing, so it is classified like any other id.
    let handler_authorized = match segments.as_slice() {
        [_, op] => matches!(*op, "$purge" | "$reindex"),
        [_, _, op] => *op == "$purge",
        _ => false,
    };
    if handler_authorized {
        return None;
    }

    // Read-shaped operations (e.g. `$everything`) are authorized as Read
    // against the resource type in the first path segment, checked before
    // the method-based fallthrough below so a POST is not misclassified as
    // Create.
    //
    // As above, the match is on the route shape and the methods the
    // operation routes serve, not on the segment text. A path that carries
    // one of these names where a resource id or version id goes
    // (`PUT /{type}/$everything`, `DELETE /{type}/{id}/_history/$meta`) is
    // dispatched to the ordinary instance handlers and is classified by its
    // method like any other id.
    let operation_method = matches!(method, "GET" | "HEAD" | "POST");
    let read_shaped = operation_method
        && match segments.as_slice() {
            [_, op] | [_, _, op] => READ_SHAPED_OPERATIONS.contains(op),
            [_, _, "_history", _, "$meta"] => true,
            _ => false,
        };
    if read_shaped {
        return Some((resource_type, FhirOperation::Read));
    }
    let update_shaped = method == "POST"
        && matches!(segments.as_slice(), [_, _, op] if UPDATE_SHAPED_OPERATIONS.contains(op));
    if update_shaped {
        return Some((resource_type, FhirOperation::Update));
    }

    // Detect compartment search: GET /{compartment_type}/{id}/{target_type}
    // The third segment is the actual resource type being accessed, so the
    // authorization check must be against the target type, not the compartment.
    if segments.len() == 3
        && matches!(method, "GET" | "HEAD")
        && !segments[2].starts_with('_')
        && !segments[2].starts_with('$')
    {
        let target_type = segments[2].to_string();
        return Some((target_type, FhirOperation::Search));
    }

    // Determine operation from method and path structure
    let operation = match method {
        "GET" | "HEAD" => {
            if segments.len() == 1 {
                // GET /Patient → search
                FhirOperation::Search
            } else if segments.len() == 2 && segments[1] == "_history" {
                // GET /Patient/_history → type history, a search (#2980)
                FhirOperation::Search
            } else {
                // GET /Patient/123, /Patient/123/_history[/vid] → read
                FhirOperation::Read
            }
        }
        "POST" => {
            if segments.len() >= 2 && segments.get(1) == Some(&"_search") {
                FhirOperation::Search
            } else {
                // POST /Patient → create
                FhirOperation::Create
            }
        }
        "PUT" => FhirOperation::Update,
        "PATCH" => FhirOperation::Update,
        "DELETE" => FhirOperation::Delete,
        _ => return None,
    };

    Some((resource_type, operation))
}

fn unauthorized_response(message: &str) -> Response {
    let body = serde_json::json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "login",
            "details": { "text": message }
        }]
    });

    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            axum::http::HeaderValue::from_static("Bearer"),
        )],
        Json(body),
    )
        .into_response()
}

fn forbidden_response(message: &str) -> Response {
    let body = serde_json::json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "forbidden",
            "details": { "text": message }
        }]
    });

    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The job routes are not resource operations: their handlers authorize
    /// the caller (#2660). A path of the same length under a real type still is.
    #[test]
    fn job_routes_are_left_to_their_handlers() {
        for (path, method) in [
            ("/export-status/job-1", "GET"),
            ("/export-status/job-1", "DELETE"),
            ("/export-file/job-1/Patient-0.ndjson", "GET"),
            ("/export/job-1/status", "GET"),
            ("/export/job-1/status", "DELETE"),
            ("/export/job-1/result", "GET"),
            ("/export/job-1/shard-0.ndjson", "GET"),
            ("/bulk-submit-status/token", "GET"),
            ("/bulk-submit-status/token", "DELETE"),
            ("/bulk-submit-file/token/part-0", "GET"),
        ] {
            assert_eq!(extract_operation(path, method), None, "{method} {path}");
        }
        assert_eq!(
            extract_operation("/Patient/p1/Observation", "GET"),
            Some(("Observation".to_string(), FhirOperation::Search))
        );
        assert!(extract_operation("/export-status/job-1/extra", "GET").is_some());
    }

    /// A patient-only token may reach the `$export` job routes, whose job it
    /// can only have started as `Patient/$export`, and no other job route.
    #[test]
    fn a_patient_only_token_may_reach_only_the_export_job_routes() {
        assert!(patient_only_unclassified_path_allowed("/"));
        assert!(patient_only_unclassified_path_allowed(
            "/export-status/job-1"
        ));
        assert!(patient_only_unclassified_path_allowed(
            "/export-file/job-1/Observation-0.ndjson"
        ));
        assert!(!patient_only_unclassified_path_allowed(
            "/export/job-1/status"
        ));
        assert!(!patient_only_unclassified_path_allowed(
            "/bulk-submit-status/token"
        ));
        assert!(!patient_only_unclassified_path_allowed("/_history"));
    }

    #[test]
    fn test_exempt_paths() {
        assert!(is_exempt_path("/metadata"));
        assert!(is_exempt_path("/health"));
        assert!(is_exempt_path("/_liveness"));
        assert!(is_exempt_path("/_readiness"));
        assert!(is_exempt_path("/.well-known/smart-configuration"));
        assert!(is_exempt_path("/.well-known/bulk-submit-jwks.json"));
        assert!(is_exempt_path("/$versions"));

        assert!(!is_exempt_path("/Patient"));
        assert!(!is_exempt_path("/Patient/123"));
        assert!(!is_exempt_path("/"));

        // Path traversal attempts must NOT be exempt
        assert!(!is_exempt_path("/Patient/metadata"));
        assert!(!is_exempt_path("/Observation/health"));
        assert!(!is_exempt_path("/Device/_liveness"));
        assert!(!is_exempt_path("/Patient/_readiness"));
        assert!(!is_exempt_path("/Patient/.well-known/smart-configuration"));
        assert!(!is_exempt_path(
            "/Patient/.well-known/bulk-submit-jwks.json"
        ));
        assert!(!is_exempt_path("/tenant/metadata"));
        assert!(!is_exempt_path("/tenant/$versions"));
    }

    fn allowed(path: &str, method: &str) -> bool {
        patient_compartment_path_check(path, method, "p1").is_ok()
    }

    #[test]
    fn patient_compartment_path_check_allows_what_handlers_confine() {
        for (path, method) in [
            ("/Observation", "GET"),
            ("/Observation", "HEAD"),
            ("/Observation", "POST"),
            ("/Observation/_search", "POST"),
            ("/Observation/o1", "GET"),
            ("/Observation/o1", "HEAD"),
            ("/Observation/o1", "PUT"),
            ("/Observation/o1", "PATCH"),
            ("/Observation/o1", "DELETE"),
            ("/Observation/o1/_history", "GET"),
            ("/Observation/o1/_history/3", "GET"),
            ("/Patient/p1/Observation", "GET"),
            ("/Patient/p1/*", "GET"),
            ("/Patient/p1/$everything", "GET"),
            ("/Patient/p1/$everything", "POST"),
            ("/Patient/$everything", "GET"),
            ("/Patient/$export", "GET"),
            ("/Patient/$export", "POST"),
        ] {
            assert!(allowed(path, method), "{method} {path}");
        }
    }

    #[test]
    fn patient_compartment_path_check_refuses_what_cannot_be_confined() {
        for (path, method) in [
            // Type-level conditional writes.
            ("/Observation", "PUT"),
            ("/Observation", "PATCH"),
            ("/Observation", "DELETE"),
            // Type history.
            ("/Observation/_history", "GET"),
            ("/Patient/_history", "GET"),
            // History deletes: versions the token may not read.
            ("/Observation/o1/_history", "DELETE"),
            ("/Observation/o1/_history/3", "DELETE"),
            // Operations other than the two that narrow themselves.
            ("/Observation/$validate", "POST"),
            ("/ValueSet/$expand", "GET"),
            ("/Observation/$export", "GET"),
            ("/Group/$export", "GET"),
            ("/Observation/o1/$validate", "POST"),
            ("/Group/g1/$export", "GET"),
            // Another patient, another compartment.
            ("/Patient/p2/Observation", "GET"),
            ("/Patient/p2/*", "GET"),
            ("/Patient/p2/$everything", "GET"),
            ("/Encounter/e1/Observation", "GET"),
            ("/Encounter/p1/Observation", "GET"),
            // Unknown shapes.
            ("/Observation/o1/_tags", "GET"),
            ("/Observation/o1/_history/3/x", "GET"),
            ("/Observation/o1/sub/4/5", "GET"),
        ] {
            let outcome = patient_compartment_path_check(path, method, "p1");
            assert!(outcome.is_err(), "{method} {path}");
            assert!(
                outcome.unwrap_err().contains("patient/ scope"),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn patient_only_unclassified_paths_allow_the_batch_root_only() {
        assert!(patient_only_unclassified_path_allowed("/"));
        assert!(patient_only_unclassified_path_allowed(""));
        for path in [
            "/_history",
            "/$export",
            "/$bulk-submit",
            "/_user/settings",
            "/console/metrics/resource-counts",
            "/_search",
        ] {
            assert!(!patient_only_unclassified_path_allowed(path), "{path}");
        }
    }

    #[test]
    fn test_extract_operation_search() {
        let (rt, op) = extract_operation("/Patient", "GET").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Search);
    }

    #[test]
    fn test_extract_operation_read() {
        let (rt, op) = extract_operation("/Patient/123", "GET").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Read);
    }

    #[test]
    fn test_extract_operation_create() {
        let (rt, op) = extract_operation("/Patient", "POST").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Create);
    }

    #[test]
    fn test_extract_operation_update() {
        let (rt, op) = extract_operation("/Patient/123", "PUT").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Update);
    }

    #[test]
    fn test_extract_operation_delete() {
        let (rt, op) = extract_operation("/Patient/123", "DELETE").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Delete);
    }

    #[test]
    fn test_extract_operation_search_post() {
        let (rt, op) = extract_operation("/Patient/_search", "POST").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Search);
    }

    #[test]
    fn test_extract_operation_batch() {
        assert!(extract_operation("/", "POST").is_none());
    }

    #[test]
    fn test_extract_operation_system_history() {
        assert_eq!(
            extract_operation("/_history", "GET"),
            Some(("*".to_string(), FhirOperation::Search)),
            "system history spans every type, so only an all-resource search grant may reach it"
        );
        assert_eq!(
            extract_operation_for_routing("/acme/_history", "GET", true),
            Some(("*".to_string(), FhirOperation::Search))
        );
    }

    #[test]
    fn test_patient_wildcard_cannot_reach_system_history() {
        assert!(patient_compartment_path_check("/_history", "GET", "p1").is_err());
    }

    #[test]
    fn test_admin_tier_permission_follows_the_method() {
        use axum::http::Method;
        assert_eq!(
            admin_tier_permission(&Method::GET).0,
            SmartPermissions::READ
        );
        assert_eq!(
            admin_tier_permission(&Method::HEAD).0,
            SmartPermissions::READ
        );
        assert_eq!(
            admin_tier_permission(&Method::POST).0,
            SmartPermissions::CREATE
        );
        assert_eq!(
            admin_tier_permission(&Method::PUT).0,
            SmartPermissions::UPDATE
        );
        assert_eq!(
            admin_tier_permission(&Method::PATCH).0,
            SmartPermissions::UPDATE
        );
        assert_eq!(
            admin_tier_permission(&Method::DELETE).0,
            SmartPermissions::DELETE
        );
        assert_eq!(
            admin_tier_permission(&Method::TRACE).0,
            SmartPermissions::DELETE
        );
        assert_eq!(admin_tier_permission(&Method::POST).1, "c");
        assert_eq!(admin_tier_permission(&Method::DELETE).1, "d");
    }

    #[test]
    fn test_extract_operation_console_is_not_a_fhir_op() {
        // Console endpoints must not be mapped onto FHIR resource operations —
        // otherwise `/console/metrics/tenants` would be authorized as a Search on
        // resource type "tenants", admitting any wildcard-search token. They are
        // gated separately by `admin_authz_middleware`. The console routes are
        // matched by the router ahead of this layer and are not declared FHIR
        // routes.
        for path in [
            "/console/metrics/tenants",
            "/console/metrics/traffic",
            "/console/metrics/resource-counts",
            "/console/metrics/uptime",
        ] {
            assert_eq!(
                classify(Some(path), path, path, "GET"),
                Classified::Unclassified {
                    admits_patient_scope: false
                },
                "{path}"
            );
        }
    }

    #[test]
    fn test_extract_operation_metadata() {
        assert!(extract_operation("/metadata", "GET").is_none());
    }

    #[test]
    fn test_extract_operation_everything_type_level() {
        for method in ["GET", "POST"] {
            let (rt, op) = extract_operation("/Patient/$everything", method).unwrap();
            assert_eq!(rt, "Patient", "method={method}");
            assert_eq!(op, FhirOperation::Read, "method={method}");
        }
    }

    #[test]
    fn test_extract_operation_everything_instance_level() {
        for method in ["GET", "POST"] {
            let (rt, op) = extract_operation("/Patient/123/$everything", method).unwrap();
            assert_eq!(rt, "Patient", "method={method}");
            assert_eq!(op, FhirOperation::Read, "method={method}");
        }
    }

    #[test]
    fn meta_is_read_and_meta_add_delete_are_updates() {
        for path in ["/Task/t1/$meta", "/Task/t1/_history/2/$meta", "/Task/$meta"] {
            for method in ["GET", "POST"] {
                assert_eq!(
                    extract_operation(path, method),
                    Some(("Task".to_string(), FhirOperation::Read)),
                    "{method} {path}"
                );
            }
        }
        // Writes of the named resource: an update scope, never a create one.
        for path in ["/Task/t1/$meta-add", "/Task/t1/$meta-delete"] {
            assert_eq!(
                extract_operation(path, "POST"),
                Some(("Task".to_string(), FhirOperation::Update)),
                "{path}"
            );
        }
    }

    #[test]
    fn an_operation_name_in_an_id_position_is_classified_by_method() {
        let op = |path: &str, method: &str| extract_operation(path, method).map(|(_, op)| op);
        for name in [
            "$everything",
            "$export",
            "$meta",
            "$meta-add",
            "$meta-delete",
        ] {
            let as_id = format!("/Observation/{name}");
            assert_eq!(op(&as_id, "PUT"), Some(FhirOperation::Update), "{as_id}");
            assert_eq!(op(&as_id, "PATCH"), Some(FhirOperation::Update), "{as_id}");
            assert_eq!(op(&as_id, "DELETE"), Some(FhirOperation::Delete), "{as_id}");

            let as_version = format!("/Observation/o1/_history/{name}");
            assert_eq!(
                op(&as_version, "DELETE"),
                Some(FhirOperation::Delete),
                "{as_version}"
            );
            assert_eq!(
                op(&as_version, "GET"),
                Some(FhirOperation::Read),
                "{as_version}"
            );
        }
        for name in ["$meta-add", "$meta-delete"] {
            let as_id = format!("/Observation/{name}");
            assert_eq!(op(&as_id, "GET"), Some(FhirOperation::Read), "{as_id}");
            assert_eq!(op(&as_id, "POST"), Some(FhirOperation::Create), "{as_id}");
            let instance = format!("/Observation/o1/{name}");
            assert_eq!(
                op(&instance, "DELETE"),
                Some(FhirOperation::Delete),
                "{instance}"
            );
        }
        for path in ["/Observation/o1/$meta", "/Observation/o1/_history/2/$meta"] {
            assert_eq!(op(path, "DELETE"), Some(FhirOperation::Delete), "{path}");
            assert_eq!(op(path, "PUT"), Some(FhirOperation::Update), "{path}");
        }
    }

    #[test]
    fn test_extract_operation_export_is_read_for_get_and_post() {
        // $export is read-shaped: GET and POST must both authorize as a Read of
        // the first-segment type, at type and Group-instance level (#1123).
        for method in ["GET", "POST"] {
            let (rt, op) = extract_operation("/Patient/$export", method).unwrap();
            assert_eq!(rt, "Patient", "type-level method={method}");
            assert_eq!(op, FhirOperation::Read, "type-level method={method}");

            let (rt, op) = extract_operation("/Group/g1/$export", method).unwrap();
            assert_eq!(rt, "Group", "group-instance method={method}");
            assert_eq!(op, FhirOperation::Read, "group-instance method={method}");
        }
    }

    #[test]
    fn test_extract_operation_system_export_is_deferred_for_both_methods() {
        // System-level `/$export` is `$`-first, so it returns None (no per-type
        // check) for GET and POST alike — already method-agnostic.
        for method in ["GET", "POST"] {
            assert!(
                extract_operation("/$export", method).is_none(),
                "method={method}"
            );
        }
    }

    #[test]
    fn test_extract_operation_compartment_search() {
        // GET /Patient/123/Observation → authz must check Observation (target), not Patient
        let (rt, op) = extract_operation("/Patient/123/Observation", "GET").unwrap();
        assert_eq!(rt, "Observation");
        assert_eq!(op, FhirOperation::Search);
    }

    #[test]
    fn test_extract_operation_compartment_search_different_types() {
        let (rt, op) = extract_operation("/Encounter/456/Procedure", "GET").unwrap();
        assert_eq!(rt, "Procedure");
        assert_eq!(op, FhirOperation::Search);
    }

    #[test]
    fn test_extract_operation_instance_history_not_compartment() {
        // GET /Patient/123/_history has 3 segments but third starts with '_'
        // so it should NOT be treated as compartment search
        let (rt, op) = extract_operation("/Patient/123/_history", "GET").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Read);
    }

    // ── URL-path tenant routing: authz must classify the TENANT-STRIPPED path ──

    #[test]
    fn test_url_routing_read_strips_tenant() {
        // GET /{tenant}/Patient/123 must authorize Read on Patient, NOT the id.
        let (rt, op) = extract_operation_for_routing("/acme/Patient/123", "GET", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Read);
    }

    #[test]
    fn test_url_routing_underscore_tenant_strips_and_classifies() {
        // Regression: an authenticated caller sends GET /_x/Patient/123 under
        // URL-path routing. `_x` is a valid, non-reserved tenant that the router
        // strips, but the leading `_` makes `extract_operation` decline the raw
        // path (`None`). Classifying the raw path first would skip the scope
        // check entirely — a full SMART scope-enforcement bypass. Stripping first
        // must yield Read Patient so the scope check runs.
        let (rt, op) = extract_operation_for_routing("/_x/Patient/123", "GET", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Read);
    }

    /// Regression guard for the trap in the #317 fix.
    ///
    /// The reserved-tenant rejection MUST NOT be implemented by making
    /// `extract_tenant_from_path` return `None` for `__system__`. If it did,
    /// this classifier would fall through to `extract_operation` on the raw
    /// path, which declines any first segment starting with `_` (see the
    /// system-paths branch above) and returns `None` — meaning **the SMART scope
    /// check is skipped entirely**. The un-stripped three-segment path then
    /// still matches the compartment-search route, so the request reaches a
    /// handler unauthorized. That would trade a tenant-isolation bug for an
    /// authorization bypass.
    ///
    /// The rejection therefore lives in `TenantExtractor` (after stripping),
    /// and path classification here is deliberately left unchanged.
    #[test]
    fn test_url_routing_reserved_tenant_still_classifies_for_scope_check() {
        let (rt, op) =
            extract_operation_for_routing("/__system__/Patient/123", "GET", true).unwrap();
        assert_eq!(
            rt, "Patient",
            "reserved-tenant paths must still classify so the scope check runs"
        );
        assert_eq!(op, FhirOperation::Read);
        // Specifically NOT the compartment reading of the un-stripped path,
        // which would authorize against a resource type of "123".
        assert_ne!(rt, "123");

        // Same for the type-level and write paths.
        let (rt, op) = extract_operation_for_routing("/__system__/Patient", "POST", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Create);

        let (rt, op) =
            extract_operation_for_routing("/__system__/Patient/123", "DELETE", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Delete);
    }

    #[test]
    fn test_url_routing_search_strips_tenant() {
        // GET /{tenant}/Patient must authorize Search on Patient, NOT the tenant.
        let (rt, op) = extract_operation_for_routing("/acme/Patient", "GET", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Search);
    }

    #[test]
    fn test_url_routing_create_strips_tenant() {
        let (rt, op) = extract_operation_for_routing("/acme/Patient", "POST", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Create);
    }

    #[test]
    fn test_url_routing_update_strips_tenant() {
        let (rt, op) = extract_operation_for_routing("/acme/Patient/123", "PUT", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Update);
    }

    #[test]
    fn test_url_routing_compartment_search_strips_tenant() {
        // GET /{tenant}/Patient/123/Observation → Search on the target type.
        let (rt, op) =
            extract_operation_for_routing("/acme/Patient/123/Observation", "GET", true).unwrap();
        assert_eq!(rt, "Observation");
        assert_eq!(op, FhirOperation::Search);
    }

    #[test]
    fn test_url_routing_untenanted_path_unchanged() {
        // A resource-type first segment is not a tenant, so nothing is stripped.
        let (rt, op) = extract_operation_for_routing("/Patient/123", "GET", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Read);
    }

    #[test]
    fn test_url_routing_console_not_stripped() {
        // /console/metrics/* is served verbatim by the router (never as a tenant
        // prefix) and must stay unauthorized-as-FHIR even with URL routing on.
        for path in [
            "/console/metrics/uptime",
            "/console/metrics/tenants",
            "/console/metrics/resource-counts",
        ] {
            assert_eq!(routed_path(path, true), path);
            assert_eq!(
                classify(Some(path), path, &routed_path(path, true), "GET"),
                Classified::Unclassified {
                    admits_patient_scope: false
                },
                "{path}"
            );
        }
    }

    #[test]
    fn test_url_routing_system_paths() {
        // `metadata` and `_history` are reserved first segments (never stripped as
        // tenants), so they fall through to raw classification: `metadata` is
        // unclassified, system history is a Search on every resource type.
        assert!(extract_operation_for_routing("/metadata", "GET", true).is_none());
        assert_eq!(
            extract_operation_for_routing("/_history", "GET", true),
            Some(("*".to_string(), FhirOperation::Search))
        );
    }

    #[test]
    fn test_url_routing_tenant_system_history() {
        // GET /{tenant}/_history strips to /_history → a Search on every resource type.
        assert_eq!(
            extract_operation_for_routing("/acme/_history", "GET", true),
            Some(("*".to_string(), FhirOperation::Search))
        );
        assert_eq!(
            extract_operation_for_routing("/acme/Patient/_history", "GET", true),
            Some(("Patient".to_string(), FhirOperation::Search))
        );
    }

    #[test]
    fn test_header_only_mode_does_not_strip() {
        // With tenant_url_routing=false, the path is used verbatim: this must be
        // identical to calling extract_operation directly (header_only unchanged).
        let (rt, op) = extract_operation_for_routing("/Patient/123", "GET", false).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Read);

        // A path that *looks* tenant-prefixed is NOT stripped in header_only mode,
        // matching the raw extract_operation compartment classification.
        let (rt, op) = extract_operation_for_routing("/acme/Patient/123", "GET", false).unwrap();
        assert_eq!(rt, extract_operation("/acme/Patient/123", "GET").unwrap().0);
        assert_eq!(op, extract_operation("/acme/Patient/123", "GET").unwrap().1);

        // A leading `_`-tenant path must NOT be stripped in header_only mode: the
        // router dispatches it to the compartment-search route, so it is checked
        // as that search, on the type its third segment names. (In url_path mode
        // it strips — see
        // `test_url_routing_underscore_tenant_strips_and_classifies`.)
        assert_eq!(
            extract_operation_for_routing("/_x/Patient/123", "GET", false),
            Some(("123".to_string(), FhirOperation::Search))
        );
        assert_eq!(
            extract_operation("/_x/Patient/123", "GET"),
            Some(("123".to_string(), FhirOperation::Search))
        );
    }

    // ── The requirement is read from the route, not from the path's shape (#3464) ──

    fn operation(resource_type: &str, operation: FhirOperation) -> Classified {
        Classified::Operation(resource_type.to_string(), operation)
    }

    fn unclassified(admits_patient_scope: bool) -> Classified {
        Classified::Unclassified {
            admits_patient_scope,
        }
    }

    /// What the path-shape rules made of a request.
    fn by_path_shape(path: &str, method: &str) -> Classified {
        match unrouted_operation(path, method) {
            Some((resource_type, operation)) => Classified::Operation(resource_type, operation),
            None => unclassified(patient_only_unclassified_path_allowed(path)),
        }
    }

    /// A path the route `pattern` matches, with ordinary values bound.
    fn sample_path(pattern: &str) -> String {
        pattern
            .split('/')
            .map(|segment| match segment {
                "{resource_type}" | "{target_type}" => "Observation",
                "{compartment_type}" => "Encounter",
                parameter if parameter.starts_with('{') => "x1",
                fixed => fixed,
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// What a forwarded terminology operation asks for (#4230): a type-level one
    /// a search of the type whose content it answers from, an instance-level one
    /// a read of the ValueSet it sends.
    fn terminology_requirement(pattern: &str) -> Option<Classified> {
        Some(match pattern {
            "/CodeSystem/$lookup"
            | "/CodeSystem/$validate-code"
            | "/CodeSystem/$subsumes"
            | "/ValueSet/$lookup" => operation("CodeSystem", FhirOperation::Search),
            "/ValueSet/$expand" | "/ValueSet/$validate-code" => {
                operation("ValueSet", FhirOperation::Search)
            }
            "/ConceptMap/$translate" => operation("ConceptMap", FhirOperation::Search),
            "/ValueSet/{id}/$expand" | "/ValueSet/{id}/$validate-code" => {
                operation("ValueSet", FhirOperation::Read)
            }
            _ => return None,
        })
    }

    /// Every declared route asks for what the path-shape rules gave a request
    /// with ordinary ids, so declaring the requirements changed no request
    /// that was classified correctly. The public discovery documents are the
    /// exception: their shape was a read of a type named `.well-known`. So are
    /// the terminology operations (#4230), which no route served before.
    #[test]
    fn a_declared_route_requires_what_its_path_shape_did() {
        for declaration in requirements::declarations() {
            let path = sample_path(declaration.pattern);
            let mut methods = vec![declaration.method.as_str()];
            if declaration.method.as_str() == "GET" {
                methods.push("HEAD");
            }
            for method in methods {
                let classified = classify(None, &path, &path, method);
                if declaration.requirement == RouteRequirement::Public {
                    assert_eq!(classified, unclassified(true), "{method} {path}");
                } else if let Some(expected) = terminology_requirement(declaration.pattern) {
                    assert_eq!(classified, expected, "{method} {path}");
                } else {
                    assert_eq!(classified, by_path_shape(&path, method), "{method} {path}");
                }
                assert_eq!(
                    classify(Some(declaration.pattern), &path, &path, method),
                    classified,
                    "{method} {path} by its matched route"
                );
            }
        }
    }

    /// The routes served without authentication are the routes declared
    /// public.
    #[test]
    fn the_exempt_paths_are_the_public_routes() {
        let mut public: Vec<&str> = requirements::declarations()
            .filter(|declaration| declaration.requirement == RouteRequirement::Public)
            .map(|declaration| declaration.pattern)
            .collect();
        public.sort_unstable();
        let mut exempt = EXEMPT_PATHS.to_vec();
        exempt.sort_unstable();
        assert_eq!(public, exempt);
    }

    /// A segment the router binds as a parameter is never read as an
    /// operation name or as a system path: the request is checked as the
    /// route it is dispatched to.
    #[test]
    fn a_bound_segment_does_not_choose_the_requirement() {
        use FhirOperation::{Read, Search};
        for (path, expected) in [
            // An operation or control name where a compartment search binds
            // its target type.
            (
                "/Observation/o1/$everything",
                operation("$everything", Search),
            ),
            ("/Group/g1/$everything", operation("$everything", Search)),
            ("/Patient/p1/$export", operation("$export", Search)),
            ("/Observation/o1/$unknown", operation("$unknown", Search)),
            ("/Observation/o1/_tags", operation("_tags", Search)),
            // A system-looking name where a route binds its resource type.
            ("/_x", operation("_x", Search)),
            ("/_x/y", operation("_x", Read)),
            ("/$x/y", operation("$x", Read)),
            ("/metadata/x", operation("metadata", Read)),
            ("/health/x", operation("health", Read)),
            ("/_x/Patient/123", operation("123", Search)),
            // A console path no console route serves reaches the FHIR router.
            ("/console/metrics", operation("console", Read)),
            ("/console/metrics/unknown", operation("unknown", Search)),
        ] {
            assert_eq!(classify(None, path, path, "GET"), expected, "GET {path}");
        }
    }

    /// A request no declared route serves keeps the classification its path
    /// shape gave it: a `404` or `405` is refused or passed on as before.
    #[test]
    fn a_request_no_route_serves_keeps_its_path_shape_classification() {
        use FhirOperation::{Create, Read, Search, Update};
        for (path, method, expected) in [
            (
                "/Observation/o1/sub/4/5",
                "GET",
                operation("Observation", Read),
            ),
            (
                "/ui/bulk-export/job-1/cancel",
                "POST",
                operation("ui", Create),
            ),
            ("/Patient/", "GET", operation("Patient", Search)),
            (
                "/Observation/$meta",
                "PUT",
                operation("Observation", Update),
            ),
            (
                "/Observation/$everything",
                "POST",
                operation("Observation", Read),
            ),
            ("/Observation/o1/$purge", "POST", unclassified(false)),
            ("/export-status/job-1", "PUT", unclassified(true)),
            ("/Observation", "OPTIONS", unclassified(false)),
        ] {
            assert_eq!(
                requirements::route_for_path(path)
                    .and_then(|pattern| { requirements::requirement(pattern, method) }),
                None,
                "{method} {path} is served by no declared route"
            );
            assert_eq!(
                classify(None, path, path, method),
                expected,
                "{method} {path}"
            );
            assert_eq!(by_path_shape(path, method), expected, "{method} {path}");
        }
    }

    /// Behind the router the matched route is the source; ahead of it — under
    /// URL-path tenant routing — the tenant-stripped path resolves to the
    /// same route.
    #[test]
    fn the_matched_route_and_the_tenant_stripped_path_agree() {
        use FhirOperation::{Delete, Read, Search, Update};
        for (path, method, template, expected) in [
            (
                "/Observation/o1",
                "GET",
                "/{resource_type}/{id}",
                operation("Observation", Read),
            ),
            (
                "/Observation/$everything",
                "PUT",
                "/{resource_type}/{id}",
                operation("Observation", Update),
            ),
            (
                "/Observation/o1/_history/$meta",
                "DELETE",
                "/{resource_type}/{id}/_history/{version_id}",
                operation("Observation", Delete),
            ),
            (
                "/Patient/p1/Observation",
                "GET",
                "/{compartment_type}/{compartment_id}/{target_type}",
                operation("Observation", Search),
            ),
            (
                "/Patient/p1/$everything",
                "POST",
                "/Patient/{id}/$everything",
                operation("Patient", Read),
            ),
            (
                "/Observation/o1/$purge",
                "DELETE",
                "/{resource_type}/{id}/$purge",
                unclassified(false),
            ),
            (
                "/export-status/job-1",
                "GET",
                "/export-status/{job_id}",
                unclassified(true),
            ),
            ("/", "POST", "/", unclassified(true)),
        ] {
            assert_eq!(
                classify(Some(template), path, path, method),
                expected,
                "{method} {path} behind the router"
            );
            for tenant in ["acme", "_x", "__system__"] {
                let prefixed = format!("/{tenant}{path}");
                let routed = routed_path(&prefixed, true);
                assert_eq!(routed, path, "{prefixed}");
                assert_eq!(
                    classify(None, &prefixed, &routed, method),
                    expected,
                    "{method} {prefixed} ahead of the router"
                );
            }
        }
    }

    /// Paths the route `pattern` matches, with the launch patient `p1` and
    /// another id where the route binds an id, in the Patient compartment and
    /// in another.
    fn patient_sample_paths(pattern: &str) -> Vec<String> {
        let mut paths = Vec::new();
        for compartment_type in ["Patient", "Encounter"] {
            for id in ["p1", "x1"] {
                let path = pattern
                    .split('/')
                    .map(|segment| match segment {
                        "{resource_type}" | "{target_type}" => "Observation",
                        "{compartment_type}" => compartment_type,
                        "{id}" | "{compartment_id}" => id,
                        parameter if parameter.starts_with('{') => "x1",
                        fixed => fixed,
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths
    }

    /// Every scope-checked route admits or refuses a compartment-confined
    /// grant as the path-shape rules did for a request with ordinary ids, so
    /// declaring the decision changed none (#3788).
    #[test]
    fn a_declared_route_admits_a_patient_scope_as_its_path_shape_did() {
        let mut checked = 0;
        for declaration in requirements::declarations() {
            if declaration.requirement.patient_access().is_none() {
                continue;
            }
            let mut methods = vec![declaration.method.as_str()];
            if declaration.method.as_str() == "GET" {
                methods.push("HEAD");
            }
            for path in patient_sample_paths(declaration.pattern) {
                for method in &methods {
                    let declared = patient_compartment_check(
                        Some(declaration.pattern),
                        &path,
                        &path,
                        method,
                        "p1",
                    );
                    assert_eq!(
                        declared.is_ok(),
                        unrouted_patient_compartment_check(&path, method, "p1").is_ok(),
                        "{method} {path}: {declared:?}"
                    );
                    if let Err(reason) = declared {
                        assert!(reason.contains("patient/ scope"), "{method} {path}");
                    }
                    checked += 1;
                }
            }
        }
        assert!(checked > 0);
    }

    /// The decision reads the segments the route binds. A `$` or `_` name
    /// is refused where a route binds a resource id or a compartment search
    /// its target type, and nowhere else.
    #[test]
    fn a_patient_scope_is_judged_by_the_segments_its_route_binds() {
        for (path, method, refused_as) in [
            ("/ValueSet/$expand", "GET", "the $expand operation"),
            ("/Observation/$export", "PUT", "the $export operation"),
            ("/Observation/_x", "GET", "/Observation/_x"),
            ("/OperationDefinition/$x", "GET", "the $x operation"),
            ("/Patient/p1/$unknown", "GET", "the $unknown operation"),
            ("/Patient/p1/_tags", "GET", "/Patient/p1/_tags"),
            (
                "/Patient/p2/$everything",
                "GET",
                "the $everything operation",
            ),
            (
                "/Patient/p2/Observation",
                "GET",
                "a search in another compartment",
            ),
            (
                "/Encounter/p1/Observation",
                "GET",
                "a search in another compartment",
            ),
            (
                "/Observation/o1/_history/3/$meta",
                "GET",
                "the $meta operation",
            ),
            ("/Observation/p1/$meta", "GET", "the $meta operation"),
            ("/Group/p1/$export", "GET", "the $export operation"),
        ] {
            let outcome = patient_compartment_path_check(path, method, "p1");
            assert_eq!(
                outcome,
                Err(patient_scope_refusal(refused_as)),
                "{method} {path}"
            );
        }
        for (path, method) in [
            ("/$x", "GET"),
            ("/Observation/$x/_history", "GET"),
            ("/Observation/o1/_history/$meta", "GET"),
            ("/OperationDefinition/x", "GET"),
            ("/Patient/p1/Patient", "GET"),
        ] {
            assert!(allowed(path, method), "{method} {path}");
        }
    }

    /// Behind the router the matched route decides; ahead of it — under
    /// URL-path tenant routing — the tenant-stripped path resolves to the
    /// same route and the same decision.
    #[test]
    fn a_patient_scope_is_judged_the_same_behind_a_tenant_prefix() {
        for (path, method, template, admitted) in [
            ("/Observation", "GET", "/{resource_type}", true),
            ("/Observation", "PUT", "/{resource_type}", false),
            ("/Observation/o1", "DELETE", "/{resource_type}/{id}", true),
            (
                "/Observation/$everything",
                "PUT",
                "/{resource_type}/{id}",
                false,
            ),
            (
                "/Observation/_history",
                "GET",
                "/{resource_type}/_history",
                false,
            ),
            (
                "/Observation/o1/_history",
                "DELETE",
                "/{resource_type}/{id}/_history",
                false,
            ),
            (
                "/Patient/p1/Observation",
                "GET",
                "/{compartment_type}/{compartment_id}/{target_type}",
                true,
            ),
            (
                "/Patient/p2/Observation",
                "GET",
                "/{compartment_type}/{compartment_id}/{target_type}",
                false,
            ),
            (
                "/Patient/p1/$everything",
                "POST",
                "/Patient/{id}/$everything",
                true,
            ),
            (
                "/Patient/p2/$everything",
                "POST",
                "/Patient/{id}/$everything",
                false,
            ),
            ("/Patient/$export", "POST", "/Patient/$export", true),
            ("/_history", "GET", "/_history", false),
        ] {
            assert_eq!(
                patient_compartment_check(Some(template), path, path, method, "p1").is_ok(),
                admitted,
                "{method} {path} behind the router"
            );
            for tenant in ["acme", "_x", "__system__"] {
                let prefixed = format!("/{tenant}{path}");
                let routed = routed_path(&prefixed, true);
                assert_eq!(routed, path, "{prefixed}");
                assert_eq!(
                    patient_compartment_check(None, &prefixed, &routed, method, "p1").is_ok(),
                    admitted,
                    "{method} {prefixed} ahead of the router"
                );
            }
        }
    }

    /// A request no declared route serves keeps the decision its path shape
    /// gave it: a `404` or `405` is refused or passed on as before.
    #[test]
    fn a_patient_scope_on_a_request_no_route_serves_keeps_its_path_shape_decision() {
        for (path, method, admitted) in [
            ("/Observation/o1", "POST", true),
            ("/Observation/_search", "GET", true),
            ("/Patient/$everything", "PUT", true),
            ("/Observation/$validate", "GET", false),
            ("/Observation/o1/sub/4/5", "GET", false),
            ("/Observation/o1/_history/3/x", "GET", false),
        ] {
            assert_eq!(
                requirements::route_for_path(path)
                    .and_then(|pattern| { requirements::requirement(pattern, method) }),
                None,
                "{method} {path} is served by no declared route"
            );
            assert_eq!(allowed(path, method), admitted, "{method} {path}");
            assert_eq!(
                unrouted_patient_compartment_check(path, method, "p1").is_ok(),
                admitted,
                "{method} {path}"
            );
        }
    }

    // ── Additional branch coverage for `extract_operation` ──

    #[test]
    fn test_extract_operation_patch() {
        // PATCH /Patient/123 → Update (same variant as PUT).
        let (rt, op) = extract_operation("/Patient/123", "PATCH").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Update);
    }

    #[test]
    fn test_extract_operation_type_history_is_search() {
        // SMART App Launch 2.2: type history is under `s`, instance history and
        // vread under `r` (#2980).
        for method in ["GET", "HEAD"] {
            assert_eq!(
                extract_operation("/Patient/_history", method),
                Some(("Patient".to_string(), FhirOperation::Search)),
                "{method}"
            );
            assert_eq!(
                extract_operation("/Patient/p1/_history", method),
                Some(("Patient".to_string(), FhirOperation::Read)),
                "{method}"
            );
            assert_eq!(
                extract_operation("/Patient/p1/_history/2", method),
                Some(("Patient".to_string(), FhirOperation::Read)),
                "{method}"
            );
        }
    }

    #[test]
    fn test_extract_operation_head_search() {
        // HEAD is classified like GET: HEAD /Patient → Search.
        let (rt, op) = extract_operation("/Patient", "HEAD").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Search);
    }

    #[test]
    fn test_extract_operation_head_read() {
        // HEAD /Patient/123 → Read.
        let (rt, op) = extract_operation("/Patient/123", "HEAD").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Read);
    }

    #[test]
    fn test_extract_operation_head_compartment_search() {
        // HEAD is in the compartment-search branch too: target type, Search.
        let (rt, op) = extract_operation("/Patient/123/Observation", "HEAD").unwrap();
        assert_eq!(rt, "Observation");
        assert_eq!(op, FhirOperation::Search);
    }

    #[test]
    fn test_extract_operation_dollar_system_op_none() {
        // A first segment starting with '$' is a system-level operation → None.
        assert!(extract_operation("/$export", "GET").is_none());
        assert!(extract_operation("/$export", "POST").is_none());
    }

    #[test]
    fn test_extract_operation_unknown_method_none() {
        // Methods other than GET/HEAD/POST/PUT/PATCH/DELETE fall through to None.
        assert!(extract_operation("/Patient", "OPTIONS").is_none());
        assert!(extract_operation("/Patient/123", "OPTIONS").is_none());
    }

    #[test]
    fn test_purge_and_reindex_defer_to_their_handlers() {
        // These handlers enforce the system/purge and system/reindex operation
        // scopes themselves. Classifying POST /Patient/$purge as a Create would
        // demand create scope for a destructive delete and would label the audit
        // trail "Create on Patient" for what is really a purge.
        assert!(extract_operation("/Patient/$purge", "POST").is_none());
        assert!(extract_operation("/Patient/123/$purge", "DELETE").is_none());
        assert!(extract_operation("/Patient/$reindex", "POST").is_none());
        assert!(extract_operation("/$reindex-status/job-1", "GET").is_none());
        assert!(extract_operation_for_routing("/acme/Patient/$purge", "POST", true).is_none());
    }

    /// The SQL-on-FHIR operations are mounted at the system level only
    /// (`/$sql-run`, `/$sql-export`), where this classifier cannot name the
    /// resource types a request reads; their handlers check a Search grant on
    /// every type the resolved subject names instead
    /// (`handlers::sof::authz`, covered by
    /// `tests/system_level_operation_scopes.rs`). Type- and instance-level
    /// operations without a handler-level check stay classified here.
    ///
    /// If you are here because you added a handler-authorized route shape to
    /// `extract_operation` and this failed: that endpoint's handler must
    /// enforce a scope itself.
    /// The handler-authorized operations are recognised by route shape. A
    /// resource id or version id that merely spells one of their names stays
    /// an ordinary instance request and keeps its scope check.
    #[test]
    fn an_id_spelled_like_a_handler_authorized_operation_keeps_its_scope_check() {
        for (path, method) in [
            ("/Observation/$purge", "POST"),
            ("/Observation/$reindex", "POST"),
            ("/Observation/o1/$purge", "POST"),
            ("/$reindex", "POST"),
            ("/$reindex-status/job-1", "GET"),
            ("/$reindex-status/job-1", "DELETE"),
        ] {
            assert!(
                extract_operation(path, method).is_none(),
                "{method} {path} is authorized by its handler"
            );
        }
        assert_eq!(
            extract_operation("/Observation/$reindex-status", "PUT"),
            Some(("Observation".to_string(), FhirOperation::Update))
        );
        assert_eq!(
            extract_operation("/Observation/$reindex-status", "GET"),
            Some(("Observation".to_string(), FhirOperation::Read))
        );
        assert_eq!(
            extract_operation("/Observation/$reindex-status", "DELETE"),
            Some(("Observation".to_string(), FhirOperation::Delete))
        );
        assert_eq!(
            extract_operation("/Observation/o1/_history/$purge", "GET"),
            Some(("Observation".to_string(), FhirOperation::Read))
        );
        assert_eq!(
            extract_operation("/Observation/o1/_history/$purge", "DELETE"),
            Some(("Observation".to_string(), FhirOperation::Delete))
        );
        assert_eq!(
            extract_operation("/Observation/$reindex-status/_history", "GET"),
            Some(("Observation".to_string(), FhirOperation::Read))
        );
    }

    #[test]
    fn test_sof_ops_are_handler_authorized_and_subscription_ops_still_require_scope() {
        assert!(extract_operation("/$sql-run", "POST").is_none());
        assert!(extract_operation("/$sql-run", "GET").is_none());
        assert!(extract_operation("/$sql-export", "POST").is_none());
        assert!(
            extract_operation("/Subscription/123/$status", "GET").is_some(),
            "subscription operations must still be scope-checked"
        );
    }

    // ── Additional branch coverage for `extract_operation_for_routing` ──

    #[test]
    fn test_url_routing_delete_strips_tenant() {
        // DELETE /{tenant}/Patient/123 → Delete on Patient (tenant stripped).
        let (rt, op) = extract_operation_for_routing("/acme/Patient/123", "DELETE", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Delete);
    }

    #[test]
    fn test_url_routing_patch_strips_tenant() {
        let (rt, op) = extract_operation_for_routing("/acme/Patient/123", "PATCH", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Update);
    }

    #[test]
    fn test_url_routing_reserved_first_segment_not_stripped() {
        // A reserved first segment (a real FHIR resource type) is never treated as
        // a tenant, so with routing on it classifies exactly like the raw path.
        let (rt, op) = extract_operation_for_routing("/Observation", "POST", true).unwrap();
        assert_eq!(rt, "Observation");
        assert_eq!(op, FhirOperation::Create);
    }

    #[test]
    fn test_url_routing_search_post_strips_tenant() {
        // POST /{tenant}/Patient/_search → Search on Patient (tenant stripped).
        let (rt, op) =
            extract_operation_for_routing("/acme/Patient/_search", "POST", true).unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(op, FhirOperation::Search);
    }

    fn peer(ip: &str) -> Option<IpAddr> {
        Some(ip.parse().unwrap())
    }

    /// A flood from one peer is reported in full only up to the budget; the
    /// rest is counted, and the first uncounted failure says so once.
    #[test]
    fn failed_auth_from_one_peer_is_reported_up_to_the_budget() {
        let mut throttle = FailedAuthThrottle::new();
        let now = Instant::now();
        let reports: Vec<FailureReport> = (0..300)
            .map(|_| throttle.note(peer("203.0.113.7"), now))
            .collect();

        let budget = FAILED_AUTH_REPORTED_PER_WINDOW as usize;
        assert_eq!(reports.iter().filter(|r| r.report).count(), budget);
        assert!(reports[..budget].iter().all(|r| r.report));
        assert_eq!(reports.iter().filter(|r| r.suppression_starts).count(), 1);
        assert!(reports[budget].suppression_starts);
        assert!(reports.iter().all(|r| r.source == "203.0.113.7"));
        assert!(
            reports
                .iter()
                .all(|r| r.suppressed_earlier == 0 && r.suppressed_evicted == 0)
        );
    }

    /// One peer spending its budget leaves another's untouched.
    #[test]
    fn failed_auth_budgets_are_per_peer() {
        let mut throttle = FailedAuthThrottle::new();
        let now = Instant::now();
        for _ in 0..50 {
            throttle.note(peer("203.0.113.7"), now);
        }
        assert!(!throttle.note(peer("203.0.113.7"), now).report);
        assert!(throttle.note(peer("203.0.113.8"), now).report);
    }

    /// The first failure after the window closes is reported again and
    /// carries the count the closed window left unreported, once.
    #[test]
    fn failed_auth_summary_follows_the_closed_window() {
        let mut throttle = FailedAuthThrottle::new();
        let start = Instant::now();
        for _ in 0..(FAILED_AUTH_REPORTED_PER_WINDOW + 25) {
            throttle.note(peer("203.0.113.7"), start);
        }

        let still_open = start + FAILED_AUTH_WINDOW - Duration::from_secs(1);
        let report = throttle.note(peer("203.0.113.7"), still_open);
        assert!(!report.report);
        assert_eq!(report.suppressed_earlier, 0);

        let closed = start + FAILED_AUTH_WINDOW;
        let report = throttle.note(peer("203.0.113.7"), closed);
        assert!(report.report);
        assert_eq!(report.suppressed_earlier, 26);

        let report = throttle.note(peer("203.0.113.7"), closed);
        assert!(report.report);
        assert_eq!(report.suppressed_earlier, 0);
    }

    /// Addresses in one IPv6 /64 share a budget; a request with no recorded
    /// peer is counted under the shared unknown source.
    #[test]
    fn failed_auth_source_is_the_ipv6_network_or_the_unknown_peer() {
        let mut throttle = FailedAuthThrottle::new();
        let now = Instant::now();
        let first = throttle.note(peer("2001:db8:1:2::1"), now);
        let second = throttle.note(peer("2001:db8:1:2:ffff::9"), now);
        assert_eq!(first.source, "2001:db8:1:2::");
        assert_eq!(second.source, first.source);
        assert_eq!(throttle.peers.len(), 1);

        assert_eq!(throttle.note(None, now).source, FAILED_AUTH_UNKNOWN_SOURCE);
    }

    /// A full map does not grow: a new peer is counted under the shared
    /// overflow source while every tracked window is still open.
    #[test]
    fn failed_auth_tracks_a_bounded_number_of_peers() {
        let mut throttle = FailedAuthThrottle::new();
        let now = Instant::now();
        for i in 0..FAILED_AUTH_MAX_PEERS as u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + i));
            assert!(throttle.note(Some(ip), now).report);
        }
        assert_eq!(throttle.peers.len(), FAILED_AUTH_MAX_PEERS);

        let mut reported = 0;
        for i in 0..1000u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x0b00_0000 + i));
            let report = throttle.note(Some(ip), now);
            assert_eq!(report.source, FAILED_AUTH_OVERFLOW_SOURCE);
            reported += usize::from(report.report);
        }
        assert_eq!(reported, FAILED_AUTH_REPORTED_PER_WINDOW as usize);
        assert_eq!(throttle.peers.len(), FAILED_AUTH_MAX_PEERS + 1);
    }

    /// Once the tracked windows have closed, a full map is emptied to admit a
    /// new peer, and the failures the dropped peers left unreported are handed
    /// to the next reported failure.
    #[test]
    fn failed_auth_prune_keeps_the_unreported_count() {
        let mut throttle = FailedAuthThrottle::new();
        let start = Instant::now();
        for i in 0..FAILED_AUTH_MAX_PEERS as u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + i));
            throttle.note(Some(ip), start);
        }
        for _ in 0..(FAILED_AUTH_REPORTED_PER_WINDOW + 4) {
            throttle.note(peer("10.0.0.0"), start);
        }

        let later = start + FAILED_AUTH_WINDOW;
        let report = throttle.note(peer("198.51.100.1"), later);
        assert_eq!(report.source, "198.51.100.1");
        assert!(report.report);
        assert_eq!(report.suppressed_evicted, 5);
        assert_eq!(throttle.peers.len(), 1);

        let report = throttle.note(peer("198.51.100.2"), later);
        assert_eq!(report.suppressed_evicted, 0);
    }

    /// A closed window's count is handed out once by the flush; the source's
    /// next failure then opens a new window with nothing earlier to report.
    #[test]
    fn failed_auth_flush_takes_a_closed_window_once() {
        let mut throttle = FailedAuthThrottle::new();
        let start = Instant::now();
        for _ in 0..300 {
            throttle.note(peer("203.0.113.7"), start);
        }
        throttle.note(peer("203.0.113.8"), start);

        let closed = start + FAILED_AUTH_WINDOW;
        assert_eq!(
            throttle.take_closed(closed),
            vec![SuppressedFailures {
                source: "203.0.113.7".to_string(),
                count: 290,
            }]
        );
        assert!(throttle.take_closed(closed).is_empty());
        assert!(throttle.peers.is_empty());

        let report = throttle.note(peer("203.0.113.7"), closed);
        assert!(report.report);
        assert_eq!(report.suppressed_earlier, 0);
        assert_eq!(report.suppressed_evicted, 0);
    }

    /// A window that is still open keeps its count, and its source stays
    /// throttled, until it closes.
    #[test]
    fn failed_auth_flush_leaves_an_open_window() {
        let mut throttle = FailedAuthThrottle::new();
        let start = Instant::now();
        for _ in 0..(FAILED_AUTH_REPORTED_PER_WINDOW + 5) {
            throttle.note(peer("203.0.113.7"), start);
        }

        let still_open = start + FAILED_AUTH_WINDOW - Duration::from_secs(1);
        assert!(throttle.take_closed(still_open).is_empty());
        assert!(!throttle.note(peer("203.0.113.7"), still_open).report);

        assert_eq!(
            throttle.take_closed(start + FAILED_AUTH_WINDOW),
            vec![SuppressedFailures {
                source: "203.0.113.7".to_string(),
                count: 6,
            }]
        );
    }

    /// The count of sources dropped from a full map is flushed once, and the
    /// next reported failure no longer carries it.
    #[test]
    fn failed_auth_flush_takes_the_evicted_count_once() {
        let mut throttle = FailedAuthThrottle::new();
        let start = Instant::now();
        for i in 0..FAILED_AUTH_MAX_PEERS as u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + i));
            throttle.note(Some(ip), start);
        }
        for _ in 0..(FAILED_AUTH_REPORTED_PER_WINDOW + 4) {
            throttle.note(peer("10.0.0.0"), start);
        }
        let later = start + FAILED_AUTH_WINDOW;
        throttle.prune(later);
        assert!(throttle.peers.is_empty());

        assert_eq!(
            throttle.take_closed(later),
            vec![SuppressedFailures {
                source: FAILED_AUTH_EVICTED_SOURCE.to_string(),
                count: 5,
            }]
        );
        assert!(throttle.take_closed(later).is_empty());
        assert_eq!(
            throttle
                .note(peer("198.51.100.1"), later)
                .suppressed_evicted,
            0
        );
    }

    /// Taking everything includes the windows that are still open, once, and
    /// leaves their sources throttled.
    #[test]
    fn failed_auth_take_all_includes_open_windows() {
        let mut throttle = FailedAuthThrottle::new();
        let now = Instant::now();
        for _ in 0..(FAILED_AUTH_REPORTED_PER_WINDOW + 7) {
            throttle.note(peer("203.0.113.7"), now);
        }
        throttle.note(peer("203.0.113.8"), now);

        assert_eq!(
            throttle.take_all(),
            vec![SuppressedFailures {
                source: "203.0.113.7".to_string(),
                count: 7,
            }]
        );
        assert!(throttle.take_all().is_empty());
        assert!(!throttle.note(peer("203.0.113.7"), now).report);
    }

    #[derive(Clone, Default)]
    struct RecordingSink {
        events: Arc<Mutex<Vec<helios_fhir::r4::AuditEvent>>>,
    }

    #[async_trait::async_trait]
    impl AuditSink for RecordingSink {
        async fn record(&self, event: helios_fhir::r4::AuditEvent) {
            self.events.lock().unwrap().push(event);
        }
        async fn flush(&self) {}
        fn name(&self) -> &str {
            "recording"
        }
    }

    impl RecordingSink {
        fn outcome_descriptions(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .map(|event| serde_json::to_value(event).unwrap())
                .map(|event| {
                    event["outcomeDesc"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string()
                })
                .collect()
        }
    }

    struct RefusingProvider;

    #[async_trait::async_trait]
    impl AuthProvider for RefusingProvider {
        async fn authenticate(&self, _authorization_header: &str) -> Result<Principal, AuthError> {
            Err(AuthError::MissingToken)
        }

        fn name(&self) -> &str {
            "refusing"
        }
    }

    fn state_recording_to(sink: &RecordingSink) -> Arc<AuthMiddlewareState> {
        Arc::new(AuthMiddlewareState {
            provider: Arc::new(RefusingProvider),
            config: Arc::new(AuthConfig::default()),
            audit_sink: Arc::new(sink.clone()),
            audit_source_observer: "Device/test".to_string(),
            audit_exclusion_filter: ExclusionFilter::new(vec![]),
            tenant_url_routing: false,
            sessions: None,
            public_base_url: "http://localhost:8080".to_string(),
            trusted_proxies: Default::default(),
        })
    }

    /// A peer that fails 300 times and then goes silent has its count
    /// written by the flush task once its window has closed, and only once;
    /// the task ends when the middleware state is dropped.
    #[tokio::test(start_paused = true)]
    async fn failed_auth_flush_task_writes_the_summary_of_a_silent_peer_once() {
        let throttle: &'static Mutex<FailedAuthThrottle> =
            Box::leak(Box::new(Mutex::new(FailedAuthThrottle::new())));
        let sink = RecordingSink::default();
        let state = state_recording_to(&sink);
        let task = tokio::spawn(supervise_failed_auth_flush(
            throttle,
            Arc::downgrade(&state),
            FAILED_AUTH_FLUSH_INTERVAL,
        ));

        for _ in 0..300 {
            throttle
                .lock()
                .unwrap()
                .note(peer("203.0.113.7"), failed_auth_now());
        }

        tokio::time::sleep(FAILED_AUTH_WINDOW - Duration::from_secs(1)).await;
        assert!(sink.outcome_descriptions().is_empty());

        tokio::time::sleep(FAILED_AUTH_FLUSH_INTERVAL * 2).await;
        assert_eq!(
            sink.outcome_descriptions(),
            vec![
                "290 further failed authentications from 203.0.113.7 were not recorded \
                 individually"
                    .to_string()
            ]
        );

        tokio::time::sleep(FAILED_AUTH_WINDOW * 2).await;
        assert_eq!(sink.outcome_descriptions().len(), 1);
        let report = throttle
            .lock()
            .unwrap()
            .note(peer("203.0.113.7"), failed_auth_now());
        assert!(report.report);
        assert_eq!(report.suppressed_earlier, 0);

        drop(state);
        tokio::time::sleep(FAILED_AUTH_FLUSH_INTERVAL * 2).await;
        assert!(task.is_finished());
    }
}
