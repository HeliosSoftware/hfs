//! Subscription manager.
//!
//! Manages the lifecycle of `Subscription` resources: CRUD, status tracking,
//! filter validation, and in-memory indexing of active subscriptions.

pub mod filters;
pub mod status;

use std::sync::Arc;

use dashmap::{DashMap, mapref::entry::Entry};
use helios_fhir::FhirVersion;
use helios_persistence::core::bulk_submit_input::redact_url;
use tokio::sync::{Mutex, watch};
use tracing::{debug, warn};

use crate::error::SubscriptionError;
use crate::notification::NotificationEventData;
use crate::topics::InMemoryTopicRegistry;

pub use filters::SubscriptionFilter;
pub use status::SubscriptionStatusCode;

/// Payload content level requested by the subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadContent {
    /// No resource content in the notification.
    Empty,
    /// Resource references only (fullUrl + request, no resource body).
    IdOnly,
    /// Full resource content included.
    FullResource,
}

impl PayloadContent {
    /// Parse from a FHIR string value.
    pub fn from_fhir_str(s: &str) -> Option<Self> {
        match s {
            "empty" => Some(Self::Empty),
            "id-only" => Some(Self::IdOnly),
            "full-resource" => Some(Self::FullResource),
            _ => None,
        }
    }

    /// Returns the FHIR string representation.
    pub fn as_fhir_str(&self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::IdOnly => "id-only",
            Self::FullResource => "full-resource",
        }
    }
}

/// Channel type for a subscription.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChannelType {
    RestHook,
    Websocket,
    Email,
    Message,
    Custom(String),
}

impl ChannelType {
    /// Parse from a FHIR channel type string.
    pub fn from_fhir_str(s: &str) -> Self {
        match s {
            "rest-hook" => Self::RestHook,
            "websocket" => Self::Websocket,
            "email" => Self::Email,
            "message" => Self::Message,
            other => Self::Custom(other.to_string()),
        }
    }

    /// Returns the FHIR string representation.
    pub fn as_fhir_str(&self) -> &str {
        match self {
            Self::RestHook => "rest-hook",
            Self::Websocket => "websocket",
            Self::Email => "email",
            Self::Message => "message",
            Self::Custom(s) => s,
        }
    }
}

/// Most channel headers a Subscription may carry. Each is added to every
/// notification request, and the HTTP client's header map has a fixed
/// capacity it panics past.
pub const MAX_CHANNEL_HEADERS: usize = 64;

/// Channel configuration for a subscription.
///
/// `Debug` redacts the endpoint and the header values, which commonly carry
/// a receiver's credentials (#2149).
#[derive(Clone)]
pub struct ChannelConfig {
    pub channel_type: ChannelType,
    pub endpoint: Option<String>,
    pub payload_mime_type: Option<String>,
    pub payload_content: PayloadContent,
    pub headers: Vec<String>,
    pub heartbeat_period: Option<u32>,
    pub timeout: Option<u32>,
    pub max_count: Option<u32>,
}

impl ChannelConfig {
    /// The endpoint with userinfo, query, and fragment removed, for logs and
    /// error messages. Empty when the channel has no endpoint.
    pub fn endpoint_for_log(&self) -> String {
        self.endpoint.as_deref().map(redact_url).unwrap_or_default()
    }
}

impl std::fmt::Debug for ChannelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            channel_type,
            endpoint,
            payload_mime_type,
            payload_content,
            headers,
            heartbeat_period,
            timeout,
            max_count,
        } = self;
        // Header names stay (they show what was configured); values do not.
        let headers: Vec<String> = headers
            .iter()
            .map(|h| match h.split_once(':') {
                Some((name, _)) => format!("{}: [redacted]", name.trim()),
                None => "[redacted]".to_string(),
            })
            .collect();
        f.debug_struct("ChannelConfig")
            .field("channel_type", channel_type)
            .field("endpoint", &endpoint.as_deref().map(redact_url))
            .field("payload_mime_type", payload_mime_type)
            .field("payload_content", payload_content)
            .field("headers", &headers)
            .field("heartbeat_period", heartbeat_period)
            .field("timeout", timeout)
            .field("max_count", max_count)
            .finish()
    }
}

/// An active subscription tracked by the manager.
///
/// This is a version-agnostic in-memory representation of the essential fields
/// needed for event evaluation and notification delivery.
#[derive(Debug, Clone)]
pub struct ActiveSubscription {
    /// The subscription resource ID.
    pub id: String,

    /// The canonical URL of the SubscriptionTopic.
    pub topic_url: String,

    /// Current status.
    pub status: SubscriptionStatusCode,

    /// Channel configuration.
    pub channel: ChannelConfig,

    /// Parsed filter criteria.
    pub filters: Vec<SubscriptionFilter>,

    /// The FHIR version of the subscription resource.
    pub fhir_version: FhirVersion,

    /// Monotonically increasing event counter.
    pub events_since_start: u64,

    /// Consecutive delivery failure count (for error/off transitions).
    pub consecutive_failures: u32,

    /// Tenant ID that owns this subscription.
    pub tenant_id: String,
}

/// A registration snapshot for work that may finish after a client update.
/// The public subscription representation deliberately carries no runtime token.
#[derive(Debug, Clone)]
pub(crate) struct SubscriptionSnapshot {
    pub subscription: ActiveSubscription,
    pub generation: GenerationToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GenerationState {
    Live,
    Terminal,
    Invalidated,
}

#[derive(Debug)]
struct Generation {
    state: watch::Sender<GenerationState>,
    status_writes: Arc<Mutex<()>>,
}

/// Shared identity and cancellation state for exactly one registration.
/// Watch retains the state even when cancellation precedes a waiter's creation.
#[derive(Debug, Clone)]
pub(crate) struct GenerationToken {
    inner: Arc<Generation>,
}

impl GenerationToken {
    fn new(status: SubscriptionStatusCode) -> Self {
        let state = if status.is_terminal() {
            GenerationState::Terminal
        } else {
            GenerationState::Live
        };
        let (state, _) = watch::channel(state);
        Self {
            inner: Arc::new(Generation {
                state,
                status_writes: Arc::new(Mutex::new(())),
            }),
        }
    }

    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        *self.inner.state.borrow() != GenerationState::Live
    }

    /// Delivery and activation stop both on terminal status and replacement.
    pub(crate) async fn cancelled(&self) {
        self.wait_for(|state| state != GenerationState::Live).await;
    }

    /// Status write-back may persist a terminal decision, but must stop when
    /// the registration that made that decision was replaced or removed.
    pub(crate) async fn invalidated(&self) {
        self.wait_for(|state| state == GenerationState::Invalidated)
            .await;
    }

    pub(crate) fn status_write_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.inner.status_writes)
    }

    async fn wait_for(&self, predicate: fn(GenerationState) -> bool) {
        let mut receiver = self.inner.state.subscribe();
        loop {
            let state = *receiver.borrow_and_update();
            if predicate(state) || receiver.changed().await.is_err() {
                return;
            }
        }
    }

    fn make_terminal(&self) {
        self.inner.state.send_if_modified(|state| {
            if *state == GenerationState::Live {
                *state = GenerationState::Terminal;
                true
            } else {
                false
            }
        });
    }

    fn invalidate(&self) {
        self.inner.state.send_replace(GenerationState::Invalidated);
    }
}

/// The exact stored intent a generation may update. Server metadata is
/// normalized away; all other fields, including unknown fields, remain fenced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusSourceFence {
    version_id: Option<String>,
    content: Arc<serde_json::Value>,
}

impl StatusSourceFence {
    fn new(resource: &serde_json::Value, source_version: Option<&str>) -> Self {
        let version_id = source_version
            .filter(|value| !value.is_empty())
            .or_else(|| {
                resource
                    .get("meta")
                    .and_then(|meta| meta.get("versionId"))
                    .and_then(|version| version.as_str())
                    .filter(|value| !value.is_empty())
            })
            .map(str::to_string);
        Self {
            version_id,
            content: Arc::new(normalize_source(resource)),
        }
    }

    pub(crate) fn matches(&self, version_id: &str, content: &serde_json::Value) -> bool {
        self.version_id
            .as_deref()
            .is_none_or(|expected| expected == version_id)
            && *self.content == normalize_source(content)
    }
}

fn normalize_source(resource: &serde_json::Value) -> serde_json::Value {
    let mut normalized = resource.clone();
    if let Some(object) = normalized.as_object_mut() {
        let remove_meta = object
            .get_mut("meta")
            .and_then(|meta| meta.as_object_mut())
            .is_some_and(|meta| {
                meta.remove("versionId");
                meta.remove("lastUpdated");
                meta.is_empty()
            });
        if remove_meta {
            object.remove("meta");
        }
    }
    normalized
}

/// Default number of events remembered per subscription.
const DEFAULT_EVENT_HISTORY_SIZE: usize = 100;

/// Default number of Subscriptions one tenant may have registered at once.
pub const DEFAULT_MAX_SUBSCRIPTIONS_PER_TENANT: usize = 1000;

/// Result of an `$events` range query (see [`SubscriptionManager::events_in_range`]).
#[derive(Debug, Clone)]
pub struct EventQuery {
    /// Current subscription status.
    pub status: SubscriptionStatusCode,
    /// Canonical URL of the subscription topic.
    pub topic_url: String,
    /// FHIR version of the subscription resource.
    pub fhir_version: FhirVersion,
    /// Number of the latest event assigned (`eventsSinceSubscriptionStart`).
    pub events_since_start: u64,
    /// Number of the oldest event still retained, if any.
    pub oldest_retained: Option<u64>,
    /// Retained events inside the requested range, oldest first.
    pub events: Vec<NotificationEventData>,
}

/// Why an `$events` range could not be served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeError {
    /// `eventsSinceNumber` / `eventsUntilNumber` must be at least 1.
    BelowMinimum { param: &'static str },
    /// `eventsSinceNumber` is greater than `eventsUntilNumber`.
    SinceAfterUntil { since: u64, until: u64 },
    /// The whole range is older than the retained history (or no history is kept).
    NoLongerRetained { oldest: Option<u64> },
}

impl RangeError {
    /// The request parameter the error is about.
    pub fn param(&self) -> &'static str {
        match self {
            Self::BelowMinimum { param } => param,
            Self::SinceAfterUntil { .. } => "eventsSinceNumber",
            Self::NoLongerRetained { .. } => "eventsSinceNumber",
        }
    }
}

impl std::fmt::Display for RangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BelowMinimum { param } => write!(f, "{param} must be 1 or greater"),
            Self::SinceAfterUntil { since, until } => write!(
                f,
                "eventsSinceNumber ({since}) is greater than eventsUntilNumber ({until})"
            ),
            Self::NoLongerRetained { oldest: Some(n) } => {
                write!(f, "events before {n} are no longer retained")
            }
            Self::NoLongerRetained { oldest: None } => {
                write!(f, "no event history is retained for this subscription")
            }
        }
    }
}

impl std::error::Error for RangeError {}

struct RegisteredSubscription {
    subscription: ActiveSubscription,
    generation: GenerationToken,
    source_fence: StatusSourceFence,
    /// Most recent events, oldest first. Numbered and trimmed under the same
    /// map guard as `subscription.events_since_start`, so the two never drift.
    history: std::collections::VecDeque<NotificationEventData>,
}

impl RegisteredSubscription {
    fn snapshot(&self) -> SubscriptionSnapshot {
        SubscriptionSnapshot {
            subscription: self.subscription.clone(),
            generation: self.generation.clone(),
        }
    }

    fn is_current(&self, snapshot: &SubscriptionSnapshot) -> bool {
        self.generation.same_generation(&snapshot.generation)
    }

    fn update_status(
        &mut self,
        new_status: SubscriptionStatusCode,
    ) -> Result<SubscriptionStatusCode, SubscriptionError> {
        let old_status = self.subscription.status;
        if !old_status.can_transition_to(new_status) {
            return Err(SubscriptionError::InvalidStatusTransition {
                from: old_status.to_string(),
                to: new_status.to_string(),
            });
        }
        self.subscription.status = new_status;
        if new_status.is_terminal() {
            self.generation.make_terminal();
        }
        debug!(
            tenant = %self.subscription.tenant_id,
            subscription_id = %self.subscription.id,
            from = %old_status,
            to = %new_status,
            "Status transition"
        );
        Ok(old_status)
    }
}

/// Manages the lifecycle and in-memory indexing of active subscriptions.
pub struct SubscriptionManager {
    /// Active subscriptions keyed by (tenant_id, subscription_id).
    subscriptions: DashMap<(String, String), RegisteredSubscription>,

    /// Topic registry for validation.
    topic_registry: Arc<InMemoryTopicRegistry>,

    /// Supported channel types.
    supported_channels: Vec<String>,

    /// Events remembered per subscription for `$events` (0 disables).
    event_history_size: usize,

    /// Domains an email subscription may name as recipient or `Cc`.
    email_recipient_domains: Vec<String>,

    /// Whether an email Subscription may carry a `From` header.
    email_from_override_allowed: bool,

    /// Registered subscriptions per tenant. An entry changes only while the
    /// `subscriptions` entry it accounts for is held, so the count never
    /// drifts from the index.
    tenant_counts: DashMap<String, usize>,

    /// Most subscriptions one tenant may have registered at once.
    max_subscriptions_per_tenant: usize,
}

impl SubscriptionManager {
    /// Creates a new subscription manager.
    pub fn new(
        topic_registry: Arc<InMemoryTopicRegistry>,
        supported_channels: Vec<String>,
    ) -> Self {
        Self {
            subscriptions: DashMap::new(),
            topic_registry,
            supported_channels,
            event_history_size: DEFAULT_EVENT_HISTORY_SIZE,
            email_recipient_domains: Vec::new(),
            email_from_override_allowed: false,
            tenant_counts: DashMap::new(),
            max_subscriptions_per_tenant: DEFAULT_MAX_SUBSCRIPTIONS_PER_TENANT,
        }
    }

