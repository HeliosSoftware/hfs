//! The interactive browser login (issue #1449) over the mounted UI router.
//!
//! No IdP runs here: `/ui/login` only builds the authorize redirect, and the
//! callback/gate/logout paths are exercised up to — not through — the token
//! exchange. The runtime is process-wide, so every test installs the same one
//! before mounting; the "no login installed" behaviour is covered separately
//! in `login_absent_http.rs` (its own process).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use helios_auth::{
    AuthError, AuthProvider, LoginConfig, Principal, ScopeSet, Session, SessionPrincipal,
    SessionStore,
};
use helios_persistence::ResourceStorage;
use helios_persistence::backends::sqlite::SqliteBackend;
use tower::ServiceExt;

/// A validator that accepts the seeded session's token as `demo-sub` carrying
/// exactly the given scopes (and tenant claim), and refuses every other bearer.
struct ScopedProvider(String, Option<String>);

#[async_trait::async_trait]
impl AuthProvider for ScopedProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        if authorization_header != "Bearer access-token-1" {
            return Err(AuthError::InvalidTokenFormat("not the seeded token".into()));
        }
        Ok(Principal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com/realms/fhir".to_string(),
            scopes: ScopeSet::parse(&self.0),
            tenant_id: self.1.clone(),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "scoped-test-provider"
    }
}

fn runtime(sessions: &Arc<SessionStore>, scopes: &str) -> helios_ui::LoginRuntime {
    runtime_for(sessions, scopes, None)
}

fn runtime_for(
    sessions: &Arc<SessionStore>,
    scopes: &str,
    tenant: Option<&str>,
) -> helios_ui::LoginRuntime {
    helios_ui::LoginRuntime {
        sessions: Arc::clone(sessions),
        provider: Arc::new(ScopedProvider(
            scopes.to_string(),
            tenant.map(str::to_string),
        )),
    }
}

/// The login runtime is process-wide and `mount` captures it at construction,
/// so a test that installs a store and then seeds it must not interleave with
/// another test's install. Every test holds this for its whole body.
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
    helios_ui::set_interactive_login(runtime(&sessions, ""));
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

fn set_cookies(response: &axum::http::Response<Body>) -> Vec<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn login_redirects_to_the_idp_with_pkce_and_sets_the_pending_cookie() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    let response = app
        .oneshot(
            Request::get("/ui/login?next=%2Fui%2Fresources")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert!(
        location.starts_with("https://idp.example.com/auth?"),
        "{location}"
    );
    assert!(location.contains("client_id=hfs-web"), "{location}");
    assert!(location.contains("response_type=code"), "{location}");
    assert!(
        location.contains("code_challenge_method=S256"),
        "{location}"
    );
    assert!(location.contains("state="), "{location}");
    let cookies = set_cookies(&response);
    let pending = cookies
        .iter()
        .find(|c| c.starts_with("__Host-hfs_login="))
        .expect("pending-login cookie");
    assert!(pending.contains("HttpOnly"), "{pending}");
    assert!(pending.contains("SameSite=Lax"), "{pending}");
    assert!(pending.contains("Secure"), "{pending}");
    assert!(pending.contains("Path=/;"), "{pending}");
    assert!(!pending.contains("Domain"), "{pending}");
}

#[tokio::test]
async fn a_page_without_a_session_is_sent_to_login_with_next() {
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
}

#[tokio::test]
async fn an_htmx_fragment_without_a_session_gets_hx_redirect_instead_of_302() {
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
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["hx-redirect"],
        "/ui/login?next=%2Fui%2Fresources"
    );
}

#[tokio::test]
async fn a_valid_session_cookie_passes_the_gate() {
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
}

