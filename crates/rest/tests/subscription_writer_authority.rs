//! The authority of a Subscription's last writer is recorded outside the
//! resource on every authenticated create and update, whatever the write path,
//! and removed with the Subscription (#3021).
#![cfg(feature = "subscriptions")]

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum_test::{TestResponse, TestServer};
use chrono::Utc;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::{
    ResourceStorage, SubscriptionAuthority, SubscriptionAuthorityStore,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::{AppState, AuthMiddlewareState, ServerConfig};
use helios_subscriptions::{
    ResourceEvent, ResourceEventType, SubscriptionConfig, SubscriptionEngine,
    SubscriptionWriteObserver,
};
use serde_json::{Value, json};

/// `ServerConfig::for_testing().default_tenant`.
const TENANT: &str = "test-tenant";
const TOPIC_URL: &str = "http://example.org/topics/encounter-start";

const SCOPES: &str = "user/Subscription.cruds user/SubscriptionTopic.cruds user/Basic.cruds \
                      user/Encounter.rs openid";

/// Two writers with the same grants: `alice-token` and `bob-token`.
struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let subject = match authorization_header {
            "Bearer alice-token" => "alice",
            "Bearer bob-token" => "bob",
            _ => return Err(AuthError::InvalidSignature),
        };
        let mut principal = Principal {
            subject: subject.to_string(),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(SCOPES),
            expires_at: Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        };
        principal
            .custom_claims
            .insert("client_id".to_string(), json!(format!("{subject}-app")));
        Ok(principal)
    }

    fn name(&self) -> &str {
        "stub"
    }
}

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");

fn version() -> FhirVersion {
    FhirVersion::default()
}

fn backport() -> bool {
    version().as_str() == "R4"
}

fn mime() -> HeaderValue {
    let fhir_version = match version().as_str() {
        "R4" => "4.0",
        "R4B" => "4.3",
        "R5" => "5.0",
        _ => "6.0",
    };
    HeaderValue::from_str(&format!(
        "application/fhir+json; fhirVersion={fhir_version}"
    ))
    .unwrap()
}

fn topic() -> Value {
    if backport() {
        json!({
            "resourceType": "Basic", "id": "topic-1",
            "code": {"coding": [{"system": "http://hl7.org/fhir/fhir-types", "code": "SubscriptionTopic"}]},
            "extension": [{
                "url": "http://hl7.org/fhir/5.0/StructureDefinition/extension-SubscriptionTopic.url",
                "valueUri": TOPIC_URL
            }, {
                "url": "http://hl7.org/fhir/4.3/StructureDefinition/extension-SubscriptionTopic.resourceTrigger",
                "extension": [
                    {"url": "resource", "valueUri": "http://hl7.org/fhir/StructureDefinition/Encounter"},
                    {"url": "supportedInteraction", "valueCode": "create"}
                ]
            }]
        })
    } else {
        json!({
            "resourceType": "SubscriptionTopic", "id": "topic-1", "url": TOPIC_URL,
            "status": "active",
            "resourceTrigger": [{"resource": "Encounter", "supportedInteraction": ["create"]}]
        })
    }
}

/// An `off` Subscription: registered dormant, so no handshake goes out. The
/// body also carries an extension claiming another writer, which must not
/// reach the record.
fn subscription(id: Option<&str>) -> Value {
    let claim = json!([{
        "url": "http://example.org/StructureDefinition/writer-authority",
        "valueString": "mallory"
    }]);
    let mut resource = if backport() {
        json!({
            "resourceType": "Subscription", "status": "off",
            "criteria": TOPIC_URL,
            "channel": {"type": "rest-hook", "endpoint": "https://receiver.example/hook", "payload": "application/fhir+json"},
            "meta": {"extension": claim}
        })
    } else {
        json!({
            "resourceType": "Subscription", "status": "off",
            "topic": TOPIC_URL,
            "channelType": {
                "system": "http://terminology.hl7.org/CodeSystem/subscription-channel-type",
                "code": "rest-hook"
            },
            "endpoint": "https://receiver.example/hook",
            "contentType": "application/fhir+json", "content": "id-only",
            "meta": {"extension": claim}
        })
    };
    if let Some(id) = id {
        resource["id"] = json!(id);
    }
    resource
}

struct Harness {
    server: TestServer,
    store: Arc<dyn SubscriptionAuthorityStore>,
}

impl Harness {
    async fn record(&self, id: &str) -> Option<SubscriptionAuthority> {
        let tenant = TenantContext::new(TenantId::new(TENANT), TenantPermissions::full_access());
        self.store.load(&tenant, id).await.unwrap()
    }

