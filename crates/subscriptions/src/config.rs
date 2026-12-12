//! Subscription engine configuration.

use std::time::Duration;

/// Configuration for the subscription engine.
#[derive(Debug, Clone)]
pub struct SubscriptionConfig {
    /// Maximum resource events retained by the nonblocking write ingress.
    /// New data events are shed when this queue is full.
    pub event_queue_capacity: usize,

    /// Share of [`Self::event_queue_capacity`] one tenant's resource events
    /// may occupy while they wait for evaluation, so that one tenant's write
    /// volume cannot shed every other tenant's events. `None` is half the
    /// queue. The effective share is kept between one and the queue capacity.
    pub event_queue_capacity_per_tenant: Option<usize>,

    /// Global budget for queued and active event notifications, including
    /// notifications sleeping between retry attempts.
    pub max_pending_notifications: usize,

    /// Maximum pending notifications for one tenant/subscription, including
    /// its active notification. This is capped at the global budget.
    pub per_subscription_queue_capacity: usize,

    /// Share of [`Self::max_pending_notifications`] one tenant's
    /// subscriptions may hold together, so that one tenant's slow or failing
    /// receivers cannot shed every other tenant's notifications. `None` is
    /// half the global budget. The effective share is kept between
    /// [`Self::per_subscription_queue_capacity`] and the global budget.
    pub max_pending_notifications_per_tenant: Option<usize>,

    /// Maximum channel attempts running simultaneously. Retry sleeps do not
    /// hold an attempt slot. A value of one serializes channel attempts.
    /// Tenants with waiting attempts take turns.
    pub dispatch_concurrency: usize,

    /// Share of [`Self::dispatch_concurrency`] one tenant's channel attempts
    /// may hold together, so that one tenant's hanging or slow receivers
    /// cannot occupy every attempt slot. `None` is half of
    /// [`Self::dispatch_concurrency`]. The effective share is kept between
    /// one and [`Self::dispatch_concurrency`]; with a concurrency of one it
    /// is that single slot. While the share is below the concurrency, a
    /// tenant that already holds a slot leaves the last free slot to tenants
    /// that hold none, so tenants at their shares cannot hold every slot
    /// between them. Set it equal to the concurrency to let one tenant use
    /// every slot (single-tenant deployments); no slot is kept free then.
    pub dispatch_concurrency_per_tenant: Option<usize>,

    /// Maximum activation flows running simultaneously, shared by live writes
    /// and startup rehydration. Tenants with pending activations take turns.
    pub handshake_concurrency: usize,

    /// Share of [`Self::handshake_concurrency`] one tenant's activation flows
    /// may run at once, so that one tenant's unanswering endpoints cannot
    /// occupy every activation slot. `None` is half of
    /// [`Self::handshake_concurrency`]. The effective share is kept between
    /// one and [`Self::handshake_concurrency`]; with a concurrency of one it
    /// is that single slot. Set it equal to the concurrency to let one
    /// tenant use every slot (single-tenant deployments).
    pub handshake_concurrency_per_tenant: Option<usize>,

    /// Maximum number of retry attempts for failed deliveries.
    pub max_retries: u32,

    /// Initial delay before the first retry.
    pub retry_initial_delay: Duration,

    /// Maximum delay between retries.
    pub retry_max_delay: Duration,

    /// Backoff multiplier for exponential backoff.
    pub retry_backoff_factor: f64,

    /// Delay before the first activation handshake attempt.
    pub handshake_initial_delay: Duration,

    /// Maximum number of activation handshake attempts.
    pub handshake_max_attempts: u32,

    /// Initial delay before retrying a failed activation handshake.
    pub handshake_retry_initial_delay: Duration,

    /// Maximum delay between activation handshake retries.
    pub handshake_retry_max_delay: Duration,

    /// How often to check for heartbeats that are due.
    pub heartbeat_check_interval: Duration,

    /// Number of consecutive failures before transitioning to `error` status.
    pub error_threshold: u32,

    /// Number of consecutive failures before transitioning to `off` status.
    pub off_threshold: u32,

    /// Supported channel types.
    pub supported_channel_types: Vec<String>,

    /// Lifetime of WebSocket binding tokens in seconds.
    pub ws_token_lifetime_secs: i64,

    /// Bytes of serialized notifications the WebSocket clients of every
    /// tenant and subscription may hold between them, queued or being sent.
    /// A notification that does not fit is not queued, and the clients with
    /// the longest backlog are dropped. Keep it at least the largest
    /// notification the server can produce (`HFS_MAX_BODY_SIZE` with
    /// `full-resource` content).
    pub ws_max_queued_bytes: usize,