    /// Sets the domains an email subscription may name as recipient or `Cc`
    /// (see [`crate::config::SmtpSettings::allowed_recipient_domains`]). None
    /// by default, which refuses every email subscription.
    pub fn with_email_recipient_domains(mut self, domains: Vec<String>) -> Self {
        self.email_recipient_domains = domains;
        self
    }

    /// Sets whether an email Subscription may carry a `From` header. Off by
    /// default: such a Subscription is refused at registration, because the
    /// visible sender of the server's mail is the operator's choice.
    pub fn with_email_from_override_allowed(mut self, allowed: bool) -> Self {
        self.email_from_override_allowed = allowed;
        self
    }

    /// Sets how many recent events are remembered per subscription (0 disables).
    pub fn with_event_history_size(mut self, size: usize) -> Self {
        self.event_history_size = size;
        self
    }

    /// Sets how many subscriptions one tenant may have registered at once.
    pub fn with_max_subscriptions_per_tenant(mut self, limit: usize) -> Self {
        self.max_subscriptions_per_tenant = limit;
        self
    }

    /// Most subscriptions one tenant may have registered at once.
    pub fn max_subscriptions_per_tenant(&self) -> usize {
        self.max_subscriptions_per_tenant
    }

    /// Number of subscriptions currently registered for a tenant, whatever
    /// their status.
    pub fn tenant_subscription_count(&self, tenant_id: &str) -> usize {
        self.tenant_counts
            .get(tenant_id)
            .map_or(0, |count| *count.value())
    }

    /// Whether registering `subscription_id` for the tenant would pass the
    /// per-tenant limit. A subscription that is already registered always
    /// fits: re-registering it replaces its entry. `None` stands for a
    /// subscription that has no id yet and is therefore new.
    ///
    /// This is an advisory answer for callers that want to refuse a write
    /// before it is stored; [`Self::register`] enforces the limit itself.
    pub fn check_tenant_capacity(
        &self,
        tenant_id: &str,
        subscription_id: Option<&str>,
    ) -> Result<(), SubscriptionError> {
        if let Some(subscription_id) = subscription_id {
            let key = (tenant_id.to_string(), subscription_id.to_string());
            if self.subscriptions.contains_key(&key) {
                return Ok(());
            }
        }
        if self.tenant_subscription_count(tenant_id) >= self.max_subscriptions_per_tenant {
            return Err(SubscriptionError::TenantLimitReached {
                limit: self.max_subscriptions_per_tenant,
            });
        }
        Ok(())
    }

    /// Takes one of the tenant's registration slots. Called with the vacant
    /// `subscriptions` entry held.
    fn reserve_tenant_slot(&self, tenant_id: &str) -> Result<(), SubscriptionError> {
        let mut count = self.tenant_counts.entry(tenant_id.to_string()).or_insert(0);
        if *count >= self.max_subscriptions_per_tenant {
            return Err(SubscriptionError::TenantLimitReached {
                limit: self.max_subscriptions_per_tenant,
            });
        }
        *count += 1;
        Ok(())
    }

    /// Returns one of the tenant's registration slots. Called with the
    /// occupied `subscriptions` entry held.
    fn release_tenant_slot(&self, tenant_id: &str) {
        if let Entry::Occupied(mut count) = self.tenant_counts.entry(tenant_id.to_string()) {
            if *count.get() <= 1 {
                count.remove();
            } else {
                *count.get_mut() -= 1;
            }
        }
    }

    /// Registers a subscription from a FHIR Subscription resource JSON.
    ///
    /// Validates the topic URL and filters against the supplied tenant's
    /// definition, as well as the channel type.
    /// On success, the subscription is stored in the in-memory index.
    pub fn register(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        resource: &serde_json::Value,
        fhir_version: FhirVersion,
    ) -> Result<ActiveSubscription, SubscriptionError> {
        self.register_snapshot(tenant_id, subscription_id, resource, fhir_version, None)
            .map(|snapshot| snapshot.subscription)
    }

    /// Register atomically with the version of the write that announced it.
    /// Public callers without that version still retain a content fence and
    /// can supply `meta.versionId` in the resource itself.
    pub(crate) fn register_snapshot(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        resource: &serde_json::Value,
        fhir_version: FhirVersion,
        source_version: Option<&str>,
    ) -> Result<SubscriptionSnapshot, SubscriptionError> {
        // Parse the subscription resource.
        let topic_url = extract_topic_url(resource, fhir_version)?;
        let channel = extract_channel_config(resource, fhir_version)?;
        let filter_strings = extract_filter_criteria(resource, fhir_version);

        // Validate topic exists.
        let topic = self
            .topic_registry
            .get_topic(tenant_id, &topic_url)
            .ok_or_else(|| SubscriptionError::TopicNotFound {
                url: topic_url.clone(),
            })?;

        // Validate channel type is supported.
        if !self
            .supported_channels
            .contains(&channel.channel_type.as_fhir_str().to_string())
        {
            return Err(SubscriptionError::UnsupportedChannel {
                channel_type: channel.channel_type.as_fhir_str().to_string(),
            });
        }

        if channel.headers.len() > MAX_CHANNEL_HEADERS {
            return Err(SubscriptionError::InvalidSubscription {
                message: format!(
                    "a channel may carry at most {MAX_CHANNEL_HEADERS} headers, got {}",
                    channel.headers.len()
                ),
            });
        }

        // Validate rest-hook endpoint is present.
        if channel.channel_type == ChannelType::RestHook && channel.endpoint.is_none() {
            return Err(SubscriptionError::InvalidEndpoint {
                message: "rest-hook channel requires an endpoint".to_string(),
            });
        }

        // Validate email endpoint is a non-empty mailto: URI.
        if channel.channel_type == ChannelType::Email {
            let endpoint =
                channel
                    .endpoint
                    .as_deref()
                    .ok_or_else(|| SubscriptionError::InvalidEndpoint {
                        message: "email channel requires a mailto: endpoint".to_string(),
                    })?;
            match endpoint.strip_prefix("mailto:") {
                Some(rest) if !rest.trim().is_empty() => {}
                _ => {
                    return Err(SubscriptionError::InvalidEndpoint {
                        message: "email endpoint must be a non-empty mailto: URI".to_string(),
                    });
                }
            }
            crate::channels::email::check_recipient_domains(
                endpoint,
                &channel.headers,
                &self.email_recipient_domains,
            )
            .map_err(|message| SubscriptionError::InvalidEndpoint { message })?;
            if !self.email_from_override_allowed
                && crate::channels::email::has_from_override(&channel.headers)
            {
                return Err(SubscriptionError::InvalidSubscription {
                    message: "email channel does not accept a From header: the sender address \
                              is set by the server"
                        .to_string(),
                });
            }
        }

        // Parse and validate filters.
        let mut parsed_filters = Vec::new();
        for filter_str in &filter_strings {
            let filter = filters::parse_filter_string(filter_str)?;
            parsed_filters.push(filter);
        }
        filters::validate_filters(&parsed_filters, &topic.can_filter_by)?;

        let status = resource
            .get("status")
            .and_then(|v| v.as_str())
            .and_then(SubscriptionStatusCode::from_fhir_str)
            .unwrap_or(SubscriptionStatusCode::Requested);

        // Carry the runtime counters across a re-registration.
        //
        // `register` runs on *every* write to the resource (create, update,
        // patch — see `SubscriptionEngine::handle_subscription_event`), and it
        // used to rebuild the entry with both counters at zero. That made an
        // unrelated edit — adding a filter, rotating an endpoint header — a
        // silent reset of the delivery circuit breaker, re-arming the server
        // against an endpoint it had already given up on, with no restart
        // involved. It also rewound `eventsSinceSubscriptionStart`, which
        // subscribers use to detect missed notifications.
        //
        // The counters are therefore preserved unless the client is *re-arming*
        // the subscription (see [`is_rearm`]), which is the one deliberate,
        // client-driven reset and the documented way back from `error`/`off`.
        let key = (tenant_id.to_string(), subscription_id.to_string());
        let mut registered = RegisteredSubscription {
            subscription: ActiveSubscription {
                id: subscription_id.to_string(),
                topic_url,
                status,
                channel,
                filters: parsed_filters,
                fhir_version,
                events_since_start: 0,
                consecutive_failures: 0,
                tenant_id: tenant_id.to_string(),
            },
            generation: GenerationToken::new(status),
            source_fence: StatusSourceFence::new(resource, source_version),
            history: std::collections::VecDeque::new(),
        };

        // Counter preservation, invalidation, and replacement share one map
        // critical section: a concurrent delivery cannot increment a value
        // between the previous-counter read and the new registration's insert.
        let (snapshot, re_registered) = match self.subscriptions.entry(key) {
            Entry::Occupied(mut entry) => {
                let previous = entry.get_mut();
                if !is_rearm(previous.subscription.status, status) {
                    registered.subscription.events_since_start =
                        previous.subscription.events_since_start;
                    registered.subscription.consecutive_failures =
                        previous.subscription.consecutive_failures;
                    // The history follows the counter: kept together, reset together.
                    registered.history = std::mem::take(&mut previous.history);
                }
                previous.generation.invalidate();
                let snapshot = registered.snapshot();
                entry.insert(registered);
                (snapshot, true)
            }
            Entry::Vacant(entry) => {
                self.reserve_tenant_slot(tenant_id)?;
                let snapshot = registered.snapshot();
                entry.insert(registered);
                (snapshot, false)
            }
        };

        debug!(
            tenant = tenant_id,
            subscription_id,
            topic = %snapshot.subscription.topic_url,
            status = %snapshot.subscription.status,
            events_since_start = snapshot.subscription.events_since_start,
            consecutive_failures = snapshot.subscription.consecutive_failures,
            re_registered,
            "Registered subscription"
        );

        Ok(snapshot)
    }

    /// Removes a subscription from the in-memory index.
    pub fn deregister(&self, tenant_id: &str, subscription_id: &str) -> bool {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        let removed = match self.subscriptions.entry(key) {
            Entry::Occupied(entry) => {
                entry.get().generation.invalidate();
                self.release_tenant_slot(tenant_id);
                entry.remove();
                true
            }
            Entry::Vacant(_) => false,
        };
        if removed {
            debug!(
                tenant = tenant_id,
                subscription_id, "Deregistered subscription"
            );
        }
        removed
    }

    /// Returns all active subscriptions for a given topic URL within a tenant.
    pub fn active_subscriptions_for_topic(
        &self,
        tenant_id: &str,
        topic_url: &str,
    ) -> Vec<ActiveSubscription> {
        self.subscriptions
            .iter()
            .filter(|entry| {
                let sub = &entry.value().subscription;
                sub.tenant_id == tenant_id
                    && sub.topic_url == topic_url
                    && sub.status == SubscriptionStatusCode::Active
            })
            .map(|entry| entry.value().subscription.clone())
            .collect()
    }

    /// Gets the current status of a subscription.
    pub fn get_subscription(
        &self,
        tenant_id: &str,
        subscription_id: &str,
    ) -> Option<ActiveSubscription> {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        self.subscriptions
            .get(&key)
            .map(|entry| entry.subscription.clone())
    }

    /// Updates the status of a subscription.
    pub fn update_status(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        new_status: SubscriptionStatusCode,
    ) -> Result<SubscriptionStatusCode, SubscriptionError> {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        let mut entry = self.subscriptions.get_mut(&key).ok_or_else(|| {
            SubscriptionError::Internal(format!("subscription not found: {subscription_id}"))
        })?;

        entry.update_status(new_status)
    }

    /// Increments the event counter and returns the new value.
    ///
    /// Does not record an history entry (there is no timestamp or focus here);
    /// the engine uses `record_event_if_current`, which does.
    pub fn increment_event_count(&self, tenant_id: &str, subscription_id: &str) -> Option<u64> {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        let mut entry = self.subscriptions.get_mut(&key)?;
        entry.subscription.events_since_start += 1;
        Some(entry.subscription.events_since_start)
    }

    /// Records a delivery failure and returns the new consecutive failure count.
    pub fn record_failure(&self, tenant_id: &str, subscription_id: &str) -> Option<u32> {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        let mut entry = self.subscriptions.get_mut(&key)?;
        entry.subscription.consecutive_failures += 1;
        let count = entry.subscription.consecutive_failures;
        warn!(
            tenant = tenant_id,
            subscription_id,
            consecutive_failures = count,
            "Delivery failure recorded"
        );
        Some(count)
    }

    /// Resets the consecutive failure counter after a successful delivery.
    pub fn reset_failures(&self, tenant_id: &str, subscription_id: &str) {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        if let Some(mut entry) = self.subscriptions.get_mut(&key) {
            entry.subscription.consecutive_failures = 0;
        }
    }

