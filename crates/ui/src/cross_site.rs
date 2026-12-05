//! Refuses `/ui` requests sent by pages on another site: every
//! state-changing one, and every read that would ride the session cookie.
//!
//! An HTML form post is a CORS "simple request": a page on any origin can
//! submit one to the UI through the browser of anyone who can reach it, with
//! no preflight. The UI's write routes (tenant administration, Bulk Import,
//! Bulk Export, settings, …) act for the browser's session, or for nobody when
//! authentication is off, so such a post would act with the visitor's network
//! position and session. The HTS UI closed the same hole for its import page
//! (#2776); this applies the check to every unsafe method under `/ui`.
//!
//! A read needs no form: an `<img>`, a `<script>` or a `fetch` on a sibling
//! subdomain sends a `GET` with the `SameSite=Lax` session cookie attached.
//! The page cannot read the answer, but the request would render as the
//! signed-in user and keep that session from idling out. A `GET` or `HEAD`
//! that carries the session cookie from another origin is therefore refused
//! too, unless the browser marks it as a navigation: following a link from
//! another site to a UI page keeps working.
//!
//! Every refusal is logged at `warn` and handed to the recorder the server
//! installed with [`set_cross_site_refusal_recorder`], which writes it to the
//! audit trail. The recorder is **process-wide**, like the interactive login,
//! because the audit sink is built before the UI is mounted.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use axum::{
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use helios_auth::{RequestOrigin, SESSION_COOKIE, SessionPrincipal, SessionStore};

use crate::WebState;

/// One `/ui` request refused because a page on another origin sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossSiteRefusal {
    /// The request method, e.g. `POST`.
    pub method: String,
    /// The request path, without its query string.
    pub path: String,
    /// The `Origin` and `Sec-Fetch-Site` the request declared.
    pub origin: RequestOrigin,
    /// The signed-in user whose session cookie the request carried: who the
    /// request tried to act as. `None` when there is no login, no cookie, or
    /// no live session behind the cookie.
    pub user: Option<SessionPrincipal>,
}

type Recorder =
    Arc<dyn Fn(CrossSiteRefusal) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

static RECORDER: RwLock<Option<Recorder>> = RwLock::new(None);

/// Install (or replace) the process-wide recorder that every refused
/// cross-site `/ui` request is handed to, after it is logged. The server
/// installs one that writes an AuditEvent; without one a refusal is only
/// logged.
pub fn set_cross_site_refusal_recorder<F, Fut>(recorder: F)
where
    F: Fn(CrossSiteRefusal) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let boxed: Recorder = Arc::new(move |refusal: CrossSiteRefusal| {
        Box::pin(recorder(refusal)) as Pin<Box<dyn Future<Output = ()> + Send>>
    });
    match RECORDER.write() {
        Ok(mut guard) => *guard = Some(boxed),
        Err(poisoned) => *poisoned.into_inner() = Some(boxed),
    }
}

fn installed_recorder() -> Option<Recorder> {
    RECORDER.read().ok().and_then(|guard| guard.clone())
}

/// Describes a refused request: what it declared about its origin, and the
/// owner of the session its cookie names, looked up without refreshing or
/// touching that session.
fn describe_refusal(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    sessions: Option<&SessionStore>,
) -> CrossSiteRefusal {
    let user = sessions.and_then(|sessions| {
        let id = helios_auth::cookie_value(headers, SESSION_COOKIE)?;
        sessions.get(&id).map(|session| session.principal)
    });
    CrossSiteRefusal {
        method: method.to_string(),
        path: path.to_string(),
        origin: RequestOrigin::from_headers(headers),
        user,
    }
}

/// Whether a request was sent by a page served from another origin: the
/// rule the REST layer applies before a session cookie authorizes a request
/// ([`helios_auth::is_cross_origin`]).
pub(crate) fn is_cross_site(headers: &HeaderMap, public_base_url: &str) -> bool {
    helios_auth::is_cross_origin(headers, public_base_url)
}

/// Whether the browser marks this request as a navigation: a link followed,
/// an address typed, a frame loaded. Scripts, images and other sub-resources
/// are not.
fn is_navigation(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-mode")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("navigate"))
}

/// Whether a safe-method request would ride the session cookie from another
/// origin: it carries the cookie, a page on another origin sent it
/// ([`is_cross_site`]), it is not a navigation, and its path is one the
/// session gate guards. The login routes and the static assets act for no
/// session, so they are never refused.
pub(crate) fn is_foreign_session_read(
    path: &str,
    headers: &HeaderMap,
    public_base_url: &str,
) -> bool {
    !crate::login::is_open_path(path)
        && helios_auth::cookie_value(headers, SESSION_COOKIE).is_some()
        && is_cross_site(headers, public_base_url)
        && !is_navigation(headers)
}

