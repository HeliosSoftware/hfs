//! The authorization layer checks a request as the route the router
//! dispatches it to (#3464): the table of declared routes resolves every path
//! to the route axum matches, and under URL-path tenant routing — where the
//! layer runs before the tenant prefix is stripped — a tenant-prefixed request
//! needs what the same request needs without the prefix. A grant that rests
//! on a `patient/` scope is confined as that route declares (#3788). Over
//! SQLite with the real router, auth and authorization middleware.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{MatchedPath, Request};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, LaunchContext, Principal, ScopeSet};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::config::{MultitenancyConfig, TenantRoutingMode};
use helios_rest::routing::requirements;
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

/// `system/*.cruds`: seeds the data.
const SYSTEM: &str = "system-token";
/// `user/Observation.rs`: read and search only.
const OBS_READ: &str = "obs-read-token";
/// `user/Observation.u`: update only.
const OBS_UPDATE: &str = "obs-update-token";
/// `patient/*.cruds` with `patient = p1`.
const P1: &str = "p1-token";
/// The tenant every token is bound to, and the URL prefix that names it.
const TENANT: &str = "acme";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let (scopes, patient) = match token {
            SYSTEM => ("system/*.cruds", None),
            OBS_READ => ("user/Observation.rs", None),
            OBS_UPDATE => ("user/Observation.u", None),
            P1 => ("patient/*.cruds", Some("p1")),
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: format!("sub-{token}"),
            issuer: "https://idp.example.com".to_string(),
            tenant_id: Some(TENANT.to_string()),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            launch_context: patient.map(|p| LaunchContext {
                patient: Some(p.to_string()),
                ..Default::default()
            }),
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

fn backend() -> SqliteBackend {
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        },
    )
    .expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    backend
}

