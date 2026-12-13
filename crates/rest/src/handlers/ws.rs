//! WebSocket subscription binding handler.
//!
//! Implements the server-side WebSocket endpoint that clients connect to
//! after obtaining a binding token via `$get-ws-binding-token`.
//!
//! The protocol is unidirectional (server → client): the server streams
//! notification bundles as JSON text frames after the client sends a
//! `bind-with-token <token>` message.
//!
//! A connection that does not bind within
//! `HFS_SUBSCRIPTION_WS_BIND_TIMEOUT_MS`, or does not accept a frame within
//! `HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS`, is closed: an upgraded socket is
//! outside the HTTP request timeout, and a peer that stops reading would
//! otherwise park the handler in `send` for as long as it keeps the socket
//! open while its notification queue fills.
//!
//! A notification must reach a bound client within
//! `HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS` of being queued, so a client that
//! accepts every frame in time but stays behind cannot hold its queued
//! notifications in memory.
//!
//! A bound client that misses either deadline, or that the subscription
//! engine drops because its queue is full, is closed with code 1008 and the
//! reason `client-too-slow`. Every close frame is sent within
//! [`CLOSE_TIMEOUT`], so a peer that is not reading gets a dropped connection
//! instead.
//!
//! A bound stream has a deadline, fixed when it is bound: the sooner of the
//! expiry of the bearer token that authorized the upgrade and the longest
//! lifetime a stream may have (`HFS_SUBSCRIPTION_WS_MAX_STREAM_LIFETIME_SECS`,
//! #3556). At the deadline the connection is closed with code 1008 and the
//! reason `credential-expired` or `stream-lifetime-exceeded`, and the client
//! binds again. Without authentication there is no token, and the longest
//! lifetime alone is the deadline.
//!
//! A notification larger than [`MAX_FRAME_PAYLOAD_BYTES`] is sent as one
//! fragmented message. The WebSocket library copies each outgoing frame into a
//! write buffer it keeps for the life of the connection, so the frame size is
//! what a connection holds however large its notifications are. axum's
//! `WebSocket` sends whole messages only, so the connection is upgraded to a
//! `tokio_tungstenite` stream here.
//!
//! Connections that have not bound yet are limited in number
//! (`HFS_SUBSCRIPTION_WS_MAX_UNBOUND_CONNECTIONS`): an upgrade past the limit
//! is refused with `503` and `Retry-After`. One peer address holds at most
//! half of those slots, and so does one tenant when the request is
//! authenticated, so neither can keep the others from binding; an upgrade
//! past a share is refused the same way. The allocator keeps the memory
//! of closed connections in its arenas, so it is asked to return it to the OS
//! every [`TRIM_AFTER_CLOSED_CONNECTIONS`] closes.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::{
    Extension,
    extract::{State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use helios_auth::Principal;
use helios_persistence::core::ResourceStorage;
use helios_subscriptions::{UnboundWsRefusal, UnboundWsSlot};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, info, warn};
use tungstenite::Message;
use tungstenite::handshake::derive_accept_key;
use tungstenite::protocol::frame::coding::{CloseCode, Data, OpCode};
use tungstenite::protocol::frame::{CloseFrame, Frame};
use tungstenite::protocol::{Role, WebSocketConfig};

use crate::error::{RestError, RestResult};
use crate::extractors::{PeerIp, TenantExtractor};
use crate::state::AppState;

/// The WebSocket connection of one client.
type Socket = WebSocketStream<TokioIo<Upgraded>>;

/// The largest message or frame the route reads from a client. The protocol
/// reads one `bind-with-token <token>` message of a few dozen bytes and
/// ignores everything after it, so the 64 MiB message and 16 MiB frame the
/// WebSocket library allows by default would only let a peer make the server
/// buffer that much per connection.
const MAX_INCOMING_MESSAGE_BYTES: usize = 4 * 1024;

/// The largest payload of one outgoing frame.
const MAX_FRAME_PAYLOAD_BYTES: usize = 64 * 1024;

