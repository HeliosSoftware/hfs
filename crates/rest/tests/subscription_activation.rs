//! Only the server moves a Subscription to `active` (#3022): a client write
//! that says `active` is stored `requested`, the engine runs the activation
//! handshake, and the Subscription becomes `active` only once the endpoint
//! accepts it. An update that keeps an active Subscription's channel keeps it
//! active without a new handshake. Covered on create, update, patch and the
//! bundle entries.
#![cfg(feature = "subscriptions")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use axum_test::{TestResponse, TestServer};
use chrono::Utc;
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::TenantId;
use helios_rest::{AppState, ServerConfig};
use helios_subscriptions::manager::SubscriptionStatusCode;
use helios_subscriptions::{
    ResourceEvent, ResourceEventType, SubscriptionConfig, SubscriptionEngine,
    SubscriptionWriteObserver,
};
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `ServerConfig::for_testing().default_tenant`.
const TENANT: &str = "test-tenant";
const TOPIC_URL: &str = "http://example.org/topics/encounter-start";

#[cfg(feature = "R4")]
fn backport(version: FhirVersion) -> bool {
    version == FhirVersion::R4
}

#[cfg(not(feature = "R4"))]
fn backport(_version: FhirVersion) -> bool {
    false
}

fn mime(version: FhirVersion) -> HeaderValue {
    let fhir_version = match version.as_str() {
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

fn topic(version: FhirVersion) -> Value {
    if backport(version) {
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

fn subscription(version: FhirVersion, status: &str, endpoint: &str) -> Value {
    if backport(version) {
        json!({
            "resourceType": "Subscription", "status": status,
            "criteria": TOPIC_URL,
            "channel": {"type": "rest-hook", "endpoint": endpoint, "payload": "application/fhir+json"}
        })
    } else {
        json!({
            "resourceType": "Subscription", "status": status,
            "topic": TOPIC_URL,
            "channelType": {
                "system": "http://terminology.hl7.org/CodeSystem/subscription-channel-type",
                "code": "rest-hook"
            },
            "endpoint": endpoint,
            "contentType": "application/fhir+json", "content": "id-only"
        })
    }
}

fn with_id(mut resource: Value, id: &str) -> Value {
    resource["id"] = json!(id);
    resource
}

fn endpoint_pointer(version: FhirVersion) -> &'static str {
    if backport(version) {
        "/channel/endpoint"
    } else {
        "/endpoint"
    }
}

struct Fixture {
    server: TestServer,
    engine: Arc<SubscriptionEngine>,
    version: FhirVersion,
}

async fn fixture(version: FhirVersion) -> Fixture {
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

    let engine = Arc::new(
        SubscriptionEngine::new(
            SubscriptionConfig {
                allow_private_endpoints: true, // receivers are on loopback
                ..Default::default()
            },
            "https://public.example/fhir".to_string(),
        )
        .with_status_store(Arc::clone(&backend) as Arc<dyn ResourceStorage>),
    );
    let topic = topic(version);
    engine
        .on_resource_event(ResourceEvent {
            tenant_id: TenantId::new(TENANT),
            fhir_version: version,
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
        .subscribe(Arc::new(SubscriptionWriteObserver::new(Arc::clone(
            &engine,
        ))));
    let app = helios_rest::routing::fhir_routes::create_routes(state);
    Fixture {
        server: TestServer::new(app).unwrap(),
        engine,
        version,
    }
}

async fn receiver(status: u16) -> MockServer {
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(status))
        .mount(&hook)
        .await;
    hook
}

async fn requests(hook: &MockServer) -> usize {
    hook.received_requests().await.unwrap_or_default().len()
}

fn hook_url(hook: &MockServer) -> String {
    format!("{}/hook", hook.uri())
}

impl Fixture {
    async fn post(&self, path: &str, body: Value) -> TestResponse {
        self.server
            .post(path)
            .add_header(header::CONTENT_TYPE, mime(self.version))
            .bytes(body.to_string().into())
            .await
    }

    async fn put(&self, id: &str, body: Value) -> TestResponse {
        self.server
            .put(&format!("/Subscription/{id}"))
            .add_header(header::CONTENT_TYPE, mime(self.version))
            .bytes(with_id(body, id).to_string().into())
            .await
    }

    async fn json_patch(&self, id: &str, patch: Value) -> TestResponse {
        self.server
            .patch(&format!("/Subscription/{id}"))
            .add_header(header::ACCEPT, mime(self.version))
            .add_header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json-patch+json"),
            )
            .bytes(patch.to_string().into())
            .await
    }

    async fn stored(&self, path: &str) -> Value {
        let response = self.server.get(path).await;
        response.assert_status_ok();
        response.json()
    }

    fn engine_status(&self, id: &str) -> Option<SubscriptionStatusCode> {
        self.engine
            .manager()
            .get_subscription(TENANT, id)
            .map(|s| s.status)
    }

    /// Waits until the stored Subscription reads `status`.
    async fn wait_for_stored(&self, id: &str, status: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let stored = self.stored(&format!("/Subscription/{id}")).await;
            if stored["status"] == status {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Subscription/{id} never became {status}: {stored}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Creates `id` through the handshake and waits until it is active.
    async fn active(&self, id: &str, hook: &MockServer) {
        let response = self
            .put(id, subscription(self.version, "active", &hook_url(hook)))
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::CREATED,
            "{}",
            response.text()
        );
        assert_eq!(response.json::<Value>()["status"], "requested");
        self.wait_for_stored(id, "active").await;
    }
}

fn status_of(response: &TestResponse) -> Value {
    response.json::<Value>()["status"].clone()
}

/// The id a bundle entry's `response.location` names.
fn location_id(entry: &Value) -> String {
    let location = entry["response"]["location"].as_str().unwrap();
    let (_, rest) = location.split_once("Subscription/").unwrap();
    rest.split('/').next().unwrap().to_string()
}

async fn a_created_active_subscription_is_requested_until_the_handshake(version: FhirVersion) {
    let fixture = fixture(version).await;
    let hook = receiver(200).await;

    let response = fixture
        .post(
            "/Subscription",
            subscription(version, "active", &hook_url(&hook)),
        )
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::CREATED,
        "{}",
        response.text()
    );
    assert_eq!(status_of(&response), "requested");
    let id = response.json::<Value>()["id"].as_str().unwrap().to_string();

    fixture.wait_for_stored(&id, "active").await;
    assert_eq!(
        fixture.engine_status(&id),
        Some(SubscriptionStatusCode::Active)
    );
    assert_eq!(requests(&hook).await, 1, "one handshake");
}

async fn a_failed_handshake_never_activates(version: FhirVersion) {
    let fixture = fixture(version).await;
    let hook = receiver(404).await;

    let response = fixture
        .put("refused", subscription(version, "active", &hook_url(&hook)))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::CREATED,
        "{}",
        response.text()
    );
    assert_eq!(status_of(&response), "requested");

    fixture.wait_for_stored("refused", "error").await;
    assert_eq!(
        fixture.engine_status("refused"),
        Some(SubscriptionStatusCode::Error)
    );
    assert_eq!(requests(&hook).await, 1, "only the handshake was sent");
}

async fn an_update_that_keeps_the_channel_stays_active(version: FhirVersion) {
    let fixture = fixture(version).await;
    let hook = receiver(200).await;
    fixture.active("kept", &hook).await;

    let mut update = subscription(version, "active", &hook_url(&hook));
    update["reason"] = json!("renamed");
    let response = fixture.put("kept", update).await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert_eq!(status_of(&response), "active");
    assert_eq!(
        fixture.engine_status("kept"),
        Some(SubscriptionStatusCode::Active)
    );

    let response = fixture
        .json_patch(
            "kept",
            json!([{"op": "replace", "path": "/reason", "value": "patched"}]),
        )
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert_eq!(status_of(&response), "active");

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(requests(&hook).await, 1, "no second handshake");
}

async fn an_endpoint_change_is_requested_and_handshaken(version: FhirVersion) {
    let fixture = fixture(version).await;
    let first = receiver(200).await;
    let second = receiver(200).await;
    let third = receiver(200).await;
    fixture.active("moved", &first).await;

    let response = fixture
        .put("moved", subscription(version, "active", &hook_url(&second)))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert_eq!(status_of(&response), "requested");
    fixture.wait_for_stored("moved", "active").await;
    assert_eq!(requests(&second).await, 1, "handshake to the new endpoint");

    let response = fixture
        .json_patch(
            "moved",
            json!([{"op": "replace", "path": endpoint_pointer(version), "value": hook_url(&third)}]),
        )
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert_eq!(status_of(&response), "requested");
    fixture.wait_for_stored("moved", "active").await;
    assert_eq!(
        requests(&third).await,
        1,
        "handshake to the patched endpoint"
    );
}

async fn bundle_entries_follow_the_same_rule(version: FhirVersion) {
    let fixture = fixture(version).await;
    let hook = receiver(200).await;

    for kind in ["batch", "transaction"] {
        let bundle = json!({"resourceType": "Bundle", "type": kind, "entry": [{
            "request": {"method": "POST", "url": "Subscription"},
            "resource": subscription(version, "active", &hook_url(&hook))
        }]});
        let response = fixture.post("/", bundle).await;
        assert_eq!(
            response.status_code(),
            StatusCode::OK,
            "{}",
            response.text()
        );
        let id = location_id(&response.json::<Value>()["entry"][0]);
        let first = fixture
            .stored(&format!("/Subscription/{id}/_history/1"))
            .await;
        assert_eq!(first["status"], "requested", "{kind}: {first}");
        fixture.wait_for_stored(&id, "active").await;
    }

    // A transaction PATCH that re-arms a Subscription the client turned off.
    let response = fixture
        .put("rearmed", subscription(version, "off", &hook_url(&hook)))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::CREATED,
        "{}",
        response.text()
    );
    let bundle = json!({"resourceType": "Bundle", "type": "transaction", "entry": [{
        "request": {"method": "PATCH", "url": "Subscription/rearmed"},
        "resource": {"resourceType": "Parameters", "parameter": [{"name": "operation", "part": [
            {"name": "type", "valueCode": "replace"},
            {"name": "path", "valueString": "Subscription.status"},
            {"name": "value", "valueCode": "active"}
        ]}]}
    }]});
    let response = fixture.post("/", bundle).await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    let patched = fixture.stored("/Subscription/rearmed/_history/2").await;
    assert_eq!(patched["status"], "requested", "{patched}");
    fixture.wait_for_stored("rearmed", "active").await;
}

macro_rules! for_version {
    ($version:expr, $module:ident) => {
        mod $module {
            use super::*;

            #[tokio::test]
            async fn a_created_active_subscription_is_requested_until_the_handshake() {
                super::a_created_active_subscription_is_requested_until_the_handshake($version)
                    .await;
            }

            #[tokio::test]
            async fn a_failed_handshake_never_activates() {
                super::a_failed_handshake_never_activates($version).await;
            }

            #[tokio::test]
            async fn an_update_that_keeps_the_channel_stays_active() {
                super::an_update_that_keeps_the_channel_stays_active($version).await;
            }

            #[tokio::test]
            async fn an_endpoint_change_is_requested_and_handshaken() {
                super::an_endpoint_change_is_requested_and_handshaken($version).await;
            }

            #[tokio::test]
            async fn bundle_entries_follow_the_same_rule() {
                super::bundle_entries_follow_the_same_rule($version).await;
            }
        }
    };
}

#[cfg(feature = "R4")]
for_version!(FhirVersion::R4, r4);

#[cfg(feature = "R5")]
for_version!(FhirVersion::R5, r5);
