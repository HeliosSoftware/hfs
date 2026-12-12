//! `/ws/subscriptions/bind` upgrades a connection before it has shown a
//! binding token, so the connections waiting to bind are limited in number.
//! An upgrade past the limit is refused with `503` and `Retry-After`, and a
//! slot is given back when its connection binds, is refused, or closes.
//!
//! One peer address holds at most half of the slots, and so does one tenant
//! when the request is authenticated, so neither keeps the others from
//! binding (#3641).
//!
//! Every test connection comes from the loopback address. The server trusts
//! it as a proxy, so the peer of a connection is the address in its
//! `X-Forwarded-For` header. The routes are served without the authentication
//! middleware; a layer puts the `Principal` that middleware would have
//! produced into the request extensions, for the tenant named in a test
//! header.
#![cfg(feature = "subscriptions")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Request;
use axum::http::HeaderName;
use axum::middleware::Next;
use axum::response::Response;
use chrono::Utc;
use futures::{SinkExt, StreamExt};
use helios_auth::{Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::tenant::TenantId;
use helios_rest::{AppState, ServerConfig};
use helios_subscriptions::{
    ResourceEvent, ResourceEventType, SubscriptionConfig, SubscriptionEngine,
};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The tenant `ServerConfig::for_testing()` resolves requests to.
const TENANT_ID: &str = "test-tenant";
const TOPIC_URL: &str = "http://example.org/topic/encounter-create";
const SUBSCRIPTION_ID: &str = "sub-ws-1";
const TENANT: HeaderName = HeaderName::from_static("x-test-tenant");

/// Where a test connection comes from: its peer address, and the tenant of
/// its token when it is authenticated.
#[derive(Clone, Copy)]
struct Caller {
    peer: &'static str,
    tenant: Option<&'static str>,
}

/// An unauthenticated connection from `peer`.
const fn peer(peer: &'static str) -> Caller {
    Caller { peer, tenant: None }
}

/// A connection from `peer` authenticated with a token of `tenant`.
const fn tenant(tenant: &'static str, peer: &'static str) -> Caller {
    Caller {
        peer,
        tenant: Some(tenant),
    }
}

const A: Caller = peer("203.0.113.1");
const B: Caller = peer("203.0.113.2");
const C: Caller = peer("203.0.113.3");

/// Makes the request an authenticated one of the tenant named in the
/// `x-test-tenant` header, or leaves it as with authentication disabled when
/// there is none.
async fn authenticate(mut request: Request, next: Next) -> Response {
    let tenant = request
        .headers()
        .get(TENANT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(tenant) = tenant {
        request.extensions_mut().insert(Principal {
            subject: "client".to_string(),
            issuer: "https://issuer.example".to_string(),
            tenant_id: Some(tenant),
            scopes: ScopeSet::parse("user/Subscription.r"),
            expires_at: Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        });
    }
    next.run(request).await
}

/// Serves the FHIR routes with a subscription engine that lets `limit`
/// connections wait to bind.
async fn serve(limit: usize) -> (SocketAddr, Arc<SubscriptionEngine>) {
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
    let mut server_config = ServerConfig::for_testing();
    server_config.trusted_proxies = "127.0.0.1".parse().expect("a proxy list");
    let state = AppState::new(backend, server_config).with_subscription_engine(Arc::clone(&engine));
    let app = helios_rest::routing::fhir_routes::create_routes(state)
        .layer(axum::middleware::from_fn(authenticate));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve");
    });
    (addr, engine)
}

async fn try_connect(addr: SocketAddr, caller: Caller) -> Result<Client, Error> {
    let mut request = format!("ws://{addr}/ws/subscriptions/bind")
        .into_client_request()
        .expect("an upgrade request");
    let headers = request.headers_mut();
    headers.insert("x-forwarded-for", HeaderValue::from_static(caller.peer));
    if let Some(tenant) = caller.tenant {
        headers.insert(TENANT, HeaderValue::from_static(tenant));
    }
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(socket, _)| socket)
}

async fn connect(addr: SocketAddr, caller: Caller) -> Client {
    try_connect(addr, caller).await.expect("upgrade")
}

/// Asserts that an upgrade is refused with `503` and a `Retry-After`.
async fn assert_refused(addr: SocketAddr, caller: Caller) {
    match try_connect(addr, caller).await {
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
async fn connect_once_a_slot_is_free(addr: SocketAddr, caller: Caller) -> Client {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match try_connect(addr, caller).await {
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

    let mut first = connect(addr, A).await;
    let _second = connect(addr, B).await;
    assert_refused(addr, C).await;
    assert_refused(addr, C).await;

    first.close(None).await.expect("close the first connection");
    let _third = connect_once_a_slot_is_free(addr, C).await;
    assert_refused(addr, A).await;
}

#[tokio::test]
async fn a_peer_holding_its_share_does_not_refuse_another_peer() {
    let (addr, _engine) = serve(4).await;

    let mut first = connect(addr, A).await;
    let _second = connect(addr, A).await;
    assert_refused(addr, A).await;

    let _other = connect(addr, B).await;
    assert_refused(addr, A).await;

    first.close(None).await.expect("close the first connection");
    let _third = connect_once_a_slot_is_free(addr, A).await;
    assert_refused(addr, A).await;
}

#[tokio::test]
async fn ipv6_addresses_of_one_network_are_one_peer() {
    let (addr, _engine) = serve(4).await;

    let _first = connect(addr, peer("2001:db8:1:2::1")).await;
    let _second = connect(addr, peer("2001:db8:1:2:ffff::9")).await;
    assert_refused(addr, peer("2001:db8:1:2::3")).await;

    let _other = connect(addr, peer("2001:db8:1:3::1")).await;
}

#[tokio::test]
async fn a_tenant_holding_its_share_does_not_refuse_another_tenant() {
    let (addr, _engine) = serve(4).await;

    let mut first = connect(addr, tenant("tenant-a", A.peer)).await;
    let _second = connect(addr, tenant("tenant-a", B.peer)).await;
    assert_refused(addr, tenant("tenant-a", C.peer)).await;

    let _other = connect(addr, tenant("tenant-b", C.peer)).await;
    assert_refused(addr, tenant("tenant-a", C.peer)).await;

    first.close(None).await.expect("close the first connection");
    let _third = connect_once_a_slot_is_free(addr, tenant("tenant-a", C.peer)).await;
}

#[tokio::test]
async fn unauthenticated_connections_are_not_held_to_a_tenant_share() {
    let (addr, _engine) = serve(4).await;

    let _first = connect(addr, A).await;
    let _second = connect(addr, B).await;
    let _third = connect(addr, C).await;
}

#[tokio::test]
async fn a_bound_client_does_not_hold_a_slot() {
    let (addr, engine) = serve(1).await;
    let token = binding_token(&engine).await;

    let mut bound = connect(addr, A).await;
    assert_refused(addr, A).await;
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

    let _waiting = connect(addr, A).await;
    assert_eq!(
        engine.ws_manager().client_count(TENANT_ID, SUBSCRIPTION_ID),
        1,
        "the bound client stays connected"
    );
    assert_refused(addr, A).await;
}

#[tokio::test]
async fn a_refused_bind_message_gives_the_slot_back() {
    let (addr, _engine) = serve(1).await;

    let mut socket = connect(addr, A).await;
    socket
        .send(Message::Text("hello".into()))
        .await
        .expect("send a message that is not a bind");
    assert_eq!(
        closed(&mut socket).await,
        Some((1008, "expected-bind-with-token".to_string()))
    );

    let _next = connect_once_a_slot_is_free(addr, A).await;
}
