//! WebSocket client connection manager.
//!
//! Tracks connected WebSocket clients per subscription. The subscriptions
//! crate uses this to broadcast notifications, while the REST crate uses
//! it to register new connections from the WebSocket upgrade handler.
//!
//! Each client has a bounded queue of [`CLIENT_QUEUE_CAPACITY`]
//! notifications. A client that stops reading its socket stops draining the
//! queue; once the queue is full the client is dropped rather than letting
//! every further matching write retain another bundle in the process until
//! the socket closes. The client reconnects and replays through `$events`.
//!
//! A notification is serialized once per broadcast and every client's queue
//! holds a reference-counted handle to the same bytes, so the memory a
//! broadcast retains does not grow with the number of clients. A
//! subscription has at most [`MAX_CLIENTS_PER_SUBSCRIPTION`] bound clients.

use bytes::Bytes;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tracing::{debug, warn};
use uuid::Uuid;

/// Notifications a bound client may have waiting before it counts as not
/// draining and is dropped.
pub const CLIENT_QUEUE_CAPACITY: usize = 256;

/// Clients one subscription may have bound at a time. A further bind is
/// refused until one of them disconnects.
pub const MAX_CLIENTS_PER_SUBSCRIPTION: usize = 16;

/// One serialized notification bundle (JSON text). Cloning it shares the
/// bytes.
pub type WsPayload = Bytes;

/// Sender half given to a connected WebSocket client.
pub type WsClientSender = mpsc::Sender<WsPayload>;

/// One bound client of a subscription.
struct BoundClient {
    id: String,
    sender: WsClientSender,
    /// When the credential that authorized the bind expires, if it has an
    /// expiry. Nothing is delivered to the client from then on.
    deadline: Option<DateTime<Utc>>,
}

impl BoundClient {
    fn is_past_deadline(&self, now: DateTime<Utc>) -> bool {
        self.deadline.is_some_and(|deadline| deadline <= now)
    }
}

/// Manages connected WebSocket clients for all active subscriptions.
pub struct WebSocketManager {
    /// Connected clients keyed by (tenant_id, subscription_id).
    clients: DashMap<(String, String), Vec<BoundClient>>,
}

impl WebSocketManager {
    /// Creates a new empty manager.
    pub fn new() -> Self {
        Self {
            clients: DashMap::new(),
        }
    }

    /// Registers a new WebSocket client for a subscription.
    ///
    /// Returns `(client_id, receiver)`. The caller (WebSocket handler) reads
    /// notifications from the receiver and forwards them over the socket.
    /// The receiver is closed ([`mpsc::Receiver::is_closed`]) as soon as the
    /// subscription is deregistered or the client let
    /// [`CLIENT_QUEUE_CAPACITY`] notifications pile up, while the queued ones
    /// are still buffered; the handler stops there instead of draining them.
    ///
    /// Returns `None` when the subscription already has
    /// [`MAX_CLIENTS_PER_SUBSCRIPTION`] connected clients.
    ///
    /// The client has no deadline; see
    /// [`register_client_until`](Self::register_client_until).
    pub fn register_client(
        &self,
        tenant_id: &str,
        subscription_id: &str,
    ) -> Option<(String, mpsc::Receiver<WsPayload>)> {
        self.register_client_until(tenant_id, subscription_id, None)
    }

    /// Registers a client like [`register_client`](Self::register_client),
    /// bound until `deadline`: the time the credential that authorized the
    /// bind expires, or `None` when it has no expiry.
    ///
    /// A client past its deadline is released the next time its subscription
    /// is broadcast to or bound: its receiver closes and it receives nothing
    /// further.
    ///
    /// Returns `None` when `deadline` has already passed, or when the
    /// subscription has [`MAX_CLIENTS_PER_SUBSCRIPTION`] connected clients.
    pub fn register_client_until(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        deadline: Option<DateTime<Utc>>,
    ) -> Option<(String, mpsc::Receiver<WsPayload>)> {
        let now = Utc::now();
        if deadline.is_some_and(|deadline| deadline <= now) {
            warn!(
                tenant_id,
                subscription_id, "WebSocket bind refused: its credential has already expired"
            );
            return None;
        }
        let mut entry = self
            .clients
            .entry((tenant_id.to_string(), subscription_id.to_string()))
            .or_default();
        entry.retain(|client| !client.sender.is_closed() && !client.is_past_deadline(now));
        if entry.len() >= MAX_CLIENTS_PER_SUBSCRIPTION {
            warn!(
                tenant_id,
                subscription_id,
                limit = MAX_CLIENTS_PER_SUBSCRIPTION,
                "WebSocket bind refused: the subscription has the most clients allowed"
            );
            return None;
        }
        let (tx, rx) = mpsc::channel(CLIENT_QUEUE_CAPACITY);
        let client_id = Uuid::new_v4().to_string();
        entry.push(BoundClient {
            id: client_id.clone(),
            sender: tx,
            deadline,
        });
        drop(entry);

        debug!(
            tenant_id,
            subscription_id,
            client_id = %client_id,
            "WebSocket client registered"
        );

        Some((client_id, rx))
    }

