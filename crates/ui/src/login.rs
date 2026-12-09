//! Interactive browser login for the web UI (issue #1449).
//!
//! Three routes and one middleware:
//!
//! - `GET /ui/login` starts an Authorization Code + PKCE login: it remembers a
//!   pending login (CSRF `state` + PKCE verifier) under a short-lived cookie and
//!   redirects the browser to the IdP.
//! - `GET /ui/callback?code&state` completes it: checks `state`, exchanges the
//!   code, establishes the server-side session, sets the session cookie and
//!   lands on the page the user originally asked for.
//! - `POST /ui/logout` ends the session, clears the cookie and, when the IdP
//!   has an end-session endpoint, sends the browser there so the IdP session
//!   ends too.
//! - [`require_session`] runs on every UI page: a request with a valid session
//!   gets its [`helios_auth::Principal`] stamped (so per-user settings key on
//!   the signed-in identity); one without is sent to `/ui/login`.
//!
//! The tokens never reach the browser. The FHIR API authenticates the pages'
//! own browser-originated calls because the REST auth middleware turns the
//! same session cookie into the session's bearer (`AuthMiddlewareState::sessions`).
//!
//! The runtime is **process-wide**, installed once at startup with
//! [`set_interactive_login`] — the same shape as the dashboard refresh
//! cadences — because the session store is shared with the REST auth layer,
//! which is built before the UI is mounted. When nothing is installed the UI
//! behaves exactly as before: no login, no gate.

use std::sync::{Arc, RwLock};

use axum::extract::{Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Utc;
use helios_auth::{AccessOutcome, AuthError, SessionStore};
use serde::Deserialize;

use crate::WebState;

/// What the UI needs to drive the login flow.
#[derive(Clone)]
pub struct LoginRuntime {
    /// The session store shared with the REST auth middleware.
    pub sessions: Arc<SessionStore>,
    /// The server's token validator, so the administrative UI routes decide
    /// on the session's verified access token rather than on the session
    /// alone (see [`require_system_scope`]).
    pub provider: Arc<dyn helios_auth::AuthProvider>,
}

impl std::fmt::Debug for LoginRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRuntime")
            .field("sessions", &self.sessions)
            .field("provider", &self.provider.name())
            .finish()
    }
}

static INTERACTIVE_LOGIN: RwLock<Option<LoginRuntime>> = RwLock::new(None);

/// Install (or replace) the process-wide interactive login. Called once from
/// the server's startup, after auth is initialized and before the UI is
/// mounted; the mount reads it into `WebState`.
pub fn set_interactive_login(runtime: LoginRuntime) {
    match INTERACTIVE_LOGIN.write() {
        Ok(mut guard) => *guard = Some(runtime),
        Err(poisoned) => *poisoned.into_inner() = Some(runtime),
    }
}

/// The installed runtime, if any.
pub(crate) fn installed() -> Option<Arc<LoginRuntime>> {
    INTERACTIVE_LOGIN
        .read()
        .ok()
        .and_then(|guard| guard.clone())
        .map(Arc::new)
}

/// Paths under `/ui` that must stay reachable without a session: the login
/// flow itself and the static assets the login-adjacent pages need.
pub(crate) fn is_open_path(path: &str) -> bool {
    matches!(path, "/ui/login" | "/ui/callback" | "/ui/logout") || path.starts_with("/ui/assets/")
}

