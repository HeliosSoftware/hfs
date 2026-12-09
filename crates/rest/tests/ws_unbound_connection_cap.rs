//! `/ws/subscriptions/bind` upgrades a connection before it has shown a
//! binding token, so the connections waiting to bind are limited in number.
//! An upgrade past the limit is refused with `503` and `Retry-After`, and a
//! slot is given back when its connection binds, is refused, or closes.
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
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The tenant `ServerConfig::for_testing()` resolves requests to.
const TENANT_ID: &str = "test-tenant";
const TOPIC_URL: &str = "http://example.org/topic/encounter-create";
const SUBSCRIPTION_ID: &str = "sub-ws-1";

/// Serves the FHIR routes with a subscription engine that lets `limit`
/// connections wait to bind.
async fn serve(limit: usize) -> (std::net::SocketAddr, Arc<SubscriptionEngine>) {
    let backend = Arc::new(SqliteBackend::in_memory().expect("in-memory sqlite"));
    backend.init_schema().expect("init schema");
    let config = SubscriptionConfig {
        supported_channel_types: vec!["websocket".to_string()],
        ws_max_unbound_connections: limit,
        ..Default::default()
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

async fn try_connect(addr: std::net::SocketAddr) -> Result<Client, Error> {
    tokio_tungstenite::connect_async(format!("ws://{addr}/ws/subscriptions/bind"))
        .await
        .map(|(socket, _)| socket)
}

async fn connect(addr: std::net::SocketAddr) -> Client {
    try_connect(addr).await.expect("upgrade")
}

/// Asserts that an upgrade is refused with `503` and a `Retry-After`.
async fn assert_refused(addr: std::net::SocketAddr) {
    match try_connect(addr).await {
        Err(Error::Http(response)) => {
            assert_eq!(response.status().as_u16(), 503);
            let retry_after = response
                .headers()
                .get("retry-after")
                .expect("the refusal carries Retry-After")
                .to_str()
                .expect("Retry-After is text");
            assert!(
                retry_after.parse::<u64>().is_ok(),
                "Retry-After is delta-seconds, got {retry_after:?}"
            );
        }
        Err(other) => panic!("the upgrade is refused with an HTTP status, got {other:?}"),
        Ok(_) => panic!("the upgrade is refused while every slot is held"),
    }
}

/// Connects once a slot is free. The server gives a slot back just after it
/// stops waiting for the bind message, which the client cannot observe.
async fn connect_once_a_slot_is_free(addr: std::net::SocketAddr) -> Client {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match try_connect(addr).await {
                Ok(socket) => return socket,
                Err(Error::Http(response)) if response.status().as_u16() == 503 => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(other) => panic!("unexpected upgrade failure: {other:?}"),
            }
        }
    })
    .await
    .expect("a slot is given back")
}

/// Reads until the server closes the connection and returns the code and
/// reason of its close frame.
async fn closed(socket: &mut Client) -> Option<(u16, String)> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = socket.next().await {
            match frame {
                Ok(Message::Close(Some(close))) => {
                    return Some((close.code.into(), close.reason.to_string()));
                }
                Ok(Message::Close(None)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
        None
    })
    .await
    .expect("the server ends the connection")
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
/// the default FHIR version) and returns a binding token for the Subscription.
async fn binding_token(engine: &SubscriptionEngine) -> String {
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
    engine
        .ws_token_manager()
        .generate_token(TENANT_ID, SUBSCRIPTION_ID)
        .expect("a binding token is issued")
        .0
}

#[tokio::test]
async fn an_upgrade_past_the_limit_is_refused_until_a_waiting_connection_closes() {
    let (addr, _engine) = serve(2).await;

    let mut first = connect(addr).await;
    let _second = connect(addr).await;
    assert_refused(addr).await;
    assert_refused(addr).await;

    first.close(None).await.expect("close the first connection");
    let _third = connect_once_a_slot_is_free(addr).await;
    assert_refused(addr).await;
}

#[tokio::test]
async fn a_bound_client_does_not_hold_a_slot() {
    let (addr, engine) = serve(1).await;
    let token = binding_token(&engine).await;

    let mut bound = connect(addr).await;
    assert_refused(addr).await;
    bound
        .send(Message::Text(format!("bind-with-token {token}").into()))
        .await
        .expect("send bind message");
    let handshake = tokio::time::timeout(Duration::from_secs(5), bound.next())
        .await
        .expect("handshake arrives");
    assert!(
        matches!(handshake, Some(Ok(Message::Text(_)))),
        "the bind is accepted and answered with the handshake notification, got {handshake:?}"
    );

    let _waiting = connect(addr).await;
    assert_eq!(
        engine.ws_manager().client_count(TENANT_ID, SUBSCRIPTION_ID),
        1,
        "the bound client stays connected"
    );
    assert_refused(addr).await;
}

#[tokio::test]
async fn a_refused_bind_message_gives_the_slot_back() {
    let (addr, _engine) = serve(1).await;

    let mut socket = connect(addr).await;
    socket
        .send(Message::Text("hello".into()))
        .await
        .expect("send a message that is not a bind");
    assert_eq!(
        closed(&mut socket).await,
        Some((1008, "expected-bind-with-token".to_string()))
    );

    let _next = connect_once_a_slot_is_free(addr).await;
}