/// How long a close frame may take to send. The peer may be bound and not
/// reading, so the send must not wait on it.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Code and reason of the close frame that ends a connection.
type Closing = (u16, &'static str);

/// The client did not keep up with its notifications.
const CLIENT_TOO_SLOW: Closing = (1008, "client-too-slow");

/// The client tried to bind a second time.
const SINGLE_BIND_ONLY: Closing = (1008, "single-bind-only");

/// The client sent a message larger than [`MAX_INCOMING_MESSAGE_BYTES`]. The
/// oversized payload is left unread, so a peer still sending it may see a
/// reset instead.
const MESSAGE_TOO_BIG: Closing = (1009, "message-too-big");

/// How many connections of this route close between two requests to return
/// freed memory to the OS. Fewer closes than this leave too little behind to
/// be worth walking every allocator arena.
const TRIM_AFTER_CLOSED_CONNECTIONS: usize = 64;

/// Counts closed connections and says when a trim is due.
struct ClosedConnections(AtomicUsize);

impl ClosedConnections {
    const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    /// Records one closed connection. True on every
    /// [`TRIM_AFTER_CLOSED_CONNECTIONS`]th call.
    fn record(&self) -> bool {
        let closed = self.0.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        closed.is_multiple_of(TRIM_AFTER_CLOSED_CONNECTIONS)
    }
}

static CLOSED_CONNECTIONS: ClosedConnections = ClosedConnections::new();

/// What the unbound slots of every connection without a recorded peer address
/// are counted under.
const UNKNOWN_PEER: &str = "unknown peer";

/// What a connection's unbound slot is counted under: the peer address, an
/// IPv6 one as its network of `ipv6_prefix` bits.
fn unbound_slot_peer(peer: Option<IpAddr>, ipv6_prefix: u8) -> String {
    match peer {
        Some(ip) => crate::extractors::rate_limit_network(ip, ipv6_prefix).to_string(),
        None => UNKNOWN_PEER.to_string(),
    }
}

/// WebSocket binding handler.
///
/// The client connects to `/ws/subscriptions/bind` and then sends
/// `bind-with-token <binding-token>` as the first message.
///
/// The stream lives no longer than the bearer token of the upgrade request
/// or the longest lifetime a stream may have: it is closed at the sooner of
/// the two.
pub async fn ws_bind_handler<S>(
    State(state): State<AppState<S>>,
    tenant: TenantExtractor,
    principal: Option<Extension<Principal>>,
    // Taken before `WebSocketUpgrade`, which removes it from the request.
    on_upgrade: Option<Extension<OnUpgrade>>,
    // Refuses a request that is not a WebSocket upgrade.
    PeerIp(peer): PeerIp,
    _upgrade: WebSocketUpgrade,
    headers: HeaderMap,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync + 'static,
{
    let engine = state
        .subscription_engine()
        .ok_or(RestError::NotImplemented {
            feature: "Subscriptions".to_string(),
        })?;

    let (Some(Extension(on_upgrade)), Some(key)) =
        (on_upgrade, headers.get(header::SEC_WEBSOCKET_KEY))
    else {
        return Err(RestError::BadRequest {
            message: "Not a WebSocket upgrade request".to_string(),
        });
    };

    let engine = Arc::clone(engine);
    let request_tenant_id = tenant.tenant_id().to_string();
    let peer = unbound_slot_peer(peer, state.config().rate_limit_ipv6_prefix);
    // Without authentication the tenant is whatever the request names, so a
    // tenant's share would limit nobody the peer's share does not.
    let slot_tenant = principal.as_ref().map(|_| request_tenant_id.as_str());
    let unbound = engine
        .try_reserve_unbound_ws_connection(&peer, slot_tenant)
        .map_err(|refusal| {
            let message = match refusal {
                UnboundWsRefusal::Server => "Too many WebSocket connections are waiting to bind",
                UnboundWsRefusal::Peer => {
                    "Too many WebSocket connections from this address are waiting to bind"
                }
                UnboundWsRefusal::Tenant => {
                    "Too many WebSocket connections of this tenant are waiting to bind"
                }
            };
            warn!(
                peer = %peer,
                tenant_id = %request_tenant_id,
                "Refusing WebSocket upgrade: {message}"
            );
            RestError::ServiceUnavailable {
                message: message.to_string(),
            }
        })?;
    let base_url = state.public_base_url_for_request(&tenant);
    let credential_expires_at = principal.map(|Extension(principal)| principal.expires_at);

    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_INCOMING_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_INCOMING_MESSAGE_BYTES))
        // The library reads into a 128 KiB buffer per connection by default,
        // which no message this route accepts can fill.
        .read_buffer_size(MAX_INCOMING_MESSAGE_BYTES);

    // Upgrade the HTTP connection to WebSocket.
    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(upgraded) => upgraded,
            Err(e) => {
                debug!(error = %e, "WebSocket upgrade was not completed");
                return;
            }
        };
        let socket =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(config))
                .await;
        handle_ws_connection(
            socket,
            engine,
            request_tenant_id,
            base_url,
            credential_expires_at,
            unbound,
        )
        .await;
        if CLOSED_CONNECTIONS.record() {
            crate::memory_trim::release_free_memory();
        }
    });

    Ok((
        StatusCode::SWITCHING_PROTOCOLS,
        [
            (header::CONNECTION, "upgrade".to_string()),
            (header::UPGRADE, "websocket".to_string()),
            (
                header::SEC_WEBSOCKET_ACCEPT,
                derive_accept_key(key.as_bytes()),
            ),
        ],
    )
        .into_response())
}

