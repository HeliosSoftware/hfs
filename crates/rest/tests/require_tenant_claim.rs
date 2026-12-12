//! `HFS_AUTH_REQUIRE_TENANT_CLAIM` on the routes (#3560): a claimless
//! `system/` token keeps the cross-tenant admin tier, which resolves no
//! tenant, and is refused on tenant-scoped FHIR routes instead of being
//! served from the default tenant. The web UI's conformance self-call, made
//! with `HFS_OUTBOUND_BEARER_TOKEN`, is still served.

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_rest::{AuthMiddlewareState, ServerConfig};

const CLAIMLESS_SYSTEM: &str = "claimless-system-token";
const TENANT_BOUND: &str = "tenant-bound-token";
const UI_SERVICE: &str = "ui-service-token";

/// One bearer per token shape under test. Like the real provider with the
/// setting on, it only issues a claimless principal for `system/` scopes.
struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let (scopes, tenant_id) = match authorization_header {
            h if h == format!("Bearer {CLAIMLESS_SYSTEM}") => ("system/*.cruds", None),
            h if h == format!("Bearer {TENANT_BOUND}") => {
                ("system/*.cruds", Some("tenanta".to_string()))
            }
            h if h == format!("Bearer {UI_SERVICE}") => (
                "system/SearchParameter.rs system/CompartmentDefinition.rs",
                None,
            ),
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com".to_string(),
            tenant_id,
            scopes: ScopeSet::parse(scopes),
            jti: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            custom_claims: serde_json::Map::new(),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "stub"
    }
}

fn server(require_tenant_claim: bool) -> TestServer {
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let auth_config = AuthConfig {
        require_tenant_claim,
        outbound_bearer_token: Some(UI_SERVICE.to_string()),
        ..Default::default()
    };
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(auth_config.clone()),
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
        auth_config,
        Some(auth),
        None,
    );
    TestServer::new(app).expect("test server")
}

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

fn assert_refused_for_the_missing_claim(response: &axum_test::TestResponse) {
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );
    let outcome = response.json::<serde_json::Value>();
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
    assert!(
        response
            .text()
            .contains("Authenticated token is missing the required tenant claim"),
        "expected the refusal to name the missing claim: {}",
        response.text()
    );
}

#[tokio::test]
async fn a_claimless_system_token_keeps_the_admin_tier() {
    let server = server(true);

    let list = server
        .get("/admin/tenants")
        .add_header(AUTHORIZATION, bearer(CLAIMLESS_SYSTEM))
        .await;
    assert_eq!(list.status_code(), StatusCode::OK, "{}", list.text());

    for path in ["/console/metrics/tenants", "/console/metrics/traffic"] {
        let metrics = server
            .get(path)
            .add_header(AUTHORIZATION, bearer(CLAIMLESS_SYSTEM))
            .await;
        assert_ne!(
            metrics.status_code(),
            StatusCode::FORBIDDEN,
            "{path}: {}",
            metrics.text()
        );
        assert_ne!(
            metrics.status_code(),
            StatusCode::UNAUTHORIZED,
            "{path}: {}",
            metrics.text()
        );
    }
}

#[tokio::test]
async fn a_claimless_system_token_is_refused_on_fhir_routes() {
    let server = server(true);

    let search = server
        .get("/Patient")
        .add_header(AUTHORIZATION, bearer(CLAIMLESS_SYSTEM))
        .await;
    assert_refused_for_the_missing_claim(&search);

    let read = server
        .get("/Patient/123")
        .add_header(AUTHORIZATION, bearer(CLAIMLESS_SYSTEM))
        .await;
    assert_refused_for_the_missing_claim(&read);

    // Naming a tenant in the request does not bind the token to it.
    for tenant in ["default", "acme"] {
        let named = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer(CLAIMLESS_SYSTEM))
            .add_header(X_TENANT_ID, HeaderValue::from_static(tenant))
            .await;
        assert_refused_for_the_missing_claim(&named);
    }
}

#[tokio::test]
async fn a_token_with_the_claim_is_served() {
    let server = server(true);
    let search = server
        .get("/Patient")
        .add_header(AUTHORIZATION, bearer(TENANT_BOUND))
        .await;
    assert_eq!(search.status_code(), StatusCode::OK, "{}", search.text());
}

#[tokio::test]
async fn the_ui_service_token_still_reads_conformance() {
    let server = server(true);

    for path in ["/SearchParameter", "/CompartmentDefinition"] {
        let search = server
            .get(path)
            .add_header(AUTHORIZATION, bearer(UI_SERVICE))
            .await;
        assert_eq!(
            search.status_code(),
            StatusCode::OK,
            "{path}: {}",
            search.text()
        );
    }

    let metadata = server
        .get("/metadata")
        .add_header(AUTHORIZATION, bearer(UI_SERVICE))
        .await;
    assert_eq!(
        metadata.status_code(),
        StatusCode::OK,
        "{}",
        metadata.text()
    );

    // Another claimless token gets no such exception on the same route.
    let other = server
        .get("/SearchParameter")
        .add_header(AUTHORIZATION, bearer(CLAIMLESS_SYSTEM))
        .await;
    assert_refused_for_the_missing_claim(&other);
}

#[tokio::test]
async fn without_the_setting_a_claimless_token_is_served_from_the_default_tenant() {
    let server = server(false);
    let search = server
        .get("/Patient")
        .add_header(AUTHORIZATION, bearer(CLAIMLESS_SYSTEM))
        .await;
    assert_eq!(search.status_code(), StatusCode::OK, "{}", search.text());
}
