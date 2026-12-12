//! WebSocket client connection manager.
//!
//! Tracks connected WebSocket clients per subscription. The subscriptions
//! crate uses this to broadcast notifications, while the REST crate uses
//! it to register new connections from the WebSocket upgrade handler.
//!
//! Each client has a bounded queue of notifications
//! ([`CLIENT_QUEUE_CAPACITY`] unless configured otherwise). A client that
//! stops reading its socket stops draining the queue; once the queue is full
//! the client is dropped rather than letting every further matching write
//! retain another bundle in the process until the socket closes. The client
//! reconnects and reads what it missed from `$events`, which lists only the
//! most recent events, by reference.
//!
//! A client that keeps its queue below that limit can still be far behind, so
//! each queued notification carries the time it was queued and the connection
//! handler closes a client that does not take one in time.
//!
//! A notification is serialized once per broadcast and every client's queue
//! holds a reference-counted handle to the same bytes, so the memory a
//! broadcast retains does not grow with the number of clients. One requester
//! has at most [`MAX_CLIENTS_PER_REQUESTER`] clients bound to a subscription,
//! so it cannot take the places other requesters bind to, and a subscription
//! has at most [`MAX_CLIENTS_PER_SUBSCRIPTION`] bound clients in all.
//!
//! The serialized notifications held for clients, across every tenant and
//! subscription, are bounded in bytes ([`DEFAULT_MAX_QUEUED_BYTES`] unless
//! configured). Each notification counts once from the moment it is queued
//! until the last client lets go of it. A notification that does not fit is
//! not queued: the clients with the longest backlog are dropped so their
//! notifications are released, and so are the clients of the subscription
//! that missed it.
//!
//! Each tenant may hold at most its share of that budget (the engine sets it
//! from the configuration, half the budget by default; a manager built
//! without one gives a tenant the whole budget). A notification that does not fit in its tenant's share
//! is not queued either, and the clients dropped to make room are that
//! tenant's own, so a tenant whose clients stop reading cannot make another
//! tenant's notifications miss the budget (#3444).
//!
//! The bound clients of one tenant, and of the whole process, can be capped
//! too; a bind past either cap is refused with a [`WsBindRefused`] naming it.
//! A client's place in those counts is held by its [`WsClientReceiver`], so a
//! client the manager dropped still counts until its connection's handler ends.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::{TryRecvError, TrySendError};
use tokio::time::Instant;
use tracing::{debug, warn};
use uuid::Uuid;

/// Notifications a bound client may have waiting, by default, before it
/// counts as not draining and is dropped.
pub const CLIENT_QUEUE_CAPACITY: usize = 256;

/// Clients one requester may have bound to one subscription at a time. A
/// further bind is refused until one of them disconnects.
pub const MAX_CLIENTS_PER_REQUESTER: usize = 16;

/// Clients one subscription may have bound at a time across all its
/// requesters.
pub const MAX_CLIENTS_PER_SUBSCRIPTION: usize = 256;

/// Bytes of serialized notifications the clients of one process may hold
/// between them when no other budget is configured.
pub const DEFAULT_MAX_QUEUED_BYTES: usize = 256 * 1024 * 1024;

/// One serialized notification bundle (JSON text). Cloning it shares the
/// bytes.
pub type WsPayload = Bytes;

/// What one tenant's WebSocket clients hold between them.
#[derive(Default)]
struct TenantUsage {
    /// Bytes of the tenant's notifications some client still holds.
    queued_bytes: AtomicUsize,
    /// The tenant's bound clients.
    clients: AtomicUsize,
}

/// The bytes of one notification, counted against the manager's budget and
/// its tenant's share until the last handle to them is dropped.
struct QueuedPayload {
    json: Vec<u8>,
    queued_bytes: Arc<AtomicUsize>,
    tenant: Arc<TenantUsage>,
}

impl AsRef<[u8]> for QueuedPayload {
    fn as_ref(&self) -> &[u8] {
        &self.json
    }
}

impl Drop for QueuedPayload {
    fn drop(&mut self) {
        let size = self.json.len();
        self.queued_bytes.fetch_sub(size, Ordering::AcqRel);
        self.tenant.queued_bytes.fetch_sub(size, Ordering::AcqRel);
    }
}

/// A bound client's place in its tenant's and the process's client counts.
/// It travels with the client's [`WsClientReceiver`], so it is given back
/// when the connection's handler lets go of the receiver, not when the
/// manager stops listing the client: a client dropped for not reading still
/// holds its connection, and the frame being written to it, until its
/// handler ends.
struct ClientSlot {
    clients: Arc<AtomicUsize>,
    tenant: Arc<TenantUsage>,
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.clients.fetch_sub(1, Ordering::AcqRel);
        self.tenant.clients.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A notification in a client's queue.
#[derive(Debug, Clone)]
pub struct QueuedNotification {
    /// The serialized notification bundle.
    pub payload: WsPayload,
    /// When the notification was queued for the client.
    pub queued_at: Instant,
}

/// Sender half given to a connected WebSocket client.
pub type WsClientSender = mpsc::Sender<QueuedNotification>;

/// Receiver half given to the handler of a bound WebSocket connection.
///
/// It is the client's queue of notifications and also its place in the
/// bound-client counts of its tenant and of the process: the place is given
/// back when this is dropped. The handler keeps it until the connection is
/// done, so a client the manager has dropped still counts while its
/// connection is open.
pub struct WsClientReceiver {
    receiver: mpsc::Receiver<QueuedNotification>,
    too_slow: Arc<AtomicBool>,
    _slot: ClientSlot,
}

impl WsClientReceiver {
    /// The next queued notification, or `None` once the queue is empty and the
    /// manager has released the client. Cancel safe.
    pub async fn recv(&mut self) -> Option<WsPayload> {
        Some(self.recv_queued().await?.payload)
    }

    /// Like [`recv`](Self::recv), with the time the notification was queued.
    /// Cancel safe.
    pub async fn recv_queued(&mut self) -> Option<QueuedNotification> {
        self.receiver.recv().await
    }

    /// The next notification if one is already queued.
    pub fn try_recv(&mut self) -> Result<WsPayload, TryRecvError> {
        Ok(self.receiver.try_recv()?.payload)
    }

