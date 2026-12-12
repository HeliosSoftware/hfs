//! The limits of a `/ws/subscriptions/bind` connection and the close frame
//! that names the one it ran into: `bind-timeout` for a connection that does
//! not bind, `client-too-slow` for a bound client that does not accept a frame
//! in time, stays behind, or lets its notification queue overflow. A peer that does not read
//! the close frame either is dropped without it, unless the OS makes room for
//! the close frame anyway (Windows enlarges a full send buffer).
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

/// How long the server tries to send a close frame.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Close code and reason of the frame that ended a connection.
type Closed = Option<(u16, String)>;

fn policy_violation(reason: &str) -> Closed {
    Some((1008, reason.to_string()))
}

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

async fn connect(addr: std::net::SocketAddr) -> Client {
    let (socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/subscriptions/bind"))
            .await
            .expect("upgrade");
    socket
}

/// Reads until the server ends the connection and returns how many
/// notifications arrived before that, and the code and reason of its close
/// frame, or `None` if it ended without one.
async fn read_to_end(socket: &mut Client) -> (usize, Closed) {
    read_slowly_to_end(socket, Duration::ZERO).await
}

/// Like [`read_to_end`], waiting `pause` after each notification.
async fn read_slowly_to_end(socket: &mut Client, pause: Duration) -> (usize, Closed) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut notifications = 0;
        while let Some(frame) = socket.next().await {
            match frame {
                Ok(Message::Close(Some(close))) => {
                    return (
                        notifications,
                        Some((close.code.into(), close.reason.to_string())),
                    );
                }
                Ok(Message::Close(None)) | Err(_) => break,
                Ok(Message::Text(_)) => {
                    notifications += 1;
                    tokio::time::sleep(pause).await;
                }
                Ok(_) => {}
            }
        }
        (notifications, None)
    })
    .await
    .expect("the server ends the connection")
}