    /// Share of [`Self::ws_max_queued_bytes`] the WebSocket clients of one
    /// tenant may hold between them, so that one tenant's clients that stop
    /// reading cannot make every other tenant's notifications miss the
    /// budget. A notification that does not fit in its tenant's share is not
    /// queued, and only that tenant's clients are dropped. `None` is half
    /// the budget; the effective share is between 1 and the budget. Set it
    /// equal to the budget to give a single tenant all of it.
    pub ws_max_queued_bytes_per_tenant: Option<usize>,

    /// WebSocket clients that may be bound at once across every tenant and
    /// subscription. A bind past it is refused. `None` is no limit.
    pub ws_max_clients: Option<usize>,

    /// WebSocket clients one tenant may have bound at once across its
    /// subscriptions. A bind past it is refused. `None` leaves only
    /// [`Self::ws_max_clients`].
    pub ws_max_clients_per_tenant: Option<usize>,

    /// Longest a bound WebSocket stream may live. The stream is closed at
    /// the sooner of this and the expiry of the credential that authorized
    /// the bind, and the client binds again. Zero is replaced by the default.
    pub ws_max_stream_lifetime: Duration,

    /// Maximum WebSocket connections that may be waiting to send their bind
    /// message at once. A connection holds a slot from the upgrade request
    /// until its bind message arrives or it closes; further upgrades are
    /// refused while every slot is held. Bound clients do not count. One peer,
    /// and one tenant, holds at most [`Self::ws_unbound_connection_share`] of
    /// the slots.
    pub ws_max_unbound_connections: usize,

    /// How long a WebSocket connection may take to send its bind message.
    /// Zero is replaced by the default.
    pub ws_bind_timeout: Duration,

    /// How long a bound WebSocket client may take to accept one frame,
    /// whatever its size. A client past it is closed. Zero is replaced by the
    /// default.
    pub ws_send_timeout: Duration,

    /// How long after it was queued a notification may still be undelivered to
    /// a bound WebSocket client. A client past it is closed, however few
    /// notifications it has waiting. It also bounds the send of one frame.
    /// Zero is replaced by the default.
    pub ws_delivery_timeout: Duration,

    /// Notifications a bound WebSocket client may have waiting. A client whose
    /// queue is full when the next one arrives is closed.
    pub ws_client_queue_capacity: usize,

    /// When `true`, rest-hook delivery to private/loopback/link-local IPs is
    /// permitted. Default `false`: the endpoint is chosen by whoever writes
    /// the Subscription. Set `HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS=true`
    /// to opt in (local development and CI). The messaging channel has its
    /// own copy in [`MessagingSettings::allow_private_endpoints`].
    pub allow_private_endpoints: bool,

    /// SMTP settings for the email channel. `None` disables the email dispatcher.
    pub smtp: Option<SmtpSettings>,

    /// FHIR Messaging channel settings. `None` disables the messaging dispatcher.
    pub messaging: Option<MessagingSettings>,

    /// Whether server-driven status transitions are written back into the
    /// stored `Subscription` resource (issue #357).
    ///
    /// `true` (the default) makes the engine's own decisions durable and
    /// visible: a subscription it activated reads back `active`, and one its
    /// delivery circuit breaker turned `off` stays `off` across a restart
    /// instead of resuming delivery to a dead endpoint.
    ///
    /// Set `HFS_SUBSCRIPTION_PERSIST_STATUS=false` to restore the previous
    /// in-memory-only behaviour. That is the kill switch for the case where
    /// this write-back is itself the incident: it costs at most three writes
    /// per subscription lifetime, but it does write to the primary backend from
    /// the delivery path.
    pub persist_status: bool,

    /// How long a single status write-back may take before it is abandoned.
    ///
    /// A hung backend must not pin the spawned dispatch task that is waiting on
    /// it. On timeout the transition stays in memory and is logged at `error`.
    pub status_write_timeout: Duration,

    /// Maximum status write-backs in flight at once.
    ///
    /// A subscriber outage can trip every subscription in a tenant at nearly the
    /// same instant; without a bound those transitions would each check out a
    /// backend connection and could starve ordinary reads.
    pub status_write_concurrency: usize,

    /// Number of most recent notification events remembered per subscription
    /// so `$events` can replay them (event number, timestamp and focus
    /// reference only, never the resource body). The history is in memory, like
    /// the event counter, and is empty after a restart. `0` disables it.
    pub event_history_size: usize,

    /// How long a Subscription keeps delivering after the last client write
    /// that recorded its writer's authority (#3021). Once the record is
    /// older, the next handshake or notification turns the Subscription
    /// `off` instead. `None` (the default) never stops a Subscription for
    /// the age of its record (`HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS`).
    pub max_authority_age: Option<Duration>,

    /// What [`Self::max_authority_age`] does to a Subscription with no
    /// recorded authority (`HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY`).
    pub unrecorded_authority: UnrecordedAuthority,

