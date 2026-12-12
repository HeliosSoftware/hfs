//! `$events` lists the resources a Subscription matched and
//! `$get-ws-binding-token` opens its notification stream, so both need,
//! besides the read grant on `Subscription`, the Search grant on every
//! resource type the Subscription's topic names. `$status` carries neither
//! identifiers nor content and stays on the read grant alone.
#![cfg(feature = "subscriptions")]

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use chrono::Utc;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::tenant::TenantId;
use helios_rest::{AppState, AuthMiddlewareState, ServerConfig};
use helios_subscriptions::{
    ResourceEvent, ResourceEventType, SubscriptionConfig, SubscriptionEngine,
};
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `ServerConfig::for_testing().default_tenant`.
const TENANT: &str = "test-tenant";
const TOPIC_URL: &str = "http://example.org/topics/encounter-start";

/// `user/Subscription.r`: may read Subscriptions and nothing else.
const SUBSCRIPTION_ONLY: &str = "subscription-only-token";
/// Adds `user/Encounter.r`: may read an Encounter by id but not search.
const ENCOUNTER_READ: &str = "encounter-read-token";
/// Adds `patient/Encounter.rs`: may search Encounters in one compartment.
const ENCOUNTER_PATIENT: &str = "encounter-patient-token";
/// Adds `user/Encounter.rs`: may search the type the topic triggers on.
const ENCOUNTER_SEARCH: &str = "encounter-search-token";

const REFUSED: [&str; 3] = [SUBSCRIPTION_ONLY, ENCOUNTER_READ, ENCOUNTER_PATIENT];

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let scopes = match authorization_header.strip_prefix("Bearer ") {
            Some(SUBSCRIPTION_ONLY) => "user/Subscription.r",
            Some(ENCOUNTER_READ) => "user/Subscription.r user/Encounter.r",
            Some(ENCOUNTER_PATIENT) => "user/Subscription.r patient/Encounter.rs",
            Some(ENCOUNTER_SEARCH) => "user/Subscription.r user/Encounter.rs",
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(scopes),
            expires_at: Utc::now() + chrono::Duration::minutes(5),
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

#[cfg(feature = "R4")]
fn backport(version: FhirVersion) -> bool {
    version == FhirVersion::R4
}

#[cfg(not(feature = "R4"))]
fn backport(_version: FhirVersion) -> bool {
    false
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

/// A Subscription on [`TOPIC_URL`]: a websocket one without an endpoint, a
/// rest-hook one with it.
fn subscription(version: FhirVersion, id: &str, endpoint: Option<&str>) -> Value {
    let channel_type = if endpoint.is_some() {
        "rest-hook"
    } else {
        "websocket"
    };
    let mut resource = if backport(version) {
        json!({
            "resourceType": "Subscription", "id": id, "status": "requested",
            "reason": "delivery read test", "criteria": TOPIC_URL,
            "channel": {"type": channel_type, "payload": "application/fhir+json"}
        })
    } else {
        json!({
            "resourceType": "Subscription", "id": id, "status": "requested",
            "topic": TOPIC_URL,
            "channelType": {
                "system": "http://terminology.hl7.org/CodeSystem/subscription-channel-type",
                "code": channel_type
            },
            "contentType": "application/fhir+json", "content": "id-only"
        })
    };
    if let Some(endpoint) = endpoint {
        if backport(version) {
            resource["channel"]["endpoint"] = json!(endpoint);
        } else {
            resource["endpoint"] = json!(endpoint);
        }
    }
    resource
}

fn event(version: FhirVersion, resource_type: &str, id: &str, resource: Value) -> ResourceEvent {
    ResourceEvent {
        tenant_id: TenantId::new(TENANT),
        fhir_version: version,
        resource_type: resource_type.to_string(),
        resource_id: id.to_string(),
        version_id: "1".to_string(),
        event_type: ResourceEventType::Create,
        resource: Some(resource),
        previous_resource: None,
        timestamp: Utc::now(),
    }
}

/// A server behind the authorization middleware whose engine holds the
/// rest-hook Subscription `hook-sub`, with one Encounter event, and the
/// websocket Subscription `ws-sub`, both on an Encounter topic.
async fn server(version: FhirVersion) -> (TestServer, MockServer) {
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hook)
        .await;

    let engine = Arc::new(SubscriptionEngine::new(
        SubscriptionConfig {
            allow_private_endpoints: true,
            supported_channel_types: vec!["rest-hook".to_string(), "websocket".to_string()],
            ..Default::default()
        },
        "https://public.example/fhir".to_string(),
    ));
    let topic_type = if backport(version) {
        "Basic"
    } else {
        "SubscriptionTopic"
    };
    let hook_url = format!("{}/hook", hook.uri());
    for (resource_type, id, resource) in [
        (topic_type, "topic-1", topic(version)),
        (
            "Subscription",
            "hook-sub",
            subscription(version, "hook-sub", Some(&hook_url)),
        ),
        (
            "Subscription",
            "ws-sub",
            subscription(version, "ws-sub", None),
        ),
        (
            "Encounter",
            "enc-1",
            json!({"resourceType": "Encounter", "id": "enc-1", "status": "in-progress"}),
        ),
    ] {
        engine
            .on_resource_event(event(version, resource_type, id, resource))
            .await;
    }
    for id in ["hook-sub", "ws-sub"] {
        assert!(
            engine.manager().get_subscription(TENANT, id).is_some(),
            "the engine did not register {id}"
        );
    }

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
    let state =
        AppState::new(backend, ServerConfig::for_testing()).with_subscription_engine(engine);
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
    let app = helios_rest::routing::fhir_routes::create_routes(state)
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            helios_rest::middleware::auth::authz_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            helios_rest::middleware::auth::auth_middleware,
        ));
    (TestServer::new(app).unwrap(), hook)
}