/// Middleware: with a login installed, a UI page request must carry a valid
/// session. One that does gets the signed-in [`helios_auth::Principal`] in its
/// extensions; one that does not is redirected to `/ui/login` with the
/// requested path as `next`. Without a login installed this is a no-op.
pub(crate) async fn require_session(
    State(state): State<WebState>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(login) = state.login.as_ref() else {
        return next.run(request).await;
    };
    let path = request.uri().path().to_string();
    if !path.starts_with("/ui") || is_open_path(&path) {
        return next.run(request).await;
    }

    // Resolve the session the way the FHIR layer will a moment later: through
    // `access_token`, which refreshes a token about to lapse and drops a
    // session whose refresh is dead. Gating on a bare lookup let a page render
    // once with a session the API had just discarded — one stale page showing
    // a raw 401 before the next navigation redirected — so the gate now settles
    // the session's fate before anything renders.
    let session_cookie = login.sessions.config().session_cookie();
    let session = match helios_auth::cookie_value(request.headers(), session_cookie) {
        Some(id) => match login.sessions.access_token(&id).await {
            AccessOutcome::Token(token) => login.sessions.get(&id).map(|session| (session, token)),
            AccessOutcome::NoSession => None,
        },
        None => None,
    };
    match session {
        Some((session, token)) => {
            // The verified token is what the FHIR layer will decide on for
            // the page's self-calls; its scopes and tenant claim are what the
            // UI's own authority checks read. A token the provider does not
            // accept leaves an identity-only principal: pages still render,
            // the API answers their calls 401, and nothing administrative
            // is granted.
            let principal = match login
                .provider
                .authenticate(&format!("Bearer {token}"))
                .await
            {
                Ok(verified) => {
                    if helios_persistence::tenant::TenantId::from_claim(verified.tenant_id())
                        .is_err()
                    {
                        request.extensions_mut().insert(Unverified);
                        request.extensions_mut().insert(RefusedTenantClaim);
                    }
                    verified
                }
                Err(_) => {
                    // No verified claim says which tenant this session may
                    // read, so it is given none: see
                    // [`refuse_unverified_tenant_reads`].
                    request.extensions_mut().insert(Unverified);
                    session_principal(&session)
                }
            };
            request.extensions_mut().insert(principal);
            request.extensions_mut().insert(SignedIn(session.principal));
            next.run(request).await
        }
        None => {
            let next_path = request
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str().to_string())
                .unwrap_or_else(|| "/ui".to_string());
            let target = format!(
                "/ui/login?{}",
                form_urlencoded::Serializer::new(String::new())
                    .append_pair("next", &next_path)
                    .finish()
            );
            // htmx fragment requests cannot follow a redirect into a full-page
            // login; tell htmx to navigate the whole window there instead.
            if request.headers().contains_key("hx-request") {
                return (
                    StatusCode::OK,
                    [(axum::http::HeaderName::from_static("hx-redirect"), target)],
                )
                    .into_response();
            }
            Redirect::to(&target).into_response()
        }
    }
}

/// The signed-in user, stamped on the request by [`require_session`] for
/// templates and handlers that show identity (the user menu, #738).
#[derive(Debug, Clone)]
pub struct SignedIn(pub helios_auth::SessionPrincipal);

fn session_principal(session: &helios_auth::Session) -> helios_auth::Principal {
    helios_auth::Principal {
        subject: session.principal.subject.clone(),
        issuer: session.principal.issuer.clone(),
        tenant_id: None,
        scopes: helios_auth::ScopeSet::empty(),
        jti: None,
        // The UI never authorizes by scope or expiry itself — the FHIR layer
        // does, on the bearer the session stands for — so this is only the
        // identity that keys per-user settings.
        expires_at: Utc::now() + chrono::Duration::hours(1),
        custom_claims: serde_json::Map::new(),
        ..Default::default()
    }
}

/// The UI routes that act on storage with the server's own authority across
/// every tenant: the tenant registry and the bulk-import workspace. The JSON
/// `/admin/tenants` API gates the same operations on a `system/*` scope that
/// carries the method's permission; these routes are held to the same rule.
pub(crate) fn is_administrative_path(path: &str) -> bool {
    path == "/ui/tenants"
        || path.starts_with("/ui/tenants/")
        || path == "/ui/bulk-import"
        || path.starts_with("/ui/bulk-import/")
}