    /// Removes a specific client by ID (called on disconnect).
    pub fn remove_client(&self, tenant_id: &str, subscription_id: &str, client_id: &str) {
        let key = (tenant_id.to_string(), subscription_id.to_string());

        if let Some(mut entry) = self.clients.get_mut(&key) {
            entry.retain(|client| client.id != client_id);
            let is_empty = entry.is_empty();
            drop(entry);

            // Clean up empty entries.
            if is_empty {
                self.clients.remove(&key);
            }
        }

        debug!(
            tenant_id,
            subscription_id, client_id, "WebSocket client removed"
        );
    }

    /// Broadcasts a notification to all connected clients for a subscription.
    ///
    /// Automatically prunes disconnected clients (closed channels) and drops
    /// a client whose queue is full, so one client that stopped reading
    /// cannot retain a copy of every later notification. Returns the number
    /// of clients that received the message.
    pub fn send_to_subscription(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        notification: &serde_json::Value,
    ) -> usize {
        let key = (tenant_id.to_string(), subscription_id.to_string());

        let Some(mut entry) = self.clients.get_mut(&key) else {
            return 0;
        };
        let payload = match serde_json::to_vec(notification) {
            Ok(json) => Bytes::from(json),
            Err(e) => {
                warn!(
                    tenant_id,
                    subscription_id,
                    error = %e,
                    "WebSocket notification could not be serialized; not sent"
                );
                return 0;
            }
        };

        let mut delivered = 0;
        let initial_count = entry.len();

        let now = Utc::now();

        // Send to all clients, removing those past their deadline and those
        // with closed or full channels.
        entry.retain(|client| {
            if client.is_past_deadline(now) {
                warn!(
                    tenant_id,
                    subscription_id,
                    client_id = %client.id,
                    "WebSocket client outlived the credential that bound it; dropping it"
                );
                return false;
            }
            match client.sender.try_send(payload.clone()) {
                Ok(()) => {
                    delivered += 1;
                    true
                }
                Err(TrySendError::Full(_)) => {
                    warn!(
                        tenant_id,
                        subscription_id,
                        client_id = %client.id,
                        queued = CLIENT_QUEUE_CAPACITY,
                        "WebSocket client is not draining its notifications; dropping it"
                    );
                    false
                }
                Err(TrySendError::Closed(_)) => {
                    debug!(client_id = %client.id, "Pruning disconnected WebSocket client");
                    false
                }
            }
        });

        let pruned = initial_count - entry.len();
        if pruned > 0 {
            warn!(
                tenant_id,
                subscription_id,
                pruned,
                "Pruned disconnected, lagging or expired WebSocket clients"
            );
        }

        // Clean up empty entries.
        if entry.is_empty() {
            drop(entry);
            self.clients.remove(&key);
        }

        delivered
    }

    /// Returns the number of connected clients for a subscription.
    pub fn client_count(&self, tenant_id: &str, subscription_id: &str) -> usize {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        self.clients.get(&key).map(|e| e.len()).unwrap_or(0)
    }

    /// Removes all clients for a subscription (called on deregistration).
    ///
    /// Dropping the senders causes receivers to return `None`, which
    /// triggers graceful close in the WebSocket handlers.
    pub fn remove_all_clients(&self, tenant_id: &str, subscription_id: &str) {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        if let Some((_, clients)) = self.clients.remove(&key) {
            debug!(
                tenant_id,
                subscription_id,
                count = clients.len(),
                "Removed all WebSocket clients for subscription"
            );
        }
    }
}

