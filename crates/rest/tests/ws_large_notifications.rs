//! A large notification on a `/ws/subscriptions/bind` connection is sent as one
//! fragmented text message, so that no frame, and so no connection's write
//! buffer, is larger than 64 KiB.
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
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The tenant `ServerConfig::for_testing()` resolves requests to.
const TENANT_ID: &str = "test-tenant";
const TOPIC_URL: &str = "http://example.org/topic/encounter-create";
const SUBSCRIPTION_ID: &str = "sub-ws-1";

const MAX_FRAME_PAYLOAD_BYTES: usize = 64 * 1024;

const TEXT: u8 = 1;
const CONTINUATION: u8 = 0;

/// Serves the FHIR routes with a subscription engine on a loopback port.
async fn serve() -> (std::net::SocketAddr, Arc<SubscriptionEngine>) {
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

/// Connects, binds and reads the handshake notification.
async fn bound_client(addr: std::net::SocketAddr, engine: &SubscriptionEngine) -> Client {
    let token = binding_token(engine).await;
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/subscriptions/bind"))
            .await
            .expect("upgrade");
    socket
        .send(Message::Text(format!("bind-with-token {token}").into()))
        .await
        .expect("send bind message");
    let handshake = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("handshake arrives");
    assert!(
        matches!(handshake, Some(Ok(Message::Text(_)))),
        "the bind is accepted and answered with the handshake notification, got {handshake:?}"
    );
    socket
}

/// A notification with two runs of `characters` two-byte characters. One run
/// starts at an even offset and the other at an odd one, so a frame boundary at
/// an even offset falls inside a character of one of them.
fn notification(characters: usize) -> Value {
    json!({
        "resourceType": "Bundle",
        "first": "\u{e9}".repeat(characters),
        "second": format!("x{}", "\u{e9}".repeat(characters)),
    })
}

fn notify(engine: &SubscriptionEngine, notification: &Value) {
    assert_eq!(
        engine
            .ws_manager()
            .send_to_subscription(TENANT_ID, SUBSCRIPTION_ID, notification),
        1
    );
}

/// One frame as it was on the wire.
struct WireFrame {
    opcode: u8,
    is_final: bool,
    payload: Vec<u8>,
}

/// Reads one frame off the connection, below the WebSocket layer of the
/// client. Nothing may be buffered in that layer.
async fn read_frame(socket: &mut Client) -> WireFrame {
    let stream = socket.get_mut();
    let first = stream.read_u8().await.expect("frame header");
    let length = stream.read_u8().await.expect("frame length");
    assert_eq!(length & 0x80, 0, "a server frame is not masked");
    let length = match length {
        126 => u64::from(stream.read_u16().await.expect("16-bit length")),
        127 => stream.read_u64().await.expect("64-bit length"),
        short => u64::from(short),
    };
    let length = usize::try_from(length).expect("frame length");
    assert!(
        length <= MAX_FRAME_PAYLOAD_BYTES,
        "a frame of {length} bytes"
    );
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await.expect("payload");
    WireFrame {
        opcode: first & 0x0f,
        is_final: first & 0x80 != 0,
        payload,
    }
}

#[tokio::test]
async fn a_large_notification_is_sent_in_frames_of_bounded_size() {
    let (addr, engine) = serve().await;
    let mut socket = bound_client(addr, &engine).await;

    let large = notification(512 * 1024);
    notify(&engine, &large);

    let mut frames = 0;
    let mut message = Vec::new();
    let mut splits_a_character = false;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(20), read_frame(&mut socket))
            .await
            .expect("the next frame arrives");
        let expected = if frames == 0 { TEXT } else { CONTINUATION };
        assert_eq!(frame.opcode, expected, "frame {frames}");
        splits_a_character |= std::str::from_utf8(&frame.payload).is_err();
        message.extend_from_slice(&frame.payload);
        frames += 1;
        if frame.is_final {
            break;
        }
    }
    assert!(frames > 1, "the notification is fragmented");
    assert!(splits_a_character, "frames end inside a character too");
    let received: Value = serde_json::from_slice(&message).expect("the frames make up the bundle");
    assert!(received == large);

    let small = json!({"resourceType": "Bundle"});
    notify(&engine, &small);
    let frame = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut socket))
        .await
        .expect("the small notification arrives");
    assert_eq!((frame.opcode, frame.is_final), (TEXT, true));
    let received: Value = serde_json::from_slice(&frame.payload).expect("a bundle");
    assert_eq!(received, small);
}

#[tokio::test]
async fn a_client_receives_a_large_notification_as_one_message() {
    let (addr, engine) = serve().await;
    let mut socket = bound_client(addr, &engine).await;

    for characters in [512 * 1024, 16, 1024 * 1024] {
        let sent = notification(characters);
        notify(&engine, &sent);
        let frame = tokio::time::timeout(Duration::from_secs(20), socket.next())
            .await
            .expect("the notification arrives");
        let Some(Ok(Message::Text(text))) = frame else {
            panic!("a notification is one text message");
        };
        let received: Value = serde_json::from_str(text.as_str()).expect("a bundle");
        assert!(received == sent, "{characters} characters");
    }
}