    /// Maximum Subscriptions one tenant may have registered at once, whatever
    /// their status. Each registration holds its parsed channel and filters
    /// and up to [`Self::event_history_size`] remembered events in memory, and
    /// every matching write evaluates each active one. A Subscription past the
    /// limit is not registered; re-registering an existing one always fits.
    /// `0` is replaced by the default.
    pub max_subscriptions_per_tenant: usize,
}

/// What happens, when a maximum authority age is set, to a Subscription whose
/// writer's authority was never recorded: one stored before records existed,
/// written without authentication, or written by a path that records none
/// (such as `$bulk-submit`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UnrecordedAuthority {
    /// Keep delivering.
    #[default]
    Keep,
    /// Turn it `off` at its next handshake or notification.
    Stop,
}

impl UnrecordedAuthority {
    /// Parses `keep` or `stop`, ignoring case and surrounding whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "keep" => Some(Self::Keep),
            "stop" => Some(Self::Stop),
            _ => None,
        }
    }

    /// The setting's value: `keep` or `stop`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Stop => "stop",
        }
    }
}

/// Default of [`SubscriptionConfig::ws_max_stream_lifetime`]: 24 hours.
pub const DEFAULT_WS_MAX_STREAM_LIFETIME: Duration = Duration::from_secs(86_400);

/// FHIR Messaging channel configuration.
#[derive(Debug, Clone)]
pub struct MessagingSettings {
    /// Endpoint URL placed in `MessageHeader.source.endpoint`. Typically the
    /// HFS base URL (`HFS_BASE_URL`).
    pub source_endpoint: String,

    /// When `true`, dispatch to endpoints that are, or resolve to,
    /// private/loopback/link-local IPs is permitted.
    /// Default `false` (SSRF guard on). Set
    /// `HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS=true` to opt in.
    pub allow_private_endpoints: bool,

    /// Receivers (`host` or `host:port`) that may be sent the server's
    /// outbound credential (`HFS_SUBSCRIPTION_MESSAGING_BEARER_TOKEN`, else
    /// `HFS_OUTBOUND_BEARER_TOKEN`) when the
    /// Subscription supplies no `Authorization` header of its own. Empty by
    /// default: the endpoint is chosen by whoever writes the Subscription, so
    /// no receiver gets the credential until the operator names it here
    /// (`HFS_SUBSCRIPTION_MESSAGING_CREDENTIAL_HOSTS`).
    pub credential_hosts: Vec<String>,
}

impl Default for SubscriptionConfig {
    fn default() -> Self {
        Self {
            event_queue_capacity: 1024,
            event_queue_capacity_per_tenant: None,
            max_pending_notifications: 1024,
            per_subscription_queue_capacity: 32,
            max_pending_notifications_per_tenant: None,
            dispatch_concurrency: 64,
            dispatch_concurrency_per_tenant: None,
            handshake_concurrency: 8,
            handshake_concurrency_per_tenant: None,
            max_retries: 10,
            retry_initial_delay: Duration::from_secs(1),
            retry_max_delay: Duration::from_secs(60),
            retry_backoff_factor: 2.0,
            handshake_initial_delay: Duration::ZERO,
            handshake_max_attempts: 1,
            handshake_retry_initial_delay: Duration::from_secs(1),
            handshake_retry_max_delay: Duration::from_secs(60),
            heartbeat_check_interval: Duration::from_secs(30),
            error_threshold: 3,
            off_threshold: 10,
            supported_channel_types: vec!["rest-hook".to_string()],
            ws_token_lifetime_secs: 30,
            ws_max_queued_bytes: crate::channels::ws_manager::DEFAULT_MAX_QUEUED_BYTES,
            ws_max_queued_bytes_per_tenant: None,
            ws_max_clients: None,
            ws_max_clients_per_tenant: None,
            ws_max_stream_lifetime: DEFAULT_WS_MAX_STREAM_LIFETIME,
            ws_max_unbound_connections: 256,
            ws_bind_timeout: Duration::from_secs(10),
            ws_send_timeout: Duration::from_secs(30),
            ws_delivery_timeout: Duration::from_secs(120),
            ws_client_queue_capacity: crate::channels::ws_manager::CLIENT_QUEUE_CAPACITY,
            allow_private_endpoints: false,
            smtp: None,
            messaging: None,
            persist_status: true,
            status_write_timeout: Duration::from_secs(5),
            status_write_concurrency: 4,
            event_history_size: 100,
            max_authority_age: None,
            unrecorded_authority: UnrecordedAuthority::Keep,
            max_subscriptions_per_tenant: crate::manager::DEFAULT_MAX_SUBSCRIPTIONS_PER_TENANT,
        }
    }
}

