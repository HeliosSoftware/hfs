//! A `/ui` read that carries the session cookie from another origin is
//! refused unless it is a navigation (issue #3182), over the mounted UI
//! router. The login runtime is process-wide, so this file is its own
//! process and every test installs the same one before mounting.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use helios_auth::{
    AuthError, AuthProvider, LoginConfig, Principal, ScopeSet, Session, SessionPrincipal,
    SessionStore,
};
use tower::ServiceExt;

/// Accepts the seeded session's token as `demo-sub`; refuses every other
/// bearer.
struct SeededProvider;

#[async_trait::async_trait]
impl AuthProvider for SeededProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        if authorization_header != "Bearer access-token-1" {
            return Err(AuthError::InvalidTokenFormat("not the seeded token".into()));
        }
        Ok(Principal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com/realms/fhir".to_string(),
            scopes: ScopeSet::parse(""),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "seeded-test-provider"
    }
}

/// `mount` captures the process-wide login at construction; every test holds
/// this for its whole body so installs do not interleave.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const SESSION_ID: &str = "sess-test-1";

/// Installs a fresh session store as the process-wide login and mounts the
/// UI on it. The store is `Secure`, so its cookie is `__Host-hfs_session`.
fn app() -> (Router, Arc<SessionStore>) {
    app_with_cookie_secure(true)
}

/// [`app`], with `HFS_UI_LOGIN_COOKIE_SECURE` as given.
fn app_with_cookie_secure(cookie_secure: bool) -> (Router, Arc<SessionStore>) {
    let sessions = Arc::new(SessionStore::new(LoginConfig {
        client_id: "hfs-web".to_string(),
        client_secret: None,
        redirect_uri: "http://localhost:8080/ui/callback".to_string(),
        scopes: "openid profile email".to_string(),
        authorization_endpoint: "https://idp.example.com/auth".to_string(),
        token_endpoint: "https://idp.example.com/token".to_string(),
        end_session_endpoint: None,
        cookie_secure,
    }));
    helios_ui::set_interactive_login(helios_ui::LoginRuntime {
        sessions: Arc::clone(&sessions),
        provider: Arc::new(SeededProvider),
    });
    let router = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        Some(std::path::PathBuf::from("../../data")),
        helios_ui::NlSearch {
            enabled: false,
            configured: false,
            model: "test-model".to_string(),
        },
        None,
        None,
        "default".to_string(),
        Arc::new(helios_ui::StaticConformanceSource::from_data_dir(
            std::path::Path::new("../../data"),
        )),
        helios_fhir::FhirVersion::R4,
        None,
        "http://localhost:8080".to_string(),
        None,
    );
    (router, sessions)
}

/// Seeds a session that was last used a minute ago and returns that instant.
fn seed_session(sessions: &SessionStore) -> Instant {
    let last_seen = Instant::now() - Duration::from_secs(60);
    sessions.insert(Session {
        id: SESSION_ID.to_string(),
        principal: SessionPrincipal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com/realms/fhir".to_string(),
            name: Some("Demo User".to_string()),
            preferred_username: Some("demo".to_string()),
            email: None,
            picture: None,
        },
        access_token: "access-token-1".to_string(),
        access_expires_at: Instant::now() + Duration::from_secs(300),
        refresh_token: None,
        id_token: None,
        last_seen,
        created_at: chrono::Utc::now(),
    });
    last_seen
}

fn last_seen(sessions: &SessionStore) -> Instant {
    sessions
        .get(SESSION_ID)
        .expect("the session is still held")
        .last_seen
}

/// `GET path` with the session cookie, under the name `sessions` issues it
/// (#3338), and the given extra headers.
async fn signed_in_get(
    app: &Router,
    sessions: &SessionStore,
    path: &str,
    extra: &[(&str, &str)],
) -> StatusCode {
    let mut request = Request::get(path).header(
        header::COOKIE,
        format!("{}={SESSION_ID}", sessions.config().session_cookie()),
    );
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn a_sub_resource_read_from_a_sibling_site_is_refused_and_leaves_the_session_alone() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let seeded = seed_session(&sessions);

    for mode in ["no-cors", "cors"] {
        let status = signed_in_get(
            &app,
            &sessions,
            "/ui/status",
            &[("sec-fetch-site", "same-site"), ("sec-fetch-mode", mode)],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{mode}");
    }
    assert_eq!(
        last_seen(&sessions),
        seeded,
        "a refused read must not keep the session alive"
    );
}

#[tokio::test]
async fn a_read_naming_another_origin_is_refused() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let seeded = seed_session(&sessions);

    let status = signed_in_get(
        &app,
        &sessions,
        "/ui/status",
        &[
            ("origin", "http://sibling.localhost:8080"),
            ("host", "localhost:8080"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(last_seen(&sessions), seeded);
}

#[tokio::test]
async fn a_navigation_from_a_sibling_site_still_opens_the_page() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    seed_session(&sessions);

    let status = signed_in_get(
        &app,
        &sessions,
        "/ui/status",
        &[
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-mode", "navigate"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_pages_own_reads_are_untouched() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    seed_session(&sessions);

    let same_origin = signed_in_get(
        &app,
        &sessions,
        "/ui/status",
        &[
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-mode", "cors"),
        ],
    )
    .await;
    assert_eq!(same_origin, StatusCode::OK);
    let no_browser_headers = signed_in_get(&app, &sessions, "/ui/status", &[]).await;
    assert_eq!(no_browser_headers, StatusCode::OK);
}

#[tokio::test]
async fn an_asset_requested_by_a_sibling_site_is_not_refused() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    seed_session(&sessions);

    let status = signed_in_get(
        &app,
        &sessions,
        "/ui/assets/app.css",
        &[
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-mode", "no-cors"),
        ],
    )
    .await;
    assert_ne!(status, StatusCode::FORBIDDEN);
}

/// With `HFS_UI_LOGIN_COOKIE_SECURE=false` the session cookie is plain
/// `hfs_session`; the same rule applies to it.
#[tokio::test]
async fn the_rule_follows_the_cookie_name_of_a_store_that_is_not_secure() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app_with_cookie_secure(false);
    let seeded = seed_session(&sessions);
    assert_eq!(sessions.config().session_cookie(), "hfs_session");

    let sibling_read = signed_in_get(
        &app,
        &sessions,
        "/ui/status",
        &[
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-mode", "no-cors"),
        ],
    )
    .await;
    assert_eq!(sibling_read, StatusCode::FORBIDDEN);
    assert_eq!(last_seen(&sessions), seeded);

    let own_read = signed_in_get(
        &app,
        &sessions,
        "/ui/status",
        &[
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-mode", "cors"),
        ],
    )
    .await;
    assert_eq!(own_read, StatusCode::OK);
}

/// Without the session cookie there is nothing to ride: the request is
/// treated like any signed-out one and sent to the login.
#[tokio::test]
async fn a_sibling_read_without_the_session_cookie_is_sent_to_login() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    let response = app
        .oneshot(
            Request::get("/ui/status")
                .header("sec-fetch-site", "same-site")
                .header("sec-fetch-mode", "no-cors")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}
