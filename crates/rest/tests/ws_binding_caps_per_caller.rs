//! The binding-token and bound-client caps of a websocket Subscription are
//! per caller: one that uses up its own allowance keeps no other caller from
//! obtaining a token or binding a client.
//!
//! The routes are served without the authentication middleware; a layer puts
//! the `Principal` that middleware would have produced into the request
//! extensions, for the subject named in a test header.
#![cfg(all(feature = "subscriptions", feature = "R4"))]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum_test::TestServer;
use chrono::Utc;
use futures::{SinkExt, StreamExt};
use helios_auth::{Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::tenant::TenantId;
use helios_rest::{AppState, ServerConfig};
use helios_subscriptions::channels::ws_manager::MAX_CLIENTS_PER_REQUESTER;
use helios_subscriptions::channels::ws_token::MAX_PENDING_TOKENS_PER_REQUESTER;
use helios_subscriptions::{
    ResourceEvent, ResourceEventType, SubscriptionConfig, SubscriptionEngine,
};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The tenant `ServerConfig::for_testing()` resolves requests to.
const TENANT_ID: &str = "test-tenant";
const TOPIC_URL: &str = "http://example.org/topic/encounter-create";
const SUBSCRIPTION_ID: &str = "sub-ws-1";
const SUBJECT: HeaderName = HeaderName::from_static("x-test-subject");
const OWNER: &str = "owner";
const OTHER: &str = "other";

/// Makes the request the subject named in the `x-test-subject` header's, or
/// leaves it as with authentication disabled when there is none.
async fn authenticate(mut request: Request, next: Next) -> Response {
    let subject = request
        .headers()
        .get(SUBJECT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(subject) = subject {
        request.extensions_mut().insert(Principal {
            subject,
            issuer: "https://issuer.example".to_string(),
            scopes: ScopeSet::parse("user/Subscription.r user/Encounter.rs"),
            expires_at: Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        });
    }
    next.run(request).await
}

/// The FHIR routes with a subscription engine holding one websocket
/// Subscription (R4 backport shapes).
async fn app() -> Router {
    let backend = Arc::new(SqliteBackend::in_memory().expect("in-memory sqlite"));
    backend.init_schema().expect("init schema");
    let config = SubscriptionConfig {
        supported_channel_types: vec!["websocket".to_string()],
        ..Default::default()
    };
    let engine = Arc::new(SubscriptionEngine::new(
        config,
        "http://localhost".to_string(),
    ));
    register_subscription(&engine).await;
    let state =
        AppState::new(backend, ServerConfig::for_testing()).with_subscription_engine(engine);
    helios_rest::routing::fhir_routes::create_routes(state)
        .layer(axum::middleware::from_fn(authenticate))
}

fn event(resource_type: &str, id: &str, resource: Value) -> ResourceEvent {
    ResourceEvent {
        tenant_id: TenantId::new(TENANT_ID),
        fhir_version: FhirVersion::R4,
        resource_type: resource_type.to_string(),
        resource_id: id.to_string(),
        version_id: "1".to_string(),
        event_type: ResourceEventType::Create,
        resource: Some(resource),
        previous_resource: None,
        timestamp: Utc::now(),
    }
}

async fn register_subscription(engine: &SubscriptionEngine) {
    engine
        .on_resource_event(event(
            "Basic",
            "topic-1",
            json!({
                "resourceType": "Basic",
                "id": "topic-1",
                "code": {
                    "coding": [{
                        "system": "http://hl7.org/fhir/fhir-types",
                        "code": "SubscriptionTopic"
                    }]
                },
                "extension": [{
                    "url": "http://hl7.org/fhir/5.0/StructureDefinition/extension-SubscriptionTopic.url",
                    "valueUri": TOPIC_URL
                }, {
                    "url": "http://hl7.org/fhir/4.3/StructureDefinition/extension-SubscriptionTopic.resourceTrigger",
                    "extension": [{
                        "url": "resource",
                        "valueUri": "http://hl7.org/fhir/StructureDefinition/Encounter"
                    }, {
                        "url": "supportedInteraction",
                        "valueCode": "create"
                    }]
                }]
            }),
        ))
        .await;
    engine
        .on_resource_event(event(
            "Subscription",
            SUBSCRIPTION_ID,
            json!({
                "resourceType": "Subscription",
                "id": SUBSCRIPTION_ID,
                "status": "requested",
                "criteria": TOPIC_URL,
                "channel": {
                    "type": "websocket",
                    "payload": "application/fhir+json"
                }
            }),
        ))
        .await;
    assert!(
        engine
            .manager()
            .get_subscription(TENANT_ID, SUBSCRIPTION_ID)
            .is_some(),
        "the websocket Subscription is registered"
    );
}

/// Requests a binding token as `subject`, or without an identity.
async fn request_token(server: &TestServer, subject: Option<&'static str>) -> (StatusCode, Value) {
    let mut request = server.get(&format!(
        "/Subscription/{SUBSCRIPTION_ID}/$get-ws-binding-token"
    ));
    if let Some(subject) = subject {
        request = request.add_header(SUBJECT, HeaderValue::from_static(subject));
    }
    let response = request.await;
    (response.status_code(), response.json())
}

async fn token(server: &TestServer, subject: &'static str) -> String {
    let (status, body) = request_token(server, Some(subject)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["parameter"][0]["valueString"]
        .as_str()
        .expect("a token")
        .to_string()
}

/// Sends the bind message on a new connection and returns the connection with
/// the first frame that answers it.
async fn bind(addr: std::net::SocketAddr, token: &str) -> (Client, Message) {
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/subscriptions/bind"))
            .await
            .expect("upgrade");
    socket
        .send(Message::Text(format!("bind-with-token {token}").into()))
        .await
        .expect("send bind message");
    let answer = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("the bind is answered")
        .expect("the connection is open")
        .expect("a frame");
    (socket, answer)
}

#[tokio::test]
async fn a_caller_holding_every_token_it_may_does_not_refuse_another_caller() {
    let server = TestServer::new(app().await).expect("test server");

    for _ in 0..MAX_PENDING_TOKENS_PER_REQUESTER {
        token(&server, OTHER).await;
    }
    let (status, body) = request_token(&server, Some(OTHER)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");

    token(&server, OWNER).await;
}

#[tokio::test]
async fn callers_without_an_identity_share_one_allowance() {
    let server = TestServer::new(app().await).expect("test server");

    for _ in 0..MAX_PENDING_TOKENS_PER_REQUESTER {
        let (status, body) = request_token(&server, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = request_token(&server, None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

#[tokio::test]
async fn a_caller_binding_every_client_it_may_does_not_refuse_another_caller() {
    let app = app().await;
    let server = TestServer::new(app.clone()).expect("test server");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let mut held = Vec::new();
    for index in 0..MAX_CLIENTS_PER_REQUESTER {
        let (socket, answer) = bind(addr, &token(&server, OTHER).await).await;
        assert!(
            matches!(answer, Message::Text(_)),
            "client {index} is answered with the handshake, got {answer:?}"
        );
        held.push(socket);
    }

    let (_refused, answer) = bind(addr, &token(&server, OTHER).await).await;
    let Message::Close(Some(close)) = answer else {
        panic!("a client past the caller's cap is closed, got {answer:?}");
    };
    assert_eq!(u16::from(close.code), 1008);
    assert_eq!(close.reason.as_str(), "too-many-clients");

    let (_bound, answer) = bind(addr, &token(&server, OWNER).await).await;
    assert!(
        matches!(answer, Message::Text(_)),
        "another caller's client is bound, got {answer:?}"
    );
}