#[tokio::test]
async fn the_unprefixed_session_cookie_does_not_pass_the_gate() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let response = app
        .oneshot(
            Request::get("/ui/status")
                .header(header::COOKIE, format!("hfs_session={}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/ui/login?next=%2Fui%2Fstatus"
    );
}

#[tokio::test]
async fn two_session_cookies_are_treated_as_signed_out() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let response = app
        .oneshot(
            Request::get("/ui/status")
                .header(
                    header::COOKIE,
                    format!(
                        "__Host-hfs_session={id}; __Host-hfs_session={id}",
                        id = session.id
                    ),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/ui/login?next=%2Fui%2Fstatus"
    );
}

#[tokio::test]
async fn a_callback_carrying_two_pending_cookies_is_rejected() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let (pending_id, _) = sessions.begin("/ui").await;
    let response = app
        .oneshot(
            Request::get("/ui/callback?code=abc&state=whatever")
                .header(
                    header::COOKIE,
                    format!("__Host-hfs_login=planted; __Host-hfs_login={pending_id}"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_unknown_session_cookie_is_treated_as_signed_out() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    let response = app
        .oneshot(
            Request::get("/ui/status")
                .header(header::COOKIE, "__Host-hfs_session=not-a-session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/ui/login?next=%2Fui%2Fstatus"
    );
}

#[tokio::test]
async fn callback_without_a_pending_login_is_rejected() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    let response = app
        .oneshot(
            Request::get("/ui/callback?code=abc&state=xyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn callback_with_a_state_mismatch_is_rejected_and_the_pending_login_is_consumed() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let (pending_id, _) = sessions.begin("/ui").await;
    let request = || {
        Request::get("/ui/callback?code=abc&state=wrong")
            .header(header::COOKIE, format!("__Host-hfs_login={pending_id}"))
            .body(Body::empty())
            .unwrap()
    };
    let response = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    // The pending cookie is cleared so the browser starts over cleanly.
    assert!(
        set_cookies(&response)
            .iter()
            .any(|c| c.starts_with("__Host-hfs_login=;") && c.contains("Max-Age=0")),
        "{:?}",
        set_cookies(&response)
    );
    // And a replay of the same pending id no longer finds a login to attack.
    let replay = app.oneshot(request()).await.unwrap();
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn callback_reporting_an_idp_error_is_rejected() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    let response = app
        .oneshot(
            Request::get("/ui/callback?error=access_denied&error_description=nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

/// `SameSite=Lax` sends the session cookie on a sibling subdomain's POST, so a
/// UI write from another origin is refused and leaves the session alone.
#[tokio::test]
async fn a_ui_write_from_a_sibling_site_is_refused() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let response = app
        .oneshot(
            Request::post("/ui/logout")
                .header(header::COOKIE, format!("__Host-hfs_session={}", session.id))
                .header("sec-fetch-site", "same-site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(sessions.get(&session.id).is_some(), "session is kept");
}

/// A browser on a plain-HTTP origin sends no `Sec-Fetch-Site`; behind a proxy
/// that rewrites `Host`, the page's own write names the public base URL in
/// `Origin` and is let through.
#[tokio::test]
async fn a_ui_write_from_the_public_origin_passes_behind_a_host_rewriting_proxy() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let response = app
        .oneshot(
            Request::post("/ui/logout")
                .header(header::COOKIE, format!("__Host-hfs_session={}", session.id))
                .header(header::ORIGIN, "http://localhost:8080")
                .header(header::HOST, "10.0.0.5:9000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(sessions.get(&session.id).is_none(), "session is ended");
}

#[tokio::test]
async fn logout_clears_the_session_and_sends_the_browser_to_the_idp_end_session() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let response = app
        .oneshot(
            Request::post("/ui/logout")
                .header(header::COOKIE, format!("__Host-hfs_session={}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert!(
        location.starts_with("https://idp.example.com/logout?"),
        "{location}"
    );
    assert!(
        location.contains("id_token_hint=id.token.hint"),
        "{location}"
    );
    assert!(
        location.contains("post_logout_redirect_uri=http%3A%2F%2Flocalhost%3A8080%2Fui"),
        "{location}"
    );
    assert!(
        set_cookies(&response)
            .iter()
            .any(|c| c.starts_with("__Host-hfs_session=;") && c.contains("Max-Age=0"))
    );
    assert!(sessions.get(&session.id).is_none(), "session is gone");
}

#[tokio::test]
async fn the_login_routes_and_assets_stay_reachable_without_a_session() {
    let _serial = SERIAL.lock().await;
    let (app, _) = app();
    for path in [
        "/ui/login",
        "/ui/callback?code=a&state=b",
        "/ui/assets/app.css",
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_ne!(
            response
                .headers()
                .get(header::LOCATION)
                .map(|v| v.to_str().unwrap()),
            Some("/ui/login?next=%2Fui%2Flogin"),
            "{path} must not be gated behind itself"
        );
    }
}

#[tokio::test]
async fn a_session_whose_token_is_dead_is_dropped_at_the_gate_not_after_a_stale_render() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    // Expired access token and no refresh token: the FHIR layer would drop it
    // on the page's first API call. The gate must settle that before the page
    // renders, so the user is sent to log in rather than shown a stale page
    // with a raw 401 in it.
    sessions.insert(Session {
        id: "sess-dead".to_string(),
        principal: SessionPrincipal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com/realms/fhir".to_string(),
            name: None,
            preferred_username: None,
            email: None,
            picture: None,
        },
        access_token: "expired".to_string(),
        access_expires_at: Instant::now() - Duration::from_secs(1),
        refresh_token: None,
        id_token: None,
        last_seen: Instant::now(),
        created_at: chrono::Utc::now(),
    });
    let response = app
        .oneshot(
            Request::get("/ui/status")
                .header(header::COOKIE, "__Host-hfs_session=sess-dead")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/ui/login?next=%2Fui%2Fstatus"
    );
    assert!(
        sessions.get("sess-dead").is_none(),
        "the dead session is gone"
    );
}

#[tokio::test]
async fn a_signed_in_page_shows_the_user_in_the_account_menu_with_sign_out() {
    let _serial = SERIAL.lock().await;
    let (app, sessions) = app();
    let session = seeded_session(&sessions);
    let response = app
        .oneshot(
            Request::get("/ui")
                .header(header::COOKIE, format!("__Host-hfs_session={}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        html.contains("<div class=\"user-menu__name\">Demo User</div>"),
        "display name from the session's claims"
    );
    assert!(
        html.contains("<div class=\"user-menu__hint\">demo@example.org</div>"),
        "email as the secondary line"
    );
    // The partial renders the initials on their own indented line inside the
    // avatar, so compare with the whitespace removed.
    let compact: String = html.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(compact.contains(">DU</summary>"), "initials in the avatar");
    assert!(
        html.contains("<form class=\"user-menu__out-form\" method=\"post\" action=\"/ui/logout\">"),
        "Sign out posts to /ui/logout"
    );
}

/// #1671: a signed-in user's page makes its self-calls with the session's
/// bearer, not the outbound service token, so the SQL listings keep working
/// after that token expires.
#[tokio::test]
async fn a_signed_in_page_self_calls_with_the_session_bearer_not_the_service_token() {
    use axum::http::HeaderMap;
    use axum::routing::get;

    async fn echo_credential(headers: HeaderMap) -> axum::Json<serde_json::Value> {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("no-credential")
            .to_string();
        axum::Json(serde_json::json!({
            "resourceType": "Bundle", "type": "searchset",
            "entry": [{"resource": {"resourceType": "ViewDefinition", "id": "vd1", "name": auth}}]
        }))
    }

    let _serial = SERIAL.lock().await;
    let sessions = Arc::new(SessionStore::new(login_config()));
    helios_ui::set_interactive_login(runtime(&sessions, ""));
    let session = seeded_session(&sessions);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = helios_ui::mount_with_body_limit_and_tenant_routing(
        Router::new().route("/ViewDefinition", get(echo_credential)),
        "9.9.9",
        Some(std::path::PathBuf::from("../../data")),
        helios_ui::NlSearch::default(),
        None,
        None,
        "default".to_string(),
        base.clone(),
        Arc::new(helios_auth::outbound::StaticBearerOutboundAuthProvider::new("service-token")),
        helios_fhir::FhirVersion::R4,
        None,
        base,
        10 * 1024 * 1024,
        false,
        None,
        helios_ui::PatientNameSearchSupport::Enabled,
        None,
    );
    let served = app.clone();
    tokio::spawn(async move { axum::serve(listener, served).await.unwrap() });

    let response = app
        .oneshot(
            Request::get("/ui/sql/view-definitions")
                .header(header::COOKIE, format!("__Host-hfs_session={}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains("Bearer access-token-1"),
        "the session's bearer"
    );
    assert!(!html.contains("Bearer service-token"));
}

// ── Administrative routes need a system scope (run-4) ────────────────────────

/// A login whose provider grants `scopes` to the seeded session, mounted over
/// an in-memory registry holding tenant `beta`.
async fn admin_app(scopes: &str) -> (Router, Arc<SessionStore>, Arc<dyn ResourceStorage>) {
    admin_app_for(scopes, None).await
}

/// [`admin_app`] with the seeded session's token bound to `tenant`.
async fn admin_app_for(
    scopes: &str,
    tenant: Option<&str>,
) -> (Router, Arc<SessionStore>, Arc<dyn ResourceStorage>) {
    let sessions = Arc::new(SessionStore::new(login_config()));
    helios_ui::set_interactive_login(runtime_for(&sessions, scopes, tenant));
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let store: Arc<dyn ResourceStorage> = Arc::new(backend);
    store.register_tenant("beta", Some("Beta")).await.unwrap();
    let router = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        None,
        helios_ui::NlSearch::default(),
        Some(Arc::clone(&store)),
        None,
        "default".to_string(),
        Arc::new(helios_ui::StaticConformanceSource::empty()),
        helios_fhir::FhirVersion::R4,
        None,
        "http://localhost:8080".to_string(),
        None,
    );
    (router, sessions, store)
}

async fn signed_in(router: &Router, method: &str, uri: &str, body: &str) -> StatusCode {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::COOKIE, "__Host-hfs_session=sess-test-1")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn a_session_without_a_system_scope_cannot_administer_tenants_or_bulk_import() {
    let _serial = SERIAL.lock().await;
    let (router, sessions, store) = admin_app("user/*.cruds").await;
    seeded_session(&sessions);

    assert_eq!(
        signed_in(&router, "DELETE", "/ui/tenants/beta?purge=true", "").await,
        StatusCode::FORBIDDEN
    );
    assert!(
        store.get_tenant("beta").await.unwrap().is_some(),
        "the refused purge must leave the tenant intact"
    );
    assert_eq!(
        signed_in(
            &router,
            "POST",
            "/ui/tenants",
            "id=newco&display_name=NewCo"
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert!(store.get_tenant("newco").await.unwrap().is_none());
    assert_eq!(
        signed_in(&router, "GET", "/ui/tenants/rows", "").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        signed_in(&router, "GET", "/ui/bulk-import", "").await,
        StatusCode::FORBIDDEN
    );
    // Ordinary pages are untouched by the gate.
    assert_ne!(
        signed_in(&router, "GET", "/ui/settings", "").await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_session_with_a_system_scope_still_administers() {
    let _serial = SERIAL.lock().await;
    let (router, sessions, store) = admin_app("system/*.cruds").await;
    seeded_session(&sessions);

    assert_eq!(
        signed_in(&router, "GET", "/ui/tenants/rows", "").await,
        StatusCode::OK
    );
    assert_eq!(
        signed_in(&router, "DELETE", "/ui/tenants/beta?purge=true", "").await,
        StatusCode::OK
    );
    assert!(store.get_tenant("beta").await.unwrap().is_none());
}

#[tokio::test]
async fn a_tenant_bound_session_cannot_administer_whatever_its_scopes() {
    let _serial = SERIAL.lock().await;
    let (router, sessions, store) = admin_app_for("system/*.cruds", Some("acme")).await;
    seeded_session(&sessions);

    assert_eq!(
        signed_in(&router, "GET", "/ui/tenants/rows", "").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        signed_in(
            &router,
            "POST",
            "/ui/tenants",
            "id=newco&display_name=NewCo"
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert!(store.get_tenant("newco").await.unwrap().is_none());
    assert_eq!(
        signed_in(&router, "DELETE", "/ui/tenants/beta?purge=true", "").await,
        StatusCode::FORBIDDEN
    );
    assert!(
        store.get_tenant("beta").await.unwrap().is_some(),
        "the refused purge must leave the tenant intact"
    );
    assert_eq!(
        signed_in(&router, "GET", "/ui/bulk-import", "").await,
        StatusCode::FORBIDDEN
    );
    assert_ne!(
        signed_in(&router, "GET", "/ui/settings", "").await,
        StatusCode::FORBIDDEN
    );

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ui/tenants")
                .header(header::COOKIE, "__Host-hfs_session=sess-test-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("bound to one tenant"), "{text}");
}

#[tokio::test]
async fn an_empty_tenant_claim_is_no_claim_for_administration() {
    let _serial = SERIAL.lock().await;
    let (router, sessions, _store) = admin_app_for("system/*.cruds", Some("")).await;
    seeded_session(&sessions);

    assert_eq!(
        signed_in(&router, "GET", "/ui/tenants/rows", "").await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_method_bit_is_checked_not_just_the_system_context() {
    let _serial = SERIAL.lock().await;
    let (router, sessions, store) = admin_app("system/*.r").await;
    seeded_session(&sessions);

    assert_eq!(
        signed_in(&router, "GET", "/ui/tenants/rows", "").await,
        StatusCode::OK
    );
    assert_eq!(
        signed_in(&router, "DELETE", "/ui/tenants/beta?purge=true", "").await,
        StatusCode::FORBIDDEN
    );
    assert!(store.get_tenant("beta").await.unwrap().is_some());
}

// ── The tenant choice is bound to the token's claim (run-4) ──────────────────

/// A login whose provider binds the seeded session to `tenant` with `scopes`,
/// over a registry holding `acme` and `beta`.
async fn tenant_app(scopes: &str, tenant: Option<&str>) -> (Router, Arc<SessionStore>) {
    let sessions = Arc::new(SessionStore::new(login_config()));
    helios_ui::set_interactive_login(runtime_for(&sessions, scopes, tenant));
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let store: Arc<dyn ResourceStorage> = Arc::new(backend);
    store.register_tenant("acme", Some("Acme")).await.unwrap();
    store.register_tenant("beta", Some("Beta")).await.unwrap();
    let router = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        None,
        helios_ui::NlSearch::default(),
        Some(Arc::clone(&store)),
        None,
        "default".to_string(),
        Arc::new(helios_ui::StaticConformanceSource::empty()),
        helios_fhir::FhirVersion::R4,
        None,
        "http://localhost:8080".to_string(),
        None,
    );
    (router, sessions)
}

async fn signed_in_body(
    router: &Router,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, String) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::COOKIE, "__Host-hfs_session=sess-test-1")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn a_session_bound_to_a_tenant_sees_and_selects_only_that_tenant() {
    let _serial = SERIAL.lock().await;
    let (router, sessions) = tenant_app("user/*.cruds", Some("acme")).await;
    seeded_session(&sessions);

    let (status, options) = signed_in_body(&router, "GET", "/ui/tenant/options", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(options.contains("acme"), "{options}");
    assert!(
        !options.contains("beta"),
        "another tenant is not offered: {options}"
    );

    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=beta").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=acme").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_system_read_scope_spans_every_tenant() {
    let _serial = SERIAL.lock().await;
    let (router, sessions) = tenant_app("system/*.r", Some("acme")).await;
    seeded_session(&sessions);

    let (status, options) = signed_in_body(&router, "GET", "/ui/tenant/options", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        options.contains("acme") && options.contains("beta"),
        "{options}"
    );
    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=beta").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_session_without_a_tenant_claim_is_confined_to_the_default_tenant() {
    let _serial = SERIAL.lock().await;
    let (router, sessions) = tenant_app("user/*.cruds", None).await;
    seeded_session(&sessions);

    let (status, options) = signed_in_body(&router, "GET", "/ui/tenant/options", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !options.contains("acme") && !options.contains("beta"),
        "{options}"
    );
    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=acme").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// A session whose access token the provider does not accept has no verified
/// tenant. It is not shown the default tenant's process-held figures: the
/// Home dashboard and the subscription inventory refuse it, while a page whose
/// data comes through the API still renders (and the API answers it `401`).
#[tokio::test]
async fn a_session_with_an_unverified_token_reads_no_tenant_state() {
    let _serial = SERIAL.lock().await;
    let (router, sessions) = tenant_app("user/*.cruds", Some("acme")).await;
    let mut session = seeded_session(&sessions);
    session.access_token = "a-token-the-provider-refuses".to_string();
    sessions.insert(session);

    for page in ["/ui", "/ui/subscriptions"] {
        let (status, body) = signed_in_body(&router, "GET", page, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{page}");
        assert!(
            body.contains("could not verify the access token"),
            "{page}: {body}"
        );
    }
    let (status, _) = signed_in_body(&router, "GET", "/ui/resources", "").await;
    assert_eq!(status, StatusCode::OK, "self-call pages still render");

    let (status, options) = signed_in_body(&router, "GET", "/ui/tenant/options", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !options.contains("acme") && !options.contains("beta"),
        "{options}"
    );
    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=acme").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

// ── A conformance read is cached only for the tenant it was answered for (#2801) ──

/// A conformance source that counts its SearchParameter fetches and answers
/// each with one parameter.
struct CountingSource(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl helios_ui::ConformanceSource for CountingSource {
    async fn fetch(
        &self,
        resource_type: &str,
        _version: helios_fhir::FhirVersion,
        _tenant: &str,
    ) -> Result<Vec<serde_json::Value>, String> {
        if resource_type != "SearchParameter" {
            return Ok(Vec::new());
        }
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![serde_json::json!({
            "resourceType": "SearchParameter",
            "id": "sp-1",
            "url": "http://example.org/SearchParameter/color",
            "name": "color",
            "code": "color",
            "status": "active",
            "type": "token",
            "base": ["Patient"],
            "expression": "Patient.extension.value"
        })])
    }
}

/// A `system/*.r` session whose token is bound to `acme` may select `beta`,
/// but the API answers its self-calls for `acme`. The SearchParameter registry
/// it reads while `beta` is selected is fetched for every request and is not
/// kept under `beta`. Back on `acme`, the registry is cached as before.
#[tokio::test]
async fn a_registry_read_for_another_tenant_than_the_claim_is_not_cached() {
    let _serial = SERIAL.lock().await;
    let sessions = Arc::new(SessionStore::new(login_config()));
    helios_ui::set_interactive_login(runtime_for(&sessions, "system/*.r", Some("acme")));
    let backend = Arc::new(SqliteBackend::in_memory().expect("in-memory sqlite"));
    backend.init_schema().expect("init schema");
    let store: Arc<dyn ResourceStorage> = backend.clone();
    store.register_tenant("acme", Some("Acme")).await.unwrap();
    store.register_tenant("beta", Some("Beta")).await.unwrap();
    let settings: Arc<dyn helios_persistence::core::SettingsStore> = backend.clone();
    let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let router = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        None,
        helios_ui::NlSearch::default(),
        Some(store),
        Some(settings),
        "default".to_string(),
        Arc::new(CountingSource(Arc::clone(&fetches))),
        helios_fhir::FhirVersion::R4,
        None,
        "http://localhost:8080".to_string(),
        None,
    );
    seeded_session(&sessions);
    let count = || fetches.load(std::sync::atomic::Ordering::SeqCst);

    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=beta").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    for uri in [
        "/ui/search-parameters",
        "/ui/search-parameters",
        "/ui/search-parameters?refresh=1",
    ] {
        let before = count();
        let (status, body) = signed_in_body(&router, "GET", uri, "").await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(body.contains("color"), "{uri}: the page still renders");
        assert_eq!(
            count(),
            before + 1,
            "{uri}: read for beta with a token bound to acme, so fetched again"
        );
    }

    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=acme").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let before = count();
    for _ in 0..2 {
        let (status, _) = signed_in_body(&router, "GET", "/ui/search-parameters", "").await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(
        count(),
        before + 1,
        "the claimed tenant's registry is cached"
    );

    // A forwarded `Authorization` header replaces the session's bearer on the
    // self-call, so its answer is not kept either, and the cached entry is
    // not dropped by its `?refresh=1`.
    let before = count();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ui/search-parameters?refresh=1")
                .header(header::COOKIE, "__Host-hfs_session=sess-test-1")
                .header(header::AUTHORIZATION, "Bearer some-other-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(count(), before + 1, "fetched for this request");
    let (status, _) = signed_in_body(&router, "GET", "/ui/search-parameters", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(count(), before + 1, "acme's cached entry was left in place");
}

// ── The tenant claim is read as the FHIR API reads it (#2934) ────────────────

/// An empty tenant claim is no claim: the session is bound to the default
/// tenant, as the API answers the same token from it.
#[tokio::test]
async fn a_session_with_an_empty_tenant_claim_is_bound_to_the_default_tenant() {
    let _serial = SERIAL.lock().await;
    let (router, sessions) = tenant_app("user/*.cruds", Some("")).await;
    seeded_session(&sessions);

    let (status, options) = signed_in_body(&router, "GET", "/ui/tenant/options", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(options.contains("default"), "{options}");
    assert!(
        !options.contains("acme") && !options.contains("beta"),
        "{options}"
    );
    assert!(
        !options.contains("value=\"\""),
        "no option with an empty tenant id: {options}"
    );

    let (status, home) = signed_in_body(&router, "GET", "/ui", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(home.contains("data-dash-ctx=\"default|"), "{home}");

    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=acme").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = signed_in_body(&router, "POST", "/ui/tenant", "tenant=").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the empty id is not a tenant"
    );
}

/// A verified token whose tenant claim the API refuses binds the session to
/// no tenant: the pages that read tenant state from the process refuse it,
/// the claim is never offered or selectable, and neither is any other tenant.
async fn assert_bound_to_no_tenant(scopes: &str, claim: &str) {
    let (router, sessions) = tenant_app(scopes, Some(claim)).await;
    seeded_session(&sessions);

    for page in ["/ui", "/ui/subscriptions"] {
        let (status, body) = signed_in_body(&router, "GET", page, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{claim:?} {page}");
        assert!(
            body.contains("tenant named in its access token"),
            "{claim:?} {page}: {body}"
        );
    }
    let (status, _) = signed_in_body(&router, "GET", "/ui/resources", "").await;
    assert_eq!(status, StatusCode::OK, "self-call pages still render");

    let (status, options) = signed_in_body(&router, "GET", "/ui/tenant/options", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !options.contains(claim) && !options.contains("acme") && !options.contains("beta"),
        "{claim:?}: {options}"
    );
    for choice in ["acme", "default"] {
        let (status, _) =
            signed_in_body(&router, "POST", "/ui/tenant", &format!("tenant={choice}")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{claim:?} {choice}");
    }
}

#[tokio::test]
async fn a_session_with_a_reserved_tenant_claim_is_bound_to_no_tenant() {
    let _serial = SERIAL.lock().await;
    assert_bound_to_no_tenant("user/*.cruds", "__system__").await;
}

#[tokio::test]
async fn a_session_with_an_unparseable_tenant_claim_is_bound_to_no_tenant() {
    let _serial = SERIAL.lock().await;
    assert_bound_to_no_tenant("user/*.cruds", "bad tenant").await;
}

/// A system scope spans the registered tenants only for a token the API would
/// serve; it does not rescue a refused claim.
#[tokio::test]
async fn a_system_scope_does_not_rescue_a_refused_tenant_claim() {
    let _serial = SERIAL.lock().await;
    assert_bound_to_no_tenant("system/*.r", "__system__").await;
}

// ── Terminology lookups follow the gate's verdict on the token (#3677) ───────

/// A loopback terminology server that expands only
/// `http://example.org/ValueSet/cardio` and holds only
/// `http://example.org/ConceptMap/ids-to-icd`. Returns its base URL and the
/// counts of `ValueSet/$expand` and `ConceptMap` requests it answered.
async fn counting_terminology() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let expands = Arc::new(AtomicUsize::new(0));
    let concept_maps = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let expand_hits = Arc::clone(&expands);
    let concept_map_hits = Arc::clone(&concept_maps);
    let stub = Router::new()
        .route(
            "/ValueSet/$expand",
            axum::routing::post(move |body: String| {
                let hits = Arc::clone(&expand_hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let params: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let url = params["parameter"][0]["valueUri"].as_str().unwrap_or("");
                    if url == "http://example.org/ValueSet/cardio" {
                        (
                            StatusCode::OK,
                            serde_json::json!({
                                "resourceType": "ValueSet", "url": url,
                                "name": "Cardio", "title": "Cardiology codes",
                                "expansion": {"total": 2}
                            })
                            .to_string(),
                        )
                    } else {
                        (StatusCode::NOT_FOUND, String::new())
                    }
                }
            }),
        )
        .route(
            "/ConceptMap",
            axum::routing::get(
                move |axum::extract::Query(query): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let hits = Arc::clone(&concept_map_hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let url = query.get("url").map(String::as_str).unwrap_or("");
                        let entry = if url == "http://example.org/ConceptMap/ids-to-icd" {
                            serde_json::json!([{"resource": {
                                "resourceType": "ConceptMap", "url": url, "name": "IdsToIcd"
                            }}])
                        } else {
                            serde_json::json!([])
                        };
                        serde_json::json!({"resourceType": "Bundle", "entry": entry}).to_string()
                    }
                },
            ),
        );
    tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    (format!("http://{addr}"), expands, concept_maps)
}

/// Renders the page of a SQL Query that depends on a stored ViewDefinition,
/// a value set and a concept map the terminology server holds, and a
/// canonical nothing answers to, for the seeded session with `scopes` and
/// tenant claim `tenant`. `accepted` is whether the provider accepts the
/// session's token. Returns the page and the `ValueSet/$expand` and
/// `ConceptMap` requests the terminology server received.
async fn sql_query_page_lookups(
    scopes: &str,
    tenant: Option<&str>,
    accepted: bool,
) -> (String, usize, usize) {
    let (terminology, expands, concept_maps) = counting_terminology().await;
    let sessions = Arc::new(SessionStore::new(login_config()));
    helios_ui::set_interactive_login(runtime_for(&sessions, scopes, tenant));
    let mut session = seeded_session(&sessions);
    if !accepted {
        session.access_token = "a-token-the-provider-refuses".to_string();
        sessions.insert(session);
    }

    let view_definition = serde_json::json!({
        "resourceType": "ViewDefinition", "id": "vd1", "name": "patients_flat",
        "status": "active", "resource": "Patient",
        "url": "http://example.org/ViewDefinition/patients_flat",
        "select": [{"column": [{"name": "id", "path": "getResourceKey()"}]}],
    });
    let library = serde_json::json!({
        "resourceType": "Library", "id": "q1", "name": "cardio_patients", "status": "active",
        "type": {"coding": [{
            "system": "http://hl7.org/fhir/uv/sql-on-fhir/CodeSystem/LibraryTypesCodes",
            "code": "sql-query"
        }]},
        "content": [{"contentType": "application/sql", "data": BASE64.encode("SELECT * FROM v")}],
        "relatedArtifact": [
            {"type": "depends-on", "label": "v", "resource": "http://example.org/ViewDefinition/patients_flat"},
            {"type": "depends-on", "label": "cardio", "resource": "http://example.org/ValueSet/cardio"},
            {"type": "depends-on", "label": "icd", "resource": "http://example.org/ConceptMap/ids-to-icd"},
            {"type": "depends-on", "label": "missing", "resource": "http://example.org/ValueSet/nope"},
        ],
    });
    let source = helios_ui::StaticConformanceSource::empty()
        .with(
            "ViewDefinition",
            helios_fhir::FhirVersion::R4,
            vec![view_definition],
        )
        .with("Library", helios_fhir::FhirVersion::R4, vec![library]);
    let router = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        Some(std::path::PathBuf::from("../../data")),
        helios_ui::NlSearch::default(),
        None,
        None,
        "default".to_string(),
        Arc::new(source),
        helios_fhir::FhirVersion::R4,
        Some(terminology),
        "http://localhost:8080".to_string(),
        None,
    );

    let (status, html) = signed_in_body(&router, "GET", "/ui/sql/queries?lib=q1", "").await;
    assert_eq!(status, StatusCode::OK, "{scopes} {tenant:?}");
    (
        html,
        expands.load(Ordering::SeqCst),
        concept_maps.load(Ordering::SeqCst),
    )
}

/// A session whose token the FHIR API accepts and that may search both
/// terminology kinds has each dependency storage does not hold looked up.
#[tokio::test]
async fn an_accepted_session_with_the_search_grant_has_terminology_looked_up() {
    let _serial = SERIAL.lock().await;
    for tenant in [None, Some("acme")] {
        let (html, expands, concept_maps) = sql_query_page_lookups("user/*.rs", tenant, true).await;
        assert_eq!(expands, 3, "{tenant:?}: one $expand per canonical");
        assert_eq!(
            concept_maps, 2,
            "{tenant:?}: one ConceptMap search per canonical that did not expand"
        );
        assert!(html.contains("Cardiology codes"), "{tenant:?}");
        assert!(html.contains("IdsToIcd"), "{tenant:?}");
    }
}

/// A verified token whose tenant claim the FHIR API refuses is refused there
/// whatever its scopes, so its search grant asks nothing of the terminology
/// server either.
#[tokio::test]
async fn a_session_with_a_refused_tenant_claim_causes_no_terminology_lookup() {
    let _serial = SERIAL.lock().await;
    for (scopes, claim) in [
        ("user/*.rs", "__system__"),
        ("user/*.rs", "bad tenant"),
        ("system/*.rs", "__system__"),
        ("user/ValueSet.rs user/ConceptMap.rs", "__system__"),
    ] {
        let (html, expands, concept_maps) = sql_query_page_lookups(scopes, Some(claim), true).await;
        assert_eq!(expands, 0, "{scopes} {claim:?}");
        assert_eq!(concept_maps, 0, "{scopes} {claim:?}");
        assert!(html.contains("Not looked up"), "{scopes} {claim:?}");
        assert!(!html.contains("Cardiology codes"), "{scopes} {claim:?}");
        assert!(!html.contains("IdsToIcd"), "{scopes} {claim:?}");
        assert!(
            html.contains("patients_flat"),
            "{scopes} {claim:?}: the stored ViewDefinition still resolves"
        );
    }
}

/// A session whose token the provider does not accept asks nothing of the
/// terminology server, whatever scopes the provider would grant.
#[tokio::test]
async fn a_session_with_an_unverified_token_causes_no_terminology_lookup() {
    let _serial = SERIAL.lock().await;
    let (html, expands, concept_maps) = sql_query_page_lookups("user/*.rs", None, false).await;
    assert_eq!(expands, 0);
    assert_eq!(concept_maps, 0);
    assert!(html.contains("Not looked up"), "{html}");
    assert!(!html.contains("Cardiology codes"));
    assert!(!html.contains("IdsToIcd"));
}

// ── The editor's $expand proxy follows the same verdict (#3773) ──────────────

/// `GET /ui/editor/expand` for the seeded session with `scopes` and tenant
/// claim `tenant`, against a terminology server that answers every
/// `GET ValueSet/$expand` with one code. `accepted` is whether the provider
/// accepts the session's token. Returns the status, the body, and how many
/// requests the terminology server received.
async fn editor_expand(
    scopes: &str,
    tenant: Option<&str>,
    accepted: bool,
) -> (StatusCode, String, usize) {
    let expands = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::clone(&expands);
    let stub = Router::new().route(
        "/ValueSet/$expand",
        axum::routing::get(move || {
            let hits = Arc::clone(&hits);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                serde_json::json!({
                    "resourceType": "ValueSet",
                    "expansion": {"contains": [
                        {"system": "http://loinc.org", "code": "8302-2", "display": "Body height"}
                    ]}
                })
                .to_string()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

    let sessions = Arc::new(SessionStore::new(login_config()));
    helios_ui::set_interactive_login(runtime_for(&sessions, scopes, tenant));
    let mut session = seeded_session(&sessions);
    if !accepted {
        session.access_token = "a-token-the-provider-refuses".to_string();
        sessions.insert(session);
    }
    let router = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        Some(std::path::PathBuf::from("../../data")),
        helios_ui::NlSearch::default(),
        None,
        None,
        "default".to_string(),
        Arc::new(helios_ui::StaticConformanceSource::empty()),
        helios_fhir::FhirVersion::R4,
        Some(format!("http://{addr}")),
        "http://localhost:8080".to_string(),
        None,
    );

    let (status, body) = signed_in_body(
        &router,
        "GET",
        "/ui/editor/expand?url=http%3A%2F%2Floinc.org%2Fvs&filter=he",
        "",
    )
    .await;
    (status, body, expands.load(Ordering::SeqCst))
}

/// A session that may search `ValueSet` gets the expansion.
#[tokio::test]
async fn a_session_with_the_value_set_search_grant_gets_the_expansion() {
    let _serial = SERIAL.lock().await;
    for scopes in ["user/ValueSet.rs", "user/*.rs"] {
        let (status, body, expands) = editor_expand(scopes, None, true).await;
        assert_eq!(status, StatusCode::OK, "{scopes}: {body}");
        assert!(body.contains("8302-2"), "{scopes}: {body}");
        assert_eq!(expands, 1, "{scopes}");
    }
}

/// A session without that grant gets the answer of a server with no
/// terminology server, and the terminology server is not asked.
#[tokio::test]
async fn a_session_without_the_value_set_search_grant_gets_no_expansion() {
    let _serial = SERIAL.lock().await;
    for scopes in [
        "",
        "openid profile",
        "user/Patient.cruds",
        "user/ConceptMap.rs",
        "patient/*.rs",
    ] {
        let (status, body, expands) = editor_expand(scopes, None, true).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{scopes}: {body}");
        assert!(body.is_empty(), "{scopes}: {body}");
        assert_eq!(expands, 0, "{scopes}");
    }
}

/// A session the FHIR API refuses — an unverified token, or a tenant claim it
/// rejects — gets no expansion whatever its scopes.
#[tokio::test]
async fn a_session_the_api_refuses_gets_no_expansion() {
    let _serial = SERIAL.lock().await;
    for (tenant, accepted) in [(None, false), (Some("__system__"), true)] {
        let (status, body, expands) = editor_expand("user/*.rs", tenant, accepted).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{tenant:?}: {body}");
        assert_eq!(expands, 0, "{tenant:?}");
    }
}
