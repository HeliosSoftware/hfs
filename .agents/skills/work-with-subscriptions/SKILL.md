---
name: work-with-subscriptions
description: Work on the HFS FHIR Subscriptions engine. Use for topic-based Subscriptions, channels (rest-hook/websocket/email/messaging), SubscriptionTopic matching, notification delivery, retry, and subscription configuration.
---

# Subscriptions

Use this when working in `helios-subscriptions`, the FHIR topic-based Subscriptions engine. It is consumed by `helios-rest` and `helios-hfs`. The engine evaluates resource events against `SubscriptionTopic` criteria and delivers notifications over channels.

## Behavior

- Enable with `HFS_SUBSCRIPTIONS_ENABLED=true`.
- Channels: rest-hook (HTTP callback), websocket, email, and messaging.
- The messaging channel is separately gated by `HFS_SUBSCRIPTION_MESSAGING_ENABLED`.
- Endpoint safety (`channels/egress.rs`, rest-hook and messaging): endpoints that are, or resolve to, private/loopback addresses are refused unless `HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS=true`, and redirects are never followed (a `3xx` is a permanent error). Tests that deliver to a loopback receiver set `SubscriptionConfig::allow_private_endpoints`.
- Notification bundles follow the topic-based subscription spec; delivery failures retry with backoff (`engine/retry.rs`).
- WebSocket subscriptions use binding tokens (`ws_token`) managed per connection (`ws_manager`). A connection must bind within 10 s; a bound client has a 256-notification queue, 30 s to accept each frame and 2 min from queueing to take each notification, and is closed (`1008 client-too-slow`) when it stops draining or stays behind; all four limits are `HFS_SUBSCRIPTION_WS_*` variables. Every close frame is sent within 5 s or given up on. A subscription takes at most 16 bound clients (`1008 too-many-clients` past it) and 16 outstanding binding tokens (`429`); a notification is serialized once and its bytes shared by every client queue (#2721); one over 64 KiB is sent as a fragmented message, so a connection's write buffer stays that size (#3078).

## Channels (`crates/subscriptions/src/channels/`)

`rest_hook`, `websocket` (+ `ws_manager`, `ws_token`), `email`, `messaging`.

## Environment

| Variable | Description |
|---|---|
| `HFS_SUBSCRIPTIONS_ENABLED` | Master switch for the subscriptions engine |
| `HFS_SUBSCRIPTION_MESSAGING_ENABLED` | Enable the messaging channel |
| `HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS` | Allow rest-hook and messaging delivery to private/loopback addresses (opt-in; local dev and CI) |
| `HFS_SUBSCRIPTION_MESSAGING_CREDENTIAL_HOSTS` | Receivers (`host` or `host:port`, comma-separated) that may be sent the server credential on messaging deliveries; unset means none |
| `HFS_SUBSCRIPTION_MESSAGING_BEARER_TOKEN` | Bearer for the listed messaging receivers; unset falls back to `HFS_OUTBOUND_BEARER_TOKEN` |
| `HFS_BASE_URL` | Base URL used in notification links |
| `HFS_SUBSCRIPTION_PERSIST_STATUS` | Write server-driven status transitions back into the stored `Subscription` (default `true`) |
| `HFS_SUBSCRIPTION_STATUS_WRITE_TIMEOUT_MS` | Per-write timeout for that write-back (default `5000`) |
| `HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE` | Events remembered per subscription for `$events` (default `100`, `0` disables; in memory only, empty after a restart) |
| `HFS_SUBSCRIPTION_WS_MAX_UNBOUND_CONNECTIONS` | WebSocket connections that may be waiting to bind at once (default `256`); further upgrades get `503` with `Retry-After` |
| `HFS_SUBSCRIPTION_WS_BIND_TIMEOUT_MS` | How long a WebSocket connection may take to bind (default `10000`) |
| `HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS` | How long a bound WebSocket client may take to accept one frame (default `30000`) |
| `HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS` | How long after it was queued a notification may still be undelivered to a bound WebSocket client (default `120000`) |
| `HFS_SUBSCRIPTION_WS_CLIENT_QUEUE_CAPACITY` | Notifications a bound WebSocket client may have waiting (default `256`) |
| `HFS_SUBSCRIPTION_REHYDRATE` | Replay stored topics/subscriptions into the engine at startup (default `true`) |
| `HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE` | Re-run activation for stored `requested`/`error` subscriptions (default `true`) |
| `HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE_CONCURRENCY` | Cap on concurrent startup handshakes (default `8`) |
| `HFS_SUBSCRIPTION_REHYDRATE_BATCH_SIZE` | Resources fetched per storage round-trip during rehydration (default `500`) |

Exact defaults are read in `crates/rest/src/lib.rs` and `crates/subscriptions/src/config.rs`.

## Status persistence (issue #357)

Server-driven status transitions (`requested` → `active` after a successful
handshake, `→ error`, `→ off` when the delivery circuit breaker trips) are
written back into the stored `Subscription` resource through the ordinary
`ResourceStorage::update`, so the behaviour is identical on SQLite, PostgreSQL,
MongoDB, S3, and composite deployments with no schema change.

Things to know when working here:

- The write happens only when `SubscriptionManager::update_status` accepts the
  transition, so it is bounded to at most three writes per subscription
  lifetime. `SubscriptionEngine::transition_status` is the single choke point —
  do not call `manager.update_status` directly from the engine.
- It **bumps `meta.versionId`** and appends to `_history`, so a client holding
  an ETag from its own POST can see `412` on a later `If-Match` write. That is
  correct optimistic-locking behaviour, not a bug.
- It fails **open**: a storage error leaves the in-memory transition in place
  and logs at `error`. Grep for `Failed to persist subscription status
  transition` to spot a server that has silently reverted to losing its
  decisions on restart.
- `off` and `entered-in-error` are terminal and are rehydrated **dormant**
  (registered so `$status` still answers, never matched, never handshaken).
  `error` is re-activated on restart, because nothing else ever performs
  `error` → `active`.
- `$status` / `$events` fall back to the stored resource when the engine does
  not hold the subscription, instead of `404`.
- `$events` returns a `query-event` status (R4 `Parameters`, R4B+ `SubscriptionStatus`) with
  an absolute subscription reference plus id-only entries for the requested
  `eventsSinceNumber`/`eventsUntilNumber` range; an invalid range is `400` + `OperationOutcome`,
  but `eventsSinceNumber` past the latest event (polling) is `200` with no events.

## Key API

`SubscriptionEngine`, `SubscriptionConfig` / `MessagingSettings`, `ResourceEvent` / `ResourceEventType`, `WebSocketManager`, `WsBindingTokenManager`, `MessagingChannel`, `SubscriptionError`.

## Code map / tests

`engine/` (+ retry), `evaluator/` (filter_match), `manager/` (filters, status), `notification/` (builder, messaging), `topics/`, `channels/`, `event.rs`, `config.rs`. CI: `.github/workflows/inferno-subscription.yml`, `subscriptions-channels.yml`, `subscriptions-smoke.yml`. Unit tests inline in `src/`; integration tests under `crates/subscriptions/tests/` where present.
