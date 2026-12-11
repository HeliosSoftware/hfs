//! A WebSocket bind past `HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT` or
//! `HFS_SUBSCRIPTION_WS_MAX_CLIENTS` is refused at the bind with a `1008`
//! close frame whose reason names the limit, rather than accepted (#3444).
#![cfg(feature = "subscriptions")]

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::{SinkExt, StreamExt};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::tenant::TenantId;
use helios_rest::{AppState, ServerConfig};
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

/// Serves the FHIR routes with a subscription engine on a loopback port.
async fn serve(config: SubscriptionConfig) -> (std::net::SocketAddr, Arc<SubscriptionEngine>) {
    let backend = Arc::new(SqliteBackend::in_memory().expect("in-memory sqlite"));
    backend.init_schema().expect("init schema");
    let config = SubscriptionConfig {
        supported_channel_types: vec!["websocket".to_string()],
        ..config
    };
    let engine = Arc::new(SubscriptionEngine::new(
        config,
        "http://localhost".to_string(),
    ));
    let state = AppState::new(backend, ServerConfig::for_testing())
        .with_subscription_engine(Arc::clone(&engine));
    let app = helios_rest::routing::fhir_routes::create_routes(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (addr, engine)
}

fn event(resource_type: &str, id: &str, resource: Value) -> ResourceEvent {
    ResourceEvent {
        tenant_id: TenantId::new(TENANT_ID),
        fhir_version: FhirVersion::default(),
        resource_type: resource_type.to_string(),
        resource_id: id.to_string(),
        version_id: "1".to_string(),
        event_type: ResourceEventType::Create,
        resource: Some(resource),
        previous_resource: None,
        timestamp: Utc::now(),
    }
}

/// Registers a topic and a websocket Subscription on it (R4 backport shapes,
/// the default FHIR version).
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

/// Connects and sends a bind message with a fresh binding token.
async fn bind(addr: std::net::SocketAddr, engine: &SubscriptionEngine) -> Client {
    let token = engine
        .ws_token_manager()
        .generate_token(TENANT_ID, SUBSCRIPTION_ID)
        .expect("a binding token is issued")
        .0;
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/subscriptions/bind"))
            .await
            .expect("upgrade");
    socket
        .send(Message::Text(format!("bind-with-token {token}").into()))
        .await
        .expect("send bind message");
    socket
}

/// The first frame the server sends after the bind: the handshake
/// notification for an accepted bind, a close frame for a refused one.
async fn first_frame(socket: &mut Client) -> Message {
    tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("the server answers the bind")
        .expect("the connection is open")
        .expect("a frame")
}

fn close_of(frame: &Message) -> Option<(u16, String)> {
    match frame {
        Message::Close(Some(close)) => Some((close.code.into(), close.reason.to_string())),
        _ => None,
    }
}

#[tokio::test]
async fn a_bind_past_the_tenant_client_limit_is_closed_naming_the_limit() {
    let (addr, engine) = serve(SubscriptionConfig {
        ws_max_clients_per_tenant: Some(1),
        ..Default::default()
    })
    .await;
    register_subscription(&engine).await;

    let mut first = bind(addr, &engine).await;
    let handshake = first_frame(&mut first).await;
    assert!(
        matches!(handshake, Message::Text(_)),
        "the first bind is accepted, got {handshake:?}"
    );

    let mut second = bind(addr, &engine).await;
    let refused = first_frame(&mut second).await;
    assert_eq!(
        close_of(&refused),
        Some((1008, "too-many-clients-per-tenant".to_string())),
        "got {refused:?}"
    );
    assert_eq!(
        engine.ws_manager().client_count(TENANT_ID, SUBSCRIPTION_ID),
        1
    );
}

#[tokio::test]
async fn a_bind_past_the_server_client_limit_is_closed_naming_the_limit() {
    let (addr, engine) = serve(SubscriptionConfig {
        ws_max_clients: Some(1),
        ..Default::default()
    })
    .await;
    register_subscription(&engine).await;

    let mut first = bind(addr, &engine).await;
    let handshake = first_frame(&mut first).await;
    assert!(
        matches!(handshake, Message::Text(_)),
        "the first bind is accepted, got {handshake:?}"
    );

    let mut second = bind(addr, &engine).await;
    let refused = first_frame(&mut second).await;
    assert_eq!(
        close_of(&refused),
        Some((1008, "too-many-clients-on-server".to_string())),
        "got {refused:?}"
    );
    assert_eq!(engine.ws_manager().bound_clients(), 1);
}