impl Default for WebSocketManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(payload: bytes::Bytes) -> serde_json::Value {
        serde_json::from_slice(&payload).expect("a notification is JSON")
    }
    use serde_json::json;

    /// Every client's queue holds the same serialized bytes: a broadcast is
    /// serialized once and not copied per client (#2721).
    #[tokio::test]
    async fn a_broadcast_shares_one_payload_between_clients() {
        let mgr = WebSocketManager::new();
        let (_a, mut rx_a) = mgr.register_client("t1", "sub-1").unwrap();
        let (_b, mut rx_b) = mgr.register_client("t1", "sub-1").unwrap();

        let notification = json!({"resourceType": "Bundle", "entry": ["x"]});
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &notification), 2);
        let a = rx_a.recv().await.unwrap();
        let b = rx_b.recv().await.unwrap();
        assert_eq!(a.as_ptr(), b.as_ptr(), "both clients hold one buffer");
        assert_eq!(json(a), notification);
    }

    /// A subscription takes at most `MAX_CLIENTS_PER_SUBSCRIPTION` clients; a
    /// client that disconnects frees its place (#2721).
    #[tokio::test]
    async fn a_subscription_binds_at_most_the_client_cap() {
        let mgr = WebSocketManager::new();
        let mut held: Vec<_> = (0..MAX_CLIENTS_PER_SUBSCRIPTION)
            .map(|i| {
                mgr.register_client("t1", "sub-1")
                    .unwrap_or_else(|| panic!("client {i} fits"))
            })
            .collect();
        assert!(mgr.register_client("t1", "sub-1").is_none());
        assert!(
            mgr.register_client("t1", "sub-2").is_some(),
            "the cap is per subscription"
        );

        drop(held.pop());
        assert!(
            mgr.register_client("t1", "sub-1").is_some(),
            "a disconnected client's place is free again"
        );
    }

    #[tokio::test]
    async fn test_register_and_receive() {
        let mgr = WebSocketManager::new();
        let (_client_id, mut rx) = mgr.register_client("t1", "sub-1").unwrap();

        let notification = json!({"resourceType": "Bundle", "type": "history"});
        let count = mgr.send_to_subscription("t1", "sub-1", &notification);

        assert_eq!(count, 1);
        let received = json(rx.recv().await.unwrap());
        assert_eq!(received, notification);
    }

    #[tokio::test]
    async fn test_multi_client_broadcast() {
        let mgr = WebSocketManager::new();
        let (_id1, mut rx1) = mgr.register_client("t1", "sub-1").unwrap();
        let (_id2, mut rx2) = mgr.register_client("t1", "sub-1").unwrap();

        let notification = json!({"type": "event-notification"});
        let count = mgr.send_to_subscription("t1", "sub-1", &notification);

        assert_eq!(count, 2);
        assert_eq!(json(rx1.recv().await.unwrap()), notification);
        assert_eq!(json(rx2.recv().await.unwrap()), notification);
    }

    #[tokio::test]
    async fn test_disconnected_client_pruned() {
        let mgr = WebSocketManager::new();
        let (_id1, rx1) = mgr.register_client("t1", "sub-1").unwrap();
        let (_id2, mut rx2) = mgr.register_client("t1", "sub-1").unwrap();

        // Drop rx1 to simulate disconnect.
        drop(rx1);

        let notification = json!({"type": "event-notification"});
        let count = mgr.send_to_subscription("t1", "sub-1", &notification);

        assert_eq!(count, 1);
        assert_eq!(json(rx2.recv().await.unwrap()), notification);
        assert_eq!(mgr.client_count("t1", "sub-1"), 1);
    }

    #[test]
    fn test_remove_client() {
        let mgr = WebSocketManager::new();
        let (id1, _rx1) = mgr.register_client("t1", "sub-1").unwrap();
        let (_id2, _rx2) = mgr.register_client("t1", "sub-1").unwrap();

        assert_eq!(mgr.client_count("t1", "sub-1"), 2);

        mgr.remove_client("t1", "sub-1", &id1);
        assert_eq!(mgr.client_count("t1", "sub-1"), 1);
    }

    #[test]
    fn test_remove_all_clients() {
        let mgr = WebSocketManager::new();
        let (_id1, _rx1) = mgr.register_client("t1", "sub-1").unwrap();
        let (_id2, _rx2) = mgr.register_client("t1", "sub-1").unwrap();

        mgr.remove_all_clients("t1", "sub-1");
        assert_eq!(mgr.client_count("t1", "sub-1"), 0);
    }

    #[tokio::test]
    async fn test_remove_all_closes_receivers() {
        let mgr = WebSocketManager::new();
        let (_id1, mut rx1) = mgr.register_client("t1", "sub-1").unwrap();

        mgr.remove_all_clients("t1", "sub-1");

        // Receiver should return None (channel closed).
        assert!(rx1.recv().await.is_none());
    }

    /// A client that stopped reading keeps its queued notifications until the
    /// queue is full, then is dropped: nothing more is retained for it, and
    /// the handler sees the channel end after the queued ones.
    #[tokio::test]
    async fn test_a_client_that_stops_draining_is_dropped_once_its_queue_is_full() {
        let mgr = WebSocketManager::new();
        let (_stalled, mut stalled_rx) = mgr.register_client("t1", "sub-1").unwrap();
        let (_draining, mut draining_rx) = mgr.register_client("t1", "sub-1").unwrap();

        for i in 0..CLIENT_QUEUE_CAPACITY {
            let n = json!({"type": "event-notification", "n": i});
            assert_eq!(mgr.send_to_subscription("t1", "sub-1", &n), 2, "{i}");
            assert_eq!(json(draining_rx.recv().await.unwrap()), n);
        }
        assert_eq!(mgr.client_count("t1", "sub-1"), 2);

        let overflow = json!({"type": "event-notification", "n": "overflow"});
        assert_eq!(
            mgr.send_to_subscription("t1", "sub-1", &overflow),
            1,
            "only the draining client receives the one past the capacity"
        );
        assert_eq!(mgr.client_count("t1", "sub-1"), 1);
        assert_eq!(json(draining_rx.recv().await.unwrap()), overflow);
        // The dropped client's receiver reports closed while its queue is
        // still full: the signal the connection handler stops on, rather
        // than delivering the backlog (#2720).
        assert!(stalled_rx.is_closed());
        assert!(!draining_rx.is_closed());

        let mut queued = 0;
        while let Some(n) = stalled_rx.recv().await.map(json) {
            assert_ne!(n, overflow, "nothing was queued past the capacity");
            queued += 1;
        }
        assert_eq!(queued, CLIENT_QUEUE_CAPACITY);
    }

    /// A client bound until a deadline receives notifications before it and
    /// none after it: the broadcast releases it and closes its receiver.
    #[tokio::test]
    async fn a_client_past_its_deadline_is_dropped_by_the_next_broadcast() {
        let mgr = WebSocketManager::new();
        let deadline = Utc::now() + chrono::Duration::milliseconds(300);
        let (_expiring, mut expiring_rx) = mgr
            .register_client_until("t1", "sub-1", Some(deadline))
            .unwrap();
        let (_unbounded, mut unbounded_rx) = mgr.register_client("t1", "sub-1").unwrap();

        let before = json!({"type": "event-notification", "n": 1});
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &before), 2);
        assert_eq!(json(expiring_rx.recv().await.unwrap()), before);
        assert_eq!(json(unbounded_rx.recv().await.unwrap()), before);

        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        let after = json!({"type": "event-notification", "n": 2});
        assert_eq!(
            mgr.send_to_subscription("t1", "sub-1", &after),
            1,
            "only the client without a deadline receives it"
        );
        assert_eq!(json(unbounded_rx.recv().await.unwrap()), after);
        assert!(expiring_rx.recv().await.is_none());
        assert_eq!(mgr.client_count("t1", "sub-1"), 1);
    }

    /// The last client of a subscription leaving through its deadline leaves
    /// no entry behind.
    #[tokio::test]
    async fn a_subscription_whose_only_client_expired_has_no_clients() {
        let mgr = WebSocketManager::new();
        let deadline = Utc::now() + chrono::Duration::milliseconds(100);
        let (_id, mut rx) = mgr
            .register_client_until("t1", "sub-1", Some(deadline))
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let n = json!({"type": "event-notification"});
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &n), 0);
        assert!(rx.recv().await.is_none());
        assert_eq!(mgr.client_count("t1", "sub-1"), 0);
    }

    /// A bind whose credential has already expired is refused, and a client
    /// past its deadline does not hold a place against the client cap.
    #[tokio::test]
    async fn an_expired_deadline_neither_binds_nor_holds_a_place() {
        let mgr = WebSocketManager::new();
        let past = Utc::now() - chrono::Duration::seconds(1);
        assert!(
            mgr.register_client_until("t1", "sub-1", Some(past))
                .is_none()
        );
        assert_eq!(mgr.client_count("t1", "sub-1"), 0);

        let deadline = Utc::now() + chrono::Duration::milliseconds(100);
        let _held: Vec<_> = (0..MAX_CLIENTS_PER_SUBSCRIPTION)
            .map(|i| {
                mgr.register_client_until("t1", "sub-1", Some(deadline))
                    .unwrap_or_else(|| panic!("client {i} fits"))
            })
            .collect();
        assert!(mgr.register_client("t1", "sub-1").is_none());

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            mgr.register_client("t1", "sub-1").is_some(),
            "expired clients free their places"
        );
        assert_eq!(mgr.client_count("t1", "sub-1"), 1);
    }

    #[test]
    fn test_send_to_nonexistent_subscription() {
        let mgr = WebSocketManager::new();
        let notification = json!({"type": "event-notification"});
        let count = mgr.send_to_subscription("t1", "sub-1", &notification);
        assert_eq!(count, 0);
    }

    #[test]
    fn test_client_count_empty() {
        let mgr = WebSocketManager::new();
        assert_eq!(mgr.client_count("t1", "sub-1"), 0);
    }
}