/// The whole app under URL-path tenant routing, with authorization on.
fn url_tenant_server() -> TestServer {
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: true,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let config = ServerConfig {
        multitenancy: MultitenancyConfig {
            routing_mode: TenantRoutingMode::UrlPath,
            ..Default::default()
        },
        ..ServerConfig::for_testing()
    };
    let app = helios_rest::create_app_with_auth(
        backend(),
        config,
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
        .put(&format!("/{TENANT}/Observation/obs-2"))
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
async fn a_tenant_prefixed_request_needs_the_scope_of_the_route_behind_the_prefix() {
    let server = url_tenant_server();
    seed(&server).await;

    let read = server
        .get(&format!("/{TENANT}/Observation/obs-2"))
        .add_header(AUTHORIZATION, bearer(OBS_READ))
        .await;
    assert_eq!(read.status_code(), StatusCode::OK, "{}", read.text());

    // `_x` is a tenant prefix too: its leading `_` does not make the request
    // a system path.
    for tenant in [TENANT, "_x"] {
        let other_type = server
            .get(&format!("/{tenant}/Patient/p1"))
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .await;
        assert_eq!(
            other_type.status_code(),
            StatusCode::FORBIDDEN,
            "GET /{tenant}/Patient/p1"
        );

        let write = server
            .put(&format!("/{tenant}/Observation/obs-2"))
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .json(&observation("obs-2"))
            .await;
        assert_eq!(
            write.status_code(),
            StatusCode::FORBIDDEN,
            "PUT /{tenant}/Observation/obs-2"
        );

        let compartment_other_type = server
            .get(&format!("/{tenant}/Observation/obs-2/Patient"))
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .await;
        assert_eq!(
            compartment_other_type.status_code(),
            StatusCode::FORBIDDEN,
            "GET /{tenant}/Observation/obs-2/Patient"
        );

        let compartment_own_type = server
            .get(&format!("/{tenant}/Encounter/e1/Observation"))
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .await;
        assert_ne!(
            compartment_own_type.status_code(),
            StatusCode::FORBIDDEN,
            "GET /{tenant}/Encounter/e1/Observation: {}",
            compartment_own_type.text()
        );
    }
}

#[tokio::test]
async fn a_tenant_prefixed_id_named_like_an_operation_needs_the_scope_of_its_method() {
    let server = url_tenant_server();
    seed(&server).await;

    for name in ["$everything", "$export", "$meta"] {
        let path = format!("/acme/Observation/{name}");
        let put = server
            .put(&path)
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .json(&observation(name))
            .await;
        assert_eq!(put.status_code(), StatusCode::FORBIDDEN, "PUT {path}");

        let delete = server
            .delete(&path)
            .add_header(AUTHORIZATION, bearer(OBS_READ))
            .await;
        assert_eq!(delete.status_code(), StatusCode::FORBIDDEN, "DELETE {path}");

        let version = format!("/acme/Observation/obs-2/_history/{name}");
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

    for name in ["$meta-add", "$meta-delete"] {
        let path = format!("/acme/Observation/{name}");
        let delete = server
            .delete(&path)
            .add_header(AUTHORIZATION, bearer(OBS_UPDATE))
            .await;
        assert_eq!(delete.status_code(), StatusCode::FORBIDDEN, "DELETE {path}");
    }
}

#[tokio::test]
async fn the_tenant_prefixed_operations_keep_their_scopes() {
    let server = url_tenant_server();
    seed(&server).await;

    let meta = server
        .get("/acme/Observation/obs-2/$meta")
        .add_header(AUTHORIZATION, bearer(OBS_READ))
        .await;
    assert_eq!(meta.status_code(), StatusCode::OK, "{}", meta.text());

    let parameters = json!({"resourceType": "Parameters", "parameter": [
        {"name": "meta", "valueMeta": {"tag": [{"system": "http://example.org/t", "code": "a"}]}}
    ]});
    let refused = server
        .post("/acme/Observation/obs-2/$meta-add")
        .add_header(AUTHORIZATION, bearer(OBS_READ))
        .json(&parameters)
        .await;
    assert_eq!(refused.status_code(), StatusCode::FORBIDDEN);

    let added = server
        .post("/acme/Observation/obs-2/$meta-add")
        .add_header(AUTHORIZATION, bearer(OBS_UPDATE))
        .json(&parameters)
        .await;
    assert_eq!(added.status_code(), StatusCode::OK, "{}", added.text());

    let purge = server
        .delete("/acme/Observation/obs-2/$purge")
        .add_header(AUTHORIZATION, bearer(OBS_READ))
        .await;
    assert_eq!(
        purge.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        purge.text()
    );
}

#[tokio::test]
async fn a_tenant_prefixed_patient_scope_is_confined_as_the_route_behind_the_prefix_declares() {
    let server = url_tenant_server();
    seed(&server).await;
    let refusal = "is not available under a patient/ scope";

    for (method, path) in [
        (Method::GET, "/Observation/_history"),
        (Method::DELETE, "/Observation"),
        (Method::DELETE, "/Observation/obs-2/_history"),
        (Method::GET, "/Observation/$expand"),
        (Method::GET, "/Patient/p2/Observation"),
        (Method::GET, "/Encounter/p1/Observation"),
        (Method::GET, "/Patient/p2/$everything"),
        (Method::GET, "/Patient/p1/$unknown"),
    ] {
        // `_x` is a tenant prefix too, and `p1` as a prefix is not the
        // launch patient.
        for tenant in [TENANT, "_x", "p1"] {
            let url = format!("/{tenant}{path}");
            let response = server
                .method(method.clone(), &url)
                .add_header(AUTHORIZATION, bearer(P1))
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::FORBIDDEN,
                "{method} {url}"
            );
            assert!(
                response.text().contains(refusal),
                "{method} {url}: {}",
                response.text()
            );
        }
    }

    for path in ["/Observation", "/Patient/p1/Observation"] {
        let url = format!("/{TENANT}{path}");
        let response = server.get(&url).add_header(AUTHORIZATION, bearer(P1)).await;
        assert_ne!(
            response.status_code(),
            StatusCode::FORBIDDEN,
            "GET {url}: {}",
            response.text()
        );
    }
}

/// Answers with the route template axum matched, in place of the handler.
async fn matched_route(request: Request, _next: Next) -> String {
    request
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_default()
}

/// The FHIR router alone, answering every request with its matched route.
fn route_reporting_server() -> TestServer {
    let state = helios_rest::AppState::new(Arc::new(backend()), ServerConfig::for_testing());
    let app = helios_rest::routing::fhir_routes::create_routes(state)
        .layer(axum::middleware::from_fn(matched_route));
    TestServer::new(app).expect("test server")
}

/// A path the route `pattern` matches, with ordinary values bound.
fn sample_path(pattern: &str) -> String {
    pattern
        .split('/')
        .map(|segment| match segment {
            "{resource_type}" | "{target_type}" => "Observation",
            "{compartment_type}" => "Encounter",
            parameter if parameter.starts_with('{') => "x1",
            fixed => fixed,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[tokio::test]
async fn the_router_and_the_declared_routes_resolve_a_path_to_the_same_route() {
    let server = route_reporting_server();

    for declaration in requirements::declarations() {
        let path = sample_path(declaration.pattern);
        let method = match declaration.method.as_str() {
            "HEAD" => Method::GET,
            name => Method::from_bytes(name.as_bytes()).expect("method"),
        };
        let routed = server.method(method, &path).await.text();
        assert_eq!(routed, declaration.pattern, "{path}");
        assert_eq!(
            requirements::route_for_path(&path),
            Some(declaration.pattern),
            "{path}"
        );
    }

    for path in [
        "/Patient/p1",
        "/Patient/p1/Observation",
        "/Patient/p1/$meta",
        "/Patient/p1/_history",
        "/Observation/$everything",
        "/Observation/o1/$everything",
        "/Group/g1/$everything",
        "/Observation/o1/$unknown",
        "/Observation/o1/_tags",
        "/Observation/o1/_history/$meta",
        "/Observation/$reindex-status",
        "/export/j1/result",
        "/export/j1/part-0.ndjson",
        "/export-status/j1/extra",
        "/_x/Patient/p1",
        "/metadata/x",
        "/console/metrics/unknown",
        "/Patient/",
        "/Observation/o1/_history/1/x",
        "/no/such/path/here",
    ] {
        let routed = server.get(path).await.text();
        assert_eq!(
            requirements::route_for_path(path).unwrap_or_default(),
            routed,
            "{path}"
        );
    }
}