    /// Returns all subscriptions (for heartbeat checking, initialization, etc.).
    pub fn all_subscriptions(&self) -> Vec<ActiveSubscription> {
        self.subscriptions
            .iter()
            .map(|e| e.value().subscription.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn get_snapshot(
        &self,
        tenant_id: &str,
        subscription_id: &str,
    ) -> Option<SubscriptionSnapshot> {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        self.subscriptions.get(&key).map(|entry| entry.snapshot())
    }

    pub(crate) fn active_snapshots_for_topic(
        &self,
        tenant_id: &str,
        topic_url: &str,
    ) -> Vec<SubscriptionSnapshot> {
        self.subscriptions
            .iter()
            .filter(|entry| {
                let sub = &entry.subscription;
                sub.tenant_id == tenant_id
                    && sub.topic_url == topic_url
                    && sub.status == SubscriptionStatusCode::Active
            })
            .map(|entry| entry.snapshot())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn all_snapshots(&self) -> Vec<SubscriptionSnapshot> {
        self.subscriptions
            .iter()
            .map(|entry| entry.snapshot())
            .collect()
    }

    pub(crate) fn is_current(&self, snapshot: &SubscriptionSnapshot) -> bool {
        let sub = &snapshot.subscription;
        let key = (sub.tenant_id.clone(), sub.id.clone());
        self.subscriptions
            .get(&key)
            .is_some_and(|entry| entry.is_current(snapshot))
    }

    pub(crate) fn is_current_status(
        &self,
        snapshot: &SubscriptionSnapshot,
        status: SubscriptionStatusCode,
    ) -> bool {
        let sub = &snapshot.subscription;
        let key = (sub.tenant_id.clone(), sub.id.clone());
        self.subscriptions
            .get(&key)
            .is_some_and(|entry| entry.is_current(snapshot) && entry.subscription.status == status)
    }

    /// Assign numbers only while the evaluated generation is still Active, and
    /// remember the event in the bounded history under the same guard.
    pub(crate) fn record_event_if_current(
        &self,
        snapshot: &SubscriptionSnapshot,
        timestamp: chrono::DateTime<chrono::Utc>,
        focus_reference: String,
    ) -> Option<u64> {
        let sub = &snapshot.subscription;
        let key = (sub.tenant_id.clone(), sub.id.clone());
        let mut entry = self.subscriptions.get_mut(&key)?;
        if !entry.is_current(snapshot)
            || entry.subscription.status != SubscriptionStatusCode::Active
        {
            return None;
        }
        entry.subscription.events_since_start += 1;
        let event_number = entry.subscription.events_since_start;
        if self.event_history_size > 0 {
            while entry.history.len() >= self.event_history_size {
                entry.history.pop_front();
            }
            entry.history.push_back(NotificationEventData {
                event_number,
                timestamp,
                focus_reference,
            });
        }
        Some(event_number)
    }

    /// Looks up the retained events of a subscription in an inclusive number range.
    ///
    /// Returns `None` when the engine does not hold the subscription. Defaults:
    /// `since` is the oldest retained event, `until` the latest event number;
    /// an `until` beyond the latest is clamped to it. A `since` beyond the
    /// latest event (the next number a polling client expects) yields no
    /// events rather than an error. A partial overlap with the retained
    /// history yields the retained subset. The history is in memory only and
    /// is empty after a restart.
    pub fn events_in_range(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        since: Option<u64>,
        until: Option<u64>,
    ) -> Option<Result<EventQuery, RangeError>> {
        let key = (tenant_id.to_string(), subscription_id.to_string());
        let entry = self.subscriptions.get(&key)?;
        let latest = entry.subscription.events_since_start;
        let oldest = entry.history.front().map(|e| e.event_number);

        let result = (|| {
            for (param, value) in [("eventsSinceNumber", since), ("eventsUntilNumber", until)] {
                if value == Some(0) {
                    return Err(RangeError::BelowMinimum { param });
                }
            }
            if let (Some(s), Some(u)) = (since, until)
                && s > u
            {
                return Err(RangeError::SinceAfterUntil { since: s, until: u });
            }
            // A range starting after the latest event asks for events that have
            // not happened yet: answer with none (polling with `last seen + 1`)
            // instead of treating it as evicted history.
            let ahead = since.is_some_and(|s| s > latest);
            let explicit = since.is_some() || until.is_some();
            let lower = since.or(oldest).unwrap_or(1);
            let upper = until.map_or(latest, |u| u.min(latest));
            let evicted = match oldest {
                Some(o) => upper < o,
                None => latest > 0,
            };
            if explicit && evicted && !ahead {
                return Err(RangeError::NoLongerRetained { oldest });
            }
            let events = entry
                .history
                .iter()
                .filter(|e| e.event_number >= lower && e.event_number <= upper)
                .cloned()
                .collect();
            Ok(EventQuery {
                status: entry.subscription.status,
                topic_url: entry.subscription.topic_url.clone(),
                fhir_version: entry.subscription.fhir_version,
                events_since_start: latest,
                oldest_retained: oldest,
                events,
            })
        })();
        Some(result)
    }

    /// Accept one delivery outcome for the current serving generation. The
    /// callback records rolling metrics synchronously under the same entry
    /// guard as the failure streak, so replacement cannot split acceptance.
    /// It must be cheap, perform no I/O, and never re-enter this manager.
    /// The returned failure count may drive async transitions after this returns.
    pub(crate) fn accept_delivery_outcome(
        &self,
        snapshot: &SubscriptionSnapshot,
        succeeded: bool,
        record_stats: impl FnOnce(),
    ) -> Option<u32> {
        let sub = &snapshot.subscription;
        let key = (sub.tenant_id.clone(), sub.id.clone());
        let mut entry = self.subscriptions.get_mut(&key)?;
        if !entry.is_current(snapshot)
            || !matches!(
                entry.subscription.status,
                SubscriptionStatusCode::Active | SubscriptionStatusCode::Error
            )
        {
            return None;
        }
        if succeeded {
            entry.subscription.consecutive_failures = 0;
        } else {
            entry.subscription.consecutive_failures += 1;
        }
        record_stats();
        let count = entry.subscription.consecutive_failures;
        if !succeeded {
            warn!(tenant = %sub.tenant_id, subscription_id = %sub.id, consecutive_failures = count, "Delivery failure recorded");
        }
        Some(count)
    }

    #[cfg(test)]
    pub(crate) fn record_failure_if_current(&self, snapshot: &SubscriptionSnapshot) -> Option<u32> {
        self.accept_delivery_outcome(snapshot, false, || {})
    }

    #[cfg(test)]
    pub(crate) fn reset_failures_if_current(&self, snapshot: &SubscriptionSnapshot) -> bool {
        self.accept_delivery_outcome(snapshot, true, || {})
            .is_some()
    }

    pub(crate) fn update_status_if_current(
        &self,
        snapshot: &SubscriptionSnapshot,
        new_status: SubscriptionStatusCode,
    ) -> Option<SubscriptionStatusCode> {
        let sub = &snapshot.subscription;
        let key = (sub.tenant_id.clone(), sub.id.clone());
        let mut entry = self.subscriptions.get_mut(&key)?;
        if !entry.is_current(snapshot) {
            return None;
        }
        entry.update_status(new_status).ok()
    }

    /// This fence can be used after an async storage read without retaining a
    /// map guard. Generation/status must be rechecked before issuing the write.
    pub(crate) fn source_fence(
        &self,
        snapshot: &SubscriptionSnapshot,
    ) -> Option<StatusSourceFence> {
        let sub = &snapshot.subscription;
        let key = (sub.tenant_id.clone(), sub.id.clone());
        let entry = self.subscriptions.get(&key)?;
        entry
            .is_current(snapshot)
            .then(|| entry.source_fence.clone())
    }

    /// Record successful server write-back only for the same registration and
    /// prior source. A late completion cannot advance a client's replacement
    /// fence. Callers serialize own writes with the generation's write lock.
    pub(crate) fn acknowledge_status_write(
        &self,
        snapshot: &SubscriptionSnapshot,
        expected_fence: &StatusSourceFence,
        new_version: &str,
        content: &serde_json::Value,
    ) -> bool {
        if new_version.is_empty() {
            return false;
        }
        let sub = &snapshot.subscription;
        let key = (sub.tenant_id.clone(), sub.id.clone());
        let mut entry = match self.subscriptions.get_mut(&key) {
            Some(entry) => entry,
            None => return false,
        };
        if !entry.is_current(snapshot) || &entry.source_fence != expected_fence {
            return false;
        }
        entry.source_fence = StatusSourceFence::new(content, Some(new_version));
        true
    }
}

/// Whether re-registering with `incoming` status re-arms a subscription that
/// was previously in `previous` status, and so should reset its runtime
/// counters.
///
/// Two cases count as re-arming, and nothing else does:
///
/// 1. The client wrote `requested` — the spec's "please (re-)activate this"
///    signal, whatever state the subscription was in.
/// 2. The client moved it out of a non-serving state (`error`, `off`,
///    `entered-in-error`) under its own steam, e.g. straight to `active`.
///
/// An ordinary edit that leaves the status alone — or any server-authored
/// status already written back into the resource — is *not* a re-arm, so it
/// keeps the delivery failure streak and the event counter intact.
fn is_rearm(previous: SubscriptionStatusCode, incoming: SubscriptionStatusCode) -> bool {
    if incoming == SubscriptionStatusCode::Requested {
        return true;
    }
    matches!(
        previous,
        SubscriptionStatusCode::Error
            | SubscriptionStatusCode::Off
            | SubscriptionStatusCode::EnteredInError
    ) && !matches!(
        incoming,
        SubscriptionStatusCode::Error
            | SubscriptionStatusCode::Off
            | SubscriptionStatusCode::EnteredInError
    )
}

// --- Version-aware field extraction ---

/// Extract the topic canonical URL from a Subscription resource.
pub fn extract_topic_url(
    resource: &serde_json::Value,
    fhir_version: FhirVersion,
) -> Result<String, SubscriptionError> {
    match fhir_version {
        // R4: topic URL is in the `criteria` field (backport IG convention)
        // or in the `backport-topic-canonical` extension.
        #[cfg(feature = "R4")]
        FhirVersion::R4 => {
            // First try backport extension.
            if let Some(url) = find_extension_value_url(
                resource,
                "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-topic-canonical",
            ) {
                return Ok(url);
            }
            // Fall back to criteria field.
            resource
                .get("criteria")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .ok_or_else(|| SubscriptionError::InvalidSubscription {
                    message: "R4 Subscription missing topic URL (criteria or backport-topic-canonical extension)".to_string(),
                })
        }

        // R4B+: topic URL is in the `topic` field (canonical reference).
        #[allow(unreachable_patterns)]
        _ => resource
            .get("topic")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| SubscriptionError::InvalidSubscription {
                message: "Subscription missing 'topic' field".to_string(),
            }),
    }
}

/// Extract channel configuration from a Subscription resource.
fn extract_channel_config(
    resource: &serde_json::Value,
    fhir_version: FhirVersion,
) -> Result<ChannelConfig, SubscriptionError> {
    match fhir_version {
        // R4: channel is a nested object with type, endpoint, payload, header.
        #[cfg(feature = "R4")]
        FhirVersion::R4 => {
            let channel =
                resource
                    .get("channel")
                    .ok_or_else(|| SubscriptionError::InvalidSubscription {
                        message: "R4 Subscription missing 'channel' field".to_string(),
                    })?;

            let channel_type_str = channel
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("rest-hook");

            let endpoint = channel
                .get("endpoint")
                .and_then(|v| v.as_str())
                .map(String::from);

            let payload_mime_type = channel
                .get("payload")
                .and_then(|v| v.as_str())
                .map(String::from);

            let headers = channel
                .get("header")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            // Payload content from backport extension.
            // Prefer channel._payload extension (spec-compliant) and fall back
            // to root extension for backward compatibility.
            let payload_content = find_channel_payload_content_code(resource)
                .or_else(|| {
                    find_extension_value_code(
                        resource,
                        "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-payload-content",
                    )
                })
            .and_then(|s| PayloadContent::from_fhir_str(&s))
            .unwrap_or(PayloadContent::IdOnly);

            let heartbeat_period = find_extension_value_unsigned_int(
                resource,
                "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-heartbeat-period",
            );

            let timeout = find_extension_value_unsigned_int(
                resource,
                "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-timeout",
            );

            let max_count = find_extension_value_unsigned_int(
                resource,
                "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-max-count",
            );

            Ok(ChannelConfig {
                channel_type: ChannelType::from_fhir_str(channel_type_str),
                endpoint,
                payload_mime_type,
                payload_content,
                headers,
                heartbeat_period,
                timeout,
                max_count,
            })
        }

        // R4B+: channel type is `channelType` coding, endpoint, content, etc.
        #[allow(unreachable_patterns)]
        _ => {
            let channel_type_str = resource
                .get("channelType")
                .and_then(|v| v.get("code"))
                .and_then(|v| v.as_str())
                .unwrap_or("rest-hook");

            let endpoint = resource
                .get("endpoint")
                .and_then(|v| v.as_str())
                .map(String::from);

            let payload_content = resource
                .get("content")
                .and_then(|v| v.as_str())
                .and_then(PayloadContent::from_fhir_str)
                .unwrap_or(PayloadContent::IdOnly);

            let payload_mime_type = resource
                .get("contentType")
                .and_then(|v| v.as_str())
                .map(String::from);

            let heartbeat_period = resource
                .get("heartbeatPeriod")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);

            let timeout = resource
                .get("timeout")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);

            let max_count = resource
                .get("maxCount")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);

            let headers = resource
                .get("parameter")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            let name = p.get("name")?.as_str()?;
                            let value = p.get("value")?.as_str()?;
                            Some(format!("{name}: {value}"))
                        })
                        .collect()
                })
                .unwrap_or_default();

            Ok(ChannelConfig {
                channel_type: ChannelType::from_fhir_str(channel_type_str),
                endpoint,
                payload_mime_type,
                payload_content,
                headers,
                heartbeat_period,
                timeout,
                max_count,
            })
        }
    }
}

/// Stores a client-written `status: active` as `requested`, so the engine runs
/// the activation handshake before anything is delivered (#3022).
///
/// Only the server moves a Subscription to `active`. A client write keeps
/// `active` only when it replaces `previous`, a stored `active` Subscription,
/// and leaves the channel the handshake was sent over unchanged (see
/// [`same_handshake_channel`]). The channel is compared under `fhir_version`
/// and under the versions startup rehydration infers from either document's
/// shape, so a document that reads differently after a restart cannot keep
/// `active` either.
///
/// Returns whether the status was rewritten.
pub fn require_activation_handshake(
    incoming: &mut serde_json::Value,
    previous: Option<&serde_json::Value>,
    fhir_version: FhirVersion,
    default_version: FhirVersion,
) -> bool {
    if status_code(incoming) != Some(SubscriptionStatusCode::Active) {
        return false;
    }
    let keeps_active = previous.is_some_and(|previous| {
        status_code(previous) == Some(SubscriptionStatusCode::Active)
            && [
                fhir_version,
                crate::rehydrate::infer_fhir_version(incoming, default_version),
                crate::rehydrate::infer_fhir_version(previous, default_version),
            ]
            .into_iter()
            .all(|version| same_handshake_channel(previous, incoming, version))
    });
    if keeps_active {
        return false;
    }
    let Some(object) = incoming.as_object_mut() else {
        return false;
    };
    object.insert(
        "status".to_string(),
        serde_json::Value::String(SubscriptionStatusCode::Requested.as_fhir_str().to_string()),
    );
    true
}