    /// Whether the manager released the client because it was not draining
    /// its notifications: its own queue was full, or it had the longest
    /// backlog when a notification did not fit in the byte budget.
    pub fn was_too_slow(&self) -> bool {
        self.too_slow.load(Ordering::Acquire)
    }

    /// Lets go of the notifications still queued and accepts no more, while
    /// keeping the client's place in the bound-client counts. For a handler
    /// that is done delivering but whose connection is still open, such as
    /// while its close frame is being sent.
    pub fn discard_queue(&mut self) {
        self.receiver.close();
        while self.receiver.try_recv().is_ok() {}
    }
}

impl Deref for WsClientReceiver {
    type Target = mpsc::Receiver<QueuedNotification>;

    fn deref(&self) -> &Self::Target {
        &self.receiver
    }
}

impl DerefMut for WsClientReceiver {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.receiver
    }
}

/// Notifications waiting in a client's queue.
fn backlog(sender: &WsClientSender) -> usize {
    sender.max_capacity() - sender.capacity()
}

/// Adds `amount` to `counter` unless that takes it past `limit`.
// `fetch_update` is deprecated from Rust 1.98 in favour of `try_update`,
// which is unstable on the 1.90 MSRV.
#[allow(deprecated)]
fn try_add(counter: &AtomicUsize, amount: usize, limit: usize) -> bool {
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
            held.checked_add(amount).filter(|total| *total <= limit)
        })
        .is_ok()
}

/// The byte budget a notification did not fit in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BudgetFull {
    /// Its tenant's share.
    Tenant,
    /// The budget of the whole process.
    Process,
}

/// Why [`WebSocketManager::register_client`] refused a bind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsBindRefused {
    /// The caller the binding token was issued to has
    /// [`MAX_CLIENTS_PER_REQUESTER`] clients bound to the subscription.
    Requester { limit: usize },
    /// The subscription has [`MAX_CLIENTS_PER_SUBSCRIPTION`] bound clients.
    Subscription { limit: usize },
    /// The tenant has the bound clients
    /// `HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT` allows.
    Tenant { limit: usize },
    /// The process has the bound clients `HFS_SUBSCRIPTION_WS_MAX_CLIENTS`
    /// allows.
    Process { limit: usize },
    /// The credential that authorized the bind has already expired.
    CredentialExpired,
}

impl WsBindRefused {
    /// The reason sent in the `1008` close frame that refuses the bind.
    pub fn close_reason(&self) -> &'static str {
        match self {
            Self::Requester { .. } | Self::Subscription { .. } => "too-many-clients",
            Self::Tenant { .. } => "too-many-clients-per-tenant",
            Self::Process { .. } => "too-many-clients-on-server",
            Self::CredentialExpired => "credential-expired",
        }
    }

    /// The client limit that was reached, when the bind was refused for one.
    pub fn limit(&self) -> Option<usize> {
        match *self {
            Self::Requester { limit }
            | Self::Subscription { limit }
            | Self::Tenant { limit }
            | Self::Process { limit } => Some(limit),
            Self::CredentialExpired => None,
        }
    }
}

impl fmt::Display for WsBindRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Requester { limit } => write!(
                f,
                "the caller has the most bound WebSocket clients allowed on this subscription \
                 ({limit})"
            ),
            Self::Subscription { limit } => write!(
                f,
                "the subscription has the most bound WebSocket clients allowed ({limit})"
            ),
            Self::Tenant { limit } => write!(
                f,
                "the tenant has the most bound WebSocket clients allowed \
                 (HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT={limit})"
            ),
            Self::Process { limit } => write!(
                f,
                "the server has the most bound WebSocket clients allowed \
                 (HFS_SUBSCRIPTION_WS_MAX_CLIENTS={limit})"
            ),
            Self::CredentialExpired => write!(
                f,
                "the credential that authorized the bind has already expired"
            ),
        }
    }
}

impl std::error::Error for WsBindRefused {}

/// One bound client of a subscription.
struct BoundClient {
    id: String,
    sender: WsClientSender,
    /// Who requested the binding token, or `None` for an unidentified caller.
    requester: Option<String>,
    /// When the stream ends, if it has a deadline: the expiry of the
    /// credential that authorized the bind or the end of the longest
    /// lifetime a stream may have, whichever is sooner. Nothing is delivered
    /// to the client from then on.
    deadline: Option<DateTime<Utc>>,
    /// Shared with the client's [`WsClientReceiver`].
    too_slow: Arc<AtomicBool>,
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
    /// Notifications a client may have waiting.
    queue_capacity: usize,
    /// Bytes of the notifications some client still holds.
    queued_bytes: Arc<AtomicUsize>,
    max_queued_bytes: usize,
    /// A tenant's share of `max_queued_bytes`; `None` is all of it.
    max_queued_bytes_per_tenant: Option<usize>,
    /// Clients bound in every tenant and subscription.
    bound_clients: Arc<AtomicUsize>,
    /// `None` is no limit.
    max_clients: Option<usize>,
    /// `None` is no limit beyond `max_clients`.
    max_clients_per_tenant: Option<usize>,
    /// Usage per tenant id.
    tenants: DashMap<String, Arc<TenantUsage>>,
}

impl WebSocketManager {
    /// Creates a new empty manager.
    pub fn new() -> Self {
        Self {
            clients: DashMap::new(),
            queue_capacity: CLIENT_QUEUE_CAPACITY,
            queued_bytes: Arc::new(AtomicUsize::new(0)),
            max_queued_bytes: DEFAULT_MAX_QUEUED_BYTES,
            max_queued_bytes_per_tenant: None,
            bound_clients: Arc::new(AtomicUsize::new(0)),
            max_clients: None,
            max_clients_per_tenant: None,
            tenants: DashMap::new(),
        }
    }

    /// Sets how many notifications a client registered from now on may have
    /// waiting. Must be at least 1.
    pub fn with_queue_capacity(mut self, queue_capacity: usize) -> Self {
        self.queue_capacity = queue_capacity;
        self
    }

    /// Sets the bytes of serialized notifications all clients may hold
    /// between them. A notification larger than this is never delivered.
    pub fn with_max_queued_bytes(mut self, max_queued_bytes: usize) -> Self {
        self.max_queued_bytes = max_queued_bytes;
        self
    }

    /// Sets the bytes of serialized notifications the clients of one tenant
    /// may hold between them. A share above the process budget is the
    /// process budget, which is also the default.
    pub fn with_max_queued_bytes_per_tenant(mut self, max_queued_bytes: usize) -> Self {
        self.max_queued_bytes_per_tenant = Some(max_queued_bytes);
        self
    }