/// Middleware: answers `403` to a request on a `/ui` path that a page on
/// another origin sent, before the session gate or any handler runs, when the
/// request has an unsafe method or, with a login installed, is a read that
/// would ride the session cookie ([`is_foreign_session_read`]). The refusal
/// is logged and reported to the installed recorder.
pub(crate) async fn refuse_cross_site_requests(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let safe_method = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    let refused = path.starts_with("/ui")
        && if safe_method {
            state.login.is_some()
                && is_foreign_session_read(path, request.headers(), &state.public_base_url)
        } else {
            is_cross_site(request.headers(), &state.public_base_url)
        };
    if refused {
        let refusal = describe_refusal(
            request.method(),
            path,
            request.headers(),
            state.login.as_ref().map(|login| &*login.sessions),
        );
        tracing::warn!(
            path = %refusal.path,
            method = %refusal.method,
            origin = refusal.origin.origin.as_deref().unwrap_or(""),
            sec_fetch_site = refusal.origin.sec_fetch_site.as_deref().unwrap_or(""),
            sub = refusal.user.as_ref().map(|u| u.subject.as_str()).unwrap_or(""),
            "Cross-site request to the UI refused"
        );
        if let Some(record) = installed_recorder() {
            record(refusal).await;
        }
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "cross-site request refused",
        )
            .into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::{
        CrossSiteRefusal, describe_refusal, installed_recorder, is_cross_site,
        is_foreign_session_read, set_cross_site_refusal_recorder,
    };
    use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};
    use helios_auth::{LoginConfig, Session, SessionPrincipal, SessionStore};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const PUBLIC: &str = "https://fhir.example/fhir";

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn store_with_session(id: &str) -> SessionStore {
        let store = SessionStore::new(LoginConfig {
            client_id: "hfs-web".to_string(),
            client_secret: None,
            redirect_uri: "https://fhir.example/ui/callback".to_string(),
            scopes: "openid".to_string(),
            authorization_endpoint: "https://idp.example.com/auth".to_string(),
            token_endpoint: "https://idp.example.com/token".to_string(),
            end_session_endpoint: None,
            cookie_secure: true,
        });
        store.insert(Session {
            id: id.to_string(),
            principal: SessionPrincipal {
                subject: "demo-sub".to_string(),
                issuer: "https://idp.example.com".to_string(),
                name: None,
                preferred_username: Some("demo".to_string()),
                email: None,
                picture: None,
            },
            access_token: "access-token-1".to_string(),
            access_expires_at: Instant::now() + Duration::from_secs(300),
            refresh_token: None,
            id_token: None,
            last_seen: Instant::now(),
            created_at: chrono::Utc::now(),
        });
        store
    }

    #[test]
    fn a_refusal_carries_the_declared_origin_and_the_session_user() {
        let store = store_with_session("sess-1");
        let request = headers(&[
            ("origin", "https://evil.example"),
            ("sec-fetch-site", "cross-site"),
            ("cookie", "hfs_lang=es; hfs_session=sess-1"),
        ]);
        let refusal = describe_refusal(&Method::POST, "/ui/tenants", &request, Some(&store));
        assert_eq!(refusal.method, "POST");
        assert_eq!(refusal.path, "/ui/tenants");
        assert_eq!(
            refusal.origin.origin.as_deref(),
            Some("https://evil.example")
        );
        assert_eq!(refusal.origin.sec_fetch_site.as_deref(), Some("cross-site"));
        let user = refusal.user.expect("the session's owner");
        assert_eq!(user.subject, "demo-sub");
        assert_eq!(user.issuer, "https://idp.example.com");
    }

    #[test]
    fn a_refusal_names_no_user_without_a_live_session() {
        let store = store_with_session("sess-1");
        let unknown = headers(&[
            ("origin", "https://evil.example"),
            ("cookie", "hfs_session=nope"),
        ]);
        let refusal = describe_refusal(&Method::POST, "/ui/tenants", &unknown, Some(&store));
        assert!(refusal.user.is_none());
        assert_eq!(
            refusal.origin.origin.as_deref(),
            Some("https://evil.example")
        );
        assert!(refusal.origin.sec_fetch_site.is_none());

        let no_cookie = headers(&[("sec-fetch-site", "same-site")]);
        let refusal = describe_refusal(&Method::DELETE, "/ui/tenants/a", &no_cookie, Some(&store));
        assert!(refusal.user.is_none());

        let known = headers(&[("cookie", "hfs_session=sess-1")]);
        let refusal = describe_refusal(&Method::POST, "/ui/tenants", &known, None);
        assert!(refusal.user.is_none(), "no login installed: no user");
    }

    #[tokio::test]
    async fn the_installed_recorder_receives_the_refusal() {
        let seen: Arc<Mutex<Vec<CrossSiteRefusal>>> = Arc::default();
        let sink = Arc::clone(&seen);
        set_cross_site_refusal_recorder(move |refusal: CrossSiteRefusal| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().unwrap().push(refusal);
            }
        });
        let refusal = describe_refusal(
            &Method::POST,
            "/ui/recorder-test",
            &headers(&[("sec-fetch-site", "cross-site")]),
            None,
        );
        let record = installed_recorder().expect("a recorder was installed");
        record(refusal.clone()).await;
        assert!(seen.lock().unwrap().contains(&refusal));
    }

    #[test]
    fn a_read_with_the_session_cookie_from_another_origin_is_foreign() {
        let foreign = |pairs: &[(&str, &str)]| {
            is_foreign_session_read("/ui/resources", &headers(pairs), PUBLIC)
        };
        assert!(foreign(&[
            ("cookie", "hfs_session=sess-1"),
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-mode", "no-cors"),
        ]));
        assert!(foreign(&[
            ("cookie", "hfs_session=sess-1"),
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-mode", "cors"),
        ]));
        assert!(
            foreign(&[
                ("cookie", "hfs_session=sess-1"),
                ("sec-fetch-site", "same-site"),
            ]),
            "no Sec-Fetch-Mode: not known to be a navigation"
        );
        assert!(foreign(&[
            ("cookie", "hfs_lang=es; hfs_session=sess-1"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "no-cors"),
        ]));
        assert!(
            foreign(&[
                ("cookie", "hfs_session=sess-1"),
                ("origin", "http://sibling.example"),
                ("host", "fhir.example"),
            ]),
            "without Sec-Fetch-Site the Origin decides"
        );
    }

    #[test]
    fn a_navigation_or_a_same_origin_read_is_not_foreign() {
        let foreign = |pairs: &[(&str, &str)]| {
            is_foreign_session_read("/ui/resources", &headers(pairs), PUBLIC)
        };
        assert!(!foreign(&[
            ("cookie", "hfs_session=sess-1"),
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-mode", "navigate"),
        ]));
        assert!(!foreign(&[
            ("cookie", "hfs_session=sess-1"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "Navigate"),
        ]));
        assert!(!foreign(&[
            ("cookie", "hfs_session=sess-1"),
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-mode", "cors"),
        ]));
        assert!(!foreign(&[
            ("cookie", "hfs_session=sess-1"),
            ("sec-fetch-site", "none"),
            ("sec-fetch-mode", "navigate"),
        ]));
        assert!(
            !foreign(&[("cookie", "hfs_session=sess-1")]),
            "no browser headers: not sent by another origin's page"
        );
        assert!(
            !foreign(&[
                ("cookie", "hfs_lang=es"),
                ("sec-fetch-site", "same-site"),
                ("sec-fetch-mode", "no-cors"),
            ]),
            "no session cookie: nothing to ride"
        );
    }

    #[test]
    fn the_login_routes_and_assets_are_never_a_foreign_read() {
        let sibling = headers(&[
            ("cookie", "hfs_session=sess-1"),
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-mode", "no-cors"),
        ]);
        for path in ["/ui/assets/app.css", "/ui/login", "/ui/callback"] {
            assert!(!is_foreign_session_read(path, &sibling, PUBLIC), "{path}");
        }
        for path in ["/ui", "/ui/resources", "/ui/tenants"] {
            assert!(is_foreign_session_read(path, &sibling, PUBLIC), "{path}");
        }
    }

    #[test]
    fn sec_fetch_site_decides_when_present() {
        let same = headers(&[("sec-fetch-site", "same-origin")]);
        assert!(!is_cross_site(&same, PUBLIC));
        assert!(!is_cross_site(
            &headers(&[("sec-fetch-site", "none")]),
            PUBLIC
        ));
        assert!(is_cross_site(
            &headers(&[("sec-fetch-site", "cross-site")]),
            PUBLIC
        ));
        assert!(is_cross_site(
            &headers(&[("sec-fetch-site", "same-site")]),
            PUBLIC
        ));
        let forged = headers(&[
            ("sec-fetch-site", "cross-site"),
            ("origin", "http://localhost:8080"),
            ("host", "localhost:8080"),
        ]);
        assert!(is_cross_site(&forged, PUBLIC));
    }

    #[test]
    fn origin_must_match_host_or_public_base_when_sec_fetch_site_is_absent() {
        let ok = |pairs: &[(&str, &str)]| !is_cross_site(&headers(pairs), PUBLIC);
        assert!(ok(&[]), "no browser headers: not a cross-site form post");
        assert!(ok(&[
            ("origin", "http://localhost:8080"),
            ("host", "localhost:8080")
        ]));
        assert!(ok(&[
            ("origin", "http://LOCALHOST:8080"),
            ("host", "localhost:8080")
        ]));
        assert!(
            ok(&[
                ("origin", "https://fhir.example"),
                ("host", "10.0.0.5:8080")
            ]),
            "proxy that rewrites Host: the public base URL's origin qualifies"
        );
        assert!(!ok(&[
            ("origin", "http://evil.example"),
            ("host", "localhost:8080")
        ]));
        assert!(!ok(&[
            ("origin", "http://localhost:8081"),
            ("host", "localhost:8080")
        ]));
        assert!(!ok(&[("origin", "null"), ("host", "localhost:8080")]));
        assert!(
            !ok(&[("origin", "http://fhir.example"), ("host", "10.0.0.5:8080")]),
            "scheme is part of the public origin"
        );
    }
}