fn status_code(resource: &serde_json::Value) -> Option<SubscriptionStatusCode> {
    resource
        .get("status")
        .and_then(|v| v.as_str())
        .and_then(SubscriptionStatusCode::from_fhir_str)
}

/// Whether two Subscriptions name the same handshake channel under
/// `fhir_version`: the fields the handshake request is built from and judged
/// on. The channel type picks the transport, the endpoint the receiver, the
/// headers and payload MIME type the request it accepted, and the payload
/// content what later notifications carry (a rest-hook `full-resource` channel
/// also requires HTTPS). A channel that cannot be read never matches.
fn same_handshake_channel(
    a: &serde_json::Value,
    b: &serde_json::Value,
    fhir_version: FhirVersion,
) -> bool {
    fn key(
        channel: &ChannelConfig,
    ) -> (
        &ChannelType,
        Option<&str>,
        Option<&str>,
        PayloadContent,
        Vec<&str>,
    ) {
        let mut headers: Vec<&str> = channel.headers.iter().map(String::as_str).collect();
        headers.sort_unstable();
        (
            &channel.channel_type,
            channel.endpoint.as_deref(),
            channel.payload_mime_type.as_deref(),
            channel.payload_content,
            headers,
        )
    }
    match (
        extract_channel_config(a, fhir_version),
        extract_channel_config(b, fhir_version),
    ) {
        (Ok(a), Ok(b)) => key(&a) == key(&b),
        _ => false,
    }
}

/// Extract filter criteria strings from a Subscription resource.
fn extract_filter_criteria(resource: &serde_json::Value, fhir_version: FhirVersion) -> Vec<String> {
    match fhir_version {
        // R4: filter criteria from backport extension.
        #[cfg(feature = "R4")]
        FhirVersion::R4 => find_all_extension_values_string(
            resource,
            "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-filter-criteria",
        ),

        // R4B+: filterBy array with resourceType, filterParameter, comparator, value.
        #[allow(unreachable_patterns)]
        _ => {
            let filter_by = match resource.get("filterBy").and_then(|v| v.as_array()) {
                Some(arr) => arr,
                None => return Vec::new(),
            };

            filter_by
                .iter()
                .filter_map(|f| {
                    let param = f.get("filterParameter")?.as_str()?;
                    let value = f.get("value")?.as_str()?;
                    let resource_type = f.get("resourceType").and_then(|v| v.as_str());
                    let comparator = f.get("comparator").and_then(|v| v.as_str());
                    let value_with_comparator = comparator
                        .filter(|c| !c.is_empty())
                        .map(|c| format!("{c}:{value}"))
                        .unwrap_or_else(|| value.to_string());

                    let filter_str = if let Some(rt) = resource_type {
                        format!("{rt}?{param}={value_with_comparator}")
                    } else {
                        format!("{param}={value_with_comparator}")
                    };

                    Some(filter_str)
                })
                .collect()
        }
    }
}

// --- Extension helpers for R4 backport ---