fn event(
    resource_type: &str,
    id: &str,
    event_type: ResourceEventType,
    resource: Option<Value>,
) -> ResourceEvent {
    ResourceEvent {
        tenant_id: TenantId::new(TENANT_ID),
        fhir_version: FhirVersion::default(),
        resource_type: resource_type.to_string(),
        resource_id: id.to_string(),
        version_id: "1".to_string(),
        event_type,
        resource,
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
            ResourceEventType::Create,
            Some(json!({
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
            })),
        ))
        .await;
    engine
        .on_resource_event(event(
            "Subscription",
            SUBSCRIPTION_ID,
            ResourceEventType::Create,
            Some(json!({
                "resourceType": "Subscription",
                "id": SUBSCRIPTION_ID,
                "status": "requested",
                "criteria": TOPIC_URL,
                "channel": {
                    "type": "websocket",
                    "payload": "application/fhir+json"
                }
            })),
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
    let mut socket = connect(addr).await;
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

/// Queues `count` notifications of about `size` bytes for the bound client.
fn notify(engine: &SubscriptionEngine, count: usize, size: usize) {
    let notification = json!({"resourceType": "Bundle", "padding": "x".repeat(size)});
    for _ in 0..count {
        engine
            .ws_manager()
            .send_to_subscription(TENANT_ID, SUBSCRIPTION_ID, &notification);
    }
}

/// Binds a client that does not read, sends it more than the socket buffers
/// hold, and returns once the server has given up on it.
async fn stalled_client(addr: std::net::SocketAddr, engine: &SubscriptionEngine) -> Client {
    let socket = bound_client(addr, engine).await;
    notify(engine, 6, 8 * 1024 * 1024);
    tokio::time::timeout(Duration::from_secs(20), async {
        while engine.ws_manager().client_count(TENANT_ID, SUBSCRIPTION_ID) != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stalled client is removed from the manager");
    socket
}

fn short_send_timeout() -> SubscriptionConfig {
    SubscriptionConfig {
        ws_send_timeout: Duration::from_millis(500),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_connection_that_does_not_bind_in_time_is_closed() {
    let (addr, _engine) = serve(SubscriptionConfig {
        ws_bind_timeout: Duration::from_millis(200),
        ..Default::default()
    })
    .await;
    let mut socket = connect(addr).await;

    assert_eq!(
        read_to_end(&mut socket).await,
        (0, policy_violation("bind-timeout"))
    );
}

#[tokio::test]
async fn a_stalled_client_that_reads_again_is_told_it_was_too_slow() {
    let (addr, engine) = serve(short_send_timeout()).await;
    let mut socket = stalled_client(addr, &engine).await;

    let (notifications, closed) = read_to_end(&mut socket).await;
    assert_eq!(closed, policy_violation("client-too-slow"));
    assert!(
        notifications < 6,
        "the queued notifications are not delivered, got {notifications}"
    );
}

#[tokio::test]
async fn a_stalled_client_that_never_reads_does_not_hold_the_close_frame() {
    let (addr, engine) = serve(short_send_timeout()).await;
    let mut socket = stalled_client(addr, &engine).await;

    tokio::time::sleep(CLOSE_TIMEOUT + Duration::from_secs(2)).await;

    // `read_to_end` panics unless the connection ends.
    let (_, closed) = read_to_end(&mut socket).await;
    assert!(
        close_frame_held_back(&closed),
        "the server gave up on the close frame and dropped the connection, got {closed:?}"
    );
}

/// Whether the close frame of a client that never read was held back.
///
/// When a send stalls, a partly sent frame of at most `MAX_FRAME_PAYLOAD_BYTES`
/// is left ahead of the close frame. Linux does not enlarge a full send buffer,
/// so the close frame never fits and the connection ends without it. Windows
/// enlarges the send buffer of a connection with data waiting, so the rest of
/// that frame and the close frame can still go out within `CLOSE_TIMEOUT`.
/// There the client may read the close frame, and the test can only check
/// that the connection ended.
fn close_frame_held_back(closed: &Closed) -> bool {
    if cfg!(windows) {
        closed.is_none() || *closed == policy_violation("client-too-slow")
    } else {
        closed.is_none()
    }
}

#[tokio::test]
async fn a_client_whose_queue_overflows_is_told_it_was_too_slow() {
    let (addr, engine) = serve(SubscriptionConfig {
        ws_client_queue_capacity: 2,
        ..Default::default()
    })
    .await;
    let mut socket = bound_client(addr, &engine).await;

    notify(&engine, 3, 16);

    assert_eq!(
        read_to_end(&mut socket).await,
        (0, policy_violation("client-too-slow"))
    );
    assert_eq!(
        engine.ws_manager().client_count(TENANT_ID, SUBSCRIPTION_ID),
        0
    );
}

/// Reads one notification every 100 ms, each well inside the send deadline,
/// and never has more than 24 of the 256 allowed waiting.
#[tokio::test]
async fn a_slow_reader_that_stays_under_the_queue_capacity_is_closed() {
    let (addr, engine) = serve(SubscriptionConfig {
        ws_delivery_timeout: Duration::from_millis(500),
        ..Default::default()
    })
    .await;
    let mut socket = bound_client(addr, &engine).await;

    notify(&engine, 24, 4 * 1024 * 1024);

    let (notifications, closed) = read_slowly_to_end(&mut socket, Duration::from_millis(100)).await;
    assert_eq!(closed, policy_violation("client-too-slow"));
    assert!(
        notifications < 24,
        "the queued notifications are not all delivered, got {notifications}"
    );
    assert_eq!(
        engine.ws_manager().client_count(TENANT_ID, SUBSCRIPTION_ID),
        0
    );
}

/// The delivery deadline counts from each notification, not from the bind or
/// from the first one.
#[tokio::test]
async fn a_client_that_keeps_up_outlives_the_delivery_deadline() {
    let (addr, engine) = serve(SubscriptionConfig {
        ws_delivery_timeout: Duration::from_secs(1),
        ..Default::default()
    })
    .await;
    let mut socket = bound_client(addr, &engine).await;

    for i in 0..20 {
        notify(&engine, 1, 16);
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("the notification arrives");
        assert!(
            matches!(frame, Some(Ok(Message::Text(_)))),
            "notification {i} is delivered, got {frame:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        engine.ws_manager().client_count(TENANT_ID, SUBSCRIPTION_ID),
        1
    );
}

#[tokio::test]
async fn a_deleted_subscription_does_not_call_its_client_too_slow() {
    let (addr, engine) = serve(SubscriptionConfig::default()).await;
    let mut socket = bound_client(addr, &engine).await;

    engine
        .on_resource_event(event(
            "Subscription",
            SUBSCRIPTION_ID,
            ResourceEventType::Delete,
            None,
        ))
        .await;

    assert_eq!(read_to_end(&mut socket).await, (0, None));
}

/// When the byte budget is full, the client with the longest backlog is told
/// it was too slow; a client of the subscription whose notification did not
/// fit is dropped without being called slow.
#[tokio::test]
async fn a_client_dropped_for_the_byte_budget_is_told_it_was_too_slow() {
    const OTHER_SUBSCRIPTION_ID: &str = "sub-ws-2";
    let notification = json!({"resourceType": "Bundle", "padding": "x".repeat(1024)});
    let size = serde_json::to_vec(&notification).expect("serialize").len();
    let (addr, engine) = serve(SubscriptionConfig {
        ws_max_queued_bytes: size * 4,
        ..Default::default()
    })
    .await;
    let mut lagging = bound_client(addr, &engine).await;

    engine
        .on_resource_event(event(
            "Subscription",
            OTHER_SUBSCRIPTION_ID,
            ResourceEventType::Create,
            Some(json!({
                "resourceType": "Subscription",
                "id": OTHER_SUBSCRIPTION_ID,
                "status": "requested",
                "criteria": TOPIC_URL,
                "channel": {
                    "type": "websocket",
                    "payload": "application/fhir+json"
                }
            })),
        ))
        .await;
    let token = engine
        .ws_token_manager()
        .generate_token(TENANT_ID, OTHER_SUBSCRIPTION_ID)
        .expect("a binding token is issued")
        .0;
    let mut reader = connect(addr).await;
    reader
        .send(Message::Text(format!("bind-with-token {token}").into()))
        .await
        .expect("send bind message");
    let handshake = tokio::time::timeout(Duration::from_secs(5), reader.next())
        .await
        .expect("handshake arrives");
    assert!(matches!(handshake, Some(Ok(Message::Text(_)))));

    // No await between these sends, so neither handler runs: two
    // notifications fill the tenant's share of the budget (half of it by
    // default) in the first client's queue, and the third, for the other
    // subscription, does not fit.
    let manager = engine.ws_manager();
    for _ in 0..2 {
        assert_eq!(
            manager.send_to_subscription(TENANT_ID, SUBSCRIPTION_ID, &notification),
            1
        );
    }
    assert_eq!(
        manager.send_to_subscription(TENANT_ID, OTHER_SUBSCRIPTION_ID, &notification),
        0
    );

    assert_eq!(
        read_to_end(&mut lagging).await,
        (0, policy_violation("client-too-slow"))
    );
    assert_eq!(read_to_end(&mut reader).await, (0, None));
}