#[derive(Debug, PartialEq, Eq)]
enum BindingTokenRejection {
    InvalidOrExpired,
    TenantMismatch { token_tenant_id: String },
}

fn validate_binding_token_for_request(
    manager: &helios_subscriptions::WsBindingTokenManager,
    token: &str,
    request_tenant_id: &str,
) -> Result<helios_subscriptions::WsBinding, BindingTokenRejection> {
    let binding = manager
        .validate_and_consume(token)
        .ok_or(BindingTokenRejection::InvalidOrExpired)?;
    if binding.tenant_id != request_tenant_id {
        return Err(BindingTokenRejection::TenantMismatch {
            token_tenant_id: binding.tenant_id,
        });
    }
    Ok(binding)
}

/// Handles the WebSocket connection lifecycle after upgrade.
///
/// Waits for a `bind-with-token` message, sends a handshake notification,
/// then streams events from the subscription engine until disconnect or until
/// the stream's deadline: the sooner of `credential_expires_at`, the expiry
/// of the token that authorized the upgrade, and the engine's longest stream
/// lifetime counted from the bind.
///
/// `unbound` is the connection's slot among those waiting to bind. It is
/// given back once the bind message has arrived or the wait for it has ended.
async fn handle_ws_connection(
    mut socket: Socket,
    engine: Arc<helios_subscriptions::SubscriptionEngine>,
    request_tenant_id: String,
    base_url: String,
    credential_expires_at: Option<DateTime<Utc>>,
    unbound: UnboundWsSlot,
) {
    let token = receive_bind_token(&mut socket, engine.config().ws_bind_timeout).await;
    drop(unbound);
    let Some(token) = token else {
        return;
    };

    // Validate and consume the binding token (single-use).
    let helios_subscriptions::WsBinding {
        tenant_id,
        subscription_id,
        requester,
    } = match validate_binding_token_for_request(
        engine.ws_token_manager(),
        &token,
        &request_tenant_id,
    ) {
        Ok(binding) => binding,
        Err(BindingTokenRejection::InvalidOrExpired) => {
            warn!("Invalid or expired WebSocket binding token");
            close_with_policy_violation(&mut socket, "invalid-or-expired-token").await;
            return;
        }
        Err(BindingTokenRejection::TenantMismatch { token_tenant_id }) => {
            warn!(
                request_tenant_id = %request_tenant_id,
                token_tenant_id = %token_tenant_id,
                "WebSocket binding token tenant does not match request tenant"
            );
            close_with_policy_violation(&mut socket, "tenant-mismatch").await;
            return;
        }
    };

    // Verify subscription still exists.
    let sub = match engine
        .manager()
        .get_subscription(&tenant_id, &subscription_id)
    {
        Some(sub) => sub,
        None => {
            warn!(subscription_id = %subscription_id, "Subscription not found for binding token");
            close_with_policy_violation(&mut socket, "subscription-not-found").await;
            return;
        }
    };

    let bound_at = Utc::now();
    if credential_expires_at.is_some_and(|expires_at| expires_at <= bound_at) {
        warn!(
            subscription_id = %subscription_id,
            "WebSocket bind refused: the token that authorized the upgrade has expired"
        );
        close(&mut socket, StreamEnd::CredentialExpired.closing()).await;
        return;
    }
    let deadline = stream_deadline(
        bound_at,
        credential_expires_at,
        engine.ws_max_stream_lifetime(),
    );

    // Register this client with the WebSocket manager, against the allowance
    // of the caller its binding token was issued to. A bind past a client
    // limit is closed with a reason naming the limit it reached.
    let (client_id, mut rx) = match engine.ws_manager().register_client_for(
        &tenant_id,
        &subscription_id,
        requester.as_deref(),
        Some(deadline.at),
    ) {
        Ok(client) => client,
        Err(refused) => {
            close_with_policy_violation(&mut socket, refused.close_reason()).await;
            return;
        }
    };
    let ws_manager = Arc::clone(engine.ws_manager());
    let send_timeout = engine.config().ws_send_timeout;
    let delivery_timeout = engine.config().ws_delivery_timeout;

    info!(
        tenant_id = %tenant_id,
        subscription_id = %subscription_id,
        client_id = %client_id,
        "WebSocket client bound with token"
    );

    // Build handshake notification after successful bind.
    let handshake_bundle = helios_subscriptions::notification::build_handshake(&sub, &base_url);

    // Send handshake notification as the first message.
    if let Ok(bundle) = handshake_bundle {
        match serde_json::to_string(&bundle) {
            Ok(msg) => {
                if let Err(failure) =
                    send_within_deadline(&mut socket, msg.into(), send_timeout).await
                {
                    warn!(
                        client_id = %client_id,
                        "Failed to send handshake, client disconnected or not reading"
                    );
                    rx.discard_queue();
                    ws_manager.remove_client(&tenant_id, &subscription_id, &client_id);
                    if failure == SendFailure::Stalled {
                        close(&mut socket, CLIENT_TOO_SLOW).await;
                    }
                    return;
                }
            }
            Err(e) => {
                warn!(
                    client_id = %client_id,
                    error = %e,
                    "Failed to serialize handshake bundle"
                );
            }
        }
    }

    let deadline_reached = tokio::time::sleep(time_until(deadline.at));
    tokio::pin!(deadline_reached);

    // Stream notifications. WebSocket is unidirectional (server → client),
    // but we monitor the socket for close frames / disconnects. The loop ends
    // with the close frame the client is owed, if any.
    let closing = loop {
        tokio::select! {
            // The token that authorized the upgrade expired, or the stream
            // has lived as long as one may.
            () = &mut deadline_reached => {
                warn!(
                    client_id = %client_id,
                    subscription_id = %subscription_id,
                    reason = deadline.end.close_reason(),
                    "This WebSocket client reached the deadline of its stream; closing"
                );
                break Some(deadline.end.closing());
            }
            // Notification from the subscription engine.
            notification = rx.recv_queued() => {
                match notification {
                    // The manager released this client: it let its queue
                    // fill and was dropped, or the subscription went away.
                    // The backlog is not delivered, so a client that reads
                    // just inside the send deadline cannot keep its queued
                    // bundles in memory for hours after being dropped.
                    Some(_) if rx.is_closed() => {
                        warn!(
                            client_id = %client_id,
                            "WebSocket client was released by the subscription engine; closing without delivering its backlog"
                        );
                        break release_closing(rx.was_too_slow(), deadline);
                    }
                    Some(notification) => {
                        let Some(send_limit) = send_deadline(
                            notification.queued_at.elapsed(),
                            send_timeout,
                            delivery_timeout,
                        ) else {
                            warn!(
                                client_id = %client_id,
                                subscription_id = %subscription_id,
                                delivery_timeout_ms = delivery_timeout.as_millis() as u64,
                                "A notification was not delivered to the client within the delivery timeout after it was queued; closing"
                            );
                            break Some(CLIENT_TOO_SLOW);
                        };
                        match send_within_deadline(&mut socket, notification.payload, send_limit.duration).await {
                            Ok(()) => {}
                            Err(SendFailure::Disconnected) => {
                                debug!(
                                    client_id = %client_id,
                                    "Client disconnected during send"
                                );
                                break None;
                            }
                            Err(SendFailure::Stalled) => {
                                warn!(
                                    client_id = %client_id,
                                    deadline_ms = send_limit.duration.as_millis() as u64,
                                    limit = send_limit.limit.name(),
                                    send_timeout_ms = send_timeout.as_millis() as u64,
                                    delivery_timeout_ms = delivery_timeout.as_millis() as u64,
                                    "Client did not accept a notification within the deadline; closing"
                                );
                                break Some(CLIENT_TOO_SLOW);
                            }
                        }
                    }
                    None => {
                        // Channel closed: the subscription was deregistered,
                        // or the manager dropped this client for not
                        // draining its queue.
                        debug!(
                            client_id = %client_id,
                            "Notification channel closed"
                        );
                        break release_closing(rx.was_too_slow(), deadline);
                    }
                }
            }
            // Monitor for client close / disconnect.
            msg = socket.next() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => {
                        debug!(
                            client_id = %client_id,
                            "Client sent close frame or disconnected"
                        );
                        break None;
                    }
                    Some(Ok(Message::Text(text))) => {
                        if parse_bind_with_token_message(text.as_str()).is_some() {
                            warn!(
                                client_id = %client_id,
                                "Received additional bind-with-token message after initial bind"
                            );
                            break Some(SINGLE_BIND_ONLY);
                        }
                        // Ignore non-bind client messages.
                    }
                    Some(Ok(_)) => {
                        // Ignore other client messages (ping/pong/binary).
                    }
                    Some(Err(e)) => {
                        warn!(
                            client_id = %client_id,
                            error = %e,
                            "WebSocket error"
                        );
                        break is_message_too_big(&e).then_some(MESSAGE_TOO_BIG);
                    }
                }
            }
        }
    };

    // Cleanup: free the queued notifications and remove this client from the
    // manager before the close frame, which may wait on the peer. The
    // receiver itself is kept until the connection is done: it is this
    // client's place in the bound-client limits.
    rx.discard_queue();
    ws_manager.remove_client(&tenant_id, &subscription_id, &client_id);
    if let Some(closing) = closing {
        close(&mut socket, closing).await;
    }
    info!(
        client_id = %client_id,
        subscription_id = %subscription_id,
        "WebSocket client disconnected"
    );
}