impl SubscriptionConfig {
    /// Slots of [`Self::ws_max_unbound_connections`] one peer, or one tenant,
    /// may hold at once: half of them, and at least one.
    pub fn ws_unbound_connection_share(&self) -> usize {
        (self.ws_max_unbound_connections / 2).max(1)
    }

    /// Resolve invalid direct-API capacities before constructing channels or
    /// semaphores. This remains synchronous and needs no Tokio runtime.
    pub(crate) fn normalize_dispatch_limits(mut self) -> Self {
        let defaults = Self::default();
        for (name, capacity, fallback) in [
            (
                "event_queue_capacity",
                &mut self.event_queue_capacity,
                defaults.event_queue_capacity,
            ),
            (
                "max_pending_notifications",
                &mut self.max_pending_notifications,
                defaults.max_pending_notifications,
            ),
            (
                "per_subscription_queue_capacity",
                &mut self.per_subscription_queue_capacity,
                defaults.per_subscription_queue_capacity,
            ),
            (
                "dispatch_concurrency",
                &mut self.dispatch_concurrency,
                defaults.dispatch_concurrency,
            ),
            (
                "handshake_concurrency",
                &mut self.handshake_concurrency,
                defaults.handshake_concurrency,
            ),
            (
                "ws_max_queued_bytes",
                &mut self.ws_max_queued_bytes,
                defaults.ws_max_queued_bytes,
            ),
            (
                "ws_max_unbound_connections",
                &mut self.ws_max_unbound_connections,
                defaults.ws_max_unbound_connections,
            ),
            (
                "ws_client_queue_capacity",
                &mut self.ws_client_queue_capacity,
                defaults.ws_client_queue_capacity,
            ),
        ] {
            if *capacity == 0 || *capacity > tokio::sync::Semaphore::MAX_PERMITS {
                tracing::warn!(
                    setting = name,
                    configured = *capacity,
                    effective = fallback,
                    "Invalid subscription dispatch limit; using default"
                );
                *capacity = fallback;
            }
        }
        for (name, timeout, fallback) in [
            (
                "ws_bind_timeout",
                &mut self.ws_bind_timeout,
                defaults.ws_bind_timeout,
            ),
            (
                "ws_send_timeout",
                &mut self.ws_send_timeout,
                defaults.ws_send_timeout,
            ),
            (
                "ws_delivery_timeout",
                &mut self.ws_delivery_timeout,
                defaults.ws_delivery_timeout,
            ),
        ] {
            if timeout.is_zero() {
                tracing::warn!(
                    setting = name,
                    effective_ms = fallback.as_millis() as u64,
                    "Subscription WebSocket timeout is zero; using default"
                );
                *timeout = fallback;
            }
        }
        if self.per_subscription_queue_capacity > self.max_pending_notifications {
            tracing::warn!(
                configured = self.per_subscription_queue_capacity,
                effective = self.max_pending_notifications,
                "Subscription queue capacity exceeds global notification budget; clamping"
            );
            self.per_subscription_queue_capacity = self.max_pending_notifications;
        }
        if self.max_subscriptions_per_tenant == 0 {
            tracing::warn!(
                setting = "max_subscriptions_per_tenant",
                effective = defaults.max_subscriptions_per_tenant,
                "Invalid subscription limit; using default"
            );
            self.max_subscriptions_per_tenant = defaults.max_subscriptions_per_tenant;
        }
        let share = match self.max_pending_notifications_per_tenant {
            Some(share) if share == 0 || share > tokio::sync::Semaphore::MAX_PERMITS => {
                tracing::warn!(
                    setting = "max_pending_notifications_per_tenant",
                    configured = share,
                    "Invalid subscription dispatch limit; using half the global budget"
                );
                self.max_pending_notifications / 2
            }
            Some(share) => share,
            None => self.max_pending_notifications / 2,
        };
        let effective = share.clamp(
            self.per_subscription_queue_capacity,
            self.max_pending_notifications,
        );
        if effective != share {
            tracing::warn!(
                setting = "max_pending_notifications_per_tenant",
                configured = share,
                effective,
                "Subscription per-tenant notification share is outside its range; clamping"
            );
        }
        if share < effective && effective == self.max_pending_notifications {
            tracing::warn!(
                per_subscription_queue_capacity = self.per_subscription_queue_capacity,
                max_pending_notifications = self.max_pending_notifications,
                "Subscription per-tenant notification share equals the global notification budget; tenants are not isolated from each other"
            );
        }
        self.max_pending_notifications_per_tenant = Some(effective);
        let half = (self.dispatch_concurrency / 2).max(1);
        let attempt_share = match self.dispatch_concurrency_per_tenant {
            Some(share) if share == 0 || share > tokio::sync::Semaphore::MAX_PERMITS => {
                tracing::warn!(
                    setting = "dispatch_concurrency_per_tenant",
                    configured = share,
                    effective = half,
                    "Invalid subscription dispatch limit; using half the dispatch concurrency"
                );
                half
            }
            Some(share) if share > self.dispatch_concurrency => {
                tracing::warn!(
                    configured = share,
                    effective = self.dispatch_concurrency,
                    "Subscription tenant attempt share exceeds dispatch concurrency; clamping"
                );
                self.dispatch_concurrency
            }
            Some(share) => share,
            None => half,
        };
        self.dispatch_concurrency_per_tenant = Some(attempt_share);
        let half = (self.handshake_concurrency / 2).max(1);
        let activation_share = match self.handshake_concurrency_per_tenant {
            Some(share) if share == 0 || share > tokio::sync::Semaphore::MAX_PERMITS => {
                tracing::warn!(
                    setting = "handshake_concurrency_per_tenant",
                    configured = share,
                    effective = half,
                    "Invalid subscription dispatch limit; using half the handshake concurrency"
                );
                half
            }
            Some(share) if share > self.handshake_concurrency => {
                tracing::warn!(
                    configured = share,
                    effective = self.handshake_concurrency,
                    "Subscription tenant activation share exceeds handshake concurrency; clamping"
                );
                self.handshake_concurrency
            }
            Some(share) => share,
            None => half,
        };
        self.handshake_concurrency_per_tenant = Some(activation_share);
        let ingress_share = match self.event_queue_capacity_per_tenant {
            Some(share) if share == 0 || share > tokio::sync::Semaphore::MAX_PERMITS => {
                tracing::warn!(
                    setting = "event_queue_capacity_per_tenant",
                    configured = share,
                    "Invalid subscription dispatch limit; using half the event queue"
                );
                self.event_queue_capacity / 2
            }
            Some(share) => share,
            None => self.event_queue_capacity / 2,
        };
        self.event_queue_capacity_per_tenant =
            Some(ingress_share.clamp(1, self.event_queue_capacity));
        let ws_half = (self.ws_max_queued_bytes / 2).max(1);
        let ws_share = match self.ws_max_queued_bytes_per_tenant {
            Some(share) if share == 0 || share > tokio::sync::Semaphore::MAX_PERMITS => {
                tracing::warn!(
                    setting = "ws_max_queued_bytes_per_tenant",
                    configured = share,
                    effective = ws_half,
                    "Invalid subscription dispatch limit; using half the WebSocket byte budget"
                );
                ws_half
            }
            Some(share) if share > self.ws_max_queued_bytes => {
                tracing::warn!(
                    setting = "ws_max_queued_bytes_per_tenant",
                    configured = share,
                    effective = self.ws_max_queued_bytes,
                    "Subscription tenant share of the WebSocket byte budget exceeds the budget; clamping"
                );
                self.ws_max_queued_bytes
            }
            Some(share) => share,
            None => ws_half,
        };
        self.ws_max_queued_bytes_per_tenant = Some(ws_share);
        for (name, limit) in [
            ("ws_max_clients", &mut self.ws_max_clients),
            (
                "ws_max_clients_per_tenant",
                &mut self.ws_max_clients_per_tenant,
            ),
        ] {
            if *limit == Some(0) {
                tracing::warn!(
                    setting = name,
                    configured = 0,
                    "Invalid WebSocket client limit; no limit applies"
                );
                *limit = None;
            }
        }
        if self.ws_max_stream_lifetime.is_zero() {
            tracing::warn!(
                setting = "ws_max_stream_lifetime",
                effective_secs = DEFAULT_WS_MAX_STREAM_LIFETIME.as_secs(),
                "Invalid WebSocket stream lifetime; using default"
            );
            self.ws_max_stream_lifetime = DEFAULT_WS_MAX_STREAM_LIFETIME;
        }
        self
    }
}