    /// The removal on delete runs in the background.
    async fn record_removed(&self, id: &str) -> bool {
        for _ in 0..200 {
            if self.record(id).await.is_none() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    async fn send(
        &self,
        method: &str,
        token: Option<&str>,
        path: &str,
        body: Option<Value>,
    ) -> TestResponse {
        let mut request = match method {
            "POST" => self.server.post(path),
            "PUT" => self.server.put(path),
            "DELETE" => self.server.delete(path),
            _ => unreachable!(),
        };
        if let Some(token) = token {
            request = request.add_header(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
            );
        }
        if let Some(body) = body {
            request = request
                .add_header(header::CONTENT_TYPE, mime())
                .bytes(body.to_string().into());
        }
        request.await
    }
}

async fn harness(authenticated: bool) -> Harness {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"));
    let backend = Arc::new(
        SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                data_dir,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    backend.init_schema().unwrap();
    let store = backend
        .subscription_authority_store()
        .expect("sqlite keeps subscription authority");

    let engine = Arc::new(
        SubscriptionEngine::new(
            SubscriptionConfig {
                allow_private_endpoints: true,
                ..Default::default()
            },
            "https://public.example/fhir".to_string(),
        )
        .with_authority_store(Arc::clone(&store)),
    );
    let topic = topic();
    engine
        .on_resource_event(ResourceEvent {
            tenant_id: TenantId::new(TENANT),
            fhir_version: version(),
            resource_type: topic["resourceType"].as_str().unwrap().to_string(),
            resource_id: "topic-1".to_string(),
            version_id: "1".to_string(),
            event_type: ResourceEventType::Create,
            resource: Some(topic),
            previous_resource: None,
            timestamp: Utc::now(),
        })
        .await;

    let state = AppState::new(backend, ServerConfig::for_testing())
        .with_subscription_engine(Arc::clone(&engine));
    state
        .write_observer()
        .subscribe(Arc::new(SubscriptionWriteObserver::new(engine)));
    let app = helios_rest::routing::fhir_routes::create_routes(state);
    let app = if authenticated {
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
        app.layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            helios_rest::middleware::auth::authz_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            helios_rest::middleware::auth::auth_middleware,
        ))
    } else {
        app
    };
    Harness {
        server: TestServer::new(app).unwrap(),
        store,
    }
}

fn assert_status(response: &TestResponse, expected: StatusCode) {
    assert_eq!(response.status_code(), expected, "{}", response.text());
}

#[tokio::test]
async fn every_write_records_its_writer_and_a_delete_removes_the_record() {
    let h = harness(true).await;

    let created = h
        .send(
            "POST",
            Some("alice-token"),
            "/Subscription",
            Some(subscription(None)),
        )
        .await;
    assert_status(&created, StatusCode::CREATED);
    let id = created
        .headers()
        .get(header::LOCATION)
        .expect("Location")
        .to_str()
        .unwrap()
        .split("Subscription/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap()
        .to_string();
    let first = h.record(&id).await.expect("the create recorded its writer");
    assert_eq!(first.subject, "alice");
    assert_eq!(first.issuer, "https://idp.example.com");
    assert_eq!(first.client_id.as_deref(), Some("alice-app"));
    assert!(first.expires_at.is_some());
    assert!(
        first
            .scopes
            .iter()
            .any(|s| s.starts_with("user/Encounter.")),
        "{:?}",
        first.scopes
    );
    assert!(
        !first.scopes.iter().any(|s| s == "openid"),
        "only scopes that grant Search: {:?}",
        first.scopes
    );

    let updated = h
        .send(
            "PUT",
            Some("bob-token"),
            &format!("/Subscription/{id}"),
            Some(subscription(Some(&id))),
        )
        .await;
    assert_status(&updated, StatusCode::OK);
    let second = h.record(&id).await.expect("the update recorded its writer");
    assert_eq!(second.subject, "bob", "the token decides, not the body");
    assert!(second.recorded_at >= first.recorded_at);

    let deleted = h
        .send(
            "DELETE",
            Some("alice-token"),
            &format!("/Subscription/{id}"),
            None,
        )
        .await;
    assert_status(&deleted, StatusCode::NO_CONTENT);
    assert!(h.record_removed(&id).await, "the delete removed the record");
}

#[tokio::test]
async fn bundle_writes_record_their_writer() {
    let h = harness(true).await;
    let bundle = |kind: &str, id: &str| {
        json!({"resourceType": "Bundle", "type": kind, "entry": [{
            "request": {"method": "PUT", "url": format!("Subscription/{id}")},
            "resource": subscription(Some(id))
        }]})
    };

    let batch = h
        .send(
            "POST",
            Some("alice-token"),
            "/",
            Some(bundle("batch", "in-batch")),
        )
        .await;
    assert_status(&batch, StatusCode::OK);
    assert_eq!(h.record("in-batch").await.unwrap().subject, "alice");

    let transaction = h
        .send(
            "POST",
            Some("bob-token"),
            "/",
            Some(bundle("transaction", "in-transaction")),
        )
        .await;
    assert_status(&transaction, StatusCode::OK);
    assert_eq!(h.record("in-transaction").await.unwrap().subject, "bob");

    let rewritten = h
        .send(
            "POST",
            Some("bob-token"),
            "/",
            Some(bundle("transaction", "in-batch")),
        )
        .await;
    assert_status(&rewritten, StatusCode::OK);
    assert_eq!(h.record("in-batch").await.unwrap().subject, "bob");
}

#[tokio::test]
async fn without_authentication_nothing_is_recorded() {
    let h = harness(false).await;
    let created = h
        .send(
            "PUT",
            None,
            "/Subscription/anon",
            Some(subscription(Some("anon"))),
        )
        .await;
    assert_status(&created, StatusCode::CREATED);
    assert!(h.record("anon").await.is_none());
}