#[derive(Debug, PartialEq, Eq)]
enum SendFailure {
    Disconnected,
    Stalled,
}

/// Which limit bounds the send of one notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendLimit {
    /// `HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS`.
    SendTimeout,
    /// What is left of `HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS`.
    DeliveryTimeout,
}

impl SendLimit {
    /// The name logged when a send runs out of time.
    fn name(self) -> &'static str {
        match self {
            Self::SendTimeout => "send-timeout",
            Self::DeliveryTimeout => "delivery-timeout",
        }
    }
}

/// How long one send may take, and which limit set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SendDeadline {
    duration: Duration,
    limit: SendLimit,
}

/// How long the send of a notification that was queued `waited` ago may take:
/// the send timeout, or what is left of the delivery timeout if that is less.
/// `None` once nothing is left of it.
///
/// Notifications are sent in the order they were queued, so bounding the one
/// being sent also bounds every one behind it.
fn send_deadline(
    waited: Duration,
    send_timeout: Duration,
    delivery_timeout: Duration,
) -> Option<SendDeadline> {
    let remaining = delivery_timeout.saturating_sub(waited);
    if remaining.is_zero() {
        None
    } else if remaining < send_timeout {
        Some(SendDeadline {
            duration: remaining,
            limit: SendLimit::DeliveryTimeout,
        })
    } else {
        Some(SendDeadline {
            duration: send_timeout,
            limit: SendLimit::SendTimeout,
        })
    }
}

