# helios-subscriptions

FHIR topic-based Subscriptions engine for the Helios FHIR Server, implementing the [FHIR Subscriptions Framework](https://build.fhir.org/subscriptions.html) across R4, R4B, R5, and R6.

R4 uses the [Subscriptions R5 Backport IG](https://build.fhir.org/ig/HL7/fhir-subscription-backport-ig/). R4B, R5, and R6 use native subscription resources.

## Overview

This crate implements topic-based subscriptions as an asynchronous pipeline that fires after every resource create, update, or delete. These are the three interaction types defined by the FHIR [`SubscriptionTopic.resourceTrigger.supportedInteraction`](https://hl7.org/fhir/subscriptiontopic.html) value set. It decomposes into five concerns:

1. **Topic Registry** — stores `SubscriptionTopic` definitions and evaluates resource triggers
2. **Subscription Manager** — tracks active `Subscription` resources and their runtime state
3. **Event Evaluator** — matches write events against active subscriptions using topic triggers and filter criteria
4. **Notification Builder** — constructs version-specific notification bundles (R4 Parameters-based backport, R4B/R5/R6 native `SubscriptionStatus`)
5. **Channel Dispatcher** — delivers notifications via pluggable channel implementations

The `SubscriptionEngine` orchestrates all five concerns. HFS feeds committed create, update, patch, and delete notices through `SubscriptionWriteObserver`: lifecycle changes apply synchronously, while data notifications enter a bounded, nonblocking dispatcher.

## Features

- **Version-aware parsing**: R4 reads the backport extension set (`backport-topic-canonical`, `backport-payload-content`, `backport-channel-type`, `backport-filter-criteria`); R4B/R5/R6 read native `topic`, `channelType`, `filterBy` fields
- **Topic lifecycle parity**: topic create/update/delete now updates the in-memory registry for both native `SubscriptionTopic` and R4 backport `Basic` topic resources
- **Status state machine**: `Requested → Active → Error → Off` with validated transitions; subscriptions activate only after a successful handshake, and a client-written `active` is stored as `requested` (see [Creating a Subscription](#creating-a-subscription))
- **Exponential backoff retry**: configurable initial delay, max delay, backoff factor, and max attempts before transitioning to `error` or `off`
- **Tenant isolation**: topics are keyed by `(tenant_id, canonical URL)` and subscriptions by `(tenant_id, subscription_id)`. Registration and event evaluation use only the owning tenant's topics; identical canonical URLs in different tenants remain independent, including after restart.
- **TLS enforcement**: `full-resource` payload subscriptions over non-HTTPS endpoints are rejected at dispatch time
- **WebSocket channel**: server-managed connection registry with short-lived binding tokens; clients connect to `/ws/subscriptions/bind`, then send `bind-with-token <token>` after calling `$get-ws-binding-token`
- **Pluggable channels**: `ChannelDispatcher` trait allows new channel types (email, FHIR messaging) to be added without touching the engine

## Channel Support

| Channel | Status | Notes |
|---------|--------|-------|
| `rest-hook` | Implemented | HTTP POST with custom headers, TLS enforcement for full-resource payloads |
| `websocket` | Implemented | Binding token flow, per-subscription client registry, unidirectional server→client streaming |
| `email` | Implemented | SMTP via `lettre`; plain-text body + `notification.json` attachment for FHIR JSON payloads; encrypted SMTP (STARTTLS/TLS) required for `full-resource` payloads |
| `fhir-messaging` | Planned (Phase 4) | Notification wrapped in a FHIR message Bundle |

## Architecture

```
ResourceEvent
     │
     ▼
SubscriptionEngine.on_resource_event()
     │
     ├─ resource_type == "Subscription"   → SubscriptionManager.register() / deregister()
     ├─ resource_type == "SubscriptionTopic" → add/update/remove topic in InMemoryTopicRegistry
     ├─ resource_type == "Basic" && fhir_version == "R4"
     │    → parse as R4 backport topic candidate; add/remove topic when valid
     │
     └─ otherwise:
           │
           ▼
       EventEvaluator.evaluate()
           │  finds matching topics + subscriptions + applies filter criteria
           ▼
       NotificationBundleBuilder.build()
           │  R4: Bundle(history) + Parameters-based SubscriptionStatus
           │  R4B/R5/R6: Bundle + native SubscriptionStatus
           ▼
       ChannelDispatcher.dispatch()
           │  rest-hook: HTTP POST with retry
           │  websocket: broadcast to connected clients (best-effort)
           ▼
       handle_delivery_failure() on exhaustion
           │  consecutive_failures >= error_threshold → Error
           │  consecutive_failures >= off_threshold   → Off
```

## Notification Bundle Format

### R4 (Backport IG)

```json
{
  "resourceType": "Bundle",
  "type": "history",
  "entry": [
    {
      "resource": {
        "resourceType": "Parameters",
        "parameter": [
          { "name": "subscription", "valueReference": { "reference": "Subscription/sub-1" } },
          { "name": "topic", "valueCanonical": "http://example.org/topic/encounter-start" },
          { "name": "status", "valueCode": "active" },
          { "name": "type", "valueCode": "event-notification" },
          { "name": "events-since-subscription-start", "valueString": "3" },
          {
            "name": "notification-event",
            "part": [
              { "name": "event-number", "valueString": "3" },
              { "name": "timestamp", "valueInstant": "2026-04-09T12:00:00Z" },
              { "name": "focus", "valueReference": { "reference": "Encounter/enc-99" } }
            ]
          }
        ]
      }
    }
  ]
}
```

### R4B/R5/R6 (Native)

`Bundle.type` is `history` for R4B and `subscription-notification` for R5/R6.

```json
{
  "resourceType": "Bundle",
  "type": "<history|subscription-notification>",
  "entry": [
    {
      "resource": {
        "resourceType": "SubscriptionStatus",
        "status": "active",
        "type": "event-notification",
        "eventsSinceSubscriptionStart": 3,
        "subscription": { "reference": "Subscription/sub-1" },
        "topic": "http://example.org/topic/encounter-start",
        "notificationEvent": [
          {
            "eventNumber": 3,
            "timestamp": "2026-04-09T12:00:00Z",
            "focus": { "reference": "Encounter/enc-99" }
          }
        ]
      }
    }
  ]
}
```

## Filter Matching

Filters use the R4 backport string format `ResourceType?parameter=value` (parsed by `parse_filter_string`) or the native R4B/R5/R6 `filterBy` array. The evaluator supports:

| Filter parameter | Resolved from |
|-----------------|---------------|
| `code` | `CodeableConcept.coding[].code` tokens |
| `category` | `CodeableConcept.coding[].code` tokens |
| `patient` / `subject` | `subject.reference` or `patient.reference` |
| `identifier` | `identifier[].value` |
| *(other)* | Direct JSON field lookup by name |

Comparators supported: `eq` (default), `in`. Native `filterBy.comparator` values are mapped into the internal filter form. FHIRPath evaluation is not used in Phase 2 — filters currently operate on the raw resource JSON.

## Configuration

`SubscriptionConfig` is constructed programmatically or from environment variables when running inside HFS:

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_SUBSCRIPTIONS_ENABLED` | `false` | Enable the subscription engine. On/off settings in this table accept `true`/`false`, `1`/`0`, `yes`/`no` and `on`/`off` in any case; surrounding whitespace is ignored and a blank value keeps the default. `hfs` refuses to start on any other value, and on a handshake, rehydration, status-write, SMTP or WebSocket bind/send timeout number that does not parse |
| `HFS_SUBSCRIPTION_EVENT_QUEUE_CAPACITY` | `1024` | Resource events waiting for evaluation |
| `HFS_SUBSCRIPTION_EVENT_QUEUE_CAPACITY_PER_TENANT` | half the event queue | Resource events of one tenant waiting for evaluation, so one tenant's write volume cannot shed the others' events; kept between 1 and the event queue capacity. Set it to the event queue capacity on a single-tenant server to give that tenant the whole queue |
| `HFS_SUBSCRIPTION_MAX_PENDING_NOTIFICATIONS` | `1024` | Global queued + active notifications, including retry sleeps |
| `HFS_SUBSCRIPTION_PER_SUBSCRIPTION_QUEUE_CAPACITY` | `32` | Queued + active notifications for one `(tenant, subscription_id)` |
| `HFS_SUBSCRIPTION_MAX_PENDING_NOTIFICATIONS_PER_TENANT` | half the global budget | Queued + active notifications for all of one tenant's subscriptions, so one tenant's slow receivers cannot shed the others'; kept between the per-subscription capacity and the global budget (a value outside that range is clamped with a warning, and a second warning says tenants are not isolated when the per-subscription capacity raises it to the whole budget) |
| `HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY` | `64` | Simultaneous channel attempts, shared by notifications and activation handshakes. Tenants with waiting attempts take turns, and each tenant's own are served in arrival order |
| `HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY_PER_TENANT` | half the dispatch concurrency | Channel attempts one tenant may run at once, so one tenant's hanging or slow receivers cannot hold every attempt slot; kept between `1` and the dispatch concurrency. Attempts past the share wait, they are not refused. While the share is below the dispatch concurrency, a tenant that already runs an attempt also leaves the last free slot to tenants that run none, so tenants at their shares cannot hold every slot between them. Set it equal to the dispatch concurrency to let a single tenant use every slot; no slot is kept free then |
| `HFS_SUBSCRIPTION_HANDSHAKE_CONCURRENCY` | `8` | Running activation flows, shared by live writes and startup rehydration. Tenants with pending activations take turns, and each tenant's own are served in arrival order |
| `HFS_SUBSCRIPTION_HANDSHAKE_CONCURRENCY_PER_TENANT` | half the handshake concurrency | Activation flows one tenant may run at once, so one tenant's unanswering endpoints cannot hold every activation slot; kept between `1` and the handshake concurrency. Activations past the share wait, they are not refused. Set it equal to the handshake concurrency to let a single tenant use every slot |
| `HFS_SUBSCRIPTION_WS_MAX_UNBOUND_CONNECTIONS` | `256` | WebSocket connections that may be waiting to send their bind message at once; an upgrade past the limit is refused with `503` and `Retry-After`. One peer address holds at most half of them (at least one), and so does one tenant when authentication is enabled; an upgrade past a share is refused the same way. The peer address follows `HFS_TRUSTED_PROXIES` and `HFS_RATE_LIMIT_IPV6_PREFIX` |
| `HFS_SUBSCRIPTION_WS_BIND_TIMEOUT_MS` | `10000` | How long a WebSocket connection may take to send its bind message (`1008 bind-timeout` past it) |
| `HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS` | `30000` | How long a bound WebSocket client may take to accept one frame, whatever its size (`1008 client-too-slow` past it); raise it for large `full-resource` notifications over slow links |
| `HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS` | `120000` | How long after it was queued a notification may still be undelivered to a bound WebSocket client (`1008 client-too-slow` past it), however few are waiting; also bounds the send of one frame, so keep it above the send timeout |
| `HFS_SUBSCRIPTION_WS_CLIENT_QUEUE_CAPACITY` | `256` | Notifications a bound WebSocket client may have waiting; a client whose queue overflows is closed (`1008 client-too-slow`) |
| `HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE` | `100` | Events remembered per subscription for `$events` (number, timestamp, focus reference only; in memory, lost on restart); `0` disables the history |
| `HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS` | *(unset: off)* | Seconds a Subscription keeps delivering after the last authenticated write recorded its writer's authority; past that its next handshake or notification turns it `off`. Unset, empty or `0` is off. See [Writer authority](#writer-authority) |
| `HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY` | `keep` | With a maximum age set: `keep` delivers for a Subscription with no recorded authority, `stop` turns it `off` at its next handshake or notification |
| `HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES` | `268435456` (256 MiB) | Bytes of serialized notifications all WebSocket clients may hold between them, across tenants and subscriptions; each notification counts once however many clients of its subscription hold it. One that does not fit is not queued: the clients with the longest backlog are closed with `1008 client-too-slow`, and that subscription's clients are dropped without a close frame; both reconnect. Keep it at least `HFS_MAX_BODY_SIZE` when `full-resource` content is in use |
| `HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES_PER_TENANT` | half of `HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES` | Share of that budget the WebSocket clients of one tenant may hold between them, so one tenant's clients that stop reading cannot make the other tenants' notifications miss it. A notification that does not fit in its tenant's share is not queued; the clients dropped to make room are that tenant's own (its longest backlog and that subscription's clients). The process budget still applies. Zero or an unparsable value keeps the default; a value above the budget is clamped to it with a warning. Set it equal to the budget on a single-tenant server to give that tenant all of it, and keep it at least `HFS_MAX_BODY_SIZE` when `full-resource` content is in use |
| `HFS_SUBSCRIPTION_WS_MAX_CLIENTS` | no limit | WebSocket clients bound at once across all tenants and subscriptions. A bind past it is closed with `1008 too-many-clients-on-server`. Zero or an unparsable value keeps no limit |
| `HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT` | no limit (only `HFS_SUBSCRIPTION_WS_MAX_CLIENTS`) | WebSocket clients one tenant may have bound at once across its subscriptions. A bind past it is closed with `1008 too-many-clients-per-tenant`. Zero or an unparsable value keeps no limit |
| `HFS_SUBSCRIPTION_WS_MAX_STREAM_LIFETIME_SECS` | `86400` (24 h) | Longest a bound WebSocket stream may live, in whole seconds counted from the bind. The stream is closed at the sooner of this and the expiry of the bearer token of the upgrade request; at this limit the close is `1008 stream-lifetime-exceeded`. It applies with authentication disabled too. Zero or an unparsable value keeps the default |
| `HFS_SUBSCRIPTION_MAX_SUBSCRIPTIONS_PER_TENANT` | `1000` | Subscriptions one tenant may have registered at once, whatever their status. A create past the limit is refused with `422` and an OperationOutcome naming the limit; updating a registered Subscription always fits. At startup the stored Subscriptions are registered in storage order up to the limit and the rest are logged and left unregistered. `0` or an unparseable value uses the default |
| `max_retries` *(config field)* | `10` | Delivery attempts per notification; `0` disables retries |
| `retry_initial_delay` *(config field)* | `1s` | Base delay for delivery backoff |
| `retry_max_delay` *(config field)* | `60s` | Maximum delivery backoff delay |
| `HFS_SUBSCRIPTION_HANDSHAKE_INITIAL_DELAY_MS` | `0` | Delay before the first activation handshake attempt |
| `HFS_SUBSCRIPTION_HANDSHAKE_MAX_ATTEMPTS` | `1` | Max activation handshake attempts before marking error |
| `HFS_SUBSCRIPTION_HANDSHAKE_RETRY_BASE_MS` | `1000` | Initial delay before retrying a failed activation handshake |
| `HFS_SUBSCRIPTION_HANDSHAKE_RETRY_MAX_MS` | `60000` | Maximum delay cap for activation handshake retries |
| `heartbeat_check_interval` *(config field)* | `30s` | Heartbeat check interval |
| `error_threshold` *(config field)* | `3` | Exhausted or permanently failed notifications before `error` |
| `off_threshold` *(config field)* | `10` | Exhausted or permanently failed notifications before `off` |
| `ws_token_lifetime_secs` *(config field)* | `30` | Binding token expiry in seconds (WebSocket only) |

The five dispatch limits accept positive integers up to Tokio's `Semaphore::MAX_PERMITS`; surrounding whitespace is ignored. Missing settings use defaults. Invalid text, zero, negative values, integer overflow, or values above that maximum log `Invalid subscription dispatch limit; using default` and use the corresponding default. Direct `SubscriptionConfig` construction applies the same zero/oversize fallback without requiring a runtime. The engine clamps the per-subscription capacity to the global notification budget and reports effective values through `dispatch_snapshot()`.

Delivery retry, heartbeat, and circuit-breaker fields in this table are programmatic settings; HFS does not parse corresponding retry/heartbeat/threshold environment variables.

### Startup rehydration

The engine's registries are in-memory, so without rehydration a restart would leave every previously-stored subscription inert — the resources still read back over the REST API, but nothing matches or delivers. At startup HFS pages stored `SubscriptionTopic`, R4-backport `Basic`, and `Subscription` resources back into the engine, for every provisioned tenant.

This runs in the background: the server begins accepting requests immediately, and subscriptions come back online shortly after. A summary line (`Subscription engine rehydrated`) reports what was restored.

HFS persists server-driven status transitions by default (`HFS_SUBSCRIPTION_PERSIST_STATUS=true`); a successful handshake updates the stored resource to `active`. Rehydration registers stored `active` subscriptions without another handshake, reactivates `requested` and `error`, and registers `off`/`entered-in-error` dormant so status queries still answer. Set `HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE=false` to register without outbound handshakes, leaving `requested`/`error` inert until rewritten. Startup handshakes use both the per-rehydration concurrency setting below and the engine-wide activation/attempt limits above.

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_SUBSCRIPTION_REHYDRATE` | `true` | Reload stored subscriptions and topics at startup |
| `HFS_SUBSCRIPTION_REHYDRATE_BATCH_SIZE` | `500` | Resources fetched per storage round-trip |
| `HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE` | `true` | Re-run the activation handshake for stored `requested` subscriptions |
| `HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE_CONCURRENCY` | `8` | Max handshakes in flight at once, across all tenants |

### Writer authority

A `Subscription` or topic write is judged by the writer's Search grant on every resource type the topic names (#2821), once, when the write happens. Each time an authenticated caller creates or updates a `Subscription` (direct `POST`/`PUT`/`PATCH`, conditional writes, and batch or transaction entries), HFS also records who wrote it, outside the resource, in a `subscription_authority` table (SQLite schema v51, PostgreSQL v59), a MongoDB collection, or S3 objects under the tenant's `bulk/subscription-authority/` prefix (#3021). The record holds the token's subject, issuer, client (`client_id`, else `azp`), the scopes that grant Search, the token's expiry, and when it was recorded. A client cannot change it through the resource body. It is removed when the Subscription is deleted or purged, and with the tenant on a tenant purge. Composite deployments keep it in the primary store. Nothing is recorded while authentication is disabled, nor for Subscriptions that reach storage by another path, such as `$bulk-submit`.

Before each notification, on every channel, the engine reads the record and requires it to grant Search on the resource type of the notification's focus, as the write was judged: through a `user/` or `system/` scope naming that type or `*` (#3443). A `patient/` scope does not count, since a delivery cannot be confined to a patient compartment, and a record with no Search scope grants no type. When the record does not grant the type, the engine turns the Subscription `off` (written back to the stored resource like any server-driven status change), sends nothing, and logs the type. This covers a topic widened after the Subscription was written, a second topic with the same canonical (#2815), and any other change to what a Subscription matches. A handshake has no focus and is not judged on type, and a Subscription with no record is not judged on type at all, so with authentication disabled delivery is unchanged. Each notification of a Subscription costs one read of the record; a record that cannot be read is logged and the notification is sent.

Set `HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS` to stop Subscriptions whose writer has not rewritten them for that long: before each handshake and each notification, on every channel, the engine reads the record, and when it is older than the maximum it turns the Subscription `off` (written back to the stored resource like any server-driven status change) and sends nothing. `off` is terminal, also across a restart, so the Subscription delivers again only after a writer with a current token rewrites it, which records their authority afresh. Each handshake then costs one read of the record too.

Subscriptions with no record (stored before the record existed, written without authentication, or written by `$bulk-submit`) keep delivering unless `HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY=stop`, which turns them `off` the same way. Each Subscription turned off logs `Turning off subscription` at `warn` with its tenant and id, which is how to list the ones a setting stopped.

The token's expiry is recorded but not enforced; a maximum age equal to the access-token lifetime your identity provider issues stops a Subscription about when its writer's token expires.

### Email channel (SMTP)

The email channel is enabled only when `HFS_SUBSCRIPTION_SMTP_HOST` and `HFS_SUBSCRIPTION_SMTP_FROM` are both set. With either missing, `email` is omitted from the server's supported channel list and any email `Subscription` is rejected with an `unsupported channel type` OperationOutcome.

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_SUBSCRIPTION_SMTP_HOST` | (unset → email disabled) | SMTP relay host. |
| `HFS_SUBSCRIPTION_SMTP_PORT` | `25` | SMTP relay port. |
| `HFS_SUBSCRIPTION_SMTP_USERNAME` | (none) | SMTP auth username. |
| `HFS_SUBSCRIPTION_SMTP_PASSWORD` | (none) | SMTP auth password. |
| `HFS_SUBSCRIPTION_SMTP_ENCRYPTION` | `starttls` | `none` \| `starttls` \| `tls`. |
| `HFS_SUBSCRIPTION_SMTP_FROM` | (unset → email disabled) | `From:` mailbox (RFC 5322) of every notification, and the SMTP envelope sender. |
| `HFS_SUBSCRIPTION_SMTP_ALLOW_FROM_OVERRIDE` | `false` | On (`true`, `1`, `yes` or `on`; `hfs` refuses to start on a value that is not an on/off value) lets a Subscription's `From` header replace the visible `From:`. Off, a Subscription carrying a `From` header is not registered. |
| `HFS_SUBSCRIPTION_SMTP_DEFAULT_SUBJECT` | built-in template | Default `Subject:` template. Supports `{notification-type}`, `{topic-url}`, `{event-number}`. |
| `HFS_SUBSCRIPTION_SMTP_TIMEOUT_SECS` | `30` | Per-send timeout. |
| `HFS_SUBSCRIPTION_SMTP_ALLOWED_RECIPIENT_DOMAINS` | (none → every email Subscription refused) | Comma-separated domains the channel may send to, for example `hospital.example,lab.example`. Applies to the `mailto:` recipient and to a `Cc` header. A domain matches exactly, ignoring case; subdomains are not implied. `*` allows every domain. |

#### Recipients

The recipient of an email Subscription (its `mailto:` endpoint) and a second recipient (a `Cc` header) are chosen by whoever writes the Subscription, and the mail leaves through the operator's relay with the operator's envelope sender. The first message, the handshake, goes out as soon as the Subscription is written, and each rewrite sends another. `HFS_SUBSCRIPTION_SMTP_ALLOWED_RECIPIENT_DOMAINS` bounds where that mail can go:

- Unset or empty, no address is allowed: an email Subscription is not registered and nothing is sent, although the channel is enabled. The server logs a warning at startup.
- With a list, a Subscription whose `mailto:` address or `Cc` address is outside the listed domains, or cannot be parsed as a single address, is refused at registration with an `invalid channel endpoint` error. The same check runs again before each send. Stored Subscriptions outside the list are refused the same way when they are loaded at startup.
- `*` allows any address, which lets every client that may write a Subscription send mail to arbitrary recipients through the relay. Use it only when all Subscription writers are trusted.

The `Subject` and `Reply-To` headers remain the subscriber's choice within the allowed domains, and there is no limit on how many messages a Subscription writer can cause to be sent to an allowed address.

Subscription `header` entries (R4 backport `channel.header`, native `Subscription.parameter`) named `Subject`, `Reply-To`, and `Cc` override the server defaults on a per-subscription basis.

The visible `From:` is the operator's: by default it is always `HFS_SUBSCRIPTION_SMTP_FROM`, and the engine refuses to register an email Subscription that carries a `From` header entry (`invalid subscription resource`, logged as `Failed to register subscription`), on a write and at startup alike, so whoever can write a Subscription cannot make the server's mail display as coming from another mailbox. Such a Subscription sends no mail until the entry is removed. Set `HFS_SUBSCRIPTION_SMTP_ALLOW_FROM_OVERRIDE=true` to accept `From` entries; the override then sets the visible `From:` only, while the envelope sender and the `Sender:` header stay the configured address. Only enable it when every client allowed to write Subscriptions is trusted to choose the sender.

Subscriptions requesting `content=full-resource` over an `HFS_SUBSCRIPTION_SMTP_ENCRYPTION=none` transport are rejected at dispatch time (analogous to the HTTPS requirement on the rest-hook channel).

### FHIR Messaging channel

The FHIR Messaging channel is disabled by default and is enabled only when `HFS_SUBSCRIPTION_MESSAGING_ENABLED=true`.

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_SUBSCRIPTION_MESSAGING_ENABLED` | `false` | Enable the FHIR Messaging subscription channel. |
| `HFS_SUBSCRIPTION_MESSAGE_SOURCE_ENDPOINT` | `HFS_BASE_URL` | Source endpoint URL used in outbound FHIR message headers. |
| `HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS` | `false` | Allow rest-hook and FHIR Messaging delivery to endpoints that are, or resolve to, private, loopback, link-local, shared (`100.64.0.0/10`) or reserved addresses; intended for local development and CI only. Applies to both channels. |
| `HFS_SUBSCRIPTION_MESSAGING_CREDENTIAL_HOSTS` | *(none)* | Comma-separated receivers (`host` or `host:port`) that may be sent the server's outbound credential when the Subscription supplies no `Authorization` header. An entry without a port matches any port; wildcards are not supported. Unset means no receiver gets it; the credential travels only over HTTPS unless private endpoints are allowed. |
| `HFS_SUBSCRIPTION_MESSAGING_BEARER_TOKEN` | *(none)* | Bearer token sent to the listed receivers. Unset falls back to `HFS_OUTBOUND_BEARER_TOKEN`, which is also the credential the server's own self-calls use and one HFS itself may accept; set this to give receivers a separate one. |

### Endpoint safety

A Subscription's endpoint is written by whoever can write the resource, so rest-hook and FHIR Messaging deliveries follow the same egress rules:

- An endpoint whose host is a literal private, loopback, link-local, shared or unspecified address is refused with a permanent error. So is one in the reserved and special-purpose ranges (`0.0.0.0/8`, `192.0.0.0/24`, `198.18.0.0/15`, the IPv4 documentation ranges, multicast, `240.0.0.0/4`, NAT64 `64:ff9b:1::/48`, IPv6 discard-only `100::/64`, benchmarking `2001:2::/48`, the non-routable identifier ranges `2001:10::/28`, `2001:20::/28` and `2001:30::/28`, the IPv6 documentation ranges `2001:db8::/32` and `3fff::/20`, SRv6 SIDs `5f00::/16`, and every other IPv6 address outside global unicast `2000::/3`, which is unallocated or reserved space). Private includes IPv6 unique local `fc00::/7` and the deprecated site-local `fec0::/10`. An IPv6 address that carries an IPv4 address (IPv4-mapped, IPv4-compatible, IPv4-translated `::ffff:0:0:0/96`, NAT64 `64:ff9b::/96`, 6to4, Teredo, or an ISATAP interface identifier `0:5efe:a.b.c.d` / `200:5efe:a.b.c.d` under any prefix) is judged by that IPv4 address. Outside `2000::/3` only the IPv4-mapped, IPv4-compatible, IPv4-translated and NAT64 `64:ff9b::/96` forms can pass, so a NAT64 address that carries a public IPv4 address stays reachable.
- A DNS name is checked when it is resolved: if it resolves only to such addresses (`localhost`, an internal record) the delivery is refused, and the connection is made to the address that was checked.
- Redirects are never followed. A `3xx` answer is a permanent delivery error, so the Subscription's headers are not re-sent to a host the endpoint did not name. Register the final URL.

`HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS=true` lifts the first two rules for local development and CI.

When `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` is set, deliveries go through that proxy and the proxy resolves the endpoint's name. HFS then resolves the name itself before each delivery and refuses it when any address it resolves to is such an address: the proxy, not HFS, picks the address it connects to, so a receiver whose name carries both a public and a private record is refused behind a proxy. It cannot check what the proxy resolves: a name only the proxy can resolve, or one that answers differently the second time, is the proxy's to refuse, and startup logs a `warn` saying so. The proxy's own host may be on a private address.

Some Subscription headers are never sent on a rest-hook or FHIR Messaging delivery, because they would change which backend answers, the path or method it sees, or how the request is framed: `Host`, `Content-Length`, `Transfer-Encoding`, the hop-by-hop headers `Connection`, `Keep-Alive`, `TE`, `Trailer` and `Upgrade`, any `Proxy-*` header, the forwarding headers `Forwarded`, `X-Forwarded`, `X-Forwarded-*`, `X-Host`, `X-Original-Host` and `X-Original-Forwarded-For`, the client-address headers `X-Real-IP`, `X-Client-IP`, `True-Client-IP`, `X-Cluster-Client-IP`, `CF-Connecting-IP` and `Fastly-Client-IP`, any `X-Envoy-*` header, and the rewrite headers `X-Original-URL`, `X-Rewrite-URL`, `X-Original-Method`, `X-HTTP-Method-Override`, `X-HTTP-Method` and `X-Method-Override`. `_` in a name is read as `-`. The list names the spellings in common use and is not complete: a receiver behind a proxy that trusts another header has to strip it there. The list is the one `$bulk-submit` applies to `fileRequestHeader`, without the fetcher-only `Range`, `If-Range` and `Accept-Encoding`. Each one is skipped with a `warn` log and the delivery goes ahead without it. Credentials such as `Authorization` and API-key headers are sent as written.

A channel may carry at most 64 headers; a Subscription with more is not registered. A delivery that panics counts as a failed delivery and the notifications queued behind it are dropped, and a handshake that panics sets the Subscription to `error`. Both are counted in the dispatch snapshot (`panicked_deliveries`, `panicked_activations`).

## Enabling in HFS

The subscription engine is an optional feature in `helios-rest` and `helios-hfs`:

```bash
# Build with subscriptions support
cargo build --bin hfs --features subscriptions

# Enable at runtime
HFS_SUBSCRIPTIONS_ENABLED=true cargo run --bin hfs --features subscriptions
```

For version-specific validation, use explicit feature selection:

```bash
cargo check -p helios-subscriptions --no-default-features --features R4
cargo check -p helios-subscriptions --no-default-features --features R4B
cargo check -p helios-subscriptions --no-default-features --features R5
cargo check -p helios-subscriptions --no-default-features --features R6
```

External smoke script supports version selection through `FHIR_VERSION` (`R4`, `R4B`, `R5`, `R6`).

When enabled, the engine auto-initializes with default configuration and begins processing events after the first resource write.

## Integration

The engine integrates into `helios-rest` through `AppState` and the post-commit `WriteObservers` fan-out. `SubscriptionWriteObserver::on_write` must stay cheap and nonblocking: it applies Subscription/topic lifecycle notices synchronously and reserves data-ingress capacity before cloning the resource payload. Ordinary resource notifications are best-effort admissions; queue-full shedding never rolls back the already-committed write.

Direct library callers can await `engine.on_resource_event(event)` for completion of admitted deliveries or activation. A shed, cancelled, or unmatched event also completes; inspect `dispatch_snapshot()` for overload counters. Cancelling the caller's future does not retract accepted work, which continues until it finishes, its generation is cancelled, or the engine is dropped.

### Registering a Topic

POST a `SubscriptionTopic` resource (R4B/R5/R6) or a `Basic` resource with the backport profile (R4) to your HFS instance. The engine picks it up automatically on the next write:

**R4B/R5/R6 (native `SubscriptionTopic`)**

```bash
curl -X POST http://localhost:8080/SubscriptionTopic \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "SubscriptionTopic",
    "url": "http://example.org/topic/encounter-start",
    "status": "active",
    "resourceTrigger": [{
      "resource": "Encounter",
      "supportedInteraction": ["create", "update"]
    }],
    "canFilterBy": [{
      "resource": "Encounter",
      "filterParameter": "patient"
    }]
  }'
```

**R4 (backport `Basic` topic representation)**

```bash
curl -X POST http://localhost:8080/Basic \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Basic",
    "code": {
      "coding": [{
        "system": "http://hl7.org/fhir/fhir-types",
        "code": "SubscriptionTopic"
      }]
    },
    "extension": [{
      "url": "http://hl7.org/fhir/5.0/StructureDefinition/extension-SubscriptionTopic.url",
      "valueUri": "http://example.org/topic/encounter-start"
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
  }'
```

### Creating a Subscription

```bash
curl -X POST http://localhost:8080/Subscription \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Subscription",
    "status": "requested",
    "topic": "http://example.org/topic/encounter-start",
    "channelType": { "code": "rest-hook" },
    "endpoint": "https://your-server.example.com/webhook",
    "content": "id-only",
    "filterBy": [{
      "filterParameter": "patient",
      "value": "Patient/123"
    }]
  }'
```

The server schedules an activation handshake notification to the endpoint. On a successful 2xx response the subscription transitions to `active`; retryable handshake failures can be retried according to the `HFS_SUBSCRIPTION_HANDSHAKE_*` settings.

Only the server moves a Subscription to `active` (#3022). A client write that says `status: active` — create, update, patch, or a batch/transaction entry — is stored as `requested`, the response shows `requested`, and the handshake above runs; the Subscription reads `active` once it succeeds and `error` if it fails. This covers re-arming an `error` or `off` Subscription by writing `active`. The one exception is an update of a Subscription whose stored status is already `active` that leaves its handshake channel unchanged: channel type, endpoint, headers (`channel.header` / `parameter`, in any order), payload MIME type and payload content (`content`, or the backport payload-content extension). Such an update keeps `active` without a new handshake; editing the topic, filters, `reason`, heartbeat or other fields does not re-run it. The channel is compared both under the request's FHIR version and under the version startup rehydration infers from the document's shape. A conditional update cannot see the stored resource before the write, so an `active` one is always stored `requested`. The rule applies to writes through the REST API of a build with the `subscriptions` feature, whether or not `HFS_SUBSCRIPTIONS_ENABLED` is set, since rehydration treats a stored `active` as already handshaken; `$bulk-submit` imports are not covered. With `HFS_SUBSCRIPTION_PERSIST_STATUS=false` the stored status never reads `active`, so every client write that says `active` runs the handshake again.

### Creating a WebSocket Subscription

```bash
curl -X POST http://localhost:8080/Subscription \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Subscription",
    "status": "requested",
    "topic": "http://example.org/topic/encounter-start",
    "channelType": { "code": "websocket" },
    "content": "full-resource"
  }'
```

WebSocket subscriptions activate immediately (no outbound handshake is required). The endpoint field is not used — the server provides the WebSocket URL via the binding token operation.

### Creating an Email Subscription

With the server configured per the SMTP env vars above, and `example.com` listed in `HFS_SUBSCRIPTION_SMTP_ALLOWED_RECIPIENT_DOMAINS`:

```bash
curl -X POST http://localhost:8080/Subscription \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Subscription",
    "status": "requested",
    "topic": "http://example.org/topic/encounter-start",
    "channelType": { "code": "email" },
    "endpoint": "mailto:nurse@example.com",
    "contentType": "application/fhir+json",
    "content": "id-only",
    "parameter": [
      { "name": "Subject", "value": "Encounter started" },
      { "name": "Reply-To", "value": "ops@example.com" }
    ]
  }'
```

The handshake notification is delivered as an email whose body is a short human-readable summary and whose `notification.json` attachment carries the full FHIR notification Bundle. Subsequent event notifications follow the same shape.

### Connecting via WebSocket

After creating a WebSocket subscription, clients connect using a short-lived binding token:

**Step 1 — Get a binding token**

```bash
GET /Subscription/{id}/$get-ws-binding-token
```

With authentication enabled the caller needs, besides the read grant on `Subscription`, an unrestricted Search grant (not one resting on a `patient/` scope) on every resource type the subscription's topic names; otherwise the answer is `403`.

Returns a `Parameters` resource:

```json
{
  "resourceType": "Parameters",
  "parameter": [
    { "name": "token",         "valueString": "550e8400-e29b-41d4-a716-446655440000" },
    { "name": "expiration",    "valueDateTime": "2026-04-12T10:00:30Z" },
    { "name": "websocket-url", "valueUrl": "ws://localhost:8080/ws/subscriptions/bind" }
  ]
}
```

Tokens are single-use and expire after 30 seconds (configurable via `ws_token_lifetime_secs`).

With authentication disabled, a `$get-ws-binding-token` request sent by a page on another origin is answered `403` unless `HFS_CORS_ORIGINS` lists that origin: it issues a token, so it is refused like a write.

**Step 2 — Connect**

```bash
# Using websocat
websocat ws://localhost:8080/ws/subscriptions/bind
# Then send:
bind-with-token 550e8400-e29b-41d4-a716-446655440000
```

After a successful bind message, the server sends a handshake notification bundle. Subsequent event notifications are pushed as JSON text frames as matching resources are written to the server.

The WebSocket protocol is **unidirectional** (server → client) after binding. Additional bind messages on the same connection are rejected; close frames trigger graceful cleanup.

**Connections waiting to bind:** at most `HFS_SUBSCRIPTION_WS_MAX_UNBOUND_CONNECTIONS` connections (256 by default) may be upgraded and not yet bound; a further upgrade is refused with `503` and `Retry-After`. One peer address holds at most half of those slots (at least one), so one peer that opens connections and never binds leaves slots for the others. An IPv6 peer is counted by its network (`HFS_RATE_LIMIT_IPV6_PREFIX`, default `/64`). Behind a reverse proxy every client has the proxy's address and shares its half, unless the proxy is listed in `HFS_TRUSTED_PROXIES`; then the peer is the client address the proxy reports in `X-Forwarded-For`. With authentication enabled one tenant also holds at most half of the slots, so a deployment whose clients all belong to one tenant has half of the configured slots in effect. A slot is given back when the connection binds, is refused, or closes.

**Deadlines and queueing:** a connection that sends no bind message within 10 seconds is closed (`1008 bind-timeout`). Each bound client has a queue of 256 notifications; a client that stops reading its socket is given 30 seconds to accept a frame and is dropped once its queue is full, so a stalled client retains no further notifications in the server. A client that reads slowly without filling its queue is bounded by time: a notification not delivered within 2 minutes of being queued ends the connection. All three cases close the connection with `1008 client-too-slow` and discard the notifications still queued, and so does being dropped for the longest backlog when the byte budget (`HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES`) is full. The other clients of the subscription whose notification did not fit are not slow: their connection ends without a close frame, as when the Subscription is deleted, and they reconnect and catch up the same way. The server waits at most 5 seconds for a close frame to be accepted; a client that still is not reading sees the connection drop without one. The three deadlines and the queue size are configurable (`HFS_SUBSCRIPTION_WS_*`, see [Configuration](#configuration)).

**Large notifications:** a notification over 64 KiB is sent as one text message split into frames of at most 64 KiB (RFC 6455 fragmentation), so a connection's write buffer stays that size whatever it has sent. WebSocket clients reassemble it; a client that reads frames itself must handle continuation frames.

**Catching up after a drop:** the client reconnects with a new binding token and reads the events it missed from `$events`. That is not a full replay: `$events` returns id-only references whatever the subscription's `content`, and only the latest `HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE` events (100 by default, fewer than the 256 notifications a full queue discards), kept in memory. A client that missed more than that, or that was away across a server restart, reads the resources it follows again.

**Credential and stream lifetime:** a bound stream has a deadline, fixed when it is bound: the sooner of the expiry of the bearer token sent on the WebSocket upgrade request and `HFS_SUBSCRIPTION_WS_MAX_STREAM_LIFETIME_SECS` (24 hours by default) after the bind. When the token expires first the server closes the connection with `1008 credential-expired`; when the stream reaches the longest lifetime first it closes it with `1008 stream-lifetime-exceeded`. Either way it delivers nothing further to it; the client requests a new binding token, binds again (with a current bearer token) and catches up through `$events`. With authentication disabled there is no token and the longest lifetime alone is the deadline.

**Incoming message size:** the server reads only the bind message, so a client message or frame larger than 4 KiB is refused and the connection is closed with `1009 message-too-big`. Notifications the server sends are not limited by this.

**Limits per subscription:** one caller (the issuer and subject of its access token) has at most 16 clients bound to a subscription at a time, and a subscription at most 256 in all; a further bind is closed with `1008 too-many-clients` until one disconnects. A client counts against the caller its binding token was issued to. One caller has at most 16 binding tokens outstanding (issued, unused, unexpired) for a subscription, and a subscription at most 256 in all; a further `$get-ws-binding-token` answers `429` with `Retry-After` set to the token lifetime. With authentication disabled all callers are one caller and share its 16 clients and 16 tokens, so any peer that can reach the server can use them up. Each notification is serialized once and every bound client's queue shares those bytes, so the memory a notification holds does not grow with the number of clients.

**Limits per tenant and server:** `HFS_SUBSCRIPTION_WS_MAX_CLIENTS_PER_TENANT` and `HFS_SUBSCRIPTION_WS_MAX_CLIENTS` cap the clients bound at once in one tenant and in the whole server (no limit by default). A bind past either is closed with `1008 too-many-clients-per-tenant` or `1008 too-many-clients-on-server` instead of being accepted. A connection counts until its handler has ended: a client dropped for not reading keeps its place while its connection is still open (up to the 30 s send deadline), and a client whose connection has closed no longer counts. The bytes of queued notifications are bounded by `HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES`, and one tenant may hold at most `HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES_PER_TENANT` of them.

**Multiple clients:** Multiple clients can bind to the same subscription simultaneously. All connected clients receive every notification.

**Subscription deletion:** Deleting the `Subscription` resource closes all connected WebSocket clients for that subscription.

### Checking Subscription Status

```bash
GET /Subscription/{id}/$status
```

Returns a `Parameters` resource (R4) or `SubscriptionStatus` resource (R4B/R5/R6) with the current runtime status and event count.

### Querying Past Events

```bash
GET /Subscription/{id}/$events?eventsSinceNumber=1&eventsUntilNumber=3
```

Returns a Bundle (`history` on R4/R4B, `subscription-notification` on R5/R6) whose first entry is the status with `type` `query-event` — a `Parameters` resource on R4, a `SubscriptionStatus` with `notificationEvent` on R4B/R5/R6 — using an absolute subscription reference like `$status`, followed by one id-only entry per event in the requested range. Without `eventsSinceNumber` the range starts at the oldest retained event; without `eventsUntilNumber` it ends at the current event count. An invalid range (non-numeric, below 1, since greater than until, or entirely older than the retained history) returns `400` with an `OperationOutcome`. An `eventsSinceNumber` beyond the event count — a client polling for the next event — returns the status with no events. The history is bounded by `HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE` and kept in memory only, like the event counter.

With authentication enabled, `$events` on a subscription the engine holds needs the same grants as `$get-ws-binding-token`: read on `Subscription` and an unrestricted Search grant on every resource type the topic names, or the answer is `403`. `$status` needs the read grant on `Subscription` only.

## Features

FHIR version support via Cargo feature flags:

| Feature | Default | Description |
|---------|---------|-------------|
| `R4` | Yes | FHIR R4 with Subscriptions R5 Backport IG |
| `R4B` | No | FHIR R4B with native Subscriptions resources |
| `R5` | No | FHIR R5 with native Subscriptions Framework |
| `R6` | No | FHIR R6 with native Subscriptions Framework |

```toml
[dependencies]
helios-subscriptions = { version = "0.1", features = ["R4"] }
```

## Design Considerations

### Bounded delivery and ordering

One ingress consumer evaluates data events and admits notifications without awaiting outbound I/O. Each nonempty `(tenant, subscription_id)` queue has one FIFO worker. A failing receiver therefore holds its own worker and retained notifications; healthy receivers can proceed when global capacity and channel-attempt slots are available. The global notification budget includes queued jobs, active sends, and retry sleeps. At most that many notification workers exist, including workers retiring after cancellation. Retry sleeps release the shared channel-attempt slot.

Channel-attempt slots are granted to tenants in turn, and to each tenant's attempts in arrival order. A tenant is skipped while it runs its share (`HFS_SUBSCRIPTION_DISPATCH_CONCURRENCY_PER_TENANT`). When that share is below the dispatch concurrency, the last free slot goes only to a tenant that runs no attempt. A tenant with healthy receivers therefore gets a slot at once while other tenants' receivers hang, unless every slot is already held by tenants that run a single attempt each; it then gets the next slot released to a tenant without one, after the tenants that waited before it. With several busy tenants, at most `dispatch concurrency - 1` attempts run at once.

Retained payload-bearing work is bounded by **ingress capacity + one evaluating event + global notification budget + running activation-flow limit**. The evaluating event can temporarily hold matching subscription snapshots. These are object-count limits, not byte quotas: resource/bundle sizes still determine memory usage. Registries and one coalesced pending activation record per registered subscription are separate from that payload bound. Activation updates replace the pending generation instead of creating a task or retaining a payload for every write.

Admission uses **drop-new** at ingress, global notification, and per-subscription capacity. The synchronous observer never blocks a committed write. A new notification may also be shed temporarily while cancelled workers retire and occupy the bounded worker slots. Fixed warning reasons identify each policy:

- `Subscription resource event shed: ingress queue full (drop-new)`
- `Subscription resource event shed: tenant share of the ingress queue full (drop-new)`
- `Subscription resource event shed: ingress closed`
- `Subscription notification shed: global queue full (drop-new)`
- `Subscription notification shed: subscription queue full (drop-new)`
- `Subscription notification shed: worker retirement limit (drop-new)`

`dispatch_snapshot()` exposes effective limits, coherent occupancy and cumulative counters (`dropped_ingress_full`, `dropped_ingress_tenant_full`, `dropped_ingress_closed`, `dropped_global_full`, `dropped_subscription_full`, `dropped_worker_full`). `resident_notifications` is the authoritative retained-notification gauge, and `handshake_concurrency_per_tenant` is the number of activation flows one tenant may run at once. These process-local diagnostics are not exported as new Prometheus series.

Ingress shedding happens before evaluation and consumes no event number. Once a subscription matches, its number advances even if notification admission fails; receivers can therefore observe gaps. Admitted events are sent FIFO within the current subscription generation, and a retry cannot be overtaken by the next event. Shedding does not increment receiver failure streaks or delivery-failure statistics. Circuit-breaker failures remain counted once per exhausted/permanently failed notification, not per HTTP attempt. `error` blocks new matches while already-admitted notifications drain; terminal `off` cancels their remainder.

A successful registration/update invalidates previous queued work and results. Ordinary edits retain counters; requested rearm resets them. Delete/recreate obtains a fresh generation. Cancellation stops pending sends/retries and prevents stale outcomes or status write-back from changing the replacement; it cannot retract a request already sent to a receiver. Status write-back also checks the originating stored version and content, so a newer client write is protected before its observer notice arrives.

Construction outside Tokio is supported. Workers bind lazily to the first dispatch's runtime; keep that runtime alive for the engine lifetime and use one engine per runtime. Observer notices received with no Tokio runtime are not dispatched. Dropping the engine closes its queues and pending completion receipts.

Delivery queues and counters are volatile: this does not provide durable/restart-safe delivery or replay. It does not change downstream WebSocket client buffers or make disconnected WebSocket delivery reliable.

### Clustering

The current architecture is **single-instance only**. The `InMemoryTopicRegistry` and `SubscriptionManager` are process-local `DashMap`s with no shared state between instances.

In a clustered deployment behind a load balancer:

```
                    Load Balancer
                   /             \
              Instance A         Instance B
              ┌──────────┐      ┌──────────┐
              │ Topics: 1│      │ Topics: 0│
              │ Subs:   3│      │ Subs:   0│
              └──────────┘      └──────────┘

POST /SubscriptionTopic → routed to A → only A has the topic
POST /Subscription      → routed to A → only A tracks it
POST /Encounter         → routed to B → B has no topics → no notification fires
```

Additional problems in a multi-instance deployment:

- **Duplicate notifications.** If events are somehow visible to multiple instances, each fires independently — the subscriber receives the same notification N times.
- **Split event counters.** `eventNumber` and `events_since_subscription_start` are per-instance counters. Instance A says event #5, Instance B says event #3 — the subscriber sees non-monotonic, duplicated sequence numbers.
- **Split failure tracking.** Instance A records 2 consecutive failures, Instance B records 1. Neither reaches the `error_threshold` of 3, so the subscription never transitions to `error` even though the endpoint has failed 3 times total.
- **Handshake races.** Two instances could both try to activate the same subscription simultaneously, sending duplicate handshake notifications.

**Common production approaches:**

| Approach | Description |
|----------|-------------|
| **Leader election** | One instance is elected (via distributed lock / lease) as the subscription processor. Others publish events to a shared queue (Postgres NOTIFY/LISTEN, Redis streams, Kafka). Simple, avoids duplication, but the leader is a bottleneck / SPOF. |
| **Subscription partitioning** | Subscriptions are hash-partitioned across instances (`subscription_id % N`). Each instance only dispatches for its assigned subscriptions. Rebalances on scale-up/down. |
| **Shared DB state / outbox pattern** | Topics, subscriptions, event counters, and failure counts live in the database. Events are written as outbox rows in the same transaction as the resource write. A single consumer dispatches from the outbox. |
| **DB change streams** | The engine subscribes to the database's change feed (Postgres logical replication, MongoDB change streams) rather than hooking into REST handlers. Any write — including batch/transaction — triggers evaluation. |

### Kafka-Based Event Bus (Future Phase)

A Kafka-backed architecture addresses most of the single-instance and performance limitations simultaneously. In this model, REST handlers publish a lightweight `ResourceEvent` to a Kafka topic instead of spawning a local task, and a separate consumer group evaluates and dispatches notifications:

```
  HFS Instance A ──┐                          ┌── Subscription Worker 1
  HFS Instance B ──┼── Kafka topic ──────────►├── Subscription Worker 2
  HFS Instance C ──┘   (resource-events)       └── Subscription Worker 3
                        partitioned by               (consumer group)
                        resource type + id
```

**Why Kafka is a good fit for FHIR Subscriptions:**

- **Decouples write path from notification path.** Handlers publish an event and return immediately — no HTTP dispatch, no retry loops, no spawned tasks. Write latency is unaffected regardless of how many subscriptions exist or how slow their endpoints are.
- **Ordering guarantees.** Kafka partitions preserve strict ordering within a partition. Partitioning by `(resource_type, resource_id)` ensures that all events for a given resource are processed in order, so subscribers see monotonically increasing `eventNumber`s.
- **Scalable consumer group.** Multiple subscription workers share the load via Kafka's consumer group protocol. Adding workers increases throughput without code changes. Kafka handles rebalancing automatically on scale-up/down.
- **Durable retry without sleeping tasks.** Failed deliveries can be published to a retry topic (or dead-letter topic) with a delay, rather than holding a task alive with `tokio::time::sleep`. The worker is freed immediately to process the next event.
- **Cluster-safe by design.** All HFS instances publish to the same topic. The consumer group ensures each event is processed exactly once — no duplicate notifications, no split counters, no handshake races.
- **Batch/transaction gap closes naturally.** Any code path that writes a resource (including batch and transaction handlers) just needs to publish an event to Kafka. The subscription evaluation happens downstream, so there is no need to wire `emit_subscription_event` into every handler individually.
- **Replay and debugging.** Kafka retains events for a configurable period. Operators can replay events to re-evaluate subscriptions after a bug fix, or inspect the event stream to diagnose why a notification was or wasn't sent.
- **Backpressure is built in.** If workers fall behind, Kafka buffers events durably on disk. Consumer lag is observable via standard Kafka metrics, giving operators clear visibility into subscription processing health.

**Trade-offs:** Kafka adds operational complexity (broker cluster, ZooKeeper/KRaft, topic configuration, monitoring). For single-node or small deployments the in-memory engine remains simpler and sufficient. Kafka is most justified when HFS is deployed as a clustered service handling high write volumes or when notification reliability is critical.

**AWS alternative:** [Amazon MSK](https://aws.amazon.com/msk/) (Managed Streaming for Apache Kafka) provides a fully managed Kafka-compatible service, eliminating broker and ZooKeeper/KRaft operational overhead. For deployments that don't need Kafka's full feature set, [Amazon SQS](https://aws.amazon.com/sqs/) with FIFO queues offers a simpler alternative — FIFO queues provide exactly-once processing and strict ordering within a message group (analogous to a Kafka partition), which maps well to partitioning by `(resource_type, resource_id)`. SQS FIFO requires no cluster management and scales automatically, making it a pragmatic choice for AWS-native deployments where Kafka's replay and retention capabilities are not required.

## Current Limitations

- FHIRPath filter criteria are not evaluated — Phase 2 uses direct JSON field matching only
- Heartbeat delivery is not yet implemented — the `heartbeat_period` field is stored but no background task fires heartbeats
- Batch and transaction bundle entries do not emit subscription events — only direct CRUD handlers (create, update, delete, patch) do
- [`eventTrigger`](https://hl7.org/fhir/subscriptiontopic.html) is not supported — only `resourceTrigger` (create, update, delete) is implemented
- The engine is in-memory only and single-instance — subscriptions and topics are not shared across cluster nodes or reloaded from storage on restart (see [Clustering](#clustering) above)
- WebSocket notifications are best-effort — if no clients are connected when an event fires the notification is silently dropped; there is no replay or queueing for late-connecting clients, and a connected client that stops reading is dropped once its queue (256 notifications by default) is full or a notification has waited 2 minutes, or earlier when the notifications held for all WebSocket clients reach `HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES` or those held for its tenant's clients reach `HFS_SUBSCRIPTION_WS_MAX_QUEUED_BYTES_PER_TENANT`
- Email and FHIR messaging channels are not yet implemented (planned for subsequent phases)