/// SMTP transport encryption mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpEncryption {
    /// Plain SMTP with no transport encryption.
    None,
    /// STARTTLS — begin in plaintext and upgrade before AUTH.
    StartTls,
    /// Implicit TLS from connect (SMTPS, typically port 465).
    Tls,
}

/// Entry of [`SmtpSettings::allowed_recipient_domains`] that admits every
/// recipient domain.
pub const ANY_RECIPIENT_DOMAIN: &str = "*";

/// SMTP client configuration for the email channel.
///
/// `Debug` redacts the password.
#[derive(Clone)]
pub struct SmtpSettings {
    /// SMTP relay host.
    pub host: String,
    /// SMTP relay port.
    pub port: u16,
    /// Optional SMTP auth username.
    pub username: Option<String>,
    /// Optional SMTP auth password.
    pub password: Option<String>,
    /// Transport encryption mode.
    pub encryption: SmtpEncryption,
    /// `From:` mailbox (RFC 5322). Required when email is enabled.
    pub from_address: String,
    /// When `true`, a Subscription's `From` header replaces the visible
    /// `From:` of the mail sent for it. Default `false`: the visible sender
    /// is always [`Self::from_address`] and a Subscription carrying a `From`
    /// header is refused at registration. Set
    /// `HFS_SUBSCRIPTION_SMTP_ALLOW_FROM_OVERRIDE=true` to opt in.
    pub allow_from_override: bool,
    /// Optional default subject template. If absent, a built-in template is used.
    pub default_subject: Option<String>,
    /// Per-send timeout in seconds.
    pub timeout_secs: u64,
    /// Domains the channel may deliver to
    /// (`HFS_SUBSCRIPTION_SMTP_ALLOWED_RECIPIENT_DOMAINS`). The domain of the
    /// `mailto:` recipient, and of a `Cc` header, must equal one of them
    /// (ASCII case is ignored; subdomains are not implied). Empty by default:
    /// the recipients are chosen by whoever writes the Subscription, so no
    /// address is mailed until the operator names its domain here. An
    /// [`ANY_RECIPIENT_DOMAIN`] entry admits every domain.
    pub allowed_recipient_domains: Vec<String>,
}