/// The frames of one text message whose UTF-8 bytes are `payload`: a text frame
/// and as many continuation frames as it takes to keep each payload within
/// [`MAX_FRAME_PAYLOAD_BYTES`]. They share the bytes of `payload`.
fn text_frames(mut payload: Bytes) -> impl Iterator<Item = Frame> {
    let mut next = Some(Data::Text);
    std::iter::from_fn(move || {
        let opcode = next?;
        let chunk = payload.split_to(payload.len().min(MAX_FRAME_PAYLOAD_BYTES));
        let is_final = payload.is_empty();
        next = (!is_final).then_some(Data::Continue);
        Some(Frame::message(chunk, OpCode::Data(opcode), is_final))
    })
}

/// Sends one text message, giving up after `deadline`: a peer that stops
/// reading leaves `send` pending once the socket buffers are full. Each frame
/// is flushed before the next is buffered.
async fn send_within_deadline<S>(
    socket: &mut WebSocketStream<S>,
    payload: Bytes,
    deadline: Duration,
) -> Result<(), SendFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let send = async {
        for frame in text_frames(payload) {
            socket.send(Message::Frame(frame)).await?;
        }
        Ok::<(), tungstenite::Error>(())
    };
    match tokio::time::timeout(deadline, send).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(SendFailure::Disconnected),
        Err(_) => Err(SendFailure::Stalled),
    }
}

/// The close frame owed to a client the subscription engine released: none
/// when the subscription went away.
fn release_closing(too_slow: bool, deadline: StreamDeadline) -> Option<Closing> {
    if deadline.at <= Utc::now() {
        Some(deadline.end.closing())
    } else if too_slow {
        Some(CLIENT_TOO_SLOW)
    } else {
        None
    }
}

/// How long until `expires_at`, or zero once it has passed.
fn time_until(expires_at: DateTime<Utc>) -> Duration {
    (expires_at - Utc::now()).to_std().unwrap_or(Duration::ZERO)
}

/// Why a bound stream ends at its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamEnd {
    /// The token that authorized the upgrade expired.
    CredentialExpired,
    /// The stream lived as long as one may.
    LifetimeExceeded,
}

impl StreamEnd {
    /// The reason sent in the `1008` close frame that ends the stream.
    fn close_reason(self) -> &'static str {
        match self {
            Self::CredentialExpired => "credential-expired",
            Self::LifetimeExceeded => "stream-lifetime-exceeded",
        }
    }

    /// The close frame that ends the stream.
    fn closing(self) -> Closing {
        (1008, self.close_reason())
    }
}

/// When a bound stream ends, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamDeadline {
    at: DateTime<Utc>,
    end: StreamEnd,
}

/// The deadline of a stream bound at `bound_at`: the sooner of
/// `credential_expires_at` and `bound_at + max_lifetime`. A bind without a
/// credential has the lifetime alone.
fn stream_deadline(
    bound_at: DateTime<Utc>,
    credential_expires_at: Option<DateTime<Utc>>,
    max_lifetime: Duration,
) -> StreamDeadline {
    let lifetime_ends_at = chrono::Duration::from_std(max_lifetime)
        .ok()
        .and_then(|lifetime| bound_at.checked_add_signed(lifetime))
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    match credential_expires_at {
        Some(expires_at) if expires_at <= lifetime_ends_at => StreamDeadline {
            at: expires_at,
            end: StreamEnd::CredentialExpired,
        },
        _ => StreamDeadline {
            at: lifetime_ends_at,
            end: StreamEnd::LifetimeExceeded,
        },
    }
}

