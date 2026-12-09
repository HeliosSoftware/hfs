//! What `/ui/callback` tells the browser when the login cannot be completed
//! because of the server's side (issue #3059): a fixed sentence and a `502`,
//! never the underlying error text.
//!
//! The login runtime is process-wide, so this file is its own process and
//! installs one whose token endpoint is a loopback port nothing listens on.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use helios_auth::{AuthError, AuthProvider, LoginConfig, Principal, SessionStore};
use tower::ServiceExt;

struct RefusingProvider;

#[async_trait::async_trait]
impl AuthProvider for RefusingProvider {
    async fn authenticate(&self, _authorization_header: &str) -> Result<Principal, AuthError> {
        Err(AuthError::InvalidTokenFormat("no token is valid".into()))
    }

    fn name(&self) -> &str {
        "refusing-test-provider"
    }
}

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A loopback address that refuses connections: bound once to reserve a free
/// port, then released.
async fn closed_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

async fn app() -> (Router, Arc<SessionStore>, u16) {
    let port = closed_port().await;
    let sessions = Arc::new(SessionStore::new(LoginConfig {
        client_id: "hfs-web".to_string(),
        client_secret: None,
        redirect_uri: "http://localhost:8080/ui/callback".to_string(),
        scopes: "openid profile email".to_string(),
        authorization_endpoint: "https://idp.example.com/auth".to_string(),
        token_endpoint: format!("http://127.0.0.1:{port}/realms/secret-realm/token"),
        end_session_endpoint: None,
        cookie_secure: true,
    }));
    helios_ui::set_interactive_login(helios_ui::LoginRuntime {
        sessions: Arc::clone(&sessions),
        provider: Arc::new(RefusingProvider),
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
    (router, sessions, port)
}

fn state_of(authorize_url: &str) -> String {
    let query = authorize_url.split_once('?').unwrap().1;
    form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .unwrap()
}

async fn body_text(response: axum::http::Response<Body>) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn failed_callback(accept_language: &str) -> (StatusCode, Vec<String>, String, u16) {
    let (app, sessions, port) = app().await;
    let (pending_id, authorize_url) = sessions.begin("/ui").await;
    let state = state_of(&authorize_url);
    let response = app
        .oneshot(
            Request::get(format!("/ui/callback?code=abc&state={state}"))
                .header(header::COOKIE, format!("__Host-hfs_login={pending_id}"))
                .header(header::ACCEPT_LANGUAGE, accept_language)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let cookies = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    (status, cookies, body_text(response).await, port)
}

#[tokio::test]
async fn an_unreachable_token_endpoint_is_answered_502_with_a_fixed_sentence() {
    let _serial = SERIAL.lock().await;
    let (status, cookies, body, port) = failed_callback("en").await;
    let port = port.to_string();
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(
        body,
        "Login failed: this server could not complete the sign-in. The problem is on the server, not in your request. Try again in a moment; if it keeps happening, ask the administrator to check the server log."
    );
    for leaked in [
        "token endpoint",
        "127.0.0.1",
        port.as_str(),
        "secret-realm",
        "Internal auth error",
        "error sending request",
    ] {
        assert!(!body.contains(leaked), "{leaked} in {body}");
    }
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with("__Host-hfs_login=;") && c.contains("Max-Age=0")),
        "{cookies:?}"
    );
    assert!(
        !cookies.iter().any(|c| c.contains("hfs_session=")),
        "{cookies:?}"
    );
}

#[tokio::test]
async fn the_fixed_sentence_follows_the_request_locale() {
    let _serial = SERIAL.lock().await;
    let (status, _, body, _) = failed_callback("es").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(body.starts_with("Inicio de sesión fallido"), "{body}");
}