/// Find a single extension with the given URL and return its `valueUrl`.
#[cfg(feature = "R4")]
fn find_extension_value_url(resource: &serde_json::Value, url: &str) -> Option<String> {
    resource
        .get("extension")?
        .as_array()?
        .iter()
        .find(|ext| ext.get("url").and_then(|v| v.as_str()) == Some(url))
        .and_then(|ext| ext.get("valueUrl").or_else(|| ext.get("valueCanonical")))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Find a single extension with the given URL and return its `valueCode`.
#[cfg(feature = "R4")]
fn find_extension_value_code(resource: &serde_json::Value, url: &str) -> Option<String> {
    resource
        .get("extension")?
        .as_array()?
        .iter()
        .find(|ext| ext.get("url").and_then(|v| v.as_str()) == Some(url))
        .and_then(|ext| ext.get("valueCode"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

#[cfg(feature = "R4")]
fn find_channel_payload_content_code(resource: &serde_json::Value) -> Option<String> {
    resource
        .get("channel")?
        .get("_payload")?
        .get("extension")?
        .as_array()?
        .iter()
        .find(|ext| {
            ext.get("url").and_then(|v| v.as_str())
                == Some(
                    "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-payload-content",
                )
        })
        .and_then(|ext| ext.get("valueCode"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Find a single extension with the given URL and return its `valueUnsignedInt`.
#[cfg(feature = "R4")]
fn find_extension_value_unsigned_int(resource: &serde_json::Value, url: &str) -> Option<u32> {
    resource
        .get("extension")?
        .as_array()?
        .iter()
        .find(|ext| ext.get("url").and_then(|v| v.as_str()) == Some(url))
        .and_then(|ext| ext.get("valueUnsignedInt"))
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
}

/// Find all extensions with the given URL and return their `valueString` values.
#[cfg(feature = "R4")]
fn find_all_extension_values_string(resource: &serde_json::Value, url: &str) -> Vec<String> {
    resource
        .get("extension")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|ext| ext.get("url").and_then(|v| v.as_str()) == Some(url))
                .filter_map(|ext| {
                    ext.get("valueString")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::event::ResourceEventType;
    use crate::topics::{FilterDefinition, ResourceTrigger, TopicDefinition};
    use serde_json::json;

    fn create_test_registry(tenant_id: &str) -> Arc<InMemoryTopicRegistry> {
        let registry = Arc::new(InMemoryTopicRegistry::new());
        registry.add_topic(
            tenant_id,
            TopicDefinition {
                canonical_url: "http://example.org/topic/encounter-start".to_string(),
                title: Some("Encounter Start".to_string()),
                resource_triggers: vec![ResourceTrigger {
                    resource_type: "Encounter".to_string(),
                    interactions: vec![ResourceEventType::Create],
                    fhirpath_criteria: None,
                }],
                can_filter_by: vec![FilterDefinition {
                    resource_type: Some("Encounter".to_string()),
                    filter_parameter: "patient".to_string(),
                    comparators: vec!["eq".to_string()],
                    modifiers: vec![],
                }],
                notification_shape: vec![],
            },
        );
        registry
    }

    /// Returns a subscription JSON compatible with the default FHIR version.
    /// R4 uses criteria + channel object; R4B+ uses topic + channelType.
    pub(crate) fn default_subscription_json() -> serde_json::Value {
        #[cfg(feature = "R4")]
        {
            json!({
                "resourceType": "Subscription",
                "id": "sub-1",
                "status": "requested",
                "criteria": "http://example.org/topic/encounter-start",
                "channel": {
                    "type": "rest-hook",
                    "endpoint": "https://example.com/webhook",
                    "payload": "application/fhir+json"
                },
                "extension": [
                    {
                        "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-topic-canonical",
                        "valueCanonical": "http://example.org/topic/encounter-start"
                    },
                    {
                        "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-payload-content",
                        "valueCode": "id-only"
                    }
                ]
            })
        }
        #[cfg(not(feature = "R4"))]
        {
            json!({
                "resourceType": "Subscription",
                "id": "sub-1",
                "status": "requested",
                "topic": "http://example.org/topic/encounter-start",
                "channelType": {
                    "system": "http://terminology.hl7.org/CodeSystem/subscription-channel-type",
                    "code": "rest-hook"
                },
                "endpoint": "https://example.com/webhook",
                "content": "id-only",
                "contentType": "application/fhir+json"
            })
        }
    }

    #[cfg(feature = "R4")]
    fn r4_subscription_json() -> serde_json::Value {
        json!({
            "resourceType": "Subscription",
            "id": "sub-r4-1",
            "status": "requested",
            "criteria": "http://example.org/topic/encounter-start",
            "channel": {
                "type": "rest-hook",
                "endpoint": "https://example.com/webhook",
                "payload": "application/fhir+json",
                "header": ["Authorization: Bearer token123"]
            },
            "extension": [
                {
                    "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-topic-canonical",
                    "valueCanonical": "http://example.org/topic/encounter-start"
                },
                {
                    "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-payload-content",
                    "valueCode": "id-only"
                },
                {
                    "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-heartbeat-period",
                    "valueUnsignedInt": 60
                }
            ]
        })
    }

    #[cfg(feature = "R5")]
    fn non_r4_test_version() -> FhirVersion {
        FhirVersion::R5
    }

    #[cfg(all(not(feature = "R5"), feature = "R4B"))]
    fn non_r4_test_version() -> FhirVersion {
        FhirVersion::R4B
    }

    #[cfg(all(not(feature = "R5"), not(feature = "R4B"), feature = "R6"))]
    fn non_r4_test_version() -> FhirVersion {
        FhirVersion::R6
    }

    fn channel_with_secrets() -> ChannelConfig {
        ChannelConfig {
            channel_type: ChannelType::RestHook,
            endpoint: Some(
                "https://user:PASSWORD@hooks.example.com/notify?token=QUERYSECRET".into(),
            ),
            payload_mime_type: None,
            payload_content: PayloadContent::IdOnly,
            headers: vec![
                "Authorization: Bearer HEADERSECRET".into(),
                "no-colon-HEADERSECRET2".into(),
            ],
            heartbeat_period: None,
            timeout: None,
            max_count: None,
        }
    }

    #[test]
    fn channel_config_debug_redacts_endpoint_and_header_values() {
        let debug = format!("{:?}", channel_with_secrets());
        for secret in ["PASSWORD", "QUERYSECRET", "HEADERSECRET"] {
            assert!(!debug.contains(secret), "{secret} leaked: {debug}");
        }
        assert!(debug.contains("hooks.example.com/notify"), "{debug}");
        assert!(debug.contains("Authorization: [redacted]"), "{debug}");
    }

    #[test]
    fn endpoint_for_log_redacts_credentials_and_keeps_host() {
        let channel = channel_with_secrets();
        assert_eq!(
            channel.endpoint_for_log(),
            "https://[redacted]@hooks.example.com/notify?[redacted]"
        );
        let none = ChannelConfig {
            endpoint: None,
            ..channel
        };
        assert_eq!(none.endpoint_for_log(), "");
    }

    #[test]
    fn test_register_r5_subscription() {
        let registry = create_test_registry("tenant-1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = default_subscription_json();
        let sub = manager
            .register("tenant-1", "sub-1", &resource, FhirVersion::default())
            .unwrap();

        assert_eq!(sub.id, "sub-1");
        assert_eq!(sub.topic_url, "http://example.org/topic/encounter-start");
        assert_eq!(sub.channel.channel_type, ChannelType::RestHook);
        assert_eq!(
            sub.channel.endpoint.as_deref(),
            Some("https://example.com/webhook")
        );
        assert_eq!(sub.channel.payload_content, PayloadContent::IdOnly);
        assert_eq!(sub.status, SubscriptionStatusCode::Requested);
        assert_eq!(sub.events_since_start, 0);
    }

    #[cfg(any(feature = "R4B", feature = "R5", feature = "R6"))]
    #[test]
    fn test_register_native_subscription_topic_and_channeltype_parsing() {
        let registry = create_test_registry("tenant-1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = json!({
            "resourceType": "Subscription",
            "id": "sub-native-1",
            "status": "requested",
            "topic": "http://example.org/topic/encounter-start",
            "channelType": {
                "system": "http://terminology.hl7.org/CodeSystem/subscription-channel-type",
                "code": "rest-hook"
            },
            "endpoint": "https://example.com/webhook",
            "contentType": "application/fhir+json",
            "content": "id-only",
            "parameter": [{
                "name": "Authorization",
                "value": "Bearer native-token"
            }]
        });

        let sub = manager
            .register("tenant-1", "sub-native-1", &resource, non_r4_test_version())
            .unwrap();

        assert_eq!(sub.topic_url, "http://example.org/topic/encounter-start");
        assert_eq!(sub.channel.channel_type, ChannelType::RestHook);
        assert_eq!(
            sub.channel.endpoint.as_deref(),
            Some("https://example.com/webhook")
        );
        assert_eq!(sub.channel.payload_content, PayloadContent::IdOnly);
        assert_eq!(
            sub.channel.headers,
            vec!["Authorization: Bearer native-token".to_string()]
        );
    }

    #[cfg(feature = "R4")]
    #[test]
    fn test_register_r4_subscription_with_backport_extensions() {
        let registry = create_test_registry("tenant-1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = r4_subscription_json();
        let sub = manager
            .register("tenant-1", "sub-r4-1", &resource, FhirVersion::R4)
            .unwrap();

        assert_eq!(sub.topic_url, "http://example.org/topic/encounter-start");
        assert_eq!(sub.channel.channel_type, ChannelType::RestHook);
        assert_eq!(sub.channel.payload_content, PayloadContent::IdOnly);
        assert_eq!(sub.channel.heartbeat_period, Some(60));
        assert_eq!(sub.channel.headers.len(), 1);
        assert!(sub.channel.headers[0].contains("Authorization"));
    }

    #[cfg(feature = "R4")]
    #[test]
    fn test_register_r4_subscription_payload_content_in_channel_payload_extension() {
        let registry = create_test_registry("tenant-1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = json!({
            "resourceType": "Subscription",
            "id": "sub-r4-2",
            "status": "requested",
            "criteria": "http://example.org/topic/encounter-start",
            "channel": {
                "type": "rest-hook",
                "endpoint": "https://example.com/webhook",
                "payload": "application/fhir+json",
                "_payload": {
                    "extension": [{
                        "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-payload-content",
                        "valueCode": "empty"
                    }]
                }
            }
        });

        let sub = manager
            .register("tenant-1", "sub-r4-2", &resource, FhirVersion::R4)
            .unwrap();

        assert_eq!(sub.channel.payload_content, PayloadContent::Empty);
    }

    /// Build a version-appropriate subscription JSON with custom topic/channel.
    pub(crate) fn build_subscription_json(
        topic_url: &str,
        channel_type: &str,
        endpoint: Option<&str>,
    ) -> serde_json::Value {
        #[cfg(feature = "R4")]
        {
            let mut sub = json!({
                "resourceType": "Subscription",
                "status": "requested",
                "criteria": topic_url,
                "channel": {
                    "type": channel_type
                },
                "extension": [{
                    "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-topic-canonical",
                    "valueCanonical": topic_url
                }]
            });
            if let Some(ep) = endpoint {
                sub["channel"]["endpoint"] = json!(ep);
            }
            sub
        }
        #[cfg(not(feature = "R4"))]
        {
            let mut sub = json!({
                "resourceType": "Subscription",
                "status": "requested",
                "topic": topic_url,
                "channelType": { "code": channel_type }
            });
            if let Some(ep) = endpoint {
                sub["endpoint"] = json!(ep);
            }
            sub
        }
    }

    #[test]
    fn test_register_invalid_topic() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = build_subscription_json(
            "http://nonexistent.org/topic/missing",
            "rest-hook",
            Some("https://example.com/webhook"),
        );

        let result = manager.register("t1", "s1", &resource, FhirVersion::default());
        assert!(matches!(
            result,
            Err(SubscriptionError::TopicNotFound { .. })
        ));
    }

    #[test]
    fn registration_rejects_a_topic_owned_only_by_another_tenant() {
        let registry = create_test_registry("tenant-a");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);
        let result = manager.register(
            "tenant-b",
            "foreign-sub",
            &default_subscription_json(),
            FhirVersion::default(),
        );
        assert!(matches!(
            result,
            Err(SubscriptionError::TopicNotFound { .. })
        ));
        assert!(
            manager
                .get_subscription("tenant-b", "foreign-sub")
                .is_none()
        );
    }

    #[test]
    fn registration_uses_the_owning_tenants_filter_definitions() {
        let registry = create_test_registry("tenant-a");
        let mut other_topic = registry
            .get_topic("tenant-a", "http://example.org/topic/encounter-start")
            .unwrap();
        other_topic.can_filter_by[0].filter_parameter = "status".to_string();
        registry.add_topic("tenant-b", other_topic);
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let filtered_resource = |parameter: &str| {
            let mut resource = default_subscription_json();
            if FhirVersion::default().as_str() == "R4" {
                resource["extension"].as_array_mut().unwrap().push(json!({
                    "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-filter-criteria",
                    "valueString": format!("Encounter?{parameter}=value")
                }));
            } else {
                resource["filterBy"] = json!([{"resourceType": "Encounter", "filterParameter": parameter, "value": "value"}]);
            }
            resource
        };
        let patient = filtered_resource("patient");
        assert!(
            manager
                .register("tenant-a", "sub-a", &patient, FhirVersion::default())
                .is_ok()
        );
        assert!(matches!(
            manager.register("tenant-b", "wrong-filter", &patient, FhirVersion::default()),
            Err(SubscriptionError::InvalidFilter { .. })
        ));
        let status = filtered_resource("status");
        assert!(
            manager
                .register("tenant-b", "sub-b", &status, FhirVersion::default())
                .is_ok()
        );
        assert!(matches!(
            manager.register("tenant-a", "wrong-filter", &status, FhirVersion::default()),
            Err(SubscriptionError::InvalidFilter { .. })
        ));
    }

    #[test]
    fn test_register_unsupported_channel() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = build_subscription_json(
            "http://example.org/topic/encounter-start",
            "email",
            Some("mailto:test@example.com"),
        );

        let result = manager.register("t1", "s1", &resource, FhirVersion::default());
        assert!(matches!(
            result,
            Err(SubscriptionError::UnsupportedChannel { .. })
        ));
    }

    fn email_manager(domains: &[&str]) -> SubscriptionManager {
        SubscriptionManager::new(create_test_registry("t1"), vec!["email".to_string()])
            .with_email_recipient_domains(domains.iter().map(|d| d.to_string()).collect())
    }

    fn email_subscription_json(endpoint: &str, cc: Option<&str>) -> serde_json::Value {
        let mut sub = build_subscription_json(
            "http://example.org/topic/encounter-start",
            "email",
            Some(endpoint),
        );
        if let Some(cc) = cc {
            #[cfg(feature = "R4")]
            {
                sub["channel"]["header"] = json!([format!("Cc: {cc}")]);
            }
            #[cfg(not(feature = "R4"))]
            {
                sub["parameter"] = json!([{ "name": "Cc", "value": cc }]);
            }
        }
        sub
    }

    #[test]
    fn email_registration_accepts_a_recipient_in_an_allowed_domain() {
        let manager = email_manager(&["hospital.example"]);
        for (id, endpoint, cc) in [
            ("s1", "mailto:nurse@hospital.example", None),
            ("s2", "mailto:nurse@HOSPITAL.example", None),
            (
                "s3",
                "mailto:nurse@hospital.example",
                Some("audit@hospital.example"),
            ),
        ] {
            let resource = email_subscription_json(endpoint, cc);
            manager
                .register("t1", id, &resource, FhirVersion::default())
                .unwrap_or_else(|e| panic!("{endpoint} {cc:?}: {e}"));
        }
    }

    #[test]
    fn email_registration_refuses_a_recipient_outside_the_allowed_domains() {
        let manager = email_manager(&["hospital.example"]);
        for endpoint in [
            "mailto:anyone@elsewhere.example",
            "mailto:nurse@sub.hospital.example",
            "mailto:not-an-email-address",
        ] {
            let resource = email_subscription_json(endpoint, None);
            let err = manager
                .register("t1", "s1", &resource, FhirVersion::default())
                .expect_err(endpoint);
            assert!(
                matches!(err, SubscriptionError::InvalidEndpoint { .. }),
                "{endpoint}: {err}"
            );
        }
        assert!(manager.get_subscription("t1", "s1").is_none());
    }

    #[test]
    fn email_registration_refuses_a_cc_outside_the_allowed_domains() {
        let manager = email_manager(&["hospital.example"]);
        let resource = email_subscription_json(
            "mailto:nurse@hospital.example",
            Some("third-party@elsewhere.example"),
        );
        let err = manager
            .register("t1", "s1", &resource, FhirVersion::default())
            .expect_err("Cc outside the allowed domains");
        match err {
            SubscriptionError::InvalidEndpoint { message } => {
                assert!(message.contains("elsewhere.example"), "{message}")
            }
            other => panic!("expected InvalidEndpoint, got {other}"),
        }
    }

    #[test]
    fn email_registration_refuses_every_recipient_when_no_domain_is_allowed() {
        let manager = email_manager(&[]);
        let resource = email_subscription_json("mailto:nurse@hospital.example", None);
        assert!(matches!(
            manager.register("t1", "s1", &resource, FhirVersion::default()),
            Err(SubscriptionError::InvalidEndpoint { .. })
        ));
    }

    #[test]
    fn email_registration_accepts_any_recipient_with_the_any_entry() {
        let manager = email_manager(&["*"]);
        let resource = email_subscription_json(
            "mailto:anyone@elsewhere.example",
            Some("third-party@other.example"),
        );
        manager
            .register("t1", "s1", &resource, FhirVersion::default())
            .expect("any recipient is allowed");
    }

    #[test]
    fn test_register_rest_hook_missing_endpoint() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = build_subscription_json(
            "http://example.org/topic/encounter-start",
            "rest-hook",
            None, // No endpoint.
        );

        let result = manager.register("t1", "s1", &resource, FhirVersion::default());
        assert!(matches!(
            result,
            Err(SubscriptionError::InvalidEndpoint { .. })
        ));
    }

    fn email_subscription_with_headers(headers: &[(&str, &str)]) -> serde_json::Value {
        let mut resource = build_subscription_json(
            "http://example.org/topic/encounter-start",
            "email",
            Some("mailto:nurse@example.com"),
        );
        #[cfg(feature = "R4")]
        {
            resource["channel"]["header"] = json!(
                headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect::<Vec<_>>()
            );
        }
        #[cfg(not(feature = "R4"))]
        {
            resource["parameter"] = json!(
                headers
                    .iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect::<Vec<_>>()
            );
        }
        resource
    }

    #[test]
    fn an_email_subscription_with_a_from_header_is_refused_by_default() {
        let manager = email_manager(&["example.com"]);

        for name in ["From", "from", "FROM"] {
            let resource = email_subscription_with_headers(&[
                ("Subject", "Lab result"),
                (name, "\"Chief Medical Officer\" <cmo@example.com>"),
            ]);
            let result = manager.register("t1", "s1", &resource, FhirVersion::default());
            assert!(
                matches!(result, Err(SubscriptionError::InvalidSubscription { ref message }) if message.contains("From header")),
                "{name}: {result:?}"
            );
        }
        assert!(manager.get_subscription("t1", "s1").is_none());
    }

    #[test]
    fn an_email_subscription_without_a_from_header_is_registered() {
        let manager = email_manager(&["example.com"]);

        let resource = email_subscription_with_headers(&[
            ("Subject", "Lab result"),
            ("Reply-To", "lab@example.com"),
        ]);
        let result = manager.register("t1", "s1", &resource, FhirVersion::default());
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn an_email_subscription_with_a_from_header_is_registered_when_allowed() {
        let manager = email_manager(&["example.com"]).with_email_from_override_allowed(true);

        let resource = email_subscription_with_headers(&[("From", "lab@example.com")]);
        let result = manager.register("t1", "s1", &resource, FhirVersion::default());
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn a_from_header_on_another_channel_is_not_refused() {
        let manager =
            SubscriptionManager::new(create_test_registry("t1"), vec!["rest-hook".to_string()]);

        let mut resource = email_subscription_with_headers(&[("From", "lab@example.com")]);
        #[cfg(feature = "R4")]
        {
            resource["channel"]["type"] = json!("rest-hook");
            resource["channel"]["endpoint"] = json!("https://example.org/hook");
        }
        #[cfg(not(feature = "R4"))]
        {
            resource["channelType"] = json!({ "code": "rest-hook" });
            resource["endpoint"] = json!("https://example.org/hook");
        }
        let result = manager.register("t1", "s1", &resource, FhirVersion::default());
        assert!(result.is_ok(), "{result:?}");
    }

    #[cfg(feature = "R4")]
    #[test]
    fn a_channel_with_more_headers_than_the_cap_is_refused() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);
        let with_headers = |n: usize| {
            let mut resource = build_subscription_json(
                "http://example.org/topic/encounter-start",
                "rest-hook",
                Some("https://example.org/hook"),
            );
            resource["channel"]["header"] =
                json!((0..n).map(|i| format!("x-h{i}: v")).collect::<Vec<_>>());
            resource
        };

        let at_cap = with_headers(MAX_CHANNEL_HEADERS);
        assert!(
            manager
                .register("t1", "s1", &at_cap, FhirVersion::R4)
                .is_ok()
        );
        let past_cap = with_headers(MAX_CHANNEL_HEADERS + 1);
        let result = manager.register("t1", "s2", &past_cap, FhirVersion::R4);
        assert!(
            matches!(result, Err(SubscriptionError::InvalidSubscription { ref message }) if message.contains("at most")),
            "{result:?}"
        );
    }

    #[test]
    fn test_deregister() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = default_subscription_json();
        manager
            .register("t1", "sub-1", &resource, FhirVersion::default())
            .unwrap();

        assert!(manager.deregister("t1", "sub-1"));
        assert!(manager.get_subscription("t1", "sub-1").is_none());

        // Deregistering again returns false.
        assert!(!manager.deregister("t1", "sub-1"));
    }

    #[test]
    fn test_active_subscriptions_for_topic() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = default_subscription_json();
        manager
            .register("t1", "sub-1", &resource, FhirVersion::default())
            .unwrap();

        // Subscription is in "requested" status, should not appear in active list.
        let active = manager
            .active_subscriptions_for_topic("t1", "http://example.org/topic/encounter-start");
        assert!(active.is_empty());

        // Transition to active.
        manager
            .update_status("t1", "sub-1", SubscriptionStatusCode::Active)
            .unwrap();

        let active = manager
            .active_subscriptions_for_topic("t1", "http://example.org/topic/encounter-start");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "sub-1");
    }

    #[test]
    fn test_status_transitions() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = default_subscription_json();
        manager
            .register("t1", "sub-1", &resource, FhirVersion::default())
            .unwrap();

        // Requested -> Active (valid).
        let old = manager
            .update_status("t1", "sub-1", SubscriptionStatusCode::Active)
            .unwrap();
        assert_eq!(old, SubscriptionStatusCode::Requested);

        // Active -> Error (valid).
        manager
            .update_status("t1", "sub-1", SubscriptionStatusCode::Error)
            .unwrap();

        // Error -> Active (valid, recovery).
        manager
            .update_status("t1", "sub-1", SubscriptionStatusCode::Active)
            .unwrap();

        // Active -> Requested (invalid).
        let result = manager.update_status("t1", "sub-1", SubscriptionStatusCode::Requested);
        assert!(matches!(
            result,
            Err(SubscriptionError::InvalidStatusTransition { .. })
        ));
    }

    #[test]
    fn test_increment_event_count() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = default_subscription_json();
        manager
            .register("t1", "sub-1", &resource, FhirVersion::default())
            .unwrap();

        assert_eq!(manager.increment_event_count("t1", "sub-1"), Some(1));
        assert_eq!(manager.increment_event_count("t1", "sub-1"), Some(2));
        assert_eq!(manager.increment_event_count("t1", "sub-1"), Some(3));

        // Nonexistent subscription.
        assert!(manager.increment_event_count("t1", "nonexistent").is_none());
    }

    #[test]
    fn test_record_and_reset_failures() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = default_subscription_json();
        manager
            .register("t1", "sub-1", &resource, FhirVersion::default())
            .unwrap();

        assert_eq!(manager.record_failure("t1", "sub-1"), Some(1));
        assert_eq!(manager.record_failure("t1", "sub-1"), Some(2));

        manager.reset_failures("t1", "sub-1");
        let sub = manager.get_subscription("t1", "sub-1").unwrap();
        assert_eq!(sub.consecutive_failures, 0);
    }

    #[test]
    fn test_tenant_isolation() {
        let registry = create_test_registry("tenant-a");
        registry.add_topic(
            "tenant-b",
            registry
                .get_topic("tenant-a", "http://example.org/topic/encounter-start")
                .unwrap(),
        );
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = default_subscription_json();
        manager
            .register("tenant-a", "sub-1", &resource, FhirVersion::default())
            .unwrap();
        manager
            .register("tenant-b", "sub-1", &resource, FhirVersion::default())
            .unwrap();

        // Each tenant sees their own subscription.
        assert!(manager.get_subscription("tenant-a", "sub-1").is_some());
        assert!(manager.get_subscription("tenant-b", "sub-1").is_some());

        // Deregistering in one tenant doesn't affect the other.
        manager.deregister("tenant-a", "sub-1");
        assert!(manager.get_subscription("tenant-a", "sub-1").is_none());
        assert!(manager.get_subscription("tenant-b", "sub-1").is_some());
    }

    #[test]
    fn test_register_with_filter_by() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        #[cfg(feature = "R4")]
        let (resource, fhir_version) = (
            json!({
                "resourceType": "Subscription",
                "status": "requested",
                "criteria": "http://example.org/topic/encounter-start",
                "channel": {
                    "type": "rest-hook",
                    "endpoint": "https://example.com/webhook"
                },
                "extension": [
                    {
                        "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-topic-canonical",
                        "valueCanonical": "http://example.org/topic/encounter-start"
                    },
                    {
                        "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-payload-content",
                        "valueCode": "full-resource"
                    },
                    {
                        "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-filter-criteria",
                        "valueString": "Encounter?patient=Patient/123"
                    }
                ]
            }),
            FhirVersion::R4,
        );
        #[cfg(all(
            not(feature = "R4"),
            any(feature = "R4B", feature = "R5", feature = "R6")
        ))]
        let (resource, fhir_version) = (
            json!({
                "resourceType": "Subscription",
                "status": "requested",
                "topic": "http://example.org/topic/encounter-start",
                "channelType": { "code": "rest-hook" },
                "endpoint": "https://example.com/webhook",
                "content": "full-resource",
                "filterBy": [{
                    "resourceType": "Encounter",
                    "filterParameter": "patient",
                    "value": "Patient/123"
                }]
            }),
            non_r4_test_version(),
        );

        let sub = manager
            .register("t1", "sub-1", &resource, fhir_version)
            .unwrap();

        assert_eq!(sub.filters.len(), 1);
        assert_eq!(sub.filters[0].filter_parameter, "patient");
        assert_eq!(sub.filters[0].value, "Patient/123");
        assert_eq!(sub.channel.payload_content, PayloadContent::FullResource);
    }

    #[cfg(any(feature = "R4B", feature = "R5", feature = "R6"))]
    #[test]
    fn test_register_with_native_filter_by_comparator() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        let resource = json!({
            "resourceType": "Subscription",
            "status": "requested",
            "topic": "http://example.org/topic/encounter-start",
            "channelType": { "code": "rest-hook" },
            "endpoint": "https://example.com/webhook",
            "filterBy": [{
                "resourceType": "Encounter",
                "filterParameter": "patient",
                "comparator": "eq",
                "value": "Patient/123"
            }]
        });

        let sub = manager
            .register("t1", "sub-1", &resource, non_r4_test_version())
            .unwrap();

        assert_eq!(sub.filters.len(), 1);
        assert_eq!(sub.filters[0].filter_parameter, "patient");
        assert_eq!(sub.filters[0].comparator, "eq");
        assert_eq!(sub.filters[0].value, "Patient/123");
    }

    #[test]
    fn test_register_with_invalid_filter() {
        let registry = create_test_registry("t1");
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);

        #[cfg(feature = "R4")]
        let (resource, fhir_version) = (
            json!({
                "resourceType": "Subscription",
                "status": "requested",
                "criteria": "http://example.org/topic/encounter-start",
                "channel": {
                    "type": "rest-hook",
                    "endpoint": "https://example.com/webhook"
                },
                "extension": [
                    {
                        "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-topic-canonical",
                        "valueCanonical": "http://example.org/topic/encounter-start"
                    },
                    {
                        "url": "http://hl7.org/fhir/uv/subscriptions-backport/StructureDefinition/backport-filter-criteria",
                        "valueString": "unknown-param=some-value"
                    }
                ]
            }),
            FhirVersion::R4,
        );
        #[cfg(all(
            not(feature = "R4"),
            any(feature = "R4B", feature = "R5", feature = "R6")
        ))]
        let (resource, fhir_version) = (
            json!({
                "resourceType": "Subscription",
                "status": "requested",
                "topic": "http://example.org/topic/encounter-start",
                "channelType": { "code": "rest-hook" },
                "endpoint": "https://example.com/webhook",
                "filterBy": [{
                    "filterParameter": "unknown-param",
                    "value": "some-value"
                }]
            }),
            non_r4_test_version(),
        );

        let result = manager.register("t1", "sub-1", &resource, fhir_version);
        assert!(matches!(
            result,
            Err(SubscriptionError::InvalidFilter { .. })
        ));
    }

    // ── Runtime counters across re-registration (issue #357) ──────────────
    //
    // `register` runs on every write to the Subscription resource. It used to
    // rebuild the entry with both counters at zero, which made an ordinary edit
    // a silent reset of the delivery circuit breaker.

    /// Builds the default test subscription with `status` replaced.
    fn subscription_with_status(status: &str) -> serde_json::Value {
        let mut resource = default_subscription_json();
        resource["status"] = json!(status);
        resource
    }

    /// Drives a subscription to `status` with the given counters, the way the
    /// engine does: register, then transition and record activity.
    fn manager_with_state(
        status: SubscriptionStatusCode,
        events: u64,
        failures: u32,
    ) -> SubscriptionManager {
        let manager =
            SubscriptionManager::new(create_test_registry("t1"), vec!["rest-hook".to_string()]);
        manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("requested"),
                FhirVersion::default(),
            )
            .expect("initial register");
        if status != SubscriptionStatusCode::Requested {
            manager
                .update_status("t1", "sub-1", status)
                .expect("drive to status");
        }
        for _ in 0..events {
            manager.increment_event_count("t1", "sub-1");
        }
        for _ in 0..failures {
            manager.record_failure("t1", "sub-1");
        }
        manager
    }

    /// Active subscription with `n` recorded events (`Encounter/<k>`), through
    /// the same path the engine uses.
    fn manager_with_history(size: usize, n: u64) -> SubscriptionManager {
        let manager =
            SubscriptionManager::new(create_test_registry("t1"), vec!["rest-hook".to_string()])
                .with_event_history_size(size);
        manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("requested"),
                FhirVersion::default(),
            )
            .expect("register");
        manager
            .update_status("t1", "sub-1", SubscriptionStatusCode::Active)
            .expect("activate");
        for k in 1..=n {
            let snapshot = manager.get_snapshot("t1", "sub-1").unwrap();
            let number = manager
                .record_event_if_current(&snapshot, chrono::Utc::now(), format!("Encounter/{k}"))
                .expect("record");
            assert_eq!(number, k);
        }
        manager
    }

    fn numbers(query: &EventQuery) -> Vec<u64> {
        query.events.iter().map(|e| e.event_number).collect()
    }

    #[test]
    fn history_is_bounded_and_drops_the_oldest() {
        let manager = manager_with_history(3, 5);
        let q = manager
            .events_in_range("t1", "sub-1", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(q.events_since_start, 5);
        assert_eq!(q.oldest_retained, Some(3));
        assert_eq!(numbers(&q), vec![3, 4, 5]);
        assert_eq!(q.events[0].focus_reference, "Encounter/3");
    }

    #[test]
    fn events_in_range_defaults_and_subranges() {
        let manager = manager_with_history(10, 4);
        let all = manager
            .events_in_range("t1", "sub-1", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&all), vec![1, 2, 3, 4]);
        let sub = manager
            .events_in_range("t1", "sub-1", Some(2), Some(3))
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&sub), vec![2, 3]);
        let one = manager
            .events_in_range("t1", "sub-1", Some(2), Some(2))
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&one), vec![2]);
        let from = manager
            .events_in_range("t1", "sub-1", Some(3), None)
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&from), vec![3, 4]);
        let upto = manager
            .events_in_range("t1", "sub-1", None, Some(2))
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&upto), vec![1, 2]);
        // `until` beyond the latest is clamped.
        let clamped = manager
            .events_in_range("t1", "sub-1", Some(3), Some(99))
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&clamped), vec![3, 4]);
    }

    #[test]
    fn events_in_range_rejects_invalid_ranges() {
        let manager = manager_with_history(10, 3);
        let err = |s, u| {
            manager
                .events_in_range("t1", "sub-1", s, u)
                .unwrap()
                .unwrap_err()
        };
        assert_eq!(
            err(Some(0), None),
            RangeError::BelowMinimum {
                param: "eventsSinceNumber"
            }
        );
        assert_eq!(
            err(None, Some(0)),
            RangeError::BelowMinimum {
                param: "eventsUntilNumber"
            }
        );
        assert_eq!(
            err(Some(3), Some(1)),
            RangeError::SinceAfterUntil { since: 3, until: 1 }
        );
    }

    /// Polling with `eventsSinceNumber = last seen + 1` when nothing new has
    /// happened is an empty result, not an error, also on a fresh subscription
    /// and with the history disabled.
    #[test]
    fn events_in_range_since_beyond_latest_is_empty() {
        for (size, n) in [(10, 3), (10, 0), (0, 3)] {
            let manager = manager_with_history(size, n);
            for (since, until) in [(n + 1, None), (n + 5, None), (n + 1, Some(n + 9))] {
                let q = manager
                    .events_in_range("t1", "sub-1", Some(since), until)
                    .unwrap()
                    .unwrap_or_else(|e| panic!("size {size}, n {n}, since {since}: {e}"));
                assert!(q.events.is_empty());
                assert_eq!(q.events_since_start, n);
            }
        }
    }

    #[test]
    fn events_in_range_evicted_and_partial_ranges() {
        let manager = manager_with_history(3, 6); // retains 4..=6
        let evicted = manager
            .events_in_range("t1", "sub-1", Some(1), Some(2))
            .unwrap();
        assert_eq!(
            evicted.unwrap_err(),
            RangeError::NoLongerRetained { oldest: Some(4) }
        );
        let partial = manager
            .events_in_range("t1", "sub-1", Some(2), Some(5))
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&partial), vec![4, 5]);
    }

    #[test]
    fn events_in_range_with_history_disabled() {
        let manager = manager_with_history(0, 3);
        let all = manager
            .events_in_range("t1", "sub-1", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(all.events_since_start, 3, "numbering still works");
        assert!(all.events.is_empty());
        let err = manager
            .events_in_range("t1", "sub-1", Some(1), Some(3))
            .unwrap()
            .unwrap_err();
        assert_eq!(err, RangeError::NoLongerRetained { oldest: None });
    }

    #[test]
    fn events_in_range_unknown_subscription_is_none() {
        let manager = manager_with_history(3, 1);
        assert!(manager.events_in_range("t1", "nope", None, None).is_none());
    }

    #[test]
    fn history_is_kept_on_edit_and_reset_on_rearm() {
        let manager = manager_with_history(10, 3);
        manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
            )
            .expect("edit");
        let kept = manager
            .events_in_range("t1", "sub-1", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&kept), vec![1, 2, 3]);

        manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("requested"),
                FhirVersion::default(),
            )
            .expect("rearm");
        let reset = manager
            .events_in_range("t1", "sub-1", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(reset.events_since_start, 0);
        assert!(reset.events.is_empty());
    }

    #[test]
    fn stale_snapshot_records_no_history() {
        let manager = manager_with_history(10, 1);
        let old = manager.get_snapshot("t1", "sub-1").unwrap();
        manager
            .register_snapshot(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
                Some("2"),
            )
            .unwrap();
        assert_eq!(
            manager.record_event_if_current(&old, chrono::Utc::now(), "Encounter/z".to_string()),
            None
        );
        let q = manager
            .events_in_range("t1", "sub-1", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&q), vec![1]);
    }

    #[test]
    fn history_is_tenant_scoped() {
        let registry = create_test_registry("t1");
        registry.add_topic(
            "t2",
            registry
                .get_topic("t1", "http://example.org/topic/encounter-start")
                .unwrap(),
        );
        let manager = SubscriptionManager::new(registry, vec!["rest-hook".to_string()]);
        for t in ["t1", "t2"] {
            manager
                .register(
                    t,
                    "sub-1",
                    &subscription_with_status("requested"),
                    FhirVersion::default(),
                )
                .unwrap();
            manager
                .update_status(t, "sub-1", SubscriptionStatusCode::Active)
                .unwrap();
        }
        let snapshot = manager.get_snapshot("t1", "sub-1").unwrap();
        manager
            .record_event_if_current(&snapshot, chrono::Utc::now(), "Encounter/a".to_string())
            .unwrap();
        let t1 = manager
            .events_in_range("t1", "sub-1", None, None)
            .unwrap()
            .unwrap();
        let t2 = manager
            .events_in_range("t2", "sub-1", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(numbers(&t1), vec![1]);
        assert!(t2.events.is_empty());
        assert_eq!(t2.events_since_start, 0);
    }

    /// An edit that does not change the status must not reset the counters.
    /// This is the client-PUT circuit-breaker reset: before #357, adding a
    /// filter or rotating a header re-armed the server against an endpoint it
    /// had already given up on, with no restart involved.
    #[test]
    fn test_reregistration_preserves_counters() {
        let manager = manager_with_state(SubscriptionStatusCode::Active, 7, 2);

        let re = manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
            )
            .expect("re-register");

        assert_eq!(re.events_since_start, 7, "event counter must not rewind");
        assert_eq!(
            re.consecutive_failures, 2,
            "failure streak must survive an ordinary edit"
        );
        assert_eq!(re.status, SubscriptionStatusCode::Active);
    }

    /// Writing `requested` is the spec's "please (re-)activate this" signal and
    /// is the documented way back from `error`/`off`. It resets the counters.
    #[test]
    fn test_client_rearm_with_requested_resets_counters() {
        let manager = manager_with_state(SubscriptionStatusCode::Error, 9, 5);

        let re = manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("requested"),
                FhirVersion::default(),
            )
            .expect("re-register");

        assert_eq!(re.status, SubscriptionStatusCode::Requested);
        assert_eq!(re.events_since_start, 0);
        assert_eq!(re.consecutive_failures, 0);
    }

    /// Moving a subscription out of `off` under the client's own steam is also
    /// a re-arm: keeping the failure streak would re-trip the breaker on the
    /// very next failure.
    #[test]
    fn test_client_rearm_out_of_off_resets_counters() {
        let manager = manager_with_state(SubscriptionStatusCode::Off, 4, 10);

        let re = manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
            )
            .expect("re-register");

        assert_eq!(re.status, SubscriptionStatusCode::Active);
        assert_eq!(re.consecutive_failures, 0);
    }

    /// A server-authored status written back into the resource (#357) is NOT a
    /// re-arm — otherwise the write-back would erase the very counters it is
    /// meant to make durable the next time the resource is registered.
    #[test]
    fn test_written_back_status_is_not_a_rearm() {
        let manager = manager_with_state(SubscriptionStatusCode::Error, 3, 4);

        // The resource now carries `error`, because write-back put it there.
        let re = manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("error"),
                FhirVersion::default(),
            )
            .expect("re-register");

        assert_eq!(re.status, SubscriptionStatusCode::Error);
        assert_eq!(re.events_since_start, 3);
        assert_eq!(re.consecutive_failures, 4);
    }

    /// A first registration always starts from zero — there is nothing to carry.
    #[test]
    fn test_first_registration_starts_at_zero() {
        let manager =
            SubscriptionManager::new(create_test_registry("t1"), vec!["rest-hook".to_string()]);
        let sub = manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
            )
            .expect("register");
        assert_eq!(sub.events_since_start, 0);
        assert_eq!(sub.consecutive_failures, 0);
    }

    /// Counters are per `(tenant, subscription)`: re-registering one tenant's
    /// subscription must not read another tenant's state.
    #[test]
    fn test_counters_are_tenant_scoped() {
        let manager = manager_with_state(SubscriptionStatusCode::Active, 6, 3);
        manager.topic_registry.add_topic(
            "t2",
            manager
                .topic_registry
                .get_topic("t1", "http://example.org/topic/encounter-start")
                .unwrap(),
        );

        let other = manager
            .register(
                "t2",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
            )
            .expect("register for other tenant");

        assert_eq!(other.events_since_start, 0);
        assert_eq!(other.consecutive_failures, 0);
        // The first tenant is untouched.
        let first = manager.get_subscription("t1", "sub-1").unwrap();
        assert_eq!(first.events_since_start, 6);
    }

    #[test]
    fn stale_terminal_and_deleted_outcomes_never_record_metrics_or_erase_prior_history() {
        let manager = manager_with_state(SubscriptionStatusCode::Active, 7, 2);
        let stats = crate::delivery_stats::DeliveryStats::new();
        let now = chrono::Utc::now().timestamp();
        stats.record_success("t1", "sub-1", true, now);
        let old = manager.get_snapshot("t1", "sub-1").unwrap();
        let replacement = manager
            .register_snapshot(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
                Some("2"),
            )
            .unwrap();
        for succeeded in [false, true] {
            assert_eq!(
                manager.accept_delivery_outcome(&old, succeeded, || panic!(
                    "stale callback must not run"
                )),
                None
            );
        }
        assert_eq!(
            manager
                .get_subscription("t1", "sub-1")
                .unwrap()
                .consecutive_failures,
            2
        );
        manager.deregister("t1", "sub-1");
        let recreated = manager
            .register_snapshot(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
                Some("3"),
            )
            .unwrap();
        assert_eq!(
            manager.accept_delivery_outcome(&replacement, false, || panic!(
                "deleted callback must not run"
            )),
            None
        );
        manager
            .update_status_if_current(&recreated, SubscriptionStatusCode::Off)
            .unwrap();
        assert_eq!(
            manager.accept_delivery_outcome(&recreated, false, || panic!(
                "terminal callback must not run"
            )),
            None
        );
        let window = stats.window("t1", "sub-1", now);
        assert_eq!(
            (window.delivered, window.first_try, window.failed),
            (1, 1, 0)
        );
    }

    #[test]
    fn accepted_metrics_and_streak_commit_before_a_concurrent_replacement() {
        use dashmap::try_result::TryResult;
        use std::sync::{Arc, mpsc};
        let manager = Arc::new(manager_with_state(SubscriptionStatusCode::Active, 7, 2));
        let stats = Arc::new(crate::delivery_stats::DeliveryStats::new());
        let now = chrono::Utc::now().timestamp();
        let old = manager.get_snapshot("t1", "sub-1").unwrap();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (continue_tx, continue_rx) = mpsc::channel();
        let (registering_tx, registering_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let worker_manager = Arc::clone(&manager);
            let worker_stats = Arc::clone(&stats);
            let worker_snapshot = old.clone();
            let worker = scope.spawn(move || {
                worker_manager.accept_delivery_outcome(&worker_snapshot, false, || {
                    accepted_tx.send(()).unwrap();
                    continue_rx.recv().unwrap(); // deterministic test-only pause before metrics
                    worker_stats.record_failure("t1", "sub-1", now);
                })
            });
            accepted_rx.recv().unwrap();
            // Check before starting any registrar, so only the outcome callback
            // can account for this lock. Release its test gate even on failure.
            let guard_held = matches!(
                manager
                    .subscriptions
                    .try_get_mut(&("t1".into(), "sub-1".into())),
                TryResult::Locked
            );
            let registering = scope.spawn(|| {
                registering_tx.send(()).unwrap();
                manager
                    .register_snapshot(
                        "t1",
                        "sub-1",
                        &subscription_with_status("active"),
                        FhirVersion::default(),
                        Some("2"),
                    )
                    .unwrap()
            });
            registering_rx.recv().unwrap();
            continue_tx.send(()).unwrap();
            assert!(guard_held, "outcome guard must span the metrics callback");
            assert_eq!(worker.join().unwrap(), Some(3));
            let replacement = registering.join().unwrap();
            assert_eq!(replacement.subscription.consecutive_failures, 3);
            assert_eq!(stats.window("t1", "sub-1", now).failed, 1);
            assert_eq!(
                manager.accept_delivery_outcome(&old, false, || panic!(
                    "now-stale result must not record twice"
                )),
                None
            );
            assert_eq!(
                manager.accept_delivery_outcome(&replacement, true, || stats
                    .record_success("t1", "sub-1", true, now)),
                Some(0)
            );
            let window = stats.window("t1", "sub-1", now);
            assert_eq!((window.delivered, window.failed), (1, 1));
        });
    }

    #[test]
    fn replacement_rejects_late_delivery_mutations_without_resetting_counters() {
        let manager = manager_with_state(SubscriptionStatusCode::Active, 7, 2);
        let old = manager.get_snapshot("t1", "sub-1").unwrap();
        let replacement = manager
            .register_snapshot(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
                Some("2"),
            )
            .unwrap();

        assert!(old.generation.is_cancelled());
        assert!(!manager.is_current(&old));
        assert!(manager.is_current(&replacement));
        assert!(!old.generation.same_generation(&replacement.generation));
        assert_eq!(
            manager.record_event_if_current(&old, chrono::Utc::now(), "Encounter/x".to_string()),
            None
        );
        assert_eq!(manager.record_failure_if_current(&old), None);
        assert!(!manager.reset_failures_if_current(&old));
        assert_eq!(
            manager.update_status_if_current(&old, SubscriptionStatusCode::Off),
            None
        );
        assert!(!manager.is_current_status(&old, SubscriptionStatusCode::Active));
        assert!(manager.source_fence(&old).is_none());

        let current = manager.get_subscription("t1", "sub-1").unwrap();
        assert_eq!(current.events_since_start, 7);
        assert_eq!(current.consecutive_failures, 2);
        assert_eq!(current.status, SubscriptionStatusCode::Active);
        assert_eq!(
            manager.record_event_if_current(
                &replacement,
                chrono::Utc::now(),
                "Encounter/x".to_string()
            ),
            Some(8)
        );

        let rearmed = manager
            .register_snapshot(
                "t1",
                "sub-1",
                &subscription_with_status("requested"),
                FhirVersion::default(),
                Some("3"),
            )
            .unwrap();
        assert!(replacement.generation.is_cancelled());
        assert_eq!(rearmed.subscription.events_since_start, 0);
        assert_eq!(rearmed.subscription.consecutive_failures, 0);
        assert_eq!(
            manager.record_event_if_current(
                &rearmed,
                chrono::Utc::now(),
                "Encounter/x".to_string()
            ),
            None
        );
    }

    #[test]
    fn deletion_invalidates_only_the_deleted_tenant_and_never_reuses_its_token() {
        let manager = manager_with_state(SubscriptionStatusCode::Active, 3, 1);
        let deleted = manager.get_snapshot("t1", "sub-1").unwrap();
        manager.topic_registry.add_topic(
            "t2",
            manager
                .topic_registry
                .get_topic("t1", "http://example.org/topic/encounter-start")
                .unwrap(),
        );
        let other = manager
            .register_snapshot(
                "t2",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
                Some("1"),
            )
            .unwrap();
        assert!(manager.deregister("t1", "sub-1"));
        assert!(deleted.generation.is_cancelled());
        assert!(!other.generation.is_cancelled());

        let recreated = manager
            .register_snapshot(
                "t1",
                "sub-1",
                &subscription_with_status("active"),
                FhirVersion::default(),
                Some("1"),
            )
            .unwrap();
        assert!(!deleted.generation.same_generation(&recreated.generation));
        assert_eq!(manager.record_failure_if_current(&deleted), None);
        assert_eq!(manager.record_failure_if_current(&other), Some(1));
        assert_eq!(recreated.subscription.events_since_start, 0);
        assert_eq!(recreated.subscription.consecutive_failures, 0);
        assert_eq!(
            manager
                .active_snapshots_for_topic("t1", &recreated.subscription.topic_url)
                .len(),
            1
        );
        assert_eq!(manager.all_snapshots().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_cancels_delivery_but_allows_its_status_write_until_replaced() {
        use std::time::Duration;
        let manager = manager_with_state(SubscriptionStatusCode::Active, 1, 1);
        let snapshot = manager.get_snapshot("t1", "sub-1").unwrap();
        let waiter = tokio::spawn({
            let token = snapshot.generation.clone();
            async move { token.cancelled().await }
        });
        tokio::task::yield_now().await;

        assert_eq!(
            manager.update_status_if_current(&snapshot, SubscriptionStatusCode::Error),
            Some(SubscriptionStatusCode::Active)
        );
        assert!(
            !snapshot.generation.is_cancelled(),
            "admitted jobs drain through error"
        );
        assert_eq!(
            manager.record_event_if_current(
                &snapshot,
                chrono::Utc::now(),
                "Encounter/x".to_string()
            ),
            None
        );
        assert_eq!(manager.record_failure_if_current(&snapshot), Some(2));
        assert!(manager.reset_failures_if_current(&snapshot));
        assert!(!manager.is_current_status(&snapshot, SubscriptionStatusCode::Active));
        assert!(manager.is_current_status(&snapshot, SubscriptionStatusCode::Error));

        assert_eq!(
            manager.update_status_if_current(&snapshot, SubscriptionStatusCode::Off),
            Some(SubscriptionStatusCode::Error)
        );
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        // A waiter created after cancellation also observes the retained state.
        tokio::time::timeout(Duration::from_secs(1), snapshot.generation.cancelled())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), snapshot.generation.invalidated())
                .await
                .is_err()
        );
        assert!(
            manager.source_fence(&snapshot).is_some(),
            "off still needs persistence"
        );
        assert_eq!(manager.record_failure_if_current(&snapshot), None);
        assert!(!manager.reset_failures_if_current(&snapshot));

        // Holding an async write lock never blocks synchronous lifecycle.
        let write_lock = snapshot.generation.status_write_lock();
        let _write_guard = write_lock.lock().await;
        manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("requested"),
                FhirVersion::default(),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), snapshot.generation.invalidated())
            .await
            .unwrap();
        assert!(manager.source_fence(&snapshot).is_none());
    }

    #[test]
    fn source_fence_preserves_exact_intent_and_advances_only_for_its_own_write() {
        let manager = manager_with_state(SubscriptionStatusCode::Active, 0, 0);
        let mut source = subscription_with_status("active");
        source["meta"] = json!({
            "versionId": "stale-metadata", "lastUpdated": "old",
            "tag": [{"system": "urn:test", "code": "operator-owned"}]
        });
        source["operatorMetadata"] = json!({"unknown": ["preserve", "these", "fields"]});
        let snapshot = manager
            .register_snapshot("t1", "sub-1", &source, FhirVersion::default(), Some("7"))
            .unwrap();
        let original = manager.source_fence(&snapshot).unwrap();
        let mut stored = source.clone();
        stored["meta"]["versionId"] = json!("7");
        stored["meta"]["lastUpdated"] = json!("new-server-time");
        assert!(original.matches("7", &stored));
        assert!(!manager.acknowledge_status_write(&snapshot, &original, "", &stored));
        assert!(
            !original.matches("8", &stored),
            "identical rewritten intent has a different version"
        );
        let mut changed_unknown = stored.clone();
        changed_unknown["operatorMetadata"]["unknown"] = json!(["changed"]);
        assert!(!original.matches("7", &changed_unknown));
        let mut changed_tag = stored.clone();
        changed_tag["meta"]["tag"][0]["code"] = json!("changed");
        assert!(!original.matches("7", &changed_tag));

        manager
            .update_status_if_current(&snapshot, SubscriptionStatusCode::Error)
            .unwrap();
        stored["status"] = json!("error");
        assert!(manager.acknowledge_status_write(&snapshot, &original, "8", &stored));
        let persisted = manager.source_fence(&snapshot).unwrap();
        assert!(persisted.matches("8", &stored));
        assert!(!persisted.matches("7", &stored));
        assert!(
            !manager.acknowledge_status_write(&snapshot, &original, "9", &stored),
            "stale acknowledgements cannot rewind the source"
        );

        let replacement = manager
            .register_snapshot(
                "t1",
                "sub-1",
                &changed_unknown,
                FhirVersion::default(),
                Some("9"),
            )
            .unwrap();
        assert!(!manager.acknowledge_status_write(&snapshot, &persisted, "10", &stored));
        assert!(
            manager
                .source_fence(&replacement)
                .unwrap()
                .matches("9", &changed_unknown)
        );
    }

    #[test]
    fn source_version_uses_metadata_fallback_and_normalizes_only_server_metadata() {
        let resource = subscription_with_status("active");
        let without_version = StatusSourceFence::new(&resource, None);
        assert!(without_version.matches("arbitrary-version", &resource));
        let mut with_meta = resource.clone();
        with_meta["meta"] = json!({"versionId": "4", "lastUpdated": "server-time"});
        assert!(without_version.matches("4", &with_meta));
        let fallback = StatusSourceFence::new(&with_meta, Some(""));
        assert!(fallback.matches("4", &resource));
        assert!(!fallback.matches("5", &resource));
        with_meta["meta"]["profile"] = json!(["urn:operator-profile"]);
        assert!(!fallback.matches("4", &with_meta));
    }

    #[test]
    fn failed_registration_preserves_the_current_generation_and_source() {
        let manager = manager_with_state(SubscriptionStatusCode::Active, 2, 1);
        let snapshot = manager.get_snapshot("t1", "sub-1").unwrap();
        let fence = manager.source_fence(&snapshot).unwrap();
        let mut invalid = subscription_with_status("active");
        // Empty resources are rejected before any registration is replaced.
        invalid.as_object_mut().unwrap().clear();
        assert!(
            manager
                .register("t1", "sub-1", &invalid, FhirVersion::default())
                .is_err()
        );
        assert!(!snapshot.generation.is_cancelled());
        assert!(manager.is_current_status(&snapshot, SubscriptionStatusCode::Active));
        assert_eq!(manager.source_fence(&snapshot).unwrap(), fence);
    }

    #[test]
    fn ordinary_reregistration_does_not_lose_concurrent_counter_increments() {
        let manager = manager_with_state(SubscriptionStatusCode::Active, 0, 0);
        let resource = subscription_with_status("active");
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                for _ in 0..1_000 {
                    manager.increment_event_count("t1", "sub-1").unwrap();
                    manager.record_failure("t1", "sub-1").unwrap();
                }
            });
            scope.spawn(|| {
                barrier.wait();
                for _ in 0..1_000 {
                    manager
                        .register("t1", "sub-1", &resource, FhirVersion::default())
                        .unwrap();
                }
            });
        });
        let subscription = manager.get_subscription("t1", "sub-1").unwrap();
        assert_eq!(subscription.events_since_start, 1_000);
        assert_eq!(subscription.consecutive_failures, 1_000);
    }

    /// `entered-in-error` used to be unparseable, so `register` fell back to
    /// `requested` and rehydration would handshake and activate a subscription
    /// the client had explicitly retracted.
    #[test]
    fn test_entered_in_error_is_registered_as_itself() {
        let manager =
            SubscriptionManager::new(create_test_registry("t1"), vec!["rest-hook".to_string()]);
        let sub = manager
            .register(
                "t1",
                "sub-1",
                &subscription_with_status("entered-in-error"),
                FhirVersion::default(),
            )
            .expect("register");
        assert_eq!(sub.status, SubscriptionStatusCode::EnteredInError);
        assert!(sub.status.is_terminal());
    }

    fn limited_manager(limit: usize) -> SubscriptionManager {
        let registry = create_test_registry("t1");
        registry.add_topic(
            "t2",
            registry
                .get_topic("t1", "http://example.org/topic/encounter-start")
                .expect("test topic"),
        );
        SubscriptionManager::new(registry, vec!["rest-hook".to_string()])
            .with_max_subscriptions_per_tenant(limit)
    }

    fn register_default(
        manager: &SubscriptionManager,
        tenant_id: &str,
        subscription_id: &str,
    ) -> Result<ActiveSubscription, SubscriptionError> {
        manager.register(
            tenant_id,
            subscription_id,
            &default_subscription_json(),
            FhirVersion::default(),
        )
    }

    #[test]
    fn a_tenant_cannot_register_more_subscriptions_than_the_limit() {
        let manager = limited_manager(2);
        register_default(&manager, "t1", "a").expect("first");
        register_default(&manager, "t1", "b").expect("second");

        let refused = register_default(&manager, "t1", "c").unwrap_err();
        assert!(
            matches!(refused, SubscriptionError::TenantLimitReached { limit: 2 }),
            "{refused}"
        );
        let message = refused.to_string();
        assert!(message.contains("maximum of 2"), "{message}");
        assert!(
            message.contains("HFS_SUBSCRIPTION_MAX_SUBSCRIPTIONS_PER_TENANT"),
            "{message}"
        );
        assert!(manager.get_subscription("t1", "c").is_none());
        assert_eq!(manager.tenant_subscription_count("t1"), 2);
        assert_eq!(manager.all_subscriptions().len(), 2);
    }

    #[test]
    fn the_subscription_limit_is_counted_per_tenant() {
        let manager = limited_manager(1);
        register_default(&manager, "t1", "a").expect("t1");
        register_default(&manager, "t2", "a").expect("t2 has its own count");
        assert!(register_default(&manager, "t1", "b").is_err());
        assert!(register_default(&manager, "t2", "b").is_err());
        assert_eq!(manager.tenant_subscription_count("t1"), 1);
        assert_eq!(manager.tenant_subscription_count("t2"), 1);
        assert_eq!(manager.tenant_subscription_count("t3"), 0);
    }

    #[test]
    fn re_registering_at_the_limit_keeps_the_slot() {
        let manager = limited_manager(2);
        register_default(&manager, "t1", "a").expect("first");
        register_default(&manager, "t1", "b").expect("second");

        for _ in 0..3 {
            manager
                .register(
                    "t1",
                    "a",
                    &subscription_with_status("off"),
                    FhirVersion::default(),
                )
                .expect("an update of a registered subscription always fits");
        }
        assert_eq!(manager.tenant_subscription_count("t1"), 2);
        assert!(register_default(&manager, "t1", "c").is_err());
    }

    #[test]
    fn deregistering_frees_the_slot() {
        let manager = limited_manager(1);
        register_default(&manager, "t1", "a").expect("first");
        assert!(register_default(&manager, "t1", "b").is_err());

        assert!(manager.deregister("t1", "a"));
        assert_eq!(manager.tenant_subscription_count("t1"), 0);
        assert!(!manager.deregister("t1", "a"));
        assert_eq!(manager.tenant_subscription_count("t1"), 0);

        register_default(&manager, "t1", "b").expect("the freed slot is reusable");
        assert_eq!(manager.tenant_subscription_count("t1"), 1);
    }

    #[test]
    fn a_refused_registration_takes_no_slot() {
        let manager = limited_manager(1);
        let unsupported =
            SubscriptionManager::new(create_test_registry("t1"), vec!["websocket".to_string()])
                .with_max_subscriptions_per_tenant(1);
        assert!(register_default(&unsupported, "t1", "bad").is_err());
        assert_eq!(unsupported.tenant_subscription_count("t1"), 0);

        assert!(register_default(&manager, "unknown-tenant", "bad").is_err());
        assert_eq!(manager.tenant_subscription_count("unknown-tenant"), 0);
        register_default(&manager, "t1", "a").expect("the slot is still free");
    }

    #[test]
    fn check_tenant_capacity_matches_what_register_would_do() {
        let manager = limited_manager(1);
        manager
            .check_tenant_capacity("t1", None)
            .expect("room below the limit");
        register_default(&manager, "t1", "a").expect("first");

        manager
            .check_tenant_capacity("t1", Some("a"))
            .expect("a registered subscription always fits");
        assert!(matches!(
            manager.check_tenant_capacity("t1", Some("b")),
            Err(SubscriptionError::TenantLimitReached { limit: 1 })
        ));
        assert!(manager.check_tenant_capacity("t1", None).is_err());
        manager
            .check_tenant_capacity("t2", None)
            .expect("another tenant has its own count");
    }

    #[test]
    fn concurrent_registrations_never_pass_the_limit() {
        const LIMIT: usize = 5;
        let manager = Arc::new(limited_manager(LIMIT));
        let handles: Vec<_> = (0..32)
            .map(|index| {
                let manager = Arc::clone(&manager);
                std::thread::spawn(move || {
                    register_default(&manager, "t1", &format!("sub-{index}")).is_ok()
                })
            })
            .collect();
        let accepted = handles
            .into_iter()
            .map(|handle| handle.join().expect("registration thread"))
            .filter(|accepted| *accepted)
            .count();
        assert_eq!(accepted, LIMIT);
        assert_eq!(manager.tenant_subscription_count("t1"), LIMIT);
        assert_eq!(manager.all_subscriptions().len(), LIMIT);
    }

    mod activation_handshake {
        use super::*;

        fn with_status(mut resource: serde_json::Value, status: &str) -> serde_json::Value {
            resource["status"] = json!(status);
            resource
        }

        fn require(
            incoming: &mut serde_json::Value,
            previous: Option<&serde_json::Value>,
            version: FhirVersion,
        ) -> bool {
            require_activation_handshake(incoming, previous, version, version)
        }

        #[test]
        fn a_client_written_active_with_nothing_stored_is_requested() {
            let mut incoming = with_status(default_subscription_json(), "active");
            assert!(require(&mut incoming, None, FhirVersion::default()));
            assert_eq!(incoming["status"], "requested");
        }

        #[test]
        fn other_statuses_are_stored_as_written() {
            let previous = with_status(default_subscription_json(), "active");
            for status in ["requested", "error", "off", "entered-in-error"] {
                let mut incoming = with_status(default_subscription_json(), status);
                assert!(!require(&mut incoming, None, FhirVersion::default()));
                assert!(!require(
                    &mut incoming,
                    Some(&previous),
                    FhirVersion::default()
                ));
                assert_eq!(incoming["status"], status);
            }
        }

        #[test]
        fn an_active_subscription_whose_channel_is_unchanged_stays_active() {
            let previous = with_status(default_subscription_json(), "active");
            let mut incoming = previous.clone();
            incoming["reason"] = json!("renamed");
            assert!(!require(
                &mut incoming,
                Some(&previous),
                FhirVersion::default()
            ));
            assert_eq!(incoming["status"], "active");
        }

        #[test]
        fn a_subscription_that_is_not_active_yet_is_requested() {
            for status in ["requested", "error", "off"] {
                let previous = with_status(default_subscription_json(), status);
                let mut incoming = with_status(default_subscription_json(), "active");
                assert!(
                    require(&mut incoming, Some(&previous), FhirVersion::default()),
                    "{status}"
                );
                assert_eq!(incoming["status"], "requested");
            }
        }

        #[cfg(feature = "R4")]
        #[test]
        fn a_backport_channel_change_is_requested() {
            let previous = with_status(r4_subscription_json(), "active");
            let changes: [fn(&mut serde_json::Value); 5] = [
                |r| r["channel"]["endpoint"] = json!("https://other.example/hook"),
                |r| r["channel"]["type"] = json!("message"),
                |r| r["channel"]["header"] = json!(["Authorization: Bearer other"]),
                |r| r["channel"]["payload"] = json!("application/fhir+xml"),
                |r| r["extension"][1]["valueCode"] = json!("full-resource"),
            ];
            for change in changes {
                let mut incoming = previous.clone();
                change(&mut incoming);
                assert!(require(&mut incoming, Some(&previous), FhirVersion::R4));
                assert_eq!(incoming["status"], "requested", "{incoming}");
            }

            let mut unchanged = previous.clone();
            unchanged["extension"][2]["valueUnsignedInt"] = json!(120);
            assert!(!require(&mut unchanged, Some(&previous), FhirVersion::R4));
        }

        #[cfg(any(feature = "R4B", feature = "R5", feature = "R6"))]
        #[test]
        fn a_native_channel_change_is_requested() {
            let previous = json!({
                "resourceType": "Subscription", "id": "sub-1", "status": "active",
                "topic": "http://example.org/topic/encounter-start",
                "channelType": {
                    "system": "http://terminology.hl7.org/CodeSystem/subscription-channel-type",
                    "code": "rest-hook"
                },
                "endpoint": "https://example.com/webhook",
                "contentType": "application/fhir+json", "content": "id-only",
                "heartbeatPeriod": 60,
                "parameter": [
                    {"name": "Authorization", "value": "Bearer a"},
                    {"name": "X-Trace", "value": "1"}
                ]
            });
            let version = non_r4_test_version();
            let changes: [fn(&mut serde_json::Value); 5] = [
                |r| r["endpoint"] = json!("https://other.example/hook"),
                |r| r["channelType"]["code"] = json!("message"),
                |r| r["parameter"][0]["value"] = json!("Bearer b"),
                |r| r["contentType"] = json!("application/fhir+xml"),
                |r| r["content"] = json!("full-resource"),
            ];
            for change in changes {
                let mut incoming = previous.clone();
                change(&mut incoming);
                assert!(require(&mut incoming, Some(&previous), version));
                assert_eq!(incoming["status"], "requested", "{incoming}");
            }

            let mut unchanged = previous.clone();
            unchanged["heartbeatPeriod"] = json!(120);
            unchanged["parameter"] = json!([
                {"name": "X-Trace", "value": "1"},
                {"name": "Authorization", "value": "Bearer a"}
            ]);
            assert!(!require(&mut unchanged, Some(&previous), version));
            assert_eq!(unchanged["status"], "active");
        }

        /// A backport-shaped document written under a native version reads no
        /// channel under that version, but rehydration reads it as R4.
        #[cfg(all(feature = "R4", any(feature = "R4B", feature = "R5", feature = "R6")))]
        #[test]
        fn the_channel_is_compared_as_rehydration_reads_it() {
            let previous = with_status(r4_subscription_json(), "active");
            let mut incoming = previous.clone();
            incoming["channel"]["endpoint"] = json!("https://other.example/hook");
            assert!(require_activation_handshake(
                &mut incoming,
                Some(&previous),
                non_r4_test_version(),
                FhirVersion::R4,
            ));
            assert_eq!(incoming["status"], "requested");
        }
    }
}
