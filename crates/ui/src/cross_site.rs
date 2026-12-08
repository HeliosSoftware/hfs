//! Refuses state-changing `/ui` requests sent by pages on another site.
//!
//! An HTML form post is a CORS "simple request": a page on any origin can
//! submit one to the UI through the browser of anyone who can reach it, with
//! no preflight. The UI's write routes (tenant administration, Bulk Import,
//! Bulk Export, settings, …) act for the browser's session, or for nobody when
//! authentication is off, so such a post would act with the visitor's network
//! position and session. The HTS UI closed the same hole for its import page
//! (#2776); this applies the check to every unsafe method under `/ui`.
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
use helios_auth::{RequestOrigin, SessionPrincipal, SessionStore};

use crate::WebState;

/// One `/ui` write refused because a page on another origin sent it.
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
/// cross-site `/ui` write is handed to, after it is logged. The server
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
        let id = helios_auth::cookie_value(headers, sessions.config().session_cookie())?;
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
/// rule the REST layer applies before a session cookie authorizes a write
/// ([`helios_auth::is_cross_origin`]).
pub(crate) fn is_cross_site(headers: &HeaderMap, public_base_url: &str) -> bool {
    helios_auth::is_cross_origin(headers, public_base_url)
}

/// Middleware: answers `403` to a cross-site request with an unsafe method on
/// a `/ui` path, before the session gate or any handler runs. The refusal is
/// logged and reported to the installed recorder.
pub(crate) async fn refuse_cross_site_writes(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    let unsafe_method = !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if unsafe_method
        && request.uri().path().starts_with("/ui")
        && is_cross_site(request.headers(), &state.public_base_url)
    {
        let refusal = describe_refusal(
            request.method(),
            request.uri().path(),
            request.headers(),
            state.login.as_ref().map(|login| &*login.sessions),
        );
        tracing::warn!(
            path = %refusal.path,
            method = %refusal.method,
            origin = refusal.origin.origin.as_deref().unwrap_or(""),
            sec_fetch_site = refusal.origin.sec_fetch_site.as_deref().unwrap_or(""),
            sub = refusal.user.as_ref().map(|u| u.subject.as_str()).unwrap_or(""),
            "Cross-site write to the UI refused"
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
        set_cross_site_refusal_recorder,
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
            ("cookie", "hfs_lang=es; __Host-hfs_session=sess-1"),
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
            ("cookie", "__Host-hfs_session=nope"),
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

        let known = headers(&[("cookie", "__Host-hfs_session=sess-1")]);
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