async fn get(server: &TestServer, token: &str, path: &str) -> TestResponse {
    server
        .get(path)
        .add_header(AUTHORIZATION, bearer(token))
        .await
}

fn assert_refused_for_encounter(response: TestResponse, context: &str) {
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{context}: {}",
        response.text()
    );
    let text = response.text();
    assert!(text.contains("Encounter"), "{context}: {text}");
}

async fn events_need_a_search_grant_on_the_topic_types(version: FhirVersion) {
    let (server, _hook) = server(version).await;

    for token in REFUSED {
        for path in [
            "/Subscription/hook-sub/$events",
            "/Subscription/hook-sub/$events?eventsSinceNumber=1&eventsUntilNumber=1",
            "/Subscription/hook-sub/$events?eventsSinceNumber=abc",
        ] {
            let refused = get(&server, token, path).await;
            assert_refused_for_encounter(refused, &format!("{token} {path}"));
        }
    }

    let granted = get(&server, ENCOUNTER_SEARCH, "/Subscription/hook-sub/$events").await;
    assert_eq!(granted.status_code(), StatusCode::OK, "{}", granted.text());
    let bundle: Value = granted.json();
    let focus: Vec<&str> = bundle["entry"].as_array().unwrap()[1..]
        .iter()
        .map(|entry| entry["request"]["url"].as_str().unwrap())
        .collect();
    assert_eq!(focus, ["Encounter/enc-1"]);
}

async fn a_binding_token_needs_a_search_grant_on_the_topic_types(version: FhirVersion) {
    let (server, _hook) = server(version).await;
    let path = "/Subscription/ws-sub/$get-ws-binding-token";

    // More refusals than a Subscription may hold unused tokens: a refused
    // request must not mint one.
    for round in 0..8 {
        for token in REFUSED {
            let refused = get(&server, token, path).await;
            assert_refused_for_encounter(refused, &format!("{token} round {round}"));
        }
    }

    let granted = get(&server, ENCOUNTER_SEARCH, path).await;
    assert_eq!(granted.status_code(), StatusCode::OK, "{}", granted.text());
    let parameters: Value = granted.json();
    let token = parameters["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .find(|parameter| parameter["name"] == "token")
        .and_then(|parameter| parameter["valueString"].as_str())
        .unwrap_or_default();
    assert!(!token.is_empty(), "{parameters}");
}

async fn status_stays_on_the_subscription_read_grant(version: FhirVersion) {
    let (server, _hook) = server(version).await;

    for token in [SUBSCRIPTION_ONLY, ENCOUNTER_SEARCH] {
        for id in ["hook-sub", "ws-sub"] {
            let status = get(&server, token, &format!("/Subscription/{id}/$status")).await;
            assert_eq!(
                status.status_code(),
                StatusCode::OK,
                "{token} {id}: {}",
                status.text()
            );
        }
    }
}

async fn an_unknown_subscription_is_still_not_found(version: FhirVersion) {
    let (server, _hook) = server(version).await;

    for token in [SUBSCRIPTION_ONLY, ENCOUNTER_SEARCH] {
        for op in ["$events", "$get-ws-binding-token"] {
            let missing = get(&server, token, &format!("/Subscription/absent/{op}")).await;
            assert_eq!(
                missing.status_code(),
                StatusCode::NOT_FOUND,
                "{token} {op}: {}",
                missing.text()
            );
        }
    }
}

macro_rules! for_version {
    ($version:expr, $module:ident) => {
        mod $module {
            use super::*;

            #[tokio::test]
            async fn events_need_a_search_grant_on_the_topic_types() {
                super::events_need_a_search_grant_on_the_topic_types($version).await;
            }

            #[tokio::test]
            async fn a_binding_token_needs_a_search_grant_on_the_topic_types() {
                super::a_binding_token_needs_a_search_grant_on_the_topic_types($version).await;
            }

            #[tokio::test]
            async fn status_stays_on_the_subscription_read_grant() {
                super::status_stays_on_the_subscription_read_grant($version).await;
            }

            #[tokio::test]
            async fn an_unknown_subscription_is_still_not_found() {
                super::an_unknown_subscription_is_still_not_found($version).await;
            }
        }
    };
}

#[cfg(feature = "R4")]
for_version!(FhirVersion::R4, r4);

#[cfg(feature = "R5")]
for_version!(FhirVersion::R5, r5);