impl std::fmt::Debug for SmtpSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            host,
            port,
            username,
            password,
            encryption,
            from_address,
            allow_from_override,
            default_subject,
            timeout_secs,
            allowed_recipient_domains,
        } = self;
        f.debug_struct("SmtpSettings")
            .field("host", host)
            .field("port", port)
            .field("username", username)
            .field("password", &password.as_ref().map(|_| "[redacted]"))
            .field("encryption", encryption)
            .field("from_address", from_address)
            .field("allow_from_override", allow_from_override)
            .field("default_subject", default_subject)
            .field("timeout_secs", timeout_secs)
            .field("allowed_recipient_domains", allowed_recipient_domains)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smtp_settings_debug_redacts_password() {
        let settings = SmtpSettings {
            host: "smtp.example.com".into(),
            port: 587,
            username: Some("mailer".into()),
            password: Some("SMTPSECRET".into()),
            encryption: SmtpEncryption::StartTls,
            from_address: "hfs@example.com".into(),
            allow_from_override: false,
            default_subject: None,
            timeout_secs: 30,
            allowed_recipient_domains: vec!["example.com".into()],
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains("SMTPSECRET"), "{debug}");
        assert!(debug.contains("smtp.example.com"), "{debug}");
        assert!(debug.contains("[redacted]"), "{debug}");
    }

    #[test]
    fn invalid_dispatch_limits_use_defaults_without_a_runtime() {
        let default = SubscriptionConfig::default();
        for invalid in [0, tokio::sync::Semaphore::MAX_PERMITS + 1, usize::MAX] {
            let config = SubscriptionConfig {
                event_queue_capacity: invalid,
                max_pending_notifications: invalid,
                per_subscription_queue_capacity: invalid,
                dispatch_concurrency: invalid,
                handshake_concurrency: invalid,
                ws_max_unbound_connections: invalid,
                ws_client_queue_capacity: invalid,
                ..SubscriptionConfig::default()
            }
            .normalize_dispatch_limits();
            assert_eq!(
                config.ws_max_unbound_connections,
                default.ws_max_unbound_connections
            );
            assert_eq!(
                config.ws_client_queue_capacity,
                default.ws_client_queue_capacity
            );
            assert_eq!(config.event_queue_capacity, default.event_queue_capacity);
            assert_eq!(
                config.max_pending_notifications,
                default.max_pending_notifications
            );
            assert_eq!(
                config.per_subscription_queue_capacity,
                default.per_subscription_queue_capacity
            );
            assert_eq!(config.dispatch_concurrency, default.dispatch_concurrency);
            assert_eq!(config.handshake_concurrency, default.handshake_concurrency);
        }
    }

    #[test]
    fn the_unbound_connection_share_is_half_the_slots_and_at_least_one() {
        let share = |ws_max_unbound_connections| {
            SubscriptionConfig {
                ws_max_unbound_connections,
                ..SubscriptionConfig::default()
            }
            .ws_unbound_connection_share()
        };
        assert_eq!(share(256), 128);
        assert_eq!(share(5), 2);
        assert_eq!(share(2), 1);
        assert_eq!(share(1), 1);
    }

    #[test]
    fn zero_websocket_timeouts_use_defaults() {
        let default = SubscriptionConfig::default();
        let config = SubscriptionConfig {
            ws_bind_timeout: Duration::ZERO,
            ws_send_timeout: Duration::ZERO,
            ws_delivery_timeout: Duration::ZERO,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(config.ws_bind_timeout, default.ws_bind_timeout);
        assert_eq!(config.ws_send_timeout, default.ws_send_timeout);
        assert_eq!(config.ws_delivery_timeout, default.ws_delivery_timeout);

        let config = SubscriptionConfig {
            ws_bind_timeout: Duration::from_millis(1),
            ws_send_timeout: Duration::from_secs(600),
            ws_delivery_timeout: Duration::from_millis(2),
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(config.ws_bind_timeout, Duration::from_millis(1));
        assert_eq!(config.ws_send_timeout, Duration::from_secs(600));
        assert_eq!(config.ws_delivery_timeout, Duration::from_millis(2));
    }

    #[test]
    fn a_zero_websocket_byte_budget_uses_the_default() {
        let config = SubscriptionConfig {
            ws_max_queued_bytes: 0,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(
            config.ws_max_queued_bytes,
            crate::channels::ws_manager::DEFAULT_MAX_QUEUED_BYTES
        );
        let config = SubscriptionConfig {
            ws_max_queued_bytes: 4096,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(config.ws_max_queued_bytes, 4096);
    }

    #[test]
    fn the_websocket_tenant_share_defaults_to_half_and_is_capped_at_the_byte_budget() {
        let share = |configured: Option<usize>| {
            SubscriptionConfig {
                ws_max_queued_bytes: 4096,
                ws_max_queued_bytes_per_tenant: configured,
                ..SubscriptionConfig::default()
            }
            .normalize_dispatch_limits()
            .ws_max_queued_bytes_per_tenant
        };
        assert_eq!(share(None), Some(2048));
        assert_eq!(share(Some(0)), Some(2048));
        assert_eq!(share(Some(1024)), Some(1024));
        assert_eq!(
            share(Some(4096)),
            Some(4096),
            "one tenant may be given it all"
        );
        assert_eq!(share(Some(1 << 20)), Some(4096));
        let smallest = SubscriptionConfig {
            ws_max_queued_bytes: 1,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(smallest.ws_max_queued_bytes_per_tenant, Some(1));
    }

    #[test]
    fn websocket_client_limits_default_to_none_and_zero_means_none() {
        let config = SubscriptionConfig::default().normalize_dispatch_limits();
        assert_eq!(config.ws_max_clients, None);
        assert_eq!(config.ws_max_clients_per_tenant, None);
        let config = SubscriptionConfig {
            ws_max_clients: Some(0),
            ws_max_clients_per_tenant: Some(0),
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(config.ws_max_clients, None);
        assert_eq!(config.ws_max_clients_per_tenant, None);
        let config = SubscriptionConfig {
            ws_max_clients: Some(500),
            ws_max_clients_per_tenant: Some(50),
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(config.ws_max_clients, Some(500));
        assert_eq!(config.ws_max_clients_per_tenant, Some(50));
    }

    #[test]
    fn the_websocket_stream_lifetime_defaults_to_a_day_and_zero_uses_the_default() {
        let config = SubscriptionConfig::default().normalize_dispatch_limits();
        assert_eq!(config.ws_max_stream_lifetime, Duration::from_secs(86_400));
        let config = SubscriptionConfig {
            ws_max_stream_lifetime: Duration::ZERO,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(config.ws_max_stream_lifetime, Duration::from_secs(86_400));
        let config = SubscriptionConfig {
            ws_max_stream_lifetime: Duration::from_millis(500),
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(config.ws_max_stream_lifetime, Duration::from_millis(500));
    }

    #[test]
    fn a_zero_subscription_limit_uses_the_default() {
        let default = SubscriptionConfig::default().max_subscriptions_per_tenant;
        assert!(default > 0);
        let zero = SubscriptionConfig {
            max_subscriptions_per_tenant: 0,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(zero.max_subscriptions_per_tenant, default);
        let kept = SubscriptionConfig {
            max_subscriptions_per_tenant: 3,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(kept.max_subscriptions_per_tenant, 3);
    }

    #[test]
    fn subscriber_capacity_is_clamped_to_the_global_budget() {
        let config = SubscriptionConfig {
            max_pending_notifications: 3,
            per_subscription_queue_capacity: 9,
            event_queue_capacity: 2,
            dispatch_concurrency: 1,
            handshake_concurrency: 1,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        assert_eq!(config.per_subscription_queue_capacity, 3);
        assert_eq!(config.max_pending_notifications, 3);
        assert_eq!(config.event_queue_capacity, 2);
        assert_eq!(config.dispatch_concurrency, 1);
        assert_eq!(config.handshake_concurrency, 1);
    }

    fn tenant_share(budget: usize, per_subscription: usize, share: Option<usize>) -> usize {
        SubscriptionConfig {
            max_pending_notifications: budget,
            per_subscription_queue_capacity: per_subscription,
            max_pending_notifications_per_tenant: share,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits()
        .max_pending_notifications_per_tenant
        .expect("normalization resolves the share")
    }

    #[test]
    fn tenant_share_is_kept_between_the_subscription_capacity_and_the_budget() {
        assert_eq!(tenant_share(1024, 32, None), 512);
        assert_eq!(tenant_share(1024, 32, Some(100)), 100);
        assert_eq!(tenant_share(1024, 32, Some(1024)), 1024);
        assert_eq!(tenant_share(1024, 32, Some(4096)), 1024);
        assert_eq!(tenant_share(1024, 32, Some(8)), 32);
        assert_eq!(tenant_share(1024, 32, Some(0)), 512);
        assert_eq!(tenant_share(32, 32, None), 32);
        assert_eq!(tenant_share(32, 64, Some(4)), 32);
        assert_eq!(tenant_share(32, 20, None), 20);
    }

    #[test]
    fn a_normalized_tenant_share_is_stable() {
        let once = SubscriptionConfig {
            max_pending_notifications: 32,
            per_subscription_queue_capacity: 32,
            ..SubscriptionConfig::default()
        }
        .normalize_dispatch_limits();
        let twice = once.clone().normalize_dispatch_limits();
        assert_eq!(
            twice.max_pending_notifications_per_tenant,
            once.max_pending_notifications_per_tenant
        );
    }

    #[test]
    fn tenant_attempt_share_defaults_to_half_and_stays_within_the_concurrency() {
        let share = |dispatch_concurrency, dispatch_concurrency_per_tenant| {
            SubscriptionConfig {
                dispatch_concurrency,
                dispatch_concurrency_per_tenant,
                ..SubscriptionConfig::default()
            }
            .normalize_dispatch_limits()
            .dispatch_concurrency_per_tenant
        };
        assert_eq!(
            SubscriptionConfig::default()
                .normalize_dispatch_limits()
                .dispatch_concurrency_per_tenant,
            Some(32)
        );
        assert_eq!(share(8, None), Some(4));
        assert_eq!(share(3, None), Some(1));
        assert_eq!(share(1, None), Some(1));
        assert_eq!(share(8, Some(3)), Some(3));
        assert_eq!(share(8, Some(8)), Some(8));
        assert_eq!(share(8, Some(9)), Some(8));
        assert_eq!(share(8, Some(0)), Some(4));
        assert_eq!(share(8, Some(usize::MAX)), Some(4));
        assert_eq!(share(0, None), Some(32));
    }

    #[test]
    fn tenant_activation_share_defaults_to_half_and_stays_within_the_concurrency() {
        let share = |handshake_concurrency, handshake_concurrency_per_tenant| {
            SubscriptionConfig {
                handshake_concurrency,
                handshake_concurrency_per_tenant,
                ..SubscriptionConfig::default()
            }
            .normalize_dispatch_limits()
            .handshake_concurrency_per_tenant
        };
        assert_eq!(
            SubscriptionConfig::default()
                .normalize_dispatch_limits()
                .handshake_concurrency_per_tenant,
            Some(4)
        );
        assert_eq!(share(8, None), Some(4));
        assert_eq!(share(3, None), Some(1));
        assert_eq!(share(1, None), Some(1));
        assert_eq!(share(8, Some(3)), Some(3));
        assert_eq!(share(8, Some(8)), Some(8));
        assert_eq!(share(8, Some(9)), Some(8));
        assert_eq!(share(8, Some(0)), Some(4));
        assert_eq!(share(8, Some(usize::MAX)), Some(4));
        assert_eq!(share(0, None), Some(4));
    }

    #[test]
    fn tenant_ingress_share_defaults_to_half_and_stays_within_the_queue() {
        let share = |capacity: usize, configured: Option<usize>| {
            SubscriptionConfig {
                event_queue_capacity: capacity,
                event_queue_capacity_per_tenant: configured,
                ..SubscriptionConfig::default()
            }
            .normalize_dispatch_limits()
            .event_queue_capacity_per_tenant
        };
        assert_eq!(share(1024, None), Some(512));
        assert_eq!(share(1, None), Some(1), "a share is never zero");
        assert_eq!(share(8, Some(3)), Some(3));
        assert_eq!(share(8, Some(8)), Some(8));
        assert_eq!(share(8, Some(20)), Some(8), "clamped to the queue");
        assert_eq!(share(8, Some(0)), Some(4), "invalid falls back to half");
        assert_eq!(
            share(8, Some(tokio::sync::Semaphore::MAX_PERMITS + 1)),
            Some(4)
        );
    }
}
