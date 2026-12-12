//! A resource id or version id that is spelled like an operation
//! (`$everything`, `$export`, `$meta`, `$meta-add`, `$meta-delete`) is served
//! by the ordinary instance handlers, so it needs the scope its method needs:
//! a read grant must not write or delete it, and an update grant must not
//! delete it. Over SQLite with the real auth and authorization middleware.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

/// `system/*.cruds`: seeds the data.
const SYSTEM: &str = "system-token";
/// `user/Observation.rs`: read and search only.
const OBS_READ: &str = "obs-read-token";
/// `user/Observation.u`: update only.
const OBS_UPDATE: &str = "obs-update-token";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let scopes = match token {
            SYSTEM => "system/*.cruds",
            OBS_READ => "user/Observation.rs",
            OBS_UPDATE => "user/Observation.u",
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: format!("sub-{token}"),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "stub"
    }
}

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

fn server() -> TestServer {
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        },
    )
    .expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let app = helios_rest::create_app_with_auth(
        backend,
        ServerConfig::for_testing(),
        AuthConfig::default(),
        Some(auth),
        None,
    );
    TestServer::new(app).expect("test server")
}

fn observation(id: &str) -> Value {
    json!({"resourceType": "Observation", "id": id, "status": "final", "code": {"text": "x"}})
}

async fn seed(server: &TestServer) {
    let response = server
        .put("/Observation/obs-2")
        .add_header(AUTHORIZATION, bearer(SYSTEM))
        .json(&observation("obs-2"))
        .await;
    assert!(
        response.status_code().is_success(),
        "seed: {}",
        response.text()
    );
}

#[tokio::test]
async fn a_read_grant_cannot_write_or_delete_an_id_named_like_a_read_operation() {
    let server = server();
    seed(&server).await;

    for name in ["$everything", "$export", "$meta"] {
        let path = format!("/Observation/{name}");
        let put = server
            .put(&path)
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .json(&observation(name))
            .await;
        assert_eq!(put.status_code(), StatusCode::FORBIDDEN, "PUT {path}");

        let patch = server
            .patch(&path)
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .add_header(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("application/json-patch+json"),
            )
            .text(r#"[{"op":"replace","path":"/status","value":"amended"}]"#)
            .await;
        assert_eq!(patch.status_code(), StatusCode::FORBIDDEN, "PATCH {path}");

        let delete = server
            .delete(&path)
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .await;
        assert_eq!(delete.status_code(), StatusCode::FORBIDDEN, "DELETE {path}");

        let version = format!("/Observation/obs-2/_history/{name}");
        let delete_version = server
            .delete(&version)
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .await;
        assert_eq!(
            delete_version.status_code(),
            StatusCode::FORBIDDEN,
            "DELETE {version}"
        );
    }

    let control = server
        .get("/Observation/obs-2")
        .add_header(AUTHORIZATION, bearer(OBS_READ))
        .await;
    assert_eq!(control.status_code(), StatusCode::OK, "{}", control.text());
}

#[tokio::test]
async fn an_update_grant_cannot_delete_an_id_named_like_an_update_operation() {
    let server = server();
    seed(&server).await;

    for name in ["$meta-add", "$meta-delete"] {
        let path = format!("/Observation/{name}");
        let delete = server
            .delete(&path)
            .add_header(AUTHORIZATION, bearer(OBS_UPDATE))
            .await;
        assert_eq!(delete.status_code(), StatusCode::FORBIDDEN, "DELETE {path}");

        let version = format!("/Observation/obs-2/_history/{name}");
        let delete_version = server
            .delete(&version)
            .add_header(AUTHORIZATION, bearer(OBS_UPDATE))
            .await;
        assert_eq!(
            delete_version.status_code(),
            StatusCode::FORBIDDEN,
            "DELETE {version}"
        );
    }
}

#[tokio::test]
async fn the_operations_themselves_keep_their_scopes() {
    let server = server();
    seed(&server).await;

    let meta = server
        .get("/Observation/obs-2/$meta")
        .add_header(AUTHORIZATION, bearer(OBS_READ))
        .await;
    assert_eq!(meta.status_code(), StatusCode::OK, "{}", meta.text());

    let parameters = json!({"resourceType": "Parameters", "parameter": [
        {"name": "meta", "valueMeta": {"tag": [{"system": "http://example.org/t", "code": "a"}]}}
    ]});
    let refused = server
        .post("/Observation/obs-2/$meta-add")
        .add_header(AUTHORIZATION, bearer(OBS_READ))
        .json(&parameters)
        .await;
    assert_eq!(refused.status_code(), StatusCode::FORBIDDEN);

    let added = server
        .post("/Observation/obs-2/$meta-add")
        .add_header(AUTHORIZATION, bearer(OBS_UPDATE))
        .json(&parameters)
        .await;
    assert_eq!(added.status_code(), StatusCode::OK, "{}", added.text());
}
