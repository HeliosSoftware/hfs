---
name: work-with-auth
description: Work on HFS authentication & authorization. Use for SMART-on-FHIR/OAuth2, JWT bearer validation, JWKS, scopes/permissions, token replay semantics, SMART discovery, and HFS_AUTH_* configuration.
---

# Authentication & Authorization

Use this when working in `helios-auth` or HFS auth behavior. The crate validates SMART-on-FHIR / OAuth2 JWT bearer tokens and enforces scopes. It is consumed by `helios-rest`, `helios-hfs`, and `helios-subscriptions`.

## Behavior

- Disabled by default. Set `HFS_AUTH_ENABLED=true` to require bearer tokens.
- Validates JWTs against a JWKS endpoint (`HFS_AUTH_JWKS_URL`), checking issuer, audience, and signing algorithm.
- Enforces SMART v2 scopes (e.g. `system/Patient.rs`) via `SmartScopePolicy` / `ScopeSet` / `SmartPermissions`. v1 scopes (`.read`, `.write`) are not parsed and grant nothing.
- Maps interactions to permissions as SMART App Launch 2.2 does (#2980): `r` = read, vread, instance history; `s` = search, type history (`GET [type]/_history`), system history (`GET /_history`, judged on the all-resource type `*`, so only a wildcard such as `system/*.s` grants it). The middleware's `extract_operation` (`crates/rest/src/middleware/auth.rs`) classifies direct requests; `entry_operation` / `entry_scope_type` (`crates/rest/src/handlers/batch.rs`) classify Bundle `GET` entries the same way. Tests: `crates/rest/tests/history_scopes.rs`, `system_level_operation_scopes.rs`.
- Derives the tenant from a JWT claim (`HFS_AUTH_TENANT_CLAIM`, default `tenant_id`).
- A token without the claim is served from `HFS_DEFAULT_TENANT` (`403` if the request names another tenant); `TenantExtractor` logs that at `debug` and counts it in `auth_tenant_claim_fallback_total` (`helios_observability::auth_metrics`). `HFS_AUTH_REQUIRE_TENANT_CLAIM=true` makes `JwksBearerAuthProvider` refuse such a token with `401` (`Missing required tenant claim '<name>'`) unless `ScopeSet::is_system_only()` holds: at least one `system/` scope and no `user/` or `patient/` scope (#2704). With the setting on, the claimless branch of `TenantExtractor::resolve` (`crates/rest/src/extractors/tenant.rs`) refuses that system-only token with `403` (`Authenticated token is missing the required tenant claim`) on every tenant-scoped route instead of serving the default tenant, so it only reaches routes that resolve no tenant: `/admin/tenants`, `/console/metrics/tenants`, `/console/metrics/traffic` (#3560). The one exception is the web UI conformance self-call (`is_ui_conformance_self_call`): bearer equal to `HFS_OUTBOUND_BEARER_TOKEN`, method `GET`, path `/metadata`, `/SearchParameter` or `/CompartmentDefinition`; the counter then counts only those. Tests: `crates/rest/tests/require_tenant_claim.rs` and the `required_claim_*` unit tests in the extractor.
- Parses the SMART launch context (`patient`/`encounter`/`fhirUser`; claim names via `HFS_AUTH_PATIENT_CLAIM` / `HFS_AUTH_ENCOUNTER_CLAIM` / `HFS_AUTH_FHIR_USER_CLAIM`) onto `Principal::launch_context`. Type-level `Patient/$everything` narrows to the `patient` context.
- Confines a `patient/` scope to the launch patient's compartment (#1618): `SmartScopePolicy::check` returns `AccessScope::PatientCompartment` for a grant that rests on a `patient/` scope (`403` when the token has no usable `patient` claim — never widened to `user/`); `authz_middleware` stores it in the request extensions and refuses paths that cannot be confined (history, conditional writes, other compartments, most `$`-operations); handlers read it through `helios_rest::patient_compartment::PatientCompartment` to filter searches (compartment filter, Patient pinned by `_id` also on `/Patient/{launch}/Patient` and `/*`, includes dropped) and to judge instance payloads with `PatientCompartmentMatcher`. `Patient/$export` is pinned to the launch patient; bundles confine `GET` entries and refuse writes. Every hop of a chained or `_has` search is judged like a direct search on its type (`helios_rest::chain_access::ChainAccess`, a `ChainHopGuard` passed in `ChainResolveOptions`, #2501): no Search scope is `403`, a `patient/`-only grant is confined. See the auth README "Patient scopes".
- Serves `/.well-known/smart-configuration` (SMART discovery), populated from the `HFS_SMART_*` endpoints.
- Holds no cross-instance state: validation is local, so instances behind a load balancer need no shared infrastructure.

## Environment

| Variable | Default | Description |
|---|---|---|
| `HFS_AUTH_ENABLED` | `false` | Require bearer-token auth |
| `HFS_AUTH_JWKS_URL` | none | JWKS endpoint for token signature verification. No redirect is followed: a `3xx` fails the fetch (#3639). A key set over 1 MiB fails the fetch too; the keys from the last good fetch stay in use (#3682) |
| `HFS_AUTH_ISSUER` | none | Expected `iss` |
| `HFS_AUTH_AUDIENCE` | none | Expected `aud` |
| `HFS_AUTH_ALGORITHMS` | `RS256,RS384,ES256,ES384` | Allowed signing algorithms |
| `HFS_AUTH_TENANT_CLAIM` | `tenant_id` | JWT claim used to resolve the tenant |
| `HFS_AUTH_REQUIRE_TENANT_CLAIM` | `false` | Never serve a token without the tenant claim from the default tenant: a user token is refused `401`; a token whose scopes are all `system/` scopes keeps the cross-tenant admin API and is refused `403` on tenant-scoped routes |
| `HFS_AUTH_PATIENT_CLAIM` | `patient` | JWT claim carrying the SMART `patient` launch context |
| `HFS_AUTH_ENCOUNTER_CLAIM` | `encounter` | JWT claim carrying the SMART `encounter` launch context |
| `HFS_AUTH_FHIR_USER_CLAIM` | `fhirUser` | JWT claim carrying the SMART `fhirUser` |
| `HFS_AUTH_JWKS_MIN_REFRESH_INTERVAL` | `10` | Minimum seconds (at least 1) between JWKS fetches triggered by an unknown `kid`, counted from the attempt whether it succeeded or failed; concurrent lookups share one fetch. Also the floor of the background refresh's retry backoff (exponential, up to an hour) when the identity provider fails |

SMART discovery passthrough (advertised in `/.well-known/smart-configuration`): `HFS_SMART_TOKEN_ENDPOINT`, `HFS_SMART_AUTHORIZE_ENDPOINT`, `HFS_SMART_JWKS_URL`, `HFS_SMART_INTROSPECTION_ENDPOINT`, `HFS_SMART_MANAGEMENT_ENDPOINT`, `HFS_SMART_REGISTRATION_ENDPOINT`, `HFS_SMART_REVOCATION_ENDPOINT`. Outbound calls can carry `HFS_OUTBOUND_BEARER_TOKEN`.

Web UI interactive login (Authorization Code + PKCE, #1449): `HFS_UI_LOGIN_CLIENT_ID` enables it (plus optional `HFS_UI_LOGIN_CLIENT_SECRET`, `HFS_UI_LOGIN_REDIRECT_URI`, `HFS_UI_LOGIN_SCOPES`, `HFS_UI_LOGIN_COOKIE_SECURE`, and `HFS_SMART_END_SESSION_ENDPOINT` for Sign out). The login's discovery and token calls follow no redirect: a `3xx` fails the discovery or the login (#3639). A discovery document or a token response over 1 MiB is not read past that size and fails the discovery or the login (#3682). Each of these calls has a fixed time limit, not configurable: 5 s to connect and 10 s for the whole call, response body included (the same total as the JWKS fetch). A call that passes it fails like an endpoint out of reach: discovery fails, the callback answers `502` with a fixed sentence and the detail goes to the log only, and a session whose refresh times out is dropped (#3820). Sessions live server-side (`crates/auth/src/session.rs`); the auth middleware turns the session cookie (`__Host-hfs_session`; plain `hfs_session` when `HFS_UI_LOGIN_COOKIE_SECURE=false`; a request carrying two is treated as carrying none, #3181) into the session's bearer for browser-originated FHIR calls, only on a request from this origin (a read or write sent by a page on another origin, a sibling subdomain included, is `401`; under `/ui` a non-navigation read carrying the cookie from another origin is `403`, #3182) and never over an explicit `Authorization`. The user's token must carry a `sub` (on Keycloak 26 that is the `basic` client scope) and SMART scopes HFS honors — an interactive user acts in the `user/` context (`user/*.cruds`); the bundled realm assigns `basic`, `profile`, `email`, `user/*.cruds` to `hfs-web` — see the auth README. Sessions are store-backed where the primary implements `helios_auth::SessionPersistence` (#1481: the `login_sessions` table/collection on SQLite, PostgreSQL and MongoDB, `_system.login-sessions/` on S3; attached from each `start_*` in `main.rs`) — shared across nodes, kept over a restart, refresh races settled by the row version; a row is keyed by a SHA-256 of the cookie value and its tokens (and a pending login's `state` and PKCE verifier) are AES-256-GCM encrypted under a key derived from the cookie value, so the store never holds a cookie value or a token in the clear (`Seal` in `session.rs`; ids and sealed fields start with `v2.`, and each backend's `sweep` deletes rows whose id does not, GHSA-2h6r-mgq9-fq5g); the in-process fallback (with a startup warning) exists only for S3 `HFS_S3_TENANCY=bucket-per-tenant` without `HFS_S3_SYSTEM_BUCKET` (#1598).

## Token replay

There is **no `jti` replay cache** — bearer access tokens are accepted as many
times as the client presents them until they expire. Do not reintroduce one
(#205): single-use `jti` semantics belong to `private_key_jwt` client assertions
(RFC 7523 §3), which the authorization server's token endpoint enforces. HFS is
a resource server with no token endpoint, so every `jti` it sees belongs to a
*reusable* access token (Keycloak and most IdPs emit one on all of them), and
replay-checking it rejects the second and every later use of a perfectly valid
token.

A replay cache cannot defend a bearer token anyway: a replayed one is
byte-identical to a legitimate one. Real anti-replay needs sender-constrained
tokens (DPoP/mTLS), where a fresh per-request proof — not the access token — is
what gets checked. `crates/auth/tests/bearer_token_reuse.rs` pins this behavior.

## Key API

`AuthConfig`, `AuthProvider` / `JwksBearerAuthProvider`, `Principal` / `LaunchContext`, `ScopeSet` / `SmartPermissions`, `SmartScopePolicy`, `JwksCache`, `SmartConfiguration`.

## Code map

`config.rs`, `provider/`, `jwks/` (cache, fetcher), `scope/` (smart_v2, permissions), `policy/`, `principal.rs`, `discovery.rs`, `outbound.rs`. Auth scopes are consumed by Bulk Data Submit (`system/bulk-submit`). Unit tests are inline in `src/`; integration tests live under `crates/auth/tests/`.

## Named operation scopes

Some operations are gated on a named scope of their own rather than on resource
permissions, via `ScopeSet::grants_operation(name, wildcard_permission)` — which
matches a literal `system/{name}` **or** a `system/*.<perm>` wildcard whose
bits include the one the operation implies (a read-only `system/*.rs` grants
none of them):

| Scope | Wildcard bit | Grants |
|---|---|---|
| `system/bulk-submit` | `c` | `$bulk-submit` ingestion |
| `system/purge` | `d` | `$purge` — permanent, irreversible deletion of a resource and its history |
| `system/reindex` | `u` | `$reindex` — rebuilding a tenant's entire search index. Polling and cancelling the job (`GET` and `DELETE /$reindex-status/[job_id]`) need the same scope: a read-only `system/*.rs` gets `403` on both |

These deliberately do **not** fall out of ordinary resource scopes: a token that
may soft-delete a Patient (`system/Patient.d`) must not thereby be able to
obliterate it, and a token that may write resources must not be able to rebuild
the search index.

The `$purge`, `$reindex`, and `$reindex-status` routes are declared
handler-authorized in `crates/rest/src/routing/requirements.rs`, so the auth
middleware runs no scope check for them and their handlers enforce the above —
`POST /Patient/$purge` would otherwise be checked as a *Create* on Patient.
That table declares what every FHIR route requires, and the router refuses to
register a route it does not declare. A scope-checked route also declares its
`PatientAccess`: what a grant resting on a `patient/` scope may do with it
(confined by the handler, the launch patient only, or refused). The auth
middleware reads that declaration and the segments the route binds
(`patient_compartment_check`), so adding such a route without the decision
does not compile (#3788). Handler-authorized is a **per-route
declaration**, not a blanket rule for `$`-paths:
SQL-on-FHIR operations have no handler-level scope check, so exempting every
`$`-path from middleware classification would leave them entirely unauthorized.
