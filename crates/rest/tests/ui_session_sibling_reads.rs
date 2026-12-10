//! A web-UI session cookie stands in for a bearer only on a request from this
//! origin, on every method (issue #3182): a read sent by a page on a sibling
//! subdomain is unauthenticated and leaves the session's idle clock alone.
//! No IdP runs here: the session is seeded, and a stub provider stands in for
//! JWKS validation.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::routing::get;
use axum::{Extension, Router};
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{
    AuthConfig, AuthError, AuthProvider, LoginConfig, Principal, ScopeSet, Session,
    SessionPrincipal, SessionStore,
};
use helios_rest::AuthMiddlewareState;
use helios_rest::middleware::auth::auth_middleware;

const GOOD_TOKEN: &str = "access-token-1";
const SESSION_ID: &str = "sess-1";

/// Accepts exactly `Bearer access-token-1`; everything else is invalid.
struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        if authorization_header == format!("Bearer {GOOD_TOKEN}") {
            Ok(Principal {
                subject: "demo-sub".to_string(),
                issuer: "https://idp.example.com".to_string(),
                tenant_id: None,
                scopes: ScopeSet::parse("system/*.cruds"),
                jti: None,
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
                custom_claims: serde_json::Map::new(),
                ..Default::default()
            })
        } else {
            Err(AuthError::InvalidSignature)
        }
    }

    fn name(&self) -> &str {
        "stub"
    }
}

/// A store holding one session that was last used a minute ago.
fn store_with_session() -> (Arc<SessionStore>, Instant) {
    let store = Arc::new(SessionStore::new(LoginConfig {
        client_id: "hfs-web".to_string(),
        client_secret: None,
        redirect_uri: "https://hfs.example.com/ui/callback".to_string(),
        scopes: "openid".to_string(),
        authorization_endpoint: "https://idp.example.com/auth".to_string(),
        token_endpoint: "https://idp.example.com/token".to_string(),
        end_session_endpoint: None,
        cookie_secure: true,
    }));
    let last_seen = Instant::now() - Duration::from_secs(60);
    store.insert(Session {
        id: SESSION_ID.to_string(),
        principal: SessionPrincipal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com".to_string(),
            name: None,
            preferred_username: None,
            email: None,
            picture: None,
        },
        access_token: GOOD_TOKEN.to_string(),
        access_expires_at: Instant::now() + Duration::from_secs(300),
        refresh_token: None,
        id_token: None,
        last_seen,
        created_at: chrono::Utc::now(),
    });
    (store, last_seen)
}

/// A one-route API behind the auth middleware; the handler reports who the
/// middleware authenticated.
fn server(sessions: Arc<SessionStore>) -> TestServer {
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: Some(sessions),
        public_base_url: "https://hfs.example.com".to_string(),
        trusted_proxies: Default::default(),
    });
    let app = Router::new()
        .route(
            "/Patient",
            get(|Extension(principal): Extension<Principal>| async move {
                principal.subject().to_string()
            }),
        )
        .layer(axum::middleware::from_fn_with_state(auth, auth_middleware));
    TestServer::new(app).expect("test server")
}

const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");
const SEC_FETCH_MODE: HeaderName = HeaderName::from_static("sec-fetch-mode");

/// The store is `Secure`, so it issues and reads the `__Host-` name (#3338).
fn session_cookie() -> HeaderValue {
    HeaderValue::from_str(&format!("__Host-hfs_session={SESSION_ID}")).unwrap()
}

fn last_seen(store: &SessionStore) -> Instant {
    store
        .get(SESSION_ID)
        .expect("the session is still held")
        .last_seen
}

#[tokio::test]
async fn a_read_from_a_sibling_site_never_rides_the_session_cookie() {
    let (store, seeded) = store_with_session();
    let server = server(Arc::clone(&store));

    let response = server
        .get("/Patient")
        .add_header(header::COOKIE, session_cookie())
        .add_header(SEC_FETCH_SITE, HeaderValue::from_static("same-site"))
        .await;
    response.assert_status(StatusCode::UNAUTHORIZED);
    assert!(
        response
            .text()
            .contains(&AuthError::CrossOriginRefused.to_string()),
        "{}",
        response.text()
    );
    assert_eq!(
        last_seen(&store),
        seeded,
        "a refused read must not keep the session alive"
    );
}

#[tokio::test]
async fn a_sibling_navigation_to_the_api_does_not_ride_the_cookie_either() {
    let (store, seeded) = store_with_session();
    let server = server(Arc::clone(&store));

    server
        .get("/Patient")
        .add_header(header::COOKIE, session_cookie())
        .add_header(SEC_FETCH_SITE, HeaderValue::from_static("same-site"))
        .add_header(SEC_FETCH_MODE, HeaderValue::from_static("navigate"))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(last_seen(&store), seeded);
}

/// A browser on a plain-HTTP origin sends no `Sec-Fetch-Site`; a `fetch`
/// from another origin still names itself in `Origin`.
#[tokio::test]
async fn a_read_naming_another_origin_never_rides_the_session_cookie() {
    let (store, seeded) = store_with_session();
    let server = server(Arc::clone(&store));

    server
        .get("/Patient")
        .add_header(header::COOKIE, session_cookie())
        .add_header(
            header::ORIGIN,
            HeaderValue::from_static("https://sibling.example.com"),
        )
        .add_header(header::HOST, HeaderValue::from_static("hfs.example.com"))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(last_seen(&store), seeded);
}

#[tokio::test]
async fn a_read_from_this_origin_still_rides_the_session_cookie() {
    let (store, seeded) = store_with_session();
    let server = server(Arc::clone(&store));

    for site in ["same-origin", "none"] {
        let response = server
            .get("/Patient")
            .add_header(header::COOKIE, session_cookie())
            .add_header(SEC_FETCH_SITE, HeaderValue::from_static(site))
            .await;
        response.assert_status(StatusCode::OK);
        assert_eq!(response.text(), "demo-sub", "{site}");
    }

    let no_browser_headers = server
        .get("/Patient")
        .add_header(header::COOKIE, session_cookie())
        .await;
    no_browser_headers.assert_status(StatusCode::OK);

    let behind_a_proxy = server
        .get("/Patient")
        .add_header(header::COOKIE, session_cookie())
        .add_header(
            header::ORIGIN,
            HeaderValue::from_static("https://hfs.example.com"),
        )
        .add_header(header::HOST, HeaderValue::from_static("10.0.0.5:8080"))
        .await;
    behind_a_proxy.assert_status(StatusCode::OK);

    assert!(
        last_seen(&store) > seeded,
        "a read the session authorized marks it used"
    );
}

#[tokio::test]
async fn an_explicit_bearer_is_validated_whatever_the_origin() {
    let (store, _) = store_with_session();
    let response = server(store)
        .get("/Patient")
        .add_header(header::COOKIE, session_cookie())
        .add_header(SEC_FETCH_SITE, HeaderValue::from_static("same-site"))
        .add_header(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {GOOD_TOKEN}")).unwrap(),
        )
        .await;
    response.assert_status(StatusCode::OK);
    assert_eq!(response.text(), "demo-sub");
}