async fn receive_bind_token(socket: &mut Socket, deadline: Duration) -> Option<String> {
    let first = match tokio::time::timeout(deadline, socket.next()).await {
        Ok(first) => first,
        Err(_) => {
            warn!(
                deadline_ms = deadline.as_millis() as u64,
                "WebSocket connection sent no bind message within the deadline"
            );
            close_with_policy_violation(socket, "bind-timeout").await;
            return None;
        }
    };
    match first {
        Some(Ok(Message::Text(text))) => {
            if let Some(token) = parse_bind_with_token_message(text.as_str()) {
                Some(token.to_string())
            } else {
                warn!("Invalid websocket bind message");
                close_with_policy_violation(socket, "expected-bind-with-token").await;
                None
            }
        }
        Some(Ok(Message::Close(_))) | None => {
            debug!("WebSocket disconnected before bind");
            None
        }
        Some(Ok(_)) => {
            warn!("WebSocket bind expects first message to be text");
            close_with_policy_violation(socket, "expected-text-bind-message").await;
            None
        }
        Some(Err(e)) => {
            warn!(error = %e, "WebSocket error before bind");
            if is_message_too_big(&e) {
                close(socket, MESSAGE_TOO_BIG).await;
            }
            None
        }
    }
}

fn parse_bind_with_token_message(message: &str) -> Option<&str> {
    let trimmed = message.trim();
    let rest = trimmed.strip_prefix("bind-with-token")?;
    let token = rest.trim_start_matches(':').trim();
    if token.is_empty() { None } else { Some(token) }
}

/// Sends a close frame, giving up after [`CLOSE_TIMEOUT`].
async fn close<S>(socket: &mut WebSocketStream<S>, (code, reason): Closing)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let frame = Message::Close(Some(CloseFrame {
        code: CloseCode::from(code),
        reason: reason.into(),
    }));
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, socket.send(frame)).await;
}

async fn close_with_policy_violation(socket: &mut Socket, reason: &'static str) {
    close(socket, (1008, reason)).await;
}