    /// Sets the clients that may be bound at once in every tenant and
    /// subscription. `None`, the default, is no limit.
    pub fn with_max_clients(mut self, max_clients: Option<usize>) -> Self {
        self.max_clients = max_clients;
        self
    }

    /// Sets the clients one tenant may have bound at once. `None`, the
    /// default, leaves only the process limit.
    pub fn with_max_clients_per_tenant(mut self, max_clients: Option<usize>) -> Self {
        self.max_clients_per_tenant = max_clients;
        self
    }

    /// Bytes of the notifications some client has yet to let go of.
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Acquire)
    }

    /// Bytes of one tenant's notifications some client has yet to let go of.
    pub fn tenant_queued_bytes(&self, tenant_id: &str) -> usize {
        self.tenants
            .get(tenant_id)
            .map_or(0, |usage| usage.queued_bytes.load(Ordering::Acquire))
    }

    /// Bound connections in every tenant and subscription whose handler
    /// still holds its [`WsClientReceiver`]. A client the manager dropped
    /// counts until its handler ends.
    pub fn bound_clients(&self) -> usize {
        self.bound_clients.load(Ordering::Acquire)
    }

    /// Clients bound in one tenant, counted as [`Self::bound_clients`] does.
    pub fn tenant_bound_clients(&self, tenant_id: &str) -> usize {
        self.tenants
            .get(tenant_id)
            .map_or(0, |usage| usage.clients.load(Ordering::Acquire))
    }

    /// The bytes one tenant's clients may hold between them.
    fn tenant_byte_limit(&self) -> usize {
        self.max_queued_bytes_per_tenant
            .map_or(self.max_queued_bytes, |share| {
                share.min(self.max_queued_bytes)
            })
    }

    fn tenant(&self, tenant_id: &str) -> Arc<TenantUsage> {
        if let Some(usage) = self.tenants.get(tenant_id) {
            return Arc::clone(usage.value());
        }
        Arc::clone(
            self.tenants
                .entry(tenant_id.to_string())
                .or_default()
                .value(),
        )
    }

    /// Counts `json` against the tenant's share and the process budget and
    /// wraps it so both counts are given back when the last client drops it.
    /// Says which budget is full when it does not fit.
    fn reserve(&self, tenant_id: &str, json: Vec<u8>) -> Result<WsPayload, BudgetFull> {
        let size = json.len();
        let tenant = self.tenant(tenant_id);
        if !try_add(&tenant.queued_bytes, size, self.tenant_byte_limit()) {
            return Err(BudgetFull::Tenant);
        }
        if !try_add(&self.queued_bytes, size, self.max_queued_bytes) {
            tenant.queued_bytes.fetch_sub(size, Ordering::AcqRel);
            return Err(BudgetFull::Process);
        }
        Ok(Bytes::from_owner(QueuedPayload {
            json,
            queued_bytes: Arc::clone(&self.queued_bytes),
            tenant,
        }))
    }

    /// Drops the clients with the longest backlog, among one tenant's
    /// subscriptions or, with `None`, every tenant's, so the notifications
    /// queued for them are released when their connections close. They are
    /// marked too slow, like a client whose own queue overflowed. Returns
    /// how many were dropped; none when no client in scope has anything
    /// queued.
    fn drop_slowest_clients(&self, tenant_id: Option<&str>) -> usize {
        let in_scope =
            |key: &(String, String)| tenant_id.is_none_or(|tenant_id| key.0 == tenant_id);
        let mut longest = 0;
        for entry in self.clients.iter() {
            if !in_scope(entry.key()) {
                continue;
            }
            for client in entry.value() {
                longest = longest.max(backlog(&client.sender));
            }
        }
        if longest == 0 {
            return 0;
        }
        let mut dropped = 0;
        self.clients.retain(|key, clients| {
            if !in_scope(key) {
                return true;
            }
            let before = clients.len();
            clients.retain(|client| {
                if backlog(&client.sender) < longest {
                    return true;
                }
                client.too_slow.store(true, Ordering::Release);
                false
            });
            dropped += before - clients.len();
            !clients.is_empty()
        });
        dropped
    }

    /// Takes a place in the tenant's and the process's client counts.
    fn take_client_slot(&self, tenant_id: &str) -> Result<ClientSlot, WsBindRefused> {
        let tenant = self.tenant(tenant_id);
        let tenant_limit = self.max_clients_per_tenant.unwrap_or(usize::MAX);
        if !try_add(&tenant.clients, 1, tenant_limit) {
            return Err(WsBindRefused::Tenant {
                limit: tenant_limit,
            });
        }
        let limit = self.max_clients.unwrap_or(usize::MAX);
        if !try_add(&self.bound_clients, 1, limit) {
            tenant.clients.fetch_sub(1, Ordering::AcqRel);
            return Err(WsBindRefused::Process { limit });
        }
        Ok(ClientSlot {
            clients: Arc::clone(&self.bound_clients),
            tenant,
        })
    }

    /// Registers a new WebSocket client for a subscription.
    ///
    /// Returns `(client_id, receiver)`. The caller (WebSocket handler) reads
    /// notifications from the receiver and forwards them over the socket.
    /// The receiver is closed ([`WsClientReceiver::is_closed`]) as soon as the
    /// subscription is deregistered or the client's queue overflows, while the
    /// queued notifications are still buffered; the handler stops there
    /// instead of draining them. [`WsClientReceiver::was_too_slow`] tells the
    /// two apart.
    ///
    /// Refuses the bind when callers without an identity already have
    /// [`MAX_CLIENTS_PER_REQUESTER`] clients bound to the subscription, when
    /// the subscription has [`MAX_CLIENTS_PER_SUBSCRIPTION`] connected
    /// clients, or when the tenant or the process has the most bound clients
    /// configured.
    ///
    /// The client has no deadline; see
    /// [`register_client_until`](Self::register_client_until).
    pub fn register_client(
        &self,
        tenant_id: &str,
        subscription_id: &str,
    ) -> Result<(String, WsClientReceiver), WsBindRefused> {
        self.register_client_until(tenant_id, subscription_id, None)
    }

    /// Registers a client like [`register_client`](Self::register_client),
    /// bound until `deadline`: the sooner of the time the credential that
    /// authorized the bind expires and the end of the longest lifetime a
    /// stream may have, or `None` for no deadline. The caller has no
    /// identity; see [`register_client_for`](Self::register_client_for).
    pub fn register_client_until(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        deadline: Option<DateTime<Utc>>,
    ) -> Result<(String, WsClientReceiver), WsBindRefused> {
        self.register_client_for(tenant_id, subscription_id, None, deadline)
    }

    /// Registers a client like
    /// [`register_client_until`](Self::register_client_until), bound by
    /// `requester`: an opaque key identifying the caller the binding token was
    /// issued to, or `None` for a caller without an identity. Callers without
    /// an identity share one allowance.
    ///
    /// Returns `(client_id, receiver)`. The caller (WebSocket handler) reads
    /// notifications from the receiver and forwards them over the socket.
    /// The receiver is closed ([`WsClientReceiver::is_closed`]) as soon as the
    /// subscription is deregistered or the client's queue overflows, while the
    /// queued notifications are still buffered; the handler stops there
    /// instead of draining them. [`WsClientReceiver::was_too_slow`] tells the
    /// two apart.
    ///
    /// A client past its deadline is released the next time its subscription
    /// is broadcast to or bound: its receiver closes and it receives nothing
    /// further.
    ///
    /// Refuses the bind when `deadline` has already passed, when the
    /// requester already has [`MAX_CLIENTS_PER_REQUESTER`] clients bound to
    /// the subscription, when the subscription has
    /// [`MAX_CLIENTS_PER_SUBSCRIPTION`] across all requesters, or when the
    /// tenant or the process has the most bound clients configured.
    pub fn register_client_for(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        requester: Option<&str>,
        deadline: Option<DateTime<Utc>>,
    ) -> Result<(String, WsClientReceiver), WsBindRefused> {
        let now = Utc::now();
        if deadline.is_some_and(|deadline| deadline <= now) {
            return Err(refuse_bind(
                tenant_id,
                subscription_id,
                WsBindRefused::CredentialExpired,
            ));
        }
        let slot = match self.take_client_slot(tenant_id) {
            Ok(slot) => slot,
            Err(refused) => return Err(refuse_bind(tenant_id, subscription_id, refused)),
        };
        let mut entry = self
            .clients
            .entry((tenant_id.to_string(), subscription_id.to_string()))
            .or_default();
        entry.retain(|client| !client.sender.is_closed() && !client.is_past_deadline(now));
        let bound_by_requester = entry
            .iter()
            .filter(|client| client.requester.as_deref() == requester)
            .count();
        if bound_by_requester >= MAX_CLIENTS_PER_REQUESTER {
            drop(entry);
            drop(slot);
            let refused = WsBindRefused::Requester {
                limit: MAX_CLIENTS_PER_REQUESTER,
            };
            return Err(refuse_bind(tenant_id, subscription_id, refused));
        }
        if entry.len() >= MAX_CLIENTS_PER_SUBSCRIPTION {
            drop(entry);
            drop(slot);
            let refused = WsBindRefused::Subscription {
                limit: MAX_CLIENTS_PER_SUBSCRIPTION,
            };
            return Err(refuse_bind(tenant_id, subscription_id, refused));
        }
        let (tx, queue) = mpsc::channel(self.queue_capacity);
        let too_slow = Arc::new(AtomicBool::new(false));
        let client_id = Uuid::new_v4().to_string();
        entry.push(BoundClient {
            id: client_id.clone(),
            sender: tx,
            requester: requester.map(str::to_string),
            deadline,
            too_slow: Arc::clone(&too_slow),
        });
        drop(entry);

        debug!(
            tenant_id,
            subscription_id,
            client_id = %client_id,
            "WebSocket client registered"
        );

        Ok((
            client_id,
            WsClientReceiver {
                receiver: queue,
                too_slow,
                _slot: slot,
            },
        ))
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
    ///
    /// When the notification does not fit in the byte budget it is queued
    /// for nobody: the clients with the longest backlog are dropped, as are
    /// this subscription's clients, which reconnect and replay. When it is
    /// the tenant's share that is full, only that tenant's clients are
    /// dropped.
    pub fn send_to_subscription(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        notification: &serde_json::Value,
    ) -> usize {
        let key = (tenant_id.to_string(), subscription_id.to_string());

        if !self.clients.contains_key(&key) {
            return 0;
        }
        let json = match serde_json::to_vec(notification) {
            Ok(json) => json,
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
        let size = json.len();
        let payload = match self.reserve(tenant_id, json) {
            Ok(payload) => payload,
            Err(full) => {
                let (budget, scope, limit) = match full {
                    BudgetFull::Tenant => ("tenant", Some(tenant_id), self.tenant_byte_limit()),
                    BudgetFull::Process => ("process", None, self.max_queued_bytes),
                };
                let slowest_dropped = self.drop_slowest_clients(scope);
                let missed = self
                    .clients
                    .remove(&key)
                    .map_or(0, |(_, clients)| clients.len());
                warn!(
                    tenant_id,
                    subscription_id,
                    size,
                    budget,
                    queued_bytes = self.queued_bytes(),
                    tenant_queued_bytes = self.tenant_queued_bytes(tenant_id),
                    limit,
                    slowest_dropped,
                    missed,
                    "WebSocket notification does not fit in the queued-bytes budget; not sent, lagging clients and this subscription's clients dropped"
                );
                return 0;
            }
        };
        let notification = QueuedNotification {
            payload,
            queued_at: Instant::now(),
        };
        let Some(mut entry) = self.clients.get_mut(&key) else {
            return 0;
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
            match client.sender.try_send(notification.clone()) {
                Ok(()) => {
                    delivered += 1;
                    true
                }
                Err(TrySendError::Full(_)) => {
                    client.too_slow.store(true, Ordering::Release);
                    warn!(
                        tenant_id,
                        subscription_id,
                        client_id = %client.id,
                        queued = self.queue_capacity,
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

fn refuse_bind(tenant_id: &str, subscription_id: &str, refused: WsBindRefused) -> WsBindRefused {
    warn!(
        tenant_id,
        subscription_id,
        limit = refused.limit(),
        reason = refused.close_reason(),
        "WebSocket bind refused: {refused}"
    );
    refused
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

    /// A requester binds at most `MAX_CLIENTS_PER_REQUESTER` clients to a
    /// subscription; a client that disconnects frees its place. Callers
    /// without an identity are one requester.
    #[tokio::test]
    async fn a_requester_binds_at_most_the_client_cap() {
        let mgr = WebSocketManager::new();
        let mut held: Vec<_> = (0..MAX_CLIENTS_PER_REQUESTER)
            .map(|i| {
                mgr.register_client("t1", "sub-1")
                    .unwrap_or_else(|e| panic!("client {i} fits: {e}"))
            })
            .collect();
        let refused = mgr.register_client("t1", "sub-1").err();
        assert_eq!(
            refused,
            Some(WsBindRefused::Requester {
                limit: MAX_CLIENTS_PER_REQUESTER
            })
        );
        assert_eq!(refused.unwrap().close_reason(), "too-many-clients");
        assert_eq!(
            mgr.tenant_bound_clients("t1"),
            MAX_CLIENTS_PER_REQUESTER,
            "a refused bind holds no place"
        );
        assert!(
            mgr.register_client("t1", "sub-2").is_ok(),
            "the cap is per subscription"
        );

        drop(held.pop());
        assert!(
            mgr.register_client("t1", "sub-1").is_ok(),
            "a disconnected client's place is free again"
        );
    }

    /// A requester at its cap keeps no other requester, identified or not,
    /// from binding.
    #[tokio::test]
    async fn a_requester_at_its_cap_does_not_refuse_another() {
        let mgr = WebSocketManager::new();
        let _held: Vec<_> = (0..MAX_CLIENTS_PER_REQUESTER)
            .map(|i| {
                mgr.register_client_for("t1", "sub-1", Some("mallory"), None)
                    .unwrap_or_else(|e| panic!("client {i} fits: {e}"))
            })
            .collect();
        assert_eq!(
            mgr.register_client_for("t1", "sub-1", Some("mallory"), None)
                .err(),
            Some(WsBindRefused::Requester {
                limit: MAX_CLIENTS_PER_REQUESTER
            })
        );
        let owner = mgr.register_client_for("t1", "sub-1", Some("owner"), None);
        assert!(owner.is_ok());
        let unidentified = mgr.register_client("t1", "sub-1");
        assert!(unidentified.is_ok());
    }

    /// All requesters together bind at most `MAX_CLIENTS_PER_SUBSCRIPTION`
    /// clients to a subscription.
    #[tokio::test]
    async fn a_subscription_binds_at_most_the_total_client_cap() {
        let mgr = WebSocketManager::new();
        let _held: Vec<_> = (0..MAX_CLIENTS_PER_SUBSCRIPTION)
            .map(|i| {
                let requester = format!("user-{}", i / MAX_CLIENTS_PER_REQUESTER);
                mgr.register_client_for("t1", "sub-1", Some(&requester), None)
                    .unwrap_or_else(|e| panic!("client {i} fits: {e}"))
            })
            .collect();
        assert_eq!(
            mgr.register_client_for("t1", "sub-1", Some("late"), None)
                .err(),
            Some(WsBindRefused::Subscription {
                limit: MAX_CLIENTS_PER_SUBSCRIPTION
            })
        );
        assert!(
            mgr.register_client_for("t1", "sub-2", Some("late"), None)
                .is_ok()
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
        assert!(
            !rx1.was_too_slow(),
            "a deregistered subscription's client was not too slow"
        );
    }

    /// The configured queue capacity replaces the default one.
    #[tokio::test]
    async fn a_client_is_dropped_at_the_configured_queue_capacity() {
        let mgr = WebSocketManager::new().with_queue_capacity(2);
        let (_id, rx) = mgr.register_client("t1", "sub-1").unwrap();

        let n = json!({"type": "event-notification"});
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &n), 1);
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &n), 1);
        assert!(!rx.is_closed());
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &n), 0);
        assert!(rx.is_closed());
        assert!(rx.was_too_slow());
    }

    /// A queued notification keeps the time it was queued, however long the
    /// client leaves it in the queue.
    #[tokio::test(start_paused = true)]
    async fn a_queued_notification_carries_the_time_it_was_queued() {
        let mgr = WebSocketManager::new();
        let (_id, mut rx) = mgr.register_client("t1", "sub-1").unwrap();

        let n = json!({"type": "event-notification"});
        mgr.send_to_subscription("t1", "sub-1", &n);
        tokio::time::advance(std::time::Duration::from_secs(5)).await;
        mgr.send_to_subscription("t1", "sub-1", &n);
        tokio::time::advance(std::time::Duration::from_secs(2)).await;

        let first = rx.recv_queued().await.unwrap();
        assert_eq!(first.queued_at.elapsed().as_secs(), 7);
        assert_eq!(json(first.payload), n);
        let second = rx.recv_queued().await.unwrap();
        assert_eq!(second.queued_at.elapsed().as_secs(), 2);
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
        assert!(stalled_rx.was_too_slow());
        assert!(!draining_rx.is_closed());
        assert!(!draining_rx.was_too_slow());

        let mut queued = 0;
        while let Some(n) = stalled_rx.recv().await.map(json) {
            assert_ne!(n, overflow, "nothing was queued past the capacity");
            queued += 1;
        }
        assert_eq!(queued, CLIENT_QUEUE_CAPACITY);
    }

    fn filler(size: usize) -> serde_json::Value {
        json!({"type": "event-notification", "filler": "x".repeat(size)})
    }

    fn serialized_len(notification: &serde_json::Value) -> usize {
        serde_json::to_vec(notification).unwrap().len()
    }

    /// A notification counts once however many clients hold it, and stops
    /// counting when the last of them lets go (#3076).
    #[tokio::test]
    async fn a_notification_counts_once_until_the_last_client_lets_go() {
        let mgr = WebSocketManager::new();
        let (_a, mut rx_a) = mgr.register_client("t1", "sub-1").unwrap();
        let (_b, mut rx_b) = mgr.register_client("t1", "sub-1").unwrap();
        assert_eq!(mgr.queued_bytes(), 0);

        let notification = filler(1000);
        let size = serialized_len(&notification);
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &notification), 2);
        assert_eq!(mgr.queued_bytes(), size);

        drop(rx_a.recv().await.unwrap());
        assert_eq!(mgr.queued_bytes(), size, "one client still holds it");
        let held = rx_b.recv().await.unwrap();
        assert_eq!(mgr.queued_bytes(), size, "held while it is being sent");
        drop(held);
        assert_eq!(mgr.queued_bytes(), 0);
    }

    /// A handler that is done delivering frees its queued notifications but
    /// keeps its place in the bound-client counts until it lets go of the
    /// receiver (#3444).
    #[tokio::test]
    async fn discarding_the_queue_frees_its_bytes_and_keeps_the_client_counted() {
        let mgr = WebSocketManager::new();
        let (id, mut rx) = mgr.register_client("t1", "sub-1").unwrap();
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &filler(1000)), 1);
        assert!(mgr.queued_bytes() > 0);

        rx.discard_queue();
        mgr.remove_client("t1", "sub-1", &id);
        assert_eq!(mgr.queued_bytes(), 0);
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &filler(1000)), 0);
        assert_eq!(mgr.bound_clients(), 1, "the connection is still open");
        assert_eq!(mgr.tenant_bound_clients("t1"), 1);

        drop(rx);
        assert_eq!(mgr.bound_clients(), 0);
        assert_eq!(mgr.tenant_bound_clients("t1"), 0);
    }

    /// A notification nobody is bound to receive is not counted.
    #[tokio::test]
    async fn a_notification_with_no_live_client_is_not_counted() {
        let mgr = WebSocketManager::new();
        let (_a, rx_a) = mgr.register_client("t1", "sub-1").unwrap();
        drop(rx_a);
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &filler(1000)), 0);
        assert_eq!(mgr.queued_bytes(), 0);
    }

    /// Clients that never read, one per subscription, cannot make the
    /// process hold more than the budget: more subscriptions do not buy more
    /// memory (#3076).
    #[tokio::test]
    async fn stalled_clients_on_many_subscriptions_share_one_budget() {
        let notification = filler(1000);
        let size = serialized_len(&notification);
        let budget = size * 20;
        let mgr = WebSocketManager::new().with_max_queued_bytes(budget);
        let subscriptions: Vec<String> = (0..8).map(|i| format!("sub-{i}")).collect();
        let stalled: Vec<_> = subscriptions
            .iter()
            .map(|id| mgr.register_client("t1", id).unwrap().1)
            .collect();

        let mut refused = false;
        for round in 0..CLIENT_QUEUE_CAPACITY {
            for id in &subscriptions {
                let delivered = mgr.send_to_subscription("t1", id, &notification);
                refused |= delivered == 0;
                assert!(
                    mgr.queued_bytes() <= budget,
                    "round {round}: {} bytes queued, budget {budget}",
                    mgr.queued_bytes()
                );
            }
        }
        assert!(refused, "the budget is reached well before any queue fills");
        assert!(
            stalled.iter().all(|rx| rx.is_closed()),
            "every stalled client was dropped"
        );
        for id in &subscriptions {
            assert_eq!(mgr.client_count("t1", id), 0);
        }

        drop(stalled);
        assert_eq!(mgr.queued_bytes(), 0, "closing the connections frees it");
        let (_fresh, mut fresh_rx) = mgr.register_client("t1", "sub-0").unwrap();
        assert_eq!(mgr.send_to_subscription("t1", "sub-0", &notification), 1);
        assert_eq!(json(fresh_rx.recv().await.unwrap()), notification);
    }

    /// When a notification does not fit, the client with the longest backlog
    /// is dropped wherever it is bound, the subscription that missed the
    /// notification loses its clients, and a client with nothing queued on
    /// another subscription stays bound.
    #[tokio::test]
    async fn a_refused_notification_drops_the_slowest_and_the_clients_that_missed_it() {
        let notification = filler(1000);
        let size = serialized_len(&notification);
        let mgr = WebSocketManager::new().with_max_queued_bytes(size * 3);
        let (_stalled, stalled_rx) = mgr.register_client("t1", "stalled").unwrap();
        let (_idle, idle_rx) = mgr.register_client("t2", "idle").unwrap();
        let (_target, target_rx) = mgr.register_client("t2", "target").unwrap();

        for _ in 0..3 {
            assert_eq!(mgr.send_to_subscription("t1", "stalled", &notification), 1);
        }
        assert_eq!(mgr.queued_bytes(), size * 3);

        assert_eq!(mgr.send_to_subscription("t2", "target", &notification), 0);
        assert!(stalled_rx.is_closed(), "the longest backlog is dropped");
        assert!(stalled_rx.was_too_slow(), "and is told it was too slow");
        assert!(target_rx.is_closed(), "its clients missed a notification");
        assert!(
            !target_rx.was_too_slow(),
            "a client that only missed a notification is not called too slow"
        );
        assert!(!idle_rx.is_closed(), "an idle client elsewhere is kept");
        assert_eq!(mgr.client_count("t2", "idle"), 1);
        assert_eq!(mgr.queued_bytes(), size * 3, "nothing more was queued");

        drop(stalled_rx);
        assert_eq!(mgr.queued_bytes(), 0);
        let (_again, mut again_rx) = mgr.register_client("t2", "target").unwrap();
        assert_eq!(mgr.send_to_subscription("t2", "target", &notification), 1);
        assert_eq!(json(again_rx.recv().await.unwrap()), notification);
    }

    /// A notification larger than the whole budget is never queued.
    #[tokio::test]
    async fn a_notification_larger_than_the_budget_is_not_queued() {
        let mgr = WebSocketManager::new().with_max_queued_bytes(100);
        let (_a, rx_a) = mgr.register_client("t1", "sub-1").unwrap();
        assert_eq!(mgr.send_to_subscription("t1", "sub-1", &filler(1000)), 0);
        assert_eq!(mgr.queued_bytes(), 0);
        assert!(rx_a.is_closed());
        assert_eq!(mgr.client_count("t1", "sub-1"), 0);
    }

    /// A tenant whose clients stop reading fills only its own share of the
    /// byte budget: another tenant's notifications still fit, and the clients
    /// dropped to make room are the stalled tenant's, even when another
    /// tenant has a longer backlog (#3444).
    #[tokio::test]
    async fn a_stalled_tenant_fills_only_its_own_share_of_the_byte_budget() {
        let big = filler(1000);
        let size = serialized_len(&big);
        let small = filler(10);
        let mgr = WebSocketManager::new()
            .with_max_queued_bytes(size * 4)
            .with_max_queued_bytes_per_tenant(size * 2);
        let (_stalled, stalled_rx) = mgr.register_client("t1", "stalled").unwrap();
        let (_missed, missed_rx) = mgr.register_client("t1", "other").unwrap();
        let (_lagging, lagging_rx) = mgr.register_client("t2", "lagging").unwrap();
        let (_live, mut live_rx) = mgr.register_client("t2", "live").unwrap();

        for _ in 0..3 {
            assert_eq!(mgr.send_to_subscription("t2", "lagging", &small), 1);
        }
        for _ in 0..2 {
            assert_eq!(mgr.send_to_subscription("t1", "stalled", &big), 1);
        }
        assert_eq!(mgr.tenant_queued_bytes("t1"), size * 2);
        assert_eq!(mgr.tenant_queued_bytes("t2"), serialized_len(&small) * 3);

        assert_eq!(
            mgr.send_to_subscription("t2", "live", &big),
            1,
            "another tenant's notification still fits"
        );
        assert_eq!(json(live_rx.recv().await.unwrap()), big);

        assert_eq!(
            mgr.send_to_subscription("t1", "other", &big),
            0,
            "t1's share is full"
        );
        assert!(stalled_rx.is_closed(), "t1's longest backlog is dropped");
        assert!(missed_rx.is_closed(), "its clients missed a notification");
        assert!(
            !lagging_rx.is_closed(),
            "a longer backlog in another tenant is kept"
        );
        assert!(!live_rx.is_closed());
        assert_eq!(mgr.client_count("t2", "lagging"), 1);
        assert_eq!(mgr.client_count("t2", "live"), 1);

        assert_eq!(
            mgr.send_to_subscription("t2", "live", &big),
            1,
            "t2 is still served while t1's share is held"
        );
        assert_eq!(json(live_rx.recv().await.unwrap()), big);

        drop(stalled_rx);
        assert_eq!(
            mgr.tenant_queued_bytes("t1"),
            0,
            "closing the connection gives t1's share back"
        );
        assert_eq!(mgr.queued_bytes(), serialized_len(&small) * 3);
        let (_again, mut again_rx) = mgr.register_client("t1", "other").unwrap();
        assert_eq!(mgr.send_to_subscription("t1", "other", &big), 1);
        assert_eq!(json(again_rx.recv().await.unwrap()), big);
    }

    /// When every tenant is within its share but the process budget is full,
    /// the client with the longest backlog is dropped whichever tenant it is
    /// in, as without shares (#3076).
    #[tokio::test]
    async fn a_full_process_budget_drops_the_slowest_client_of_any_tenant() {
        let notification = filler(1000);
        let size = serialized_len(&notification);
        let mgr = WebSocketManager::new()
            .with_max_queued_bytes(size * 3)
            .with_max_queued_bytes_per_tenant(size * 2);
        let (_stalled, stalled_rx) = mgr.register_client("t1", "stalled").unwrap();
        let (_slow, slow_rx) = mgr.register_client("t2", "slow").unwrap();
        let (_target, target_rx) = mgr.register_client("t2", "target").unwrap();

        for _ in 0..2 {
            assert_eq!(mgr.send_to_subscription("t1", "stalled", &notification), 1);
        }
        assert_eq!(mgr.send_to_subscription("t2", "slow", &notification), 1);
        assert_eq!(mgr.queued_bytes(), size * 3);

        assert_eq!(mgr.send_to_subscription("t2", "target", &notification), 0);
        assert!(stalled_rx.is_closed(), "the longest backlog is in t1");
        assert!(target_rx.is_closed(), "its clients missed a notification");
        assert!(!slow_rx.is_closed(), "a shorter backlog is kept");
        assert_eq!(mgr.queued_bytes(), size * 3, "nothing more was queued");
    }

    /// A tenant binds at most its client limit across all its
    /// subscriptions; other tenants are not limited by it, and a closed
    /// connection frees its place (#3444).
    #[test]
    fn a_bind_past_the_tenant_client_limit_is_refused() {
        let mgr = WebSocketManager::new().with_max_clients_per_tenant(Some(2));
        let (_a, rx_a) = mgr.register_client("t1", "sub-1").unwrap();
        let (_b, _rx_b) = mgr.register_client("t1", "sub-2").unwrap();

        let refused = mgr.register_client("t1", "sub-3").err();
        assert_eq!(refused, Some(WsBindRefused::Tenant { limit: 2 }));
        let refused = refused.unwrap();
        assert_eq!(refused.close_reason(), "too-many-clients-per-tenant");
        assert!(
            refused
                .to_string()
                .contains("HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT=2"),
            "{refused}"
        );
        assert_eq!(mgr.tenant_bound_clients("t1"), 2);
        assert_eq!(mgr.client_count("t1", "sub-3"), 0);

        let (_other, _rx_other) = mgr
            .register_client("t2", "sub-1")
            .expect("the limit is per tenant");

        drop(rx_a);
        let (_c, _rx_c) = mgr
            .register_client("t1", "sub-3")
            .expect("a closed connection frees its place");
        assert_eq!(mgr.tenant_bound_clients("t1"), 2);
    }

    /// The process binds at most its client limit across all tenants, and a
    /// connection that ended frees its place (#3444).
    #[test]
    fn a_bind_past_the_process_client_limit_is_refused() {
        let mgr = WebSocketManager::new().with_max_clients(Some(2));
        let (a, rx_a) = mgr.register_client("t1", "sub-1").unwrap();
        let (_b, _rx_b) = mgr.register_client("t2", "sub-1").unwrap();

        let refused = mgr.register_client("t3", "sub-1").err();
        assert_eq!(refused, Some(WsBindRefused::Process { limit: 2 }));
        let refused = refused.unwrap();
        assert_eq!(refused.close_reason(), "too-many-clients-on-server");
        assert!(
            refused
                .to_string()
                .contains("HFS_SUBSCRIPTION_WS_MAX_CLIENTS=2"),
            "{refused}"
        );
        assert_eq!(mgr.bound_clients(), 2);
        assert_eq!(
            mgr.tenant_bound_clients("t3"),
            0,
            "a refused bind holds no place in its tenant"
        );

        mgr.remove_client("t1", "sub-1", &a);
        assert_eq!(
            mgr.bound_clients(),
            2,
            "a removed client counts while its handler holds the receiver"
        );
        drop(rx_a);
        assert_eq!(mgr.bound_clients(), 1);
        let (_c, _rx_c) = mgr
            .register_client("t3", "sub-1")
            .expect("a connection that ended frees its place");
        assert_eq!(mgr.bound_clients(), 2);
    }

    /// A client the manager dropped for not reading keeps its place in the
    /// client counts while its handler still holds the receiver: the
    /// connection, and the frame being written to it, are still there. A
    /// tenant cannot go past its limit by having its clients dropped and
    /// binding again (#3444).
    #[test]
    fn a_dropped_client_counts_until_its_handler_lets_go_of_the_receiver() {
        let mgr = WebSocketManager::new().with_max_clients_per_tenant(Some(1));
        let notification = json!({"resourceType": "Bundle"});
        let (_stalled, stalled_rx) = mgr.register_client("t1", "sub-1").unwrap();
        for _ in 0..=CLIENT_QUEUE_CAPACITY {
            mgr.send_to_subscription("t1", "sub-1", &notification);
        }
        assert_eq!(
            mgr.client_count("t1", "sub-1"),
            0,
            "dropped for a full queue"
        );
        assert!(stalled_rx.is_closed());
        assert_eq!(mgr.tenant_bound_clients("t1"), 1);
        assert_eq!(
            mgr.register_client("t1", "sub-2").err(),
            Some(WsBindRefused::Tenant { limit: 1 }),
            "the dropped client's connection is still open"
        );

        drop(stalled_rx);
        assert_eq!(mgr.tenant_bound_clients("t1"), 0);
        assert_eq!(mgr.bound_clients(), 0);
        mgr.register_client("t1", "sub-2")
            .expect("the handler ended, so its place is free");
    }

    /// A manager built without a share gives a tenant the whole byte budget
    /// and binds any number of clients; the engine always sets the share
    /// from `SubscriptionConfig`, whose default is half the budget (#3444).
    #[test]
    fn a_manager_without_a_share_gives_one_tenant_the_whole_budget_and_no_client_limit() {
        assert_eq!(
            WebSocketManager::new().tenant_byte_limit(),
            DEFAULT_MAX_QUEUED_BYTES
        );
        assert_eq!(
            WebSocketManager::new()
                .with_max_queued_bytes(4096)
                .tenant_byte_limit(),
            4096,
            "the share follows the process budget"
        );
        assert_eq!(
            WebSocketManager::new()
                .with_max_queued_bytes(4096)
                .with_max_queued_bytes_per_tenant(1 << 20)
                .tenant_byte_limit(),
            4096,
            "a share above the process budget is the process budget"
        );

        let mgr = WebSocketManager::new();
        let held: Vec<_> = (0..MAX_CLIENTS_PER_REQUESTER * 8)
            .map(|i| {
                mgr.register_client("t1", &format!("sub-{}", i % 8))
                    .unwrap_or_else(|e| panic!("client {i} binds: {e}"))
            })
            .collect();
        assert_eq!(mgr.bound_clients(), held.len());
        assert_eq!(mgr.tenant_bound_clients("t1"), held.len());

        drop(held);
        assert_eq!(mgr.bound_clients(), 0);
        assert_eq!(mgr.tenant_bound_clients("t1"), 0);
    }

    /// A client bound until a deadline receives notifications before it and
    /// none after it: the broadcast releases it and closes its receiver.
    #[tokio::test]
    async fn a_client_past_its_deadline_is_dropped_by_the_next_broadcast() {
        let mgr = WebSocketManager::new();
        let deadline = Utc::now() + chrono::Duration::milliseconds(300);
        let (_expiring, mut expiring_rx) = mgr
            .register_client_for("t1", "sub-1", None, Some(deadline))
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
        assert!(!expiring_rx.was_too_slow());
        assert_eq!(mgr.client_count("t1", "sub-1"), 1);
    }

    /// The last client of a subscription leaving through its deadline leaves
    /// no entry behind.
    #[tokio::test]
    async fn a_subscription_whose_only_client_expired_has_no_clients() {
        let mgr = WebSocketManager::new();
        let deadline = Utc::now() + chrono::Duration::milliseconds(100);
        let (_id, mut rx) = mgr
            .register_client_for("t1", "sub-1", None, Some(deadline))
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
                .is_err()
        );
        assert_eq!(mgr.client_count("t1", "sub-1"), 0);

        let deadline = Utc::now() + chrono::Duration::milliseconds(100);
        let _held: Vec<_> = (0..MAX_CLIENTS_PER_REQUESTER)
            .map(|i| {
                mgr.register_client_until("t1", "sub-1", Some(deadline))
                    .unwrap_or_else(|e| panic!("client {i} fits: {e}"))
            })
            .collect();
        assert!(mgr.register_client("t1", "sub-1").is_err());

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            mgr.register_client("t1", "sub-1").is_ok(),
            "expired clients free their places"
        );
        assert_eq!(mgr.client_count("t1", "sub-1"), 1);
    }

    /// A bind with both a requester and a deadline is refused past the
    /// requester's cap, and the clients it bound end at their deadline without
    /// touching another requester's.
    #[tokio::test]
    async fn a_client_with_a_requester_and_a_deadline_is_held_to_both() {
        let mgr = WebSocketManager::new();
        let deadline = Utc::now() + chrono::Duration::milliseconds(300);
        let mut held: Vec<_> = (0..MAX_CLIENTS_PER_REQUESTER)
            .map(|i| {
                mgr.register_client_for("t1", "sub-1", Some("alice"), Some(deadline))
                    .unwrap_or_else(|e| panic!("client {i} fits: {e}"))
            })
            .collect();
        assert!(
            mgr.register_client_for("t1", "sub-1", Some("alice"), Some(deadline))
                .is_err(),
            "the requester is at its cap"
        );
        let (_bob, mut bob_rx) = mgr
            .register_client_for("t1", "sub-1", Some("bob"), None)
            .expect("another requester binds");

        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        let n = json!({"type": "event-notification"});
        assert_eq!(
            mgr.send_to_subscription("t1", "sub-1", &n),
            1,
            "only the client without a deadline receives it"
        );
        assert_eq!(json(bob_rx.recv().await.unwrap()), n);
        for (_, rx) in &mut held {
            assert!(rx.recv().await.is_none(), "closed at its deadline");
        }
        assert!(
            mgr.register_client_for("t1", "sub-1", Some("alice"), None)
                .is_ok(),
            "expired clients free the requester's places"
        );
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