/// The permission bit an administrative request needs, by method: `r` to
/// view, `c` to create, `u` to change, `d` to delete or purge.
fn administrative_permission(method: &axum::http::Method) -> helios_auth::SmartPermissions {
    use axum::http::Method;
    use helios_auth::SmartPermissions;
    match *method {
        Method::GET | Method::HEAD | Method::OPTIONS => SmartPermissions::READ,
        Method::POST => SmartPermissions::CREATE,
        Method::PUT | Method::PATCH => SmartPermissions::UPDATE,
        _ => SmartPermissions::DELETE,
    }
}

/// Middleware: with a login installed, an administrative route is reached
/// only when the principal [`require_session`] stamped from the session's
/// verified token carries no tenant claim and holds a `system/*` scope with
/// the method's permission. A token bound to a tenant is refused on every
/// method, as on the JSON `/admin/tenants` API. Anything else is answered
/// `403` with the shell's notice. Without a login installed this is a no-op:
/// the bearer-only posture refuses these routes elsewhere, and with
/// authentication off nothing can be asked.
pub(crate) async fn require_system_scope(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    if state.login.is_none() || !is_administrative_path(request.uri().path()) {
        return next.run(request).await;
    }
    let permission = administrative_permission(request.method());
    let principal = request.extensions().get::<helios_auth::Principal>();
    let refusal = match principal {
        Some(principal) if principal.tenant_id().is_some_and(|t| !t.is_empty()) => {
            Some("auth-admin-tenant-bound")
        }
        Some(principal) if principal.scopes.has_system_scope(permission) => None,
        _ => Some("auth-admin-scope"),
    };
    let Some(notice) = refusal else {
        return next.run(request).await;
    };
    let locale = request
        .extensions()
        .get::<crate::i18n::RequestLocale>()
        .copied()
        .unwrap_or_default();
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        crate::i18n::I18n::new(locale).t(notice),
    )
        .into_response()
}

/// Stamped by [`require_session`] next to the identity-only principal when
/// the provider did not accept the session's access token. Such a session
/// carries no verified tenant claim, so nothing may be read for it from
/// process state under a tenant chosen on its behalf.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Unverified;

/// Stamped by [`require_session`] next to [`Unverified`] when the provider
/// accepted the session's token but its tenant claim is malformed or names a
/// reserved tenant. The FHIR API refuses such a token, so the session is
/// bound to no tenant; the marker only selects the notice that says why.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RefusedTenantClaim;

/// The pages that render a tenant's figures from process state rather than
/// through a self-call the FHIR API authorizes: the Home dashboard and the
/// subscription inventory.
fn reads_tenant_state_directly(path: &str) -> bool {
    path == "/ui" || path == "/ui/subscriptions"
}