/// Whether `error` is the WebSocket layer refusing a message or frame larger
/// than [`MAX_INCOMING_MESSAGE_BYTES`].
fn is_message_too_big(error: &tungstenite::Error) -> bool {
    matches!(error, tungstenite::Error::Capacity(_))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use chrono::Utc;
    use tokio::io::AsyncReadExt;
    use tokio::time::Instant;
    use tokio_tungstenite::WebSocketStream;
    use tungstenite::protocol::Role;
    use tungstenite::protocol::frame::coding::{Data, OpCode};

    use super::{
        BindingTokenRejection, CLIENT_TOO_SLOW, CLOSE_TIMEOUT, ClosedConnections,
        MAX_FRAME_PAYLOAD_BYTES, SendDeadline, SendFailure, SendLimit, StreamDeadline, StreamEnd,
        TRIM_AFTER_CLOSED_CONNECTIONS, UNKNOWN_PEER, close, parse_bind_with_token_message,
        release_closing, send_deadline, send_within_deadline, stream_deadline, text_frames,
        time_until, unbound_slot_peer, validate_binding_token_for_request,
    };

    /// The in-memory connection holds a fixed number of bytes. A TCP connection
    /// does not: the OS may enlarge its buffers and let the close frame out.
    #[tokio::test(start_paused = true)]
    async fn a_close_frame_that_does_not_fit_is_given_up_after_the_close_timeout() {
        const CAPACITY: usize = 1024;
        let send_timeout = Duration::from_millis(500);
        let (server, mut client) = tokio::io::duplex(CAPACITY);
        let mut socket = WebSocketStream::from_raw_socket(server, Role::Server, None).await;

        let payload = Bytes::from(vec![b'x'; MAX_FRAME_PAYLOAD_BYTES]);
        let sent = send_within_deadline(&mut socket, payload, send_timeout).await;
        assert!(matches!(sent, Err(SendFailure::Stalled)));

        let started = Instant::now();
        tokio::time::timeout(CLOSE_TIMEOUT * 2, close(&mut socket, CLIENT_TOO_SLOW))
            .await
            .expect("the close frame is given up");
        assert!(started.elapsed() >= CLOSE_TIMEOUT, "the close frame waits");
        drop(socket);

        let mut received = Vec::new();
        client
            .read_to_end(&mut received)
            .await
            .expect("the connection ends");
        assert_eq!(
            received.len(),
            CAPACITY,
            "only what fitted before the stall arrives"
        );
    }

    #[test]
    fn an_unbound_slot_is_counted_under_the_address_or_its_ipv6_network() {
        let peer = |ip: &str| unbound_slot_peer(Some(ip.parse().expect("an address")), 64);
        assert_eq!(peer("203.0.113.7"), "203.0.113.7");
        assert_eq!(peer("::ffff:203.0.113.7"), "203.0.113.7");
        assert_eq!(peer("2001:db8:1:2::1"), peer("2001:db8:1:2:ffff::9"));
        assert_ne!(peer("2001:db8:1:2::1"), peer("2001:db8:1:3::1"));
        assert_eq!(unbound_slot_peer(None, 64), UNKNOWN_PEER);
    }

    #[test]
    fn a_send_is_bounded_by_both_the_send_and_the_delivery_timeout() {
        let send = Duration::from_secs(30);
        let delivery = Duration::from_secs(120);
        let by_send = Some(SendDeadline {
            duration: send,
            limit: SendLimit::SendTimeout,
        });
        assert_eq!(send_deadline(Duration::ZERO, send, delivery), by_send);
        assert_eq!(
            send_deadline(Duration::from_secs(90), send, delivery),
            by_send
        );
        assert_eq!(
            send_deadline(Duration::from_secs(119), send, delivery),
            Some(SendDeadline {
                duration: Duration::from_secs(1),
                limit: SendLimit::DeliveryTimeout,
            }),
            "what is left of the delivery timeout"
        );
        for overdue in [120, 121, 7200] {
            assert_eq!(
                send_deadline(Duration::from_secs(overdue), send, delivery),
                None
            );
        }
    }

    /// Opcode, finality and payload length of each frame, after checking that
    /// the frames put together are the message and share its bytes.
    fn frames_of(payload: Bytes) -> Vec<(OpCode, bool, usize)> {
        let frames: Vec<_> = text_frames(payload.clone()).collect();
        let mut offset = 0;
        for frame in &frames {
            let chunk = frame.payload();
            assert_eq!(chunk, &payload[offset..offset + chunk.len()]);
            if !chunk.is_empty() {
                assert_eq!(
                    chunk.as_ptr(),
                    payload[offset..].as_ptr(),
                    "a frame does not copy the payload"
                );
            }
            offset += chunk.len();
        }
        assert_eq!(offset, payload.len());
        frames
            .iter()
            .map(|frame| {
                let header = frame.header();
                (header.opcode, header.is_final, frame.payload().len())
            })
            .collect()
    }

    #[test]
    fn a_message_is_split_into_frames_of_bounded_size() {
        const MAX: usize = MAX_FRAME_PAYLOAD_BYTES;
        let text = OpCode::Data(Data::Text);
        let more = OpCode::Data(Data::Continue);
        let message = |len: usize| Bytes::from(vec![b'x'; len]);

        assert_eq!(frames_of(message(0)), [(text, true, 0)]);
        assert_eq!(frames_of(message(10)), [(text, true, 10)]);
        assert_eq!(frames_of(message(MAX)), [(text, true, MAX)]);
        assert_eq!(
            frames_of(message(MAX + 1)),
            [(text, false, MAX), (more, true, 1)]
        );
        assert_eq!(
            frames_of(message(2 * MAX + 7)),
            [(text, false, MAX), (more, false, MAX), (more, true, 7)]
        );
    }

    #[test]
    fn a_released_client_is_told_why_unless_its_subscription_went_away() {
        let now = Utc::now();
        let at = |at, end| StreamDeadline { at, end };
        let ahead = now + chrono::Duration::seconds(60);
        let behind = now - chrono::Duration::seconds(1);
        for end in [StreamEnd::CredentialExpired, StreamEnd::LifetimeExceeded] {
            assert_eq!(release_closing(true, at(ahead, end)), Some(CLIENT_TOO_SLOW));
            assert_eq!(release_closing(false, at(ahead, end)), None);
            for too_slow in [true, false] {
                assert_eq!(
                    release_closing(too_slow, at(behind, end)),
                    Some((1008, end.close_reason()))
                );
            }
        }
    }

    #[test]
    fn time_until_a_past_expiry_is_zero() {
        assert_eq!(
            time_until(Utc::now() - chrono::Duration::seconds(5)),
            Duration::ZERO
        );
        let remaining = time_until(Utc::now() + chrono::Duration::seconds(60));
        assert!(remaining > Duration::from_secs(50) && remaining <= Duration::from_secs(60));
    }

    #[test]
    fn a_token_that_outlives_the_longest_lifetime_ends_the_stream_at_that_lifetime() {
        let bound_at = Utc::now();
        assert_eq!(
            stream_deadline(
                bound_at,
                Some(bound_at + chrono::Duration::hours(48)),
                Duration::from_secs(86_400),
            ),
            StreamDeadline {
                at: bound_at + chrono::Duration::hours(24),
                end: StreamEnd::LifetimeExceeded,
            }
        );
        assert_eq!(
            stream_deadline(
                bound_at,
                Some(bound_at + chrono::Duration::seconds(1)),
                Duration::from_millis(250),
            ),
            StreamDeadline {
                at: bound_at + chrono::Duration::milliseconds(250),
                end: StreamEnd::LifetimeExceeded,
            }
        );
    }

    #[test]
    fn a_token_that_expires_within_the_longest_lifetime_ends_the_stream_at_its_expiry() {
        let bound_at = Utc::now();
        let expires_at = bound_at + chrono::Duration::minutes(5);
        assert_eq!(
            stream_deadline(bound_at, Some(expires_at), Duration::from_secs(86_400)),
            StreamDeadline {
                at: expires_at,
                end: StreamEnd::CredentialExpired,
            }
        );
        let at_the_lifetime = bound_at + chrono::Duration::hours(24);
        assert_eq!(
            stream_deadline(bound_at, Some(at_the_lifetime), Duration::from_secs(86_400)),
            StreamDeadline {
                at: at_the_lifetime,
                end: StreamEnd::CredentialExpired,
            }
        );
    }

    #[test]
    fn a_bind_without_a_credential_ends_at_the_longest_lifetime() {
        let bound_at = Utc::now();
        assert_eq!(
            stream_deadline(bound_at, None, Duration::from_secs(86_400)),
            StreamDeadline {
                at: bound_at + chrono::Duration::hours(24),
                end: StreamEnd::LifetimeExceeded,
            }
        );
    }

    #[test]
    fn a_lifetime_past_the_calendar_still_gives_a_deadline() {
        let bound_at = Utc::now();
        let expires_at = bound_at + chrono::Duration::hours(1);
        assert_eq!(
            stream_deadline(bound_at, None, Duration::MAX),
            StreamDeadline {
                at: chrono::DateTime::<Utc>::MAX_UTC,
                end: StreamEnd::LifetimeExceeded,
            }
        );
        assert_eq!(
            stream_deadline(bound_at, Some(expires_at), Duration::MAX),
            StreamDeadline {
                at: expires_at,
                end: StreamEnd::CredentialExpired,
            }
        );
    }

    #[test]
    fn each_stream_end_has_a_close_reason_of_its_own() {
        assert_eq!(
            StreamEnd::CredentialExpired.close_reason(),
            "credential-expired"
        );
        assert_eq!(
            StreamEnd::LifetimeExceeded.close_reason(),
            "stream-lifetime-exceeded"
        );
    }

    #[test]
    fn a_trim_is_due_once_per_batch_of_closed_connections() {
        let closed = ClosedConnections::new();
        for round in 0..3 {
            for _ in 1..TRIM_AFTER_CLOSED_CONNECTIONS {
                assert!(!closed.record(), "round {round}: no trim before the batch");
            }
            assert!(
                closed.record(),
                "round {round}: the batch's last close trims"
            );
        }
    }

    #[test]
    fn test_parse_bind_with_token_message() {
        assert_eq!(
            parse_bind_with_token_message("bind-with-token abc123"),
            Some("abc123")
        );
        assert_eq!(
            parse_bind_with_token_message("bind-with-token: abc123"),
            Some("abc123")
        );
        assert_eq!(
            parse_bind_with_token_message(" bind-with-token   abc123 "),
            Some("abc123")
        );
        assert_eq!(parse_bind_with_token_message("bind-with-token"), None);
        assert_eq!(parse_bind_with_token_message("hello"), None);
    }

    #[test]
    fn binding_token_tenant_must_match_request_tenant() {
        let manager = helios_subscriptions::WsBindingTokenManager::new(30);
        let (token, _) = manager.generate_token("acme", "subscription-1").unwrap();

        assert_eq!(
            validate_binding_token_for_request(&manager, &token, "other"),
            Err(BindingTokenRejection::TenantMismatch {
                token_tenant_id: "acme".to_string(),
            })
        );
        assert!(manager.validate_and_consume(&token).is_none());
    }

    #[test]
    fn binding_token_matching_request_tenant_is_accepted() {
        let manager = helios_subscriptions::WsBindingTokenManager::new(30);
        let (token, _) = manager.generate_token("acme", "subscription-1").unwrap();

        assert_eq!(
            validate_binding_token_for_request(&manager, &token, "acme"),
            Ok(helios_subscriptions::WsBinding {
                tenant_id: "acme".to_string(),
                subscription_id: "subscription-1".to_string(),
                requester: None,
            })
        );
    }
}
