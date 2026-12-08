//! The caching policy of the UI router with a browser login installed: what
//! a signed-in user sees is `no-store`, and so are the session gate's own
//! answers and the sign-out redirect.
//!
//! The login runtime is process-wide, so this file is its own process and
//! every test installs the same runtime before mounting.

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

/// Accepts the seeded session's token as `demo-sub` and refuses every other
/// bearer.
struct SeededTokenProvider;

#[async_trait::async_trait]
impl AuthProvider for SeededTokenProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        if authorization_header != "Bearer access-token-1" {
            return Err(AuthError::InvalidTokenFormat("not the seeded token".into()));
        }
        Ok(Principal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com/realms/fhir".to_string(),
            scopes: ScopeSet::parse(""),
            tenant_id: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "seeded-token-test-provider"
    }
}

/// `mount` captures the process-wide login runtime at construction, so a test
/// that installs a store and then seeds it must not interleave with another
/// test's install. Every test holds this for its whole body.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn login_config() -> LoginConfig {
    LoginConfig {
        client_id: "hfs-web".to_string(),
        client_secret: None,
        redirect_uri: "http://localhost:8080/ui/callback".to_string(),
        scopes: "openid profile email".to_string(),
        authorization_endpoint: "https://idp.example.com/auth".to_string(),
        token_endpoint: "https://idp.example.com/token".to_string(),
        end_session_endpoint: Some("https://idp.example.com/logout".to_string()),
        cookie_secure: true,
    }
}

/// Installs a fresh session store as the process-wide login and mounts the
/// UI on it. Returns the store so a test can seed sessions.
fn app() -> (Router, Arc<SessionStore>) {
    let sessions = Arc::new(SessionStore::new(login_config()));
    helios_ui::set_interactive_login(helios_ui::LoginRuntime {
        sessions: Arc::clone(&sessions),
        provider: Arc::new(SeededTokenProvider),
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

fn seeded_session(sessions: &SessionStore) -> Session {
    let session = Session {
        id: "sess-test-1".to_string(),
        principal: SessionPrincipal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com/realms/fhir".to_string(),
            name: Some("Demo User".to_string()),
            preferred_username: Some("demo".to_string()),
            email: Some("demo@example.org".to_string()),
            picture: None,
        },
        access_token: "access-token-1".to_string(),
        access_expires_at: Instant::now() + Duration::from_secs(300),
        refresh_token: None,
        id_token: Some("id.token.hint".to_string()),
        last_seen: Instant::now(),
        created_at: chrono::Utc::now(),
    };
    sessions.insert(session.clone());
    session
}

fn cache_control(response: &axum::http::Response<Body>) -> Option<&str> {
    response
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().unwrap())
}

#[tokio::test]
async fn a_signed_in_page_is_not_stored_by_the_browser() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let response = app
        .oneshot(
            Request::get("/ui/status")
                .header(header::COOKIE, format!("__Host-hfs_session={}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cache_control(&response), Some("no-store"));
}

#[tokio::test]
async fn a_signed_in_htmx_fragment_is_not_stored_by_the_browser() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let response = app
        .oneshot(
            Request::get("/ui/status")
                .header(header::COOKIE, format!("__Host-hfs_session={}", session.id))
                .header("hx-request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cache_control(&response), Some("no-store"));
}

#[tokio::test]
async fn the_redirect_to_login_is_not_stored_by_the_browser() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    let response = app
        .oneshot(
            Request::get("/ui/resources?type=Patient")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/ui/login?next=%2Fui%2Fresources%3Ftype%3DPatient"
    );
    assert_eq!(cache_control(&response), Some("no-store"));
}

#[tokio::test]
async fn the_htmx_redirect_to_login_is_not_stored_by_the_browser() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    let response = app
        .oneshot(
            Request::get("/ui/resources")
                .header("hx-request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.headers()["hx-redirect"],
        "/ui/login?next=%2Fui%2Fresources"
    );
    assert_eq!(cache_control(&response), Some("no-store"));
}

#[tokio::test]
async fn the_same_page_asked_again_after_sign_out_is_answered_by_the_gate() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let cookie = format!("__Host-hfs_session={}", session.id);

    let page = app
        .clone()
        .oneshot(
            Request::get("/ui/status")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(cache_control(&page), Some("no-store"));

    let logout = app
        .clone()
        .oneshot(
            Request::post("/ui/logout")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::SEE_OTHER);
    assert_eq!(cache_control(&logout), Some("no-store"));

    let again = app
        .oneshot(
            Request::get("/ui/status")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        again.headers()[header::LOCATION],
        "/ui/login?next=%2Fui%2Fstatus"
    );
    assert_eq!(cache_control(&again), Some("no-store"));
}

#[tokio::test]
async fn embedded_assets_keep_their_revalidating_policy_with_a_login_installed() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    let response = app
        .oneshot(
            Request::get("/ui/assets/app.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cache_control(&response), Some("no-cache"));
}
