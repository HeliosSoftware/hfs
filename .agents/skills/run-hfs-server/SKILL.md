---
name: run-hfs-server
description: Run, configure, or debug the main HFS FHIR server. Use for hfs binary startup, HFS environment variables, storage backend selection, multi-tenancy routing, HFS REST endpoints, request/response compression, S3 storage, and server behavior flags.
---

# HFS Server

Use this when working with the `helios-hfs` binary or HFS runtime configuration.

## Running

```bash
# Default: R4, SQLite, port 8080
cargo run --bin hfs

# PostgreSQL
HFS_STORAGE_BACKEND=postgres HFS_DATABASE_URL="postgresql://user:pass@localhost/fhir" cargo run --bin hfs

# SQLite plus Elasticsearch
HFS_STORAGE_BACKEND=sqlite-es HFS_ELASTICSEARCH_NODES="http://localhost:9200" cargo run --bin hfs

# S3, requires the s3 feature
HFS_STORAGE_BACKEND=s3 HFS_S3_BUCKET=my-bucket cargo run --bin hfs --features s3

# Environment overrides
HFS_SERVER_PORT=3000 HFS_LOG_LEVEL=debug cargo run --bin hfs
```

## Server Environment

| Variable | Default | Description |
|---|---|---|
| `HFS_SERVER_PORT` | `8080` | Server port |
| `HFS_SERVER_HOST` | `127.0.0.1` | Host to bind. With authentication off (`HFS_AUTH_ENABLED`), any other address than loopback is logged as a warning at startup: any peer that can reach the listener can read and write every tenant's resources |
| `HFS_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to (comma-separated, `*` for any); others get 421. More than one `Host` header gets 400, whatever this is set to. Empty: loopback names and the `HFS_BASE_URL` host on a loopback bind, no check on any other bind |
| `HFS_LOG_LEVEL` | `info` | Log level: error, warn, info, debug, trace |
| `HFS_BASE_URL` | `http://localhost:8080` | Public HTTP(S) base for Location headers and Bundle links |
| `HFS_DATA_DIR` | `./data` | FHIR data directory, including search parameters |
| `HFS_SEARCH_PARAM_CACHE_TTL` | `3600` | Seconds between refreshes of the in-memory SearchParameter registry from storage; a param POSTed to one cluster node becomes visible to others within this interval. `0` disables the refresh. |
| `HFS_UI_ENABLED` | `true` | Serve the web UI at `/ui`. `false` = headless (`/ui` returns 404 + OperationOutcome). Replaces the removed `headless` build feature (#975) |
| `HFS_DASHBOARD_RECONCILE_SECS` | `30` | Seconds between Home dashboard reconcile passes (`--dashboard-reconcile-interval-secs`). Whole seconds, `> 0`; `0` or non-numeric fails startup. Also spaces per-tenant full recounts (max(interval, 10 × last recount duration)) and failed-seed retries |
| `HFS_DASHBOARD_REFRESH_SECS` | `5` | Seconds between refreshes of a Home dashboard whose figures are moving (`--dashboard-refresh-secs`). Whole seconds, `> 0`, `<=` `HFS_DASHBOARD_IDLE_REFRESH_SECS`; otherwise fails startup. In-memory counters only |
| `HFS_DASHBOARD_IDLE_REFRESH_SECS` | `10` | Seconds between watch ticks of a settled Home dashboard (`--dashboard-idle-refresh-secs`). Whole seconds, `> 0`, `>=` `HFS_DASHBOARD_REFRESH_SECS`; otherwise fails startup |

Set `HFS_BASE_URL` explicitly for containers and reverse proxies. Include any
published path prefix. HFS rejects non-HTTP(S) values, credentials, query
strings, and fragments, and it never derives the public base from request
forwarding headers. A loopback base that conflicts with the listener produces
a startup warning.

## Limits

| Variable | Default | Description |
|---|---|---|
| `HFS_MAX_BODY_SIZE` | `134217728` | Max request body size in bytes (128 MiB), applied after decompression; sized for the largest per-patient Synthea Bundle (#1662); such a bundle takes minutes, so raise `HFS_REQUEST_TIMEOUT` too |
| `HFS_LARGE_BUNDLE_CONCURRENCY` | `2` on SQLite, off elsewhere | Most Bundle requests with bodies of 8 MiB or more parsed and executed at once; further ones queue (#2020). A SQLite setting: unset, the gate is on (2) only when the primary backend is SQLite, where it stops write-lock timeouts under concurrent large imports; other backends handle that concurrency well, so it stays off there unless set. `0` disables it. The permit is taken after the body is buffered, so it bounds parse-and-execute memory, not the buffered bodies themselves, and time spent queued counts toward `HFS_REQUEST_TIMEOUT` — queued Bundles can time out without running if that is set tightly. |
| `HFS_REQUEST_TIMEOUT` | `30` | Request timeout in seconds; `/ui` routes answer within it plus 5 seconds (`504`), except a tenant delete |
| `HFS_DEFAULT_PAGE_SIZE` | `20` | Default search result page size |
| `HFS_MAX_PAGE_SIZE` | `1000` | Maximum search result page size |
| `HFS_EVERYTHING_MAX_UNPAGED` | `10000` | Ceiling on `match` entries for an unpaged `Patient/$everything`; when reached the response is paged and carries a `next` link. |
| `HFS_RATE_LIMIT_IPV6_PREFIX` | `64` | Prefix length (0-128) an unauthenticated IPv6 client is rate limited by (`$nl-search`, bulk-submit status polls); IPv4 clients are limited per address |
| `HFS_RATE_LIMIT_IPV6_WIDE_PREFIX` | `48` | Shorter prefix length (0-128) an unauthenticated IPv6 client is also rate limited by, together with every other client in it; not applied unless shorter than `HFS_RATE_LIMIT_IPV6_PREFIX` |
| `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR` | `16` | Multiple of the per-client limits that all clients in one wide network have together; `0` disables the wider limit |
| `HFS_TRUSTED_PROXIES` | (unset) | Comma-separated CIDR blocks or addresses of the reverse proxies in front of the server. Only a connection from one of them has its `X-Forwarded-For` read, and the per-address rate limits (`$nl-search`, bulk-submit status polls) and the bound on failed-authentication log lines and AuditEvents then count the right-most address in it that is not itself a trusted proxy. Unset, the header is never read, so behind a proxy every anonymous client shares the proxy's bucket |

## Compression

`hfs`, `sof-server`, and `hts` accept gzip, deflate, br, and zstd request bodies via `Content-Encoding`. Unsupported encodings return `415`. Responses are compressed when the client sends `Accept-Encoding`; `Content-Encoding` and `Vary: Accept-Encoding` are set. Body-size limits are enforced on decompressed bodies. SOF does not recompress `application/parquet` or `application/zip`.

## CORS

| Variable | Default | Description |
|---|---|---|
| `HFS_ENABLE_CORS` | `true` | Enable CORS |
| `HFS_CORS_ORIGINS` | `*` | Allowed origins. With authentication off, a write sent by a page on another origin is refused with `403` unless that origin is listed here (`*` lists none). A `$export` kick-off and `$get-ws-binding-token` sent by `GET` count as writes |
| `HFS_CORS_METHODS` | `GET,POST,PUT,PATCH,DELETE,OPTIONS` | Allowed methods |
| `HFS_CORS_HEADERS` | `Content-Type,Authorization,Accept,...` | Allowed headers |

## Storage

| Variable | Default | Description |
|---|---|---|
| `HFS_STORAGE_BACKEND` | `sqlite` | Storage mode |
| `HFS_DATABASE_URL` | none | Database connection string. On Unix a SQLite database file the server creates is `0600` (its `-wal`/`-shm` files follow) and a directory it creates to hold a database is `0700`; a dangling symbolic link or a `file:` URI gets the same `0600` file; an existing database keeps its mode, so `chmod 600` it and its `-wal`/`-shm` files yourself when upgrading. When one of them is readable or writable by group or others the server logs one warning at startup and does not change the mode. |
| `HFS_ELASTICSEARCH_NODES` | `http://localhost:9200` | Comma-separated Elasticsearch node URLs |
| `HFS_ELASTICSEARCH_INDEX_PREFIX` | `hfs` | Elasticsearch index prefix |
| `HFS_ELASTICSEARCH_USERNAME` | none | Elasticsearch basic auth username |
| `HFS_ELASTICSEARCH_PASSWORD` | none | Elasticsearch basic auth password |
| `HFS_ELASTICSEARCH_REFRESH_INTERVAL` | `1s` | Index `refresh_interval`, set on creation and reconciled onto existing `{prefix}_*` indices at startup, overwriting hand-set values (`-1` disables periodic refresh). With `wait_for` it is the price of every write |
| `HFS_ELASTICSEARCH_WRITE_REFRESH` | `false` | `refresh` parameter on index/delete writes: `false`, `wait_for`, or `true` |
| `HFS_ELASTICSEARCH_MAX_TERMS_COUNT` | `65536` | Index `max_terms_count`: most values one `terms` query carries; a chained or `_has` search that pins more ids is sent as several `terms` clauses of at most this many each (#1548). Set on new indices |
| `HFS_ELASTICSEARCH_NESTED_OBJECTS_LIMIT` | `50000` | Index `mapping.nested_objects.limit`: max nested objects per document across all nested search-parameter fields. Set on new indices; raised at startup on existing indices below it |
| `HFS_COMPOSITE_SYNC_MODE` | `asynchronous` | ES-backed composite write sync mode: asynchronous, synchronous, or hybrid |
| `HFS_COMPOSITE_SYNC_SHUTDOWN_TIMEOUT` | `8` | Seconds the graceful shutdown spends flushing the composite sync queue to the search backend (#2277). What is still queued when it runs out is recorded as needs-reindex instead of written; `0` skips the flush. Runs after the bulk workers drain (`HFS_WORKER_SHUTDOWN_TIMEOUT`, 20 by default), so the two fit the usual 30 s grace period. Without a ledger (S3-backed composite) those items are only counted and logged |
| `HFS_MONGODB_SOF_CURSOR_BATCH_SIZE` | `512` | Documents per cursor batch of a SQL-on-FHIR scan (`1` to `100000`; anything else fails startup). Lower = lower first-row latency on selective views (the first row waits for one full batch); higher = fewer round trips against a remote MongoDB (about 3,500 `getMore` per 1.8M rows at `512`, about 7,000 at `256`). Memory is bounded by this many documents per reply. |
| `HFS_MONGODB_COMPOSITE_TUPLE_AUTO_CHECK` | `true` | A token+quantity composite search of a tenant without a `tuple_code` marker starts a background coverage check (one check at a time per instance, one per tenant; none while the post-upgrade block is in force); a clean tenant gets marked and switches to the tuple index without `$reindex`. `false` turns the check off on this instance. See `crates/persistence/mongodb/search-indexes.md` |
| `HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS` | `24` | Hours, from its `blocked_at`, that the post-upgrade block (the `composite_tuple_auto_blocked` document in `search_layout`, written on an upgrade from generation 5 or lower) stops the background check; covers older instances still running after a rolling deploy. `0` keeps it until deleted; a hand-inserted block without `blocked_at` never expires. Stop every older instance before the grace ends. See `crates/persistence/mongodb/search-indexes.md` |

MongoDB pool and timeout options resolve as: an explicitly set `HFS_MONGODB_*` variable (`MAX_CONNECTIONS`, `CONNECT_TIMEOUT_MS`, `SERVER_SELECTION_TIMEOUT_MS`) > the same option in the connection URI (`maxPoolSize`, `connectTimeoutMS`, `serverSelectionTimeoutMS`) > the HFS default (pool `10`, idle `60s`). `appName` and `maxIdleTimeMS` have no variable: URI, else the default (`helios-persistence`, `60s`). An unset variable defers to the URI; an unparsable one is treated as unset. `waitQueueTimeoutMS` has no effect (the Rust driver has no checkout timeout); watch `mongodb_pool_waiting_callers` and `mongodb_pool_checkout_wait_seconds` on `/metrics`. Full table: `README.md`, "MongoDB pool and timeout precedence".

A large transaction Bundle on the native MongoDB backend writes its search rows after the commit (#1975); what a crash, the Bundle deadline or a failed batch leaves in the `search_index_pending` ledger is finished by a repair task (`HFS_MONGODB_DEFERRED_INDEX_REPAIR_INTERVAL`, default `60` seconds, `0` turns it off). Watch `mongodb_deferred_search_index_oldest_pending_seconds` (age of the oldest unfinished Bundle: committed, not fully searchable) and `mongodb_deferred_search_index_pending_chunks` on `/metrics`; the repair pass sets both, so they are absent while it is off and as fresh as its last pass. `mongodb_deferred_search_index_repair_failed_chunks_total`, `mongodb_deferred_search_index_step_seconds`, `mongodb_deferred_search_index_step_rows_total` and `mongodb_deferred_search_index_steps_incomplete_total{reason}` (`deadline` or `failure`) report repair failures and the post-commit step itself. No tenant or Bundle labels. Meaning, log lines and an alert: `crates/persistence/README.md`, "Deferred search indexing for large MongoDB transaction Bundles".

Use `HFS_COMPOSITE_SYNC_MODE=synchronous` **and** `HFS_ELASTICSEARCH_WRITE_REFRESH=wait_for` when callers need read-your-write search semantics, such as integration tests or bulk loads that immediately search. Either alone still leaves a window: synchronous mode only guarantees the document reached Elasticsearch, and it is not searchable until the next index refresh. See `crates/persistence/README.md` (Search visibility on Elasticsearch-backed composites). Transaction conditional references (`Organization?identifier=…` in a resource body) and `If-None-Exist` creates are exempt: they make acknowledged writes visible before resolving, on any setting (#1047).

### When the search index misses a write (#1334)

On an ES-backed composite the primary is the system of record: a write succeeds once the primary has committed it, in **every** `HFS_COMPOSITE_SYNC_MODE` (synchronous included), even if Elasticsearch then refuses the document after the sync retries. The client sees the same `201`/`200`/`204` either way; the resource is readable by id but missing from (or stale in) search until it is re-synced. That failure is never silent:

- **Metric** (`/metrics`): `composite_secondary_sync_failures_total{backend,operation}` counts final failures (once per failed write, not per retry; `backend` is the secondary's id, `es`; `operation` is `create`/`update`/`delete`). `composite_secondary_sync_needs_reindex` is the number of resources currently recorded as owed. Alert on the gauge staying above zero. No tenant, type or id labels — `/metrics` is public.
- **Log event**: one `ERROR` "Secondary sync failed; …" per final failure with fields `tenant`, `resource_type`, `id`, `version`, `backend_id`, `operation`, `attempts`, `recorded`, `error`. No resource content.
- **Durable record**: one row per (tenant, type, id, backend) in the primary's `secondary_sync_failures` table (SQLite, PostgreSQL) or collection (MongoDB): `operation`, `first_failed_at`, `last_failed_at`, `last_error`, `attempts`. It survives restarts. A later successful write of the same resource clears it. **S3 primaries keep no ledger**: metric and log only (`recorded=false`), repair with `$reindex`.
- **Repair**: a background task re-syncs recorded resources from the primary's *current* state (a delete if the primary no longer has it) and clears the record; a secondary that is still down leaves the record for the next pass. It is idempotent and safe alongside writes. `$reindex` also rebuilds the index; the next pass then finds the records in sync and clears them.

| Variable | Default | Description |
|---|---|---|
| `HFS_COMPOSITE_SYNC_REPAIR_INTERVAL` | `60` | Seconds between repair passes; `0` disables the task (the records are still written) |
| `HFS_COMPOSITE_SYNC_REPAIR_BATCH` | `100` | Records examined per pass, least recently failed first |

To list what is owed: `SELECT * FROM secondary_sync_failures ORDER BY last_failed_at;` on the primary.

### Startup check for stored non-FHIR resource types (#3106)

After the backend is up, a background task checks each tenant for resources stored under a type that is not a FHIR resource type. Releases before the `$bulk-submit` type check could store them. The FHIR API refuses the type, so they cannot be read, searched or deleted through it.

- **Log**: one `WARN` "Resources are stored under a type that is not a FHIR resource type" per tenant and type, with fields `tenant`, `resource_type` (quoted, escaped, cut to 64 characters) and `count`. At most 20 such lines, then one closing `WARN` with `tenant_and_type_pairs`, `not_listed` and `resources`, which says the resources are not reachable through the FHIR API. Nothing is logged when none are found.
- **Scope**: tenants in the tenant registry plus the default tenant; current, non-deleted resources only (no history or search-index rows). One grouped count per tenant, no resource body is read.
- **Rule**: exact, case-sensitive match against the resource types of every FHIR version in the build, the rule `$bulk-submit` refuses an output file by.
- **Backends**: SQLite, PostgreSQL and MongoDB, alone or with Elasticsearch. S3 with Elasticsearch counts from the search index. Standalone S3 has no per-type counts and is not checked.
- **Failure**: the check never delays or fails startup. A count that fails or takes longer than 60 seconds leaves the tenant unchecked: one `WARN` with the number of unchecked tenants, detail at `debug`.
- **Removal**: the check only reports. HFS has no command that removes these resources; they stay until they are removed in the database.

## Storage Backends

| Mode | Value |
|---|---|
| SQLite | `sqlite` |
| SQLite plus Elasticsearch | `sqlite-elasticsearch` or `sqlite-es` |
| PostgreSQL | `postgres`, `pg`, or `postgresql` |
| PostgreSQL plus Elasticsearch | `postgres-elasticsearch` or `pg-es` |
| S3 | `s3` |
| S3 plus Elasticsearch | `s3-elasticsearch` or `s3-es` |

S3 requires `--features s3`:

```bash
cargo build -p helios-hfs --features s3
HFS_STORAGE_BACKEND=s3 HFS_S3_BUCKET=my-bucket HFS_S3_REGION=us-east-1 cargo run --bin hfs --features s3
```

| Variable | Default | Description |
|---|---|---|
| `HFS_S3_TENANCY` | `prefix-per-tenant` | `prefix-per-tenant` (one shared bucket, tenant key prefixes) or `bucket-per-tenant` (a dedicated bucket per mapped tenant), see below |
| `HFS_S3_BUCKET` | `hfs` | The shared bucket, prefix-per-tenant only |
| `HFS_S3_TENANT_BUCKETS` | none | Bucket-per-tenant, required: `tenant=bucket,…`, must include `HFS_DEFAULT_TENANT` |
| `HFS_S3_SYSTEM_BUCKET` | none | Bucket-per-tenant, optional: the tenant-independent bucket (registry, user settings, login sessions, bulk-submit index, `__system__`) |
| `HFS_S3_REGION` | AWS chain | AWS region override |
| `HFS_S3_ENDPOINT` | AWS | S3-compatible endpoint URL, such as MinIO |
| `HFS_S3_FORCE_PATH_STYLE` | `false` | Required by MinIO and most S3-compatible providers |
| `HFS_S3_ALLOW_HTTP` | `true` | Allow insecure HTTP endpoint URLs when `HFS_S3_ENDPOINT` is set |
| `HFS_S3_VALIDATE_BUCKETS` | `true` | Validate bucket existence on startup |
| `HFS_S3_KEYSPACE_LAYOUT` | `v1` | `v1` (flat) or `v2` (sharded by id hash, no `history/system/`): the layout **new, empty tenants** get; fixed per tenant by a marker object once chosen (see S3 keyspace layout) |
| `HFS_S3_SCAN_CONCURRENCY` | `32` | The most `GetObject` requests S3 reads may have in flight at once, shared by every request on the S3 store: SQL-on-FHIR scans and by-id reads (`$sql-run`, previews, SQL Query, `$sql-export`), type counts, conditional-create and SearchParameter scans, and `_history`. A whole number of at least 1. Writes (startup seeding, bulk writes) are unaffected |

The standard AWS credential chain applies. For S3-compatible endpoints, set `HFS_S3_ENDPOINT` and `HFS_S3_FORCE_PATH_STYLE=true`. One HFS process shares a single AWS credential chain, so a MinIO primary store and real-AWS bulk-export output store cannot be combined in the same process.

### S3 requires conditional writes

The S3 backend depends on **conditional `PutObject`** (`If-Match` and
`If-None-Match: *`) for correctness — not only for `/_user/settings`, but for
FHIR resource create, update, and delete, which use it for optimistic locking.

AWS S3, MinIO, Cloudflare R2, and recent Ceph RGW support it. **Google Cloud
Storage's S3-interop API and Backblaze B2 do not**, and are therefore unsupported
as an HFS primary store. A store that *rejects* the precondition headers fails
loudly; one that silently *ignores* them would turn every concurrent write into a
lost update with no error anywhere, so verify support before pointing HFS at an
unfamiliar S3-compatible provider.

### Conditional interactions on S3

S3 has no search index, so of the four conditional interactions it serves only
**conditional create** (`POST [type]` with `If-None-Exist`, and `batch` entries
with `ifNoneExist`), identifier-scoped (#1435): `_id` criteria read the objects
they name, `identifier` criteria walk the type's prefix (one `LIST` plus `GET`s
until the second match) and are read as token search reads them (`code`,
`system|code`, `|code`, `system|`; repeated criteria AND, comma lists OR). Any
other parameter is refused with `400` before anything is read. Conditional
update, delete and patch answer `501`, and the CapabilityStatement says so.
The scan costs what an export or SQL-on-FHIR scan of the type costs; see #1502
for the `LIST` curve on large prefixes.

### S3 tenancy: prefix-per-tenant or bucket-per-tenant (#1598)

`HFS_S3_TENANCY` selects where tenants live. The default, `prefix-per-tenant`,
keeps every tenant in `HFS_S3_BUCKET` under its own key prefix (shared storage,
like every other backend). `bucket-per-tenant` gives each tenant a dedicated
bucket, for deployments that need per-tenant bucket policies, lifecycle rules,
encryption keys or regions:

```bash
HFS_STORAGE_BACKEND=s3 HFS_S3_TENANCY=bucket-per-tenant \
HFS_S3_TENANT_BUCKETS="default=hfs-default,acme=hfs-acme" \
HFS_S3_SYSTEM_BUCKET=hfs-system ./hfs
```

Rules the binary enforces at startup, each a fatal error with the variable
named: the two modes' variables do not mix (`HFS_S3_BUCKET` is refused under
bucket-per-tenant, `HFS_S3_TENANT_BUCKETS`/`HFS_S3_SYSTEM_BUCKET` under
prefix-per-tenant); `HFS_S3_TENANT_BUCKETS` is required and must map
`HFS_DEFAULT_TENANT`; every tenant id goes through the canonical validator
(`__system__` cannot be mapped); two tenants cannot share a bucket (they would
write identical keys); and every bucket, system bucket included, must already
exist (`HeadBucket`, unless `HFS_S3_VALIDATE_BUCKETS=false`). HFS never
creates buckets.

The map is the provisioning. At startup every mapped tenant is registered
(when a system bucket hosts the registry) and seeded with the conformance
resources; `POST /admin/tenants` for an id outside the map answers `400`
"has no bucket assigned", as does any request for such a tenant. Adding a
tenant means creating its bucket, adding it to `HFS_S3_TENANT_BUCKETS` and
restarting. `DELETE /admin/tenants/{id}` deregisters (and with `?purge=true`
empties the bucket's `resources/`, `history/` and `bulk/` prefixes), but a
tenant still in the map is registered again at the next start.

`HFS_S3_SYSTEM_BUCKET` is where the cross-tenant state goes in this mode:
`tenants/`, `_system.user-settings/`, `_system.login-sessions/`,
`_system.bulk-submit/`, and the `__system__` tenant's own `resources/` (the
AuditEvent trail of `HFS_AUDIT_BACKEND=database`). It is optional. Without it
`/admin/tenants`, `/_user/settings` and `$bulk-submit` answer `501`, the
tenants page lists nothing, web login sessions are held in process (one node
or sticky sessions; a restart signs everyone out, and startup warns), and a
shared database audit sink is refused at startup (give it `HFS_AUDIT_S3_BUCKET`
instead). Tenant discovery (`/admin/tenants` data counts, console tenant
metrics) is `unsupported` in this mode either way: tenants live in a static
map, and HFS does not enumerate the account's buckets.

A tenant's bucket holds its data with no tenant prefix: `resources/`,
`history/`, `bulk/submit/` directly under the optional `HFS_S3_PREFIX`. IAM per
bucket is therefore simple: the tenant's bucket policy needs the FHIR prefixes
below with the leading `{tenant}/` segment dropped; the system bucket's policy
needs the three cross-tenant prefixes plus `resources/` and `history/` for
`__system__`.

### S3 key prefixes (IAM)

The backend writes under these prefixes inside `HFS_S3_BUCKET` (each below the
optional `HFS_S3_PREFIX`; in bucket-per-tenant mode drop the `{tenant}/` segment
and read "the tenant's bucket" for the first group and "`HFS_S3_SYSTEM_BUCKET`"
for the rest):

| Prefix | Contents |
|---|---|
| `{tenant}/resources/`, `{tenant}/history/` | FHIR resources and history (`history/_keyspace.json` is the per-tenant layout marker; the policy must allow `GetObject`/`PutObject` on it) |
| `{tenant}/bulk/submit/` | Bulk-submit staging |
| `tenants/` | Tenant registry |
| `_system.user-settings/` | Per-user UI settings (`/_user/settings`) |
| `_system.login-sessions/` | Web UI login sessions and pending logins (#1481) |

The last three are **cross-tenant** and sit outside any tenant prefix. A
least-privilege bucket policy scoped only to the FHIR prefixes will pass startup
validation (which only issues `HeadBucket`) and then return `AccessDenied` — a
500 on every affected request. Grant the policy these prefixes too.

Note also that a **bucket-wide** lifecycle rule (expiration or Glacier
transition) will apply to `_system.user-settings/` and `_system.login-sessions/`
as well: expiry silently resets users' preferences or signs everyone out, and a
Glacier transition makes them unreadable. Scope lifecycle rules to the FHIR
prefixes.

## Per-user UI settings

`GET`/`PUT`/`PATCH /_user/settings` stores an opaque, per-user JSON document (UI
theme, default tenant, saved and recent queries, and each sidebar rail's
`rails.<page>` last-selection/recents, see `/work-with-ui`). It is keyed by
user only, never by tenant. Responses carry a weak `ETag` (`W/"{version}"`);
clients may send `If-Match` on a write for optimistic concurrency.

### Tenant scoping inside the document (#313)

The row is keyed by user, but most of what a client stores is derived from one
*tenant's* data — a saved query like `Patient?name=smith&birthdate=1970-01-01` is
a PHI-bearing string. Those keys are therefore stored under a reserved `byTenant`
map so `purge_tenant_data` can reach them; only `theme`, `nav`, `fhirVersion` and
`tenantId` stay user-global.

**The wire format is unchanged** — the server projects on read and scopes on
write, so clients still see a flat document and need no changes. Two operational
consequences:

- **Saved queries and recent searches now change when a user switches tenants.**
  That is the intended semantics (a query saved against `acme` is meaningless in
  `beta`), but it will be reported as "my queries disappeared" if unannounced.
- **Deleting a tenant with `?purge=true` now also erases that tenant's saved and
  recent queries from every user's settings document**, on all four backends and
  through both the `/admin/tenants` API and the `/ui/tenants` page. The document
  itself survives — it holds other tenants' content and the user's global
  preferences — and its `version` is bumped, so a client holding a stale `ETag`
  gets a `412` and re-reads rather than writing the purged content back.

A document written before this existed keeps working: it is still readable, the
first write files its keys under the tenant it recorded in `tenantId` (or the
writing tenant if it never recorded one), and a purge sweeps any that remain
unattributed. Sending `byTenant` in a request body is rejected with `422`.

Supported on the **SQLite, PostgreSQL, MongoDB, and S3** backends. Elasticsearch is
search-only and never a standalone primary, so an Elasticsearch-only deployment
gets an explained `501 Not Implemented`. On S3 the store is also unavailable (and
reports the same `501`) under `HFS_S3_TENANCY=bucket-per-tenant` with no
`HFS_S3_SYSTEM_BUCKET`, since there is nowhere tenant-independent to keep a
user-global document (#1598; see "S3 tenancy" above).

When authentication is disabled, every caller resolves to the same fallback user
key (`l2:`) and therefore **shares one settings document**. When auth is enabled,
each caller's key is derived injectively from the token's `iss` and `sub`
(`u2:{iss_len}:{iss}:{sub}`); a document written under the pre-#270 `iss|sub`
encoding is migrated to the new key on first access.

## Formats

JSON is always available. FHIR XML (`_format=xml`, `Accept: application/fhir+xml`)
needs the `xml` feature on the `hfs` build (`cargo build -p helios-hfs --features xml`);
without it every XML request answers `406 Not Acceptable` with an OperationOutcome
that says so, and `/metadata` advertises `json` only. NDJSON is for the bulk
endpoints.

## Multi-tenancy

| Variable | Default | Description |
|---|---|---|
| `HFS_DEFAULT_TENANT` | `default` | Default tenant ID |
| `HFS_TENANT_ROUTING_MODE` | `header_only` | `header_only`, `url_path`, or `both` |
| `HFS_TENANT_STRICT_VALIDATION` | `false` | Error if URL and header tenant disagree |
| `HFS_TENANT_REQUIRE_PROVISIONED` | `false` | Reject (`404`) a request for a tenant that was not provisioned through the admin API (backends that keep a tenant registry). While this and authentication are both off, a caller chooses its tenant, so per-tenant caps do not bound it: only the shared `HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS`, `HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS` and `HFS_EXPORT_MAX_JOBS_ANONYMOUS` budgets do, and startup logs a warning saying so |
| `HFS_AUTH_TENANT_CLAIM` | `tenant_id` | JWT claim carrying the tenant id when authentication is enabled (`helios-auth`); `HFS_JWT_TENANT_CLAIM` is refused at startup |
| `HFS_AUTH_REQUIRE_TENANT_CLAIM` | `false` | Never serve a token without the tenant claim from the default tenant: a user token is refused `401`; a token whose scopes are all `system/` scopes keeps the cross-tenant admin API and is refused `403` on tenant-scoped routes (`helios-auth`) |

```bash
# Via header, default
curl -H "X-Tenant-ID: clinic-a" http://localhost:8080/Patient

# Via URL path, requires HFS_TENANT_ROUTING_MODE=url_path or both
curl http://localhost:8080/clinic-a/Patient
```

## Behavior

| Variable | Default | Description |
|---|---|---|
| `HFS_DEFAULT_FHIR_VERSION` | `R4` (a build without `R4` uses its only enabled version, and refuses to start without this setting if it enables more than one) | Default FHIR version: R4, R4B, R5, R6 |
| `HFS_ENABLE_REQUEST_ID` | `true` | Enable request ID tracking |
| `HFS_RETURN_GONE` | `true` | Return 410 Gone for deleted resources instead of 404 |
| `HFS_ENABLE_VERSIONING` | `true` | Enable ETag versioning |
| `HFS_REQUIRE_IF_MATCH` | `false` | Require If-Match header for updates and deletes |
| `HFS_UPDATE_CREATE` | `true` | Whether a `PUT` may create a resource under the id the client chose (update as create): `true` (every resource type), `false` (none), `only:Patient,Group` (the listed types) or `except:Patient,Group` (every type but those). Where it is off, a `PUT` that finds no current resource to update answers `405 Method Not Allowed`, a deleted resource is not restored by a `PUT`, `/metadata` reports `updateCreate: false` for the type, and `POST` is the way to create it. Applies to `PUT [type]/[id]`, to a conditional `PUT` whose body names an id, and to `PUT` entries of batch and transaction Bundles; `$bulk-submit` loads keep the ids of their source |

## Resource Validation

FHIR Schema based validation (helios-fhir-validator). `$validate` is always
available (`POST /[type]/$validate`, `GET|POST /[type]/[id]/$validate`);
these settings gate the write path and tune the shared service. Stored
StructureDefinitions (per tenant) become validatable profiles on write.

| Variable | Default | Description |
|---|---|---|
| `HFS_VALIDATION_MODE` | `off` | Write-path validation: `off`, `log`, or `enforce` (422 on invalid) |
| `HFS_VALIDATION_META_PROFILES` | `true` | Validate against `meta.profile` claims |
| `HFS_VALIDATION_UNKNOWN_PROFILE` | `warn` | Unresolvable profiles: `warn`, `error`, or `ignore` |
| `HFS_VALIDATION_CONSTRAINTS` | `true` | Evaluate FHIRPath invariants |
| `HFS_VALIDATION_CONSTRAINT_BUDGET_MS` | `10000` | Time one resource's FHIRPath invariants may take; it also ends an invariant that is running, and the ones not reached or not finished are reported as one error (`0` = no limit) |
| `HFS_VALIDATION_SUPPRESS_CONSTRAINTS` | `dom-6` | Comma-separated constraint ids to skip |
| `HFS_VALIDATION_TERMINOLOGY` | `off` | Required-binding checks: `off` or `remote` (`ValueSet/$validate-code` against `HFS_TERMINOLOGY_SERVER`; an answer over 1 MiB, or over `HFS_TERMINOLOGY_MAX_RESPONSE_BYTES` when that is smaller, fails the check). A redirect to another scheme, host or port is not followed: the check fails with the `3xx` status, like any other failed call (#3639) |
| `HFS_VALIDATION_TERMINOLOGY_TIMEOUT_MS` | `3000` | Per-check terminology timeout |
| `HFS_VALIDATION_TERMINOLOGY_FAIL` | `open` | Terminology outage posture: `open` (warn) or `closed` (error) |
| `HFS_VALIDATION_STORED_PROFILES` | `true` | Maintain per-tenant profile registries from stored StructureDefinitions |

Note: tenant profile registries are in-memory and populated by
StructureDefinition writes since process start (no startup warm-load yet).

## Referential Integrity

Off by default: a literal reference is stored as it was sent, also when it
names a resource that does not exist.

| Variable | Default | Description |
|---|---|---|
| `HFS_REFERENCE_POLICY` | `off` | Comma-separated list of `enforced` and `local`, or `off` |

- `enforced`: a literal reference to a resource of this server (`Type/id`,
  with or without `_history/vid` or this server's base URL) must resolve to
  an existing, not deleted resource **in the request's tenant**, or the write
  answers `422` with one issue per broken reference naming its element
  (`Encounter.serviceProvider`). An id that exists only in another tenant is
  a missing resource.
- `local`: a reference to another server (an absolute URL outside this
  server's base) is refused with `422`.
- Checked: create, update, patch, and batch and transaction write entries. A
  transaction is checked before anything executes; references between its
  entries (`urn:uuid:` fullUrls, the `Type/id` of a `PUT` entry) resolve. A
  patch is checked for the references its patch document introduces.
- Not checked: `$bulk-submit` ingestion, and deletes (a delete can still
  leave a stored reference dangling). Contained (`#id`) and logical
  (`identifier`-only) references are left alone.
- With authentication on, the check is judged as the token's read of the
  referenced type: no read or search grant on it is a `403`, and under a
  `patient/` grant a resource outside the compartment counts as missing.
- `/metadata` lists the active codes in `rest.resource.referencePolicy`.

Code: `crates/rest/src/reference_integrity.rs`.

## API Endpoints

| Interaction | Method | URL |
|---|---|---|
| capabilities | GET | `/metadata` |
| read | GET | `/[type]/[id]` |
| vread | GET | `/[type]/[id]/_history/[vid]` |
| update | PUT | `/[type]/[id]` |
| patch | PATCH | `/[type]/[id]` |
| delete | DELETE | `/[type]/[id]` |
| create | POST | `/[type]` |
| search | GET/POST | `/[type]?params` or `/[type]/_search` |
| search, system | GET/POST | `/?params` or `/_search` — **not supported**: `501` + OperationOutcome (`not-supported`), and not listed in `/metadata` (#1338). With the UI mounted, bare `GET /` (no query) redirects to `/ui` |
| history, instance | GET | `/[type]/[id]/_history` |
| history, type | GET | `/[type]/_history` |
| history, system | GET | `/_history` |
| batch/transaction | POST | `/` |
| health | GET | `/health` |
| purge, instance | DELETE | `/[type]/[id]/$purge` |
| purge, type | POST | `/[type]/$purge` |
| reindex | POST | `/$reindex`, `/[type]/$reindex` |
| reindex status / cancel | GET/DELETE | `/$reindex-status/[job_id]` |
| everything, instance | GET/POST | `/Patient/[id]/$everything` |
| everything, type | GET/POST | `/Patient/$everything` |

`DELETE [type]/[id]` of a resource that never existed or is already deleted
is a no-op success (#2523): `204`, or `200` with an informational
OperationOutcome under `Prefer: return=OperationOutcome`, as a conditional
delete with no match answers. Batch and transaction entries answer `204` too,
and the rest of a transaction commits. It used to be `404` (`410` on S3, and a
`400` for the whole transaction). `If-Match` on an absent or deleted resource
is still `412`; a read of a deleted resource is still `410`.

`$purge` (permanent, irreversible deletion including history) and `$reindex`
(rebuild the search index) are administrative, non-FHIR operations. They require
the `system/purge` / `system/reindex` scopes, never ordinary resource scopes.
`AuditEvent` can never be purged. `$reindex` returns `501` on the `s3` backend
standalone (no search index exists to rebuild) and its job state is per-process,
so poll the node you kicked off against. See the
[helios-rest README](../../../crates/rest/README.md#administrative-operations).

A `batch` `PUT`/`DELETE` entry with `request.ifMatch` answers like the same
request with `If-Match` (#2527): a stale tag is a `412` entry; a satisfied one
writes against the version it was checked against, so another writer landing
after the check makes the entry `409` (its version survives), and a `PUT` on a
resource deleted after the check is `404` (no revive). Two entries with the same
`ifMatch` for one id write once; the other is `409` if checked before the winner
wrote, `412` if after (always `412` on SQLite, which runs entries serially).
Entries without `ifMatch` stay last-writer-wins. Code: `check_entry_if_match` in
`crates/rest/src/handlers/batch.rs`; tests: `crates/rest/tests/if_match_write_race.rs`.