/// Middleware: a session whose token the provider did not accept is refused
/// the pages that read a tenant's state from the process, with `403` and the
/// shell's notice. Falling back to the server default tenant would show that
/// tenant's figures to a user whose token may be bound to another one, while
/// the API answers the same session `401`. Every other page still renders:
/// its data comes through self-calls the API refuses itself. A session whose
/// verified token carries a tenant claim the API refuses is held to the same
/// rule, with a notice naming the claim instead.
pub(crate) async fn refuse_unverified_tenant_reads(request: Request, next: Next) -> Response {
    if request.extensions().get::<Unverified>().is_none()
        || !reads_tenant_state_directly(request.uri().path())
    {
        return next.run(request).await;
    }
    let locale = request
        .extensions()
        .get::<crate::i18n::RequestLocale>()
        .copied()
        .unwrap_or_default();
    let notice = match request.extensions().get::<RefusedTenantClaim>() {
        Some(_) => "auth-tenant-claim-refused",
        None => "auth-unverified-session",
    };
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        crate::i18n::I18n::new(locale).t(notice),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoginQuery {
    #[serde(default)]
    next: Option<String>,
}

/// `GET /ui/login` — start the login and send the browser to the IdP.
pub(crate) async fn login(
    State(state): State<WebState>,
    Query(query): Query<LoginQuery>,
) -> Response {
    let Some(login) = state.login.as_ref() else {
        return not_configured();
    };
    let next = query.next.as_deref().unwrap_or("/ui");
    let (pending_id, authorize_url) = login.sessions.begin(next).await;
    tracing::info!(next = %next, "web login started; redirecting to the identity provider");
    let config = login.sessions.config();
    let mut response = Redirect::to(&authorize_url).into_response();
    append_cookie(
        &mut response,
        &cookie(
            config.pending_cookie(),
            &pending_id,
            Some(600),
            config.cookie_secure,
        ),
    );
    response
}

#[derive(Debug, Deserialize)]
pub(crate) struct CallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

/// `GET /ui/callback` — the IdP sends the browser back here with the code.
pub(crate) async fn callback(
    State(state): State<WebState>,
    Query(query): Query<CallbackQuery>,
    request: Request,
) -> Response {
    let Some(login) = state.login.as_ref() else {
        return not_configured();
    };
    let config = login.sessions.config();
    let secure = config.cookie_secure;
    let pending_cookie = config.pending_cookie();

    if let Some(error) = query.error {
        let detail = query.error_description.unwrap_or_default();
        return login_failed(
            StatusCode::BAD_REQUEST,
            &format!("the identity provider refused the login: {error} {detail}"),
            pending_cookie,
            secure,
        );
    }
    let (Some(code), Some(state_param)) = (query.code, query.state) else {
        return login_failed(
            StatusCode::BAD_REQUEST,
            "the callback carried no code or state",
            pending_cookie,
            secure,
        );
    };
    let Some(pending_id) = helios_auth::cookie_value(request.headers(), pending_cookie) else {
        return login_failed(
            StatusCode::BAD_REQUEST,
            "no login is pending in this browser — start again from /ui/login",
            pending_cookie,
            secure,
        );
    };

    match login
        .sessions
        .complete(&pending_id, &state_param, &code)
        .await
    {
        Ok((session, next)) => {
            tracing::info!(
                subject = %session.principal.subject,
                user = %session.principal.display(),
                "web login completed"
            );
            let mut response = Redirect::to(&next).into_response();
            append_cookie(
                &mut response,
                &cookie(config.session_cookie(), &session.id, None, secure),
            );
            append_cookie(&mut response, &cookie(pending_cookie, "", Some(0), secure));
            response
        }
        Err(err) => {
            let locale = request
                .extensions()
                .get::<crate::i18n::RequestLocale>()
                .copied()
                .unwrap_or_default();
            callback_failed(&err, locale, pending_cookie, secure)
        }
    }
}

/// The answer to a callback whose login could not be completed. A failure the
/// browser's own request caused (a stale or replayed pending login, a state
/// mismatch, a code the identity provider refused) is answered `400` with its
/// reason. An [`AuthError::InternalError`] is the server's side failing (the
/// login-session store, or the token endpoint out of reach): its text goes to
/// the server log only, and the browser gets `502` with a fixed sentence.
fn callback_failed(
    err: &AuthError,
    locale: crate::i18n::RequestLocale,
    pending_cookie: &str,
    secure: bool,
) -> Response {
    match err {
        AuthError::InternalError(detail) => {
            tracing::warn!(error = %detail, "web login could not be completed");
            let mut response = (
                StatusCode::BAD_GATEWAY,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                crate::i18n::I18n::new(locale).t("auth-login-unavailable"),
            )
                .into_response();
            append_cookie(&mut response, &cookie(pending_cookie, "", Some(0), secure));
            response
        }
        other => login_failed(
            StatusCode::BAD_REQUEST,
            &other.to_string(),
            pending_cookie,
            secure,
        ),
    }
}

/// `POST /ui/logout` — end the session; then the IdP's session too, when it
/// offers RP-initiated logout.
pub(crate) async fn logout(State(state): State<WebState>, request: Request) -> Response {
    let Some(login) = state.login.as_ref() else {
        return not_configured();
    };
    let secure = login.sessions.config().cookie_secure;
    let session_cookie = login.sessions.config().session_cookie();
    let session_id = helios_auth::cookie_value(request.headers(), session_cookie);
    let end_session = match session_id.as_deref() {
        Some(id) => login.sessions.logout(id).await,
        None => None,
    };

    let post_logout = format!("{}/ui", state.public_base_url.trim_end_matches('/'));
    let end_session_requested = end_session.is_some();
    let target = match end_session {
        Some((endpoint, id_token_hint)) => {
            let mut query = form_urlencoded::Serializer::new(String::new());
            query.append_pair("post_logout_redirect_uri", &post_logout);
            query.append_pair("client_id", &login.sessions.config().client_id);
            if let Some(hint) = id_token_hint {
                query.append_pair("id_token_hint", &hint);
            }
            let separator = if endpoint.contains('?') { '&' } else { '?' };
            format!("{endpoint}{separator}{}", query.finish())
        }
        None => "/ui/login".to_string(),
    };
    tracing::info!(
        idp_logout = end_session_requested,
        "web logout; session cleared"
    );
    let mut response = Redirect::to(&target).into_response();
    append_cookie(&mut response, &cookie(session_cookie, "", Some(0), secure));
    response
}

fn not_configured() -> Response {
    (
        StatusCode::NOT_FOUND,
        "interactive login is not configured on this server",
    )
        .into_response()
}

fn login_failed(status: StatusCode, detail: &str, pending_cookie: &str, secure: bool) -> Response {
    let mut response = (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("Login failed: {detail}"),
    )
        .into_response();
    append_cookie(&mut response, &cookie(pending_cookie, "", Some(0), secure));
    response
}

/// A `Set-Cookie` value. `max_age` of `Some(0)` deletes the cookie; `None`
/// makes it a session cookie (cleared when the browser closes).
fn cookie(name: &str, value: &str, max_age: Option<u64>, secure: bool) -> String {
    let mut parts = vec![
        format!("{name}={value}"),
        "Path=/".to_string(),
        "HttpOnly".to_string(),
        "SameSite=Lax".to_string(),
    ];
    if secure {
        parts.push("Secure".to_string());
    }
    if let Some(max_age) = max_age {
        parts.push(format!("Max-Age={max_age}"));
    }
    parts.join("; ")
}

fn append_cookie(response: &mut Response, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_paths_bypass_the_session_gate() {
        assert!(is_open_path("/ui/login"));
        assert!(is_open_path("/ui/callback"));
        assert!(is_open_path("/ui/logout"));
        assert!(is_open_path("/ui/assets/app.css"));
        assert!(!is_open_path("/ui"));
        assert!(!is_open_path("/ui/resources"));
    }

    #[test]
    fn session_cookie_is_httponly_lax_and_secure_by_default() {
        let c = cookie(helios_auth::HOST_SESSION_COOKIE, "abc", None, true);
        assert_eq!(
            c,
            "__Host-hfs_session=abc; Path=/; HttpOnly; SameSite=Lax; Secure"
        );
        assert!(!c.contains("Domain"));
        let dev = cookie(helios_auth::SESSION_COOKIE, "abc", None, false);
        assert_eq!(dev, "hfs_session=abc; Path=/; HttpOnly; SameSite=Lax");
        let cleared = cookie(helios_auth::HOST_SESSION_COOKIE, "", Some(0), true);
        assert!(cleared.ends_with("Max-Age=0"));
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn an_internal_failure_is_answered_502_without_its_text() {
        let err = AuthError::InternalError(
            "read pending login: S3 error (HTTP 500, code=InternalError): bucket hfs-sessions at 10.0.0.7:9000".to_string(),
        );
        let response = callback_failed(
            &err,
            crate::i18n::RequestLocale::default(),
            helios_auth::HOST_PENDING_COOKIE,
            true,
        );
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let cleared = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .any(|c| c.to_str().unwrap().starts_with("__Host-hfs_login=;"));
        assert!(cleared, "the pending cookie is cleared");
        let body = body_text(response).await;
        assert!(body.starts_with("Login failed"), "{body}");
        for leaked in [
            "S3",
            "10.0.0.7",
            "hfs-sessions",
            "pending login",
            "Internal auth error",
        ] {
            assert!(!body.contains(leaked), "{leaked} in {body}");
        }
    }

    #[tokio::test]
    async fn a_failure_of_the_request_keeps_its_reason_and_400() {
        let err = AuthError::ValidationError("state mismatch".to_string());
        let response = callback_failed(
            &err,
            crate::i18n::RequestLocale::default(),
            helios_auth::HOST_PENDING_COOKIE,
            true,
        );
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_text(response).await;
        assert!(body.contains("state mismatch"), "{body}");
    }
}

/// The `Authorization` value a self-call made on this request's behalf should
/// carry when the browser sent none of its own: the signed-in user's session
/// bearer (issue #1480). Resolved through the same `access_token` path the
/// REST middleware uses — a token about to lapse is refreshed, a session whose
/// refresh is dead is dropped — so a page's server-side call runs with exactly
/// the credential its browser-side calls run with. `None` when no login is
/// installed or the request carries no valid session; a data self-call then
/// carries no credential at all, and only the conformance reads fall back to
/// the process's outbound service credential (#2692).
pub(crate) async fn session_authorization(
    state: &WebState,
    headers: &axum::http::HeaderMap,
) -> Option<String> {
    let login = state.login.as_ref()?;
    let id = helios_auth::cookie_value(headers, login.sessions.config().session_cookie())?;
    match login.sessions.access_token(&id).await {
        AccessOutcome::Token(token) => Some(format!("Bearer {token}")),
        AccessOutcome::NoSession => None,
    }
}

/// A [`crate::Caller`] for this request: the browser's own `Authorization`
/// when it sent one, else the signed-in session's bearer (#1480), else none —
/// in which case the `$sql-export` self-call carries no credential (#2692),
/// never the outbound service credential. The `$sql-export` self-calls run
/// as the user who clicked.
pub(crate) async fn caller_for(
    state: &WebState,
    headers: &axum::http::HeaderMap,
    tenant: &str,
) -> crate::Caller {
    let mut caller = crate::Caller::from_request(headers, tenant);
    if caller.authorization.is_none() {
        caller.authorization = session_authorization(state, headers).await;
    }
    caller
}

/// The credential a page's own server-side self-call carries under the
/// interactive login (#1480): the browser's `Authorization` when it sent one,
/// else the signed-in session's bearer, else nothing (#2692).
#[cfg(test)]
mod selfcall_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use axum::http::{HeaderMap, HeaderValue, header};
    use helios_auth::{LoginConfig, Session, SessionPrincipal, SessionStore};

    use super::*;

    const TOKEN: &str = "access-token-1";

    fn store() -> Arc<SessionStore> {
        let store = Arc::new(SessionStore::new(LoginConfig {
            client_id: "hfs-web".to_string(),
            client_secret: None,
            redirect_uri: "http://localhost:8080/ui/callback".to_string(),
            scopes: "openid".to_string(),
            authorization_endpoint: "https://idp.example.com/auth".to_string(),
            token_endpoint: "https://idp.example.com/token".to_string(),
            end_session_endpoint: None,
            cookie_secure: true,
        }));
        store.insert(Session {
            id: "sess-1".to_string(),
            principal: SessionPrincipal {
                subject: "demo-sub".to_string(),
                issuer: "https://idp.example.com".to_string(),
                name: Some("Demo User".to_string()),
                preferred_username: None,
                email: None,
                picture: None,
            },
            access_token: TOKEN.to_string(),
            access_expires_at: Instant::now() + Duration::from_secs(300),
            refresh_token: None,
            id_token: None,
            last_seen: Instant::now(),
            created_at: Utc::now(),
        });
        store
    }

    /// A real `WebState`, with or without a login installed.
    fn web_state(sessions: Option<Arc<SessionStore>>) -> WebState {
        let source: Arc<dyn crate::ConformanceSource> = Arc::new(
            crate::StaticConformanceSource::from_data_dir(std::path::Path::new("../../data")),
        );
        WebState {
            version: "9.9.9",
            sp_catalog: Arc::new(crate::search_params::SpCatalog::new(source.clone())),
            nl: Arc::new(crate::NlSearch::default()),
            compartments: Arc::new(crate::compartments::CompartmentCatalog::new(source.clone())),
            conformance: source,
            tenants: None,
            tenant_inventory: None,
            provisioning: Default::default(),
            data_dir: None,
            public_base_url: "http://localhost:8080".to_string(),
            self_base_url: "http://localhost:8080".to_string(),
            tenant_path_routing: false,
            fhir_version: helios_fhir::FhirVersion::R4,
            default_tenant: "default".to_string(),
            terminology: None,
            settings: None,
            bulk_provider: None,
            write_observer: None,
            patient_name_search: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            login: sessions.map(|sessions| {
                Arc::new(LoginRuntime {
                    sessions,
                    provider: Arc::new(NoScopes),
                })
            }),
        }
    }

    /// A validator that accepts every bearer as an identity with no scopes.
    struct NoScopes;

    #[async_trait::async_trait]
    impl helios_auth::AuthProvider for NoScopes {
        async fn authenticate(
            &self,
            _authorization_header: &str,
        ) -> Result<helios_auth::Principal, helios_auth::AuthError> {
            Ok(helios_auth::Principal::default())
        }

        fn name(&self) -> &str {
            "no-scopes"
        }
    }

    fn cookie(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[tokio::test]
    async fn session_authorization_is_the_session_bearer_only_for_a_valid_cookie() {
        let state = web_state(Some(store()));
        assert_eq!(
            session_authorization(&state, &cookie("hfs_lang=es; __Host-hfs_session=sess-1")).await,
            Some(format!("Bearer {TOKEN}"))
        );
        assert_eq!(session_authorization(&state, &HeaderMap::new()).await, None);
        assert_eq!(
            session_authorization(&state, &cookie("__Host-hfs_session=nope")).await,
            None
        );
        // No login installed: the cookie means nothing.
        let no_login = web_state(None);
        assert_eq!(
            session_authorization(&no_login, &cookie("__Host-hfs_session=sess-1")).await,
            None
        );
    }

    #[tokio::test]
    async fn caller_for_prefers_the_browser_header_then_the_session_then_nothing() {
        let state = web_state(Some(store()));

        let mut both = cookie("__Host-hfs_session=sess-1");
        both.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer browser-token"),
        );
        let caller = caller_for(&state, &both, "clinic-a").await;
        assert_eq!(
            caller.authorization.as_deref(),
            Some("Bearer browser-token")
        );
        assert_eq!(caller.tenant, "clinic-a");

        let caller = caller_for(&state, &cookie("__Host-hfs_session=sess-1"), "clinic-a").await;
        assert_eq!(
            caller.authorization.as_deref(),
            Some(format!("Bearer {TOKEN}").as_str())
        );

        let caller = caller_for(&state, &HeaderMap::new(), "clinic-a").await;
        assert_eq!(caller.authorization, None);
    }

    async fn built_headers(state: &WebState, headers: &HeaderMap) -> reqwest::header::HeaderMap {
        let request = reqwest::Client::new().get("http://127.0.0.1:1/Patient/$export");
        crate::bulk_export::forward_identity(state, request, headers, "clinic-a", "aud")
            .await
            .expect("credential resolved")
            .build()
            .expect("request builds")
            .headers()
            .clone()
    }

    #[tokio::test]
    async fn forward_identity_runs_the_self_call_as_the_signed_in_user() {
        let state = web_state(Some(store()));

        // Session cookie, no browser header: the session's bearer goes on.
        let sent = built_headers(&state, &cookie("__Host-hfs_session=sess-1")).await;
        assert_eq!(
            sent.get("authorization").and_then(|v| v.to_str().ok()),
            Some(format!("Bearer {TOKEN}").as_str())
        );
        assert_eq!(
            sent.get("x-tenant-id").and_then(|v| v.to_str().ok()),
            Some("clinic-a")
        );

        // The browser's own header still wins, verbatim.
        let mut both = cookie("__Host-hfs_session=sess-1");
        both.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer browser-token"),
        );
        let sent = built_headers(&state, &both).await;
        assert_eq!(
            sent.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer browser-token")
        );

        // No session: nothing goes on.
        let sent = built_headers(&state, &HeaderMap::new()).await;
        assert!(sent.get("authorization").is_none());
    }

    /// #2692: a caller that brought no credential sends nothing on a data
    /// self-call (`$export`, its manifest and files, the Patient/Group
    /// lookups, `$bulk-submit`). `WebState` holds no outbound service
    /// credential at all — only the conformance source does — so there is
    /// nothing for these self-calls to fall back to.
    #[tokio::test]
    async fn forward_identity_sends_nothing_for_an_anonymous_caller() {
        let state = web_state(None);
        let sent = built_headers(&state, &HeaderMap::new()).await;
        assert!(
            sent.get("authorization").is_none(),
            "anonymous self-call carried {:?}",
            sent.get("authorization")
        );

        // The browser's own credential still rides, unchanged.
        let mut own = HeaderMap::new();
        own.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer browser-token"),
        );
        let sent = built_headers(&state, &own).await;
        assert_eq!(
            sent.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer browser-token")
        );
    }

    async fn import_headers(
        state: &WebState,
        submission: &crate::bulk_import::Submission,
        headers: &HeaderMap,
    ) -> reqwest::header::HeaderMap {
        let request = reqwest::Client::new().post("http://localhost:8080/$bulk-submit");
        crate::bulk_import::authorize_self_call(state, submission, headers, request, "aud")
            .await
            .expect("credential resolved")
            .build()
            .expect("request builds")
            .headers()
            .clone()
    }

    #[tokio::test]
    async fn the_import_page_submits_to_this_server_as_the_signed_in_user_too() {
        let state = web_state(Some(store()));
        let to_self = crate::bulk_import::Submission {
            auth: "none".to_string(),
            recipient_base_url: "http://localhost:8080".to_string(),
            ..Default::default()
        };

        // Same order as every other page: the session's bearer goes on.
        let sent = import_headers(&state, &to_self, &cookie("__Host-hfs_session=sess-1")).await;
        assert_eq!(
            sent.get("authorization").and_then(|v| v.to_str().ok()),
            Some(format!("Bearer {TOKEN}").as_str())
        );

        // The browser's own header still wins.
        let mut both = cookie("__Host-hfs_session=sess-1");
        both.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer browser-token"),
        );
        let sent = import_headers(&state, &to_self, &both).await;
        assert_eq!(
            sent.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer browser-token")
        );

        // Another server never sees this server's user or service token.
        let elsewhere = crate::bulk_import::Submission {
            auth: "none".to_string(),
            recipient_base_url: "https://recipient.example".to_string(),
            ..Default::default()
        };
        let sent = import_headers(&state, &elsewhere, &cookie("__Host-hfs_session=sess-1")).await;
        assert!(sent.get("authorization").is_none());
    }
}
