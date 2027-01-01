# Environment Variables

All server behavior is controlled through environment variables. No configuration files are required.

At startup, `hfs` logs a warning for each `HFS_*` variable that is set but that no Helios component reads, naming the closest known variable when there is one (for example `HFS_AUTH_TENANT_CLAIMS is set but no Helios component reads it; did you mean HFS_AUTH_TENANT_CLAIM?`). A misspelt name otherwise leaves the setting it meant at its default. Values are never logged.

## Server

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_SERVER_PORT` | `8080` | Server port |
| `HFS_SERVER_HOST` | `127.0.0.1` | Host to bind. With authentication off (`HFS_AUTH_ENABLED`), any other address than loopback is logged as a warning at startup: any peer that can reach the listener can read and write every tenant's resources |
| `HFS_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to, comma-separated; `*` turns the check off. A request whose `Host` header names another host is refused with `421`, which stops a web page from reaching a loopback-only server through DNS rebinding. Ports are not compared. A request with more than one `Host` header is refused with `400`, whatever this is set to. Empty: checked only when `HFS_SERVER_HOST` is a loopback address (an IPv4-mapped one such as `::ffff:127.0.0.1` included), and then `localhost`, loopback addresses and the host of `HFS_BASE_URL` are allowed; any other bind is not checked. Loopback names and the `HFS_BASE_URL` host stay allowed when names are listed. Behind a reverse proxy that forwards the public `Host` to a loopback-bound HFS, set `HFS_BASE_URL` or list the name here. |
| `HFS_LOG_LEVEL` | `info` | Log level: `error`, `warn`, `info`, `debug`, `trace` |
| `HFS_BASE_URL` | `http://localhost:8080` | Public HTTP(S) base for Location headers and Bundle links |
| `HFS_PUBLIC_URL_FROM_REQUEST` | `false` | Build response links and `Location` from the request's address, keeping the `HFS_BASE_URL` path: the `Host` header, or `X-Forwarded-Proto`/`-Host`/`-Port` when the connection comes from a proxy in `HFS_TRUSTED_PROXIES`. The host must be a loopback name, the `HFS_BASE_URL` host or a name in `HFS_ALLOWED_HOSTS`; any other request gets `HFS_BASE_URL` links |
| `HFS_DATA_DIR` | `./data` | Path to FHIR data directory (search parameters) |
| `HFS_SEARCH_PARAM_CACHE_TTL` | `3600` | Seconds between refreshes of the in-memory SearchParameter registry from storage. In a cluster, a SearchParameter POSTed to one node becomes visible to the others within this interval. `0` disables the periodic refresh. |
| `HFS_DASHBOARD_RECONCILE_SECS` | `30` | Seconds between Home dashboard reconcile passes against storage (CLI `--dashboard-reconcile-interval-secs`). Whole seconds, must be `> 0`; `0` or a non-numeric value is a startup error. A tenant's full recount is additionally spaced to at most every max(interval, 10 × its last recount duration); also how soon a failed background seed is retried. |
| `HFS_DASHBOARD_REFRESH_SECS` | `5` | Seconds between refreshes of a Home dashboard whose figures are moving (approximate, or an import running) (CLI `--dashboard-refresh-secs`). Re-reads in-memory counters only, never storage. Whole seconds, must be `> 0` and `<=` `HFS_DASHBOARD_IDLE_REFRESH_SECS`; otherwise a startup error. |
| `HFS_DASHBOARD_IDLE_REFRESH_SECS` | `10` | Seconds between watch ticks of a Home dashboard whose figures are settled (exact, no import running), so an open tab notices an import starting (CLI `--dashboard-idle-refresh-secs`). Whole seconds, must be `> 0` and `>=` `HFS_DASHBOARD_REFRESH_SECS`; otherwise a startup error. |

`HFS_BASE_URL` must be an absolute `http` or `https` URL with a host. It may
include a deployment path prefix, such as `https://example.com/fhir`, but it
must not include credentials, a query string, or a fragment. HFS normalizes a
trailing slash and rejects invalid values before it starts. Configure the
public address explicitly behind a proxy. Request `Host`, `Forwarded`, and
`X-Forwarded-*` headers do not change advertised URLs, unless
`HFS_PUBLIC_URL_FROM_REQUEST` is on.

## Limits

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_MAX_BODY_SIZE` | `134217728` | Max request body size (bytes; applies to the decompressed body for compressed requests). The 128 MiB default covers the largest per-patient Synthea Bundle (#1662); a batch or transaction body is parsed whole in memory, so lower it on small hosts. A bundle that size takes minutes to process (the largest, 27,056 entries, took about 2 minutes on a release build with SQLite), and `HFS_REQUEST_TIMEOUT` can answer 408 before it finishes: raise that too when posting large bundles. |
| `HFS_REQUEST_TIMEOUT` | `30` | Request timeout (seconds). A streamed `$sql-run` (ViewDefinition subject) body that is not complete this long after the request started is aborted |
| `HFS_DEFAULT_PAGE_SIZE` | `20` | Default search result page size |
| `HFS_MAX_PAGE_SIZE` | `1000` | Maximum search result page size |
| `HFS_EVERYTHING_MAX_UNPAGED` | `10000` | Ceiling on `match` entries for an unpaged `Patient/$everything`; when reached the response is paged and carries a `next` link. |

Request bodies may be sent compressed (`Content-Encoding: gzip`, `deflate`,
`br`, or `zstd`); unsupported encodings are rejected with `415`. Responses
are compressed when the client sends `Accept-Encoding`.

## CORS

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_ENABLE_CORS` | `true` | Enable CORS |
| `HFS_CORS_ORIGINS` | `*` | Allowed origins. With authentication off, a write sent by a page on another origin is refused with `403` unless that origin is listed here (`*` lists none). A `$export` kick-off and `$get-ws-binding-token` sent by `GET` count as writes |
| `HFS_CORS_METHODS` | `GET,POST,PUT,PATCH,DELETE,OPTIONS` | Allowed methods |
| `HFS_CORS_HEADERS` | `Content-Type,Authorization,Accept,...` | Allowed headers |

## Storage

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_STORAGE_BACKEND` | `sqlite` | Backend mode (see [Storage Backends](storage-backends.md)) |
| `HFS_DATABASE_URL` | `fhir.db` | Database URL (SQLite path or PostgreSQL connection string) |
| `HFS_ELASTICSEARCH_NODES` | `http://localhost:9200` | Comma-separated Elasticsearch node URLs |
| `HFS_ELASTICSEARCH_INDEX_PREFIX` | `hfs` | Elasticsearch index name prefix |
| `HFS_ELASTICSEARCH_USERNAME` | *(none)* | Elasticsearch basic auth username |
| `HFS_ELASTICSEARCH_PASSWORD` | *(none)* | Elasticsearch basic auth password |
| `HFS_ELASTICSEARCH_REFRESH_INTERVAL` | `1s` | Index `refresh_interval`, set on creation and reconciled onto existing `{prefix}_*` indices at startup, overwriting hand-set values (`-1` disables periodic refresh). With `wait_for` it is the price of every write |
| `HFS_ELASTICSEARCH_WRITE_REFRESH` | `false` | `refresh` parameter on index/delete writes: `false`, `wait_for`, or `true` |
| `HFS_COMPOSITE_SYNC_SHUTDOWN_TIMEOUT` | `8` | Seconds the graceful shutdown spends flushing the composite sync queue to the search backend. Items still queued when it runs out are recorded as needing a reindex (S3-backed composite: only counted and logged); `0` skips the flush |
| `HFS_ELASTICSEARCH_NESTED_OBJECTS_LIMIT` | `50000` | Index `mapping.nested_objects.limit`: max nested objects per document across all nested search-parameter fields. Set on new indices; raised at startup on existing indices below it |
| `HFS_ELASTICSEARCH_REQUEST_TIMEOUT_MS` | `30000` | Timeout of every Elasticsearch request, including `_bulk`, in milliseconds. A `_bulk` request that times out is split in half and resent |
| `HFS_ELASTICSEARCH_BULK_MAX_BYTES` | `10485760` | Byte cap per `_bulk` request body (10 MiB), applied together with the 500-operation cap |
| `HFS_ELASTICSEARCH_BULK_CONCURRENCY` | `4` | `_bulk` requests of one page in flight at once; the page is cut into that many requests (never more than one request per 250 operations); splitting and back-off stay sequential per request |
| `HFS_ELASTICSEARCH_CONTAINED_SWEEP_CONCURRENCY` | `0` (built-in 16) | Most contained-document sweeps (`_delete_by_query`) in flight at once; a refused sweep is repeated on its own with jittered back-off |
| `HFS_ELASTICSEARCH_REINDEX_PREPARE_THREADS` | `0` | Extraction threads for `$reindex` pages and the index-during-ingest sink on the Elasticsearch writer: `0` = cores − 1 (1–16), `1` = none beyond the page's own thread |
| `HFS_REINDEX_BATCH_BYTES` | `33554432` (32 MiB) | Byte cap on one page of the automatic rebuild and of a manual `POST $reindex` (`0` = count only). A `$reindex` job stops with status `failed` after 3 consecutive pages in which every resource failed and at least one failed transiently (the store is unavailable), instead of running to the end with errors. On MongoDB a page that fails transiently is first run again from its delete, up to four runs with 50–100 % jittered pauses of 100, 200 and 400 ms and a 30 s budget; the job's `errors` list holds at most the first 100 entries and `errorCount` is the total. Honoured by the SQLite source (a page may exceed the cap by one resource) and by the PostgreSQL and MongoDB sources (a page never exceeds the cap unless it holds a single resource); the Elasticsearch and S3 sources page by count only |
| `HFS_PG_MAX_COMPOSITE_ROWS` | `65536` | Most composite search index rows one resource becomes on PostgreSQL. A composite parameter (`code-value-quantity`, `combo-code-value-concept`, ...) is indexed as one row per combination of its component values, so a `code` with N codings and a value with M codings is N x M rows. A combination group that would take the resource past this limit is not indexed and is logged at `warn`: the write succeeds and the resource is still found by each component parameter (`code`, `value-concept`), but not by that composite parameter. Minimum `1024`; a lower value or one that is not a whole number stops the server at startup. A change applies to resources written or reindexed afterwards, so run `$reindex` after raising it |
| `HFS_PG_REINDEX_STORED_BYTES_CAP` | `false` | Opt-in PostgreSQL byte-cap measure for `HFS_REINDEX_BATCH_BYTES`: `false` (default) sizes rows by decoded JSON text bytes (`octet_length(data::text)`); `true` sizes rows by stored/compressed bytes (`pg_column_size(data)`), avoiding detoasting unadmitted wide rows at the cost of decoded pages exceeding the cap by the compression ratio |
| `HFS_REINDEX_PREFETCH` | `true` | Fetch the next `$reindex` page from the primary while the current one is written, for `POST $reindex` and the automatic rebuild alike, wherever the source allows it: standalone SQLite, PostgreSQL and MongoDB, whose page read touches only stored resources that no page write changes; `mongo-es` (id phase); and `sqlite-es`, `postgres-es`, `s3-es`, where search is offloaded so the page read and the Elasticsearch write touch disjoint stores. `false` restores the serial fetch → write loop on every backend (#1250) |
| `HFS_REINDEX_ESTIMATE_TOTAL` | `false` | Opt-in fast setup for time-scoped (`updatedSince`) and deferred bulk-submit rebuilds: `false` (default) runs exact upfront `COUNT(*)` queries so progress totals are exact from the start; `true` uses PostgreSQL planner estimates (`EXPLAIN`) and reconciles `total` to actual processed rows |
| `HFS_REINDEX_TIME_SCOPED_PARALLEL` | `false` | Opt-in multi-stream splitting and PostgreSQL page prefetching for time-scoped (`updatedSince`) reindexes: `false` (default) keeps time-scoped runs single-stream with the prefetch rules they had before this setting; `true` enables disjoint `[since, until)` stream partitions (`HFS_REINDEX_STREAMS`) and PostgreSQL time-scoped page prefetching |
| `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE` | `false` | Opt-in companion to `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD`: allows bulk index rebuild on time-scoped (`updatedSince`) deferred rebuilds ONLY when `updatedSince` covers every live non-seeded row of every resource type in every tenant (whole-store initial load). The server-seeded conformance types (`SearchParameter` and `CompartmentDefinition`) are exempted so ordinary initial manifests qualify without naming them or arriving within `HFS_BULK_SUBMIT_REINDEX_SINCE_MARGIN` of first start; while indexes are dropped, searches on them merely run unindexed (slower, never wrong). Incremental manifests, partial-type manifests on populated stores, stores with live non-seeded rows in another tenant, and resource-ID manifests keep indexes live. Only the PostgreSQL backend answers the coverage question; every other backend keeps its indexes live. On PostgreSQL bulk rebuilds, raising PostgreSQL `max_wal_size` (8–16 GB) and `checkpoint_timeout` (30 min) is recommended to avoid forced checkpoint stalls |
| `HFS_PG_BULK_INDEX_REBUILD_FTS` | `false` | Opt-in PostgreSQL companion to `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD`: also defers and crash-safely rebuilds `resource_fts` GIN indexes (`idx_fts_content`, `idx_fts_narrative`) alongside `search_index` value indexes |
| `HFS_ELASTICSEARCH_REINDEX_REFRESH` | *(unset)* | `refresh` parameter for `$reindex`, deferred-rebuild and index-during-ingest writes: `false`, `wait_for`, or `true`. Unset = no per-request refresh on those bulk writes, whatever `HFS_ELASTICSEARCH_WRITE_REFRESH` says |
| `HFS_REINDEX_BATCH_SIZE` | `1000` | Page size of the automatic deferred rebuild after a bulk import (all backends). `POST $reindex` keeps its own `batchSize`, capped at 10,000 |
| `HFS_REINDEX_STREAMS` | `auto` | Page streams per resource type of the automatic search-index rebuild: each type is split into that many id ranges, fetched and written at once. `auto` is half the cores, at most 8; `1` keeps one serial page loop. Every writer caps it: SQLite runs one stream (one writer), standalone PostgreSQL at most `HFS_POSTGRES_REINDEX_WIDTH`, MongoDB at most 8 (and its pool), Elasticsearch 8. Manual `POST $reindex` runs use `auto` |
| `HFS_POSTGRES_REINDEX_WIDTH` | `auto` | Concurrent write groups of the search-index rebuild on the standalone `postgres` backend. `auto` is a quarter of the connection pool, at most 8 (pools of 32 and more reach 8); an explicit value is capped by the pool. No longer follows `HFS_BULK_SUBMIT_FILE_CONCURRENCY`. Ignored on composites (pg-es), where PostgreSQL is not a rebuild writer |
| `HFS_PG_COVERING_REFERENCE_INDEX` | `false` | Opt-in on standalone PostgreSQL (truthy values: `1`, `true`, `on`, `yes`, case-insensitive; default `false` leaves the existing index untouched). Upgrades `idx_search_reference_pattern` online (`CREATE INDEX CONCURRENTLY`) to add `INCLUDE (resource_id)` for `Index Only Scan` cohort/reference lookups (zero heap fetches only after `VACUUM` / autovacuum updates the visibility map). Startup blocks for the build (~334 s measured on a ~20M-resource corpus); `CREATE`/`DROP`/`RENAME` waits are bounded by `lock_timeout` with retries and fail soft (warn and continue startup on error). Worst case: a query or transaction left open for more than 5 s on the same database (it need not touch `search_index`) can fail each of the three build attempts after the build work is done, so startup blocks for up to about three build times and still comes up without the covering index; run it in a quiet window, with no long transactions open. Unsetting the flag keeps the upgraded index. Disables B-tree deduplication, so the index grows more the more resources share a reference: 3× (5.5 → 16 GB) to 8× (146 → 1,225 MB) measured on mixed corpora, up to ~20× where most references are shared by 100 or more resources. Check free disk first: the old and new index exist side by side until the swap. Enable on one instance or during maintenance, not while another instance runs a bulk index rebuild. Ignored when search is offloaded or on audit-only backends |
| `HFS_PG_FAST_TYPE_COUNTS` | `false` | Opt-in on PostgreSQL (truthy values: `1`, `true`, `on`, `yes`, case-insensitive; default `false` runs zero extra startup queries/DDL, background tasks, or write triggers). Installs `resource_type_counts` plus an unindexed append-only `resource_type_count_deltas` table with statement-level transition-table triggers on `resources`, atomically backfills at startup (~13.2 s on ~20M resources under `SHARE ROW EXCLUSIVE`, blocking writes to `resources` but not reads, with a 5 s `lock_timeout` × 3 attempts, failing soft to `resources` scans on error), and compacts committed deltas every 5 s in the background (silent when healthy; logs one `WARN` after 12 consecutive failed ticks per failure streak and one `INFO` on recovery). Normal DML triggers take zero row or advisory locks (plain live-row updates append nothing). Serves `count_all_types`, `count`, `count_by_types`, `count_by_tenant`, and unfiltered `GET /{Type}?_summary=count` / `_total=accurate` in sub-millisecond time (~0.01–0.02 ms steady state; measured write overhead: within noise on bulk submit, +1.7%–2.2% on 32–64 concurrent transaction Bundles, -1.2% to +3.8% on 32–64 concurrent single creates). Deleting all rows of a type leaves a `live_count = 0` row in `resource_type_counts` (bounded by tenants × FHIR versions × resource types; reads omit zero-count types; tenant purge and `TRUNCATE` clear them). Caveats: operator `DISABLE TRIGGER` (while disabled) or `session_replication_role = replica` causes counter drift; restarting with `HFS_PG_FAST_TYPE_COUNTS=true` detects disabled triggers and reinstalls/backfills, while healthy already-initialized installs keep their existing trigger functions across restarts (unreleased dev installs without `resource_type_count_deltas` recreate and backfill). Unsetting returns the instance to `resources` scans without dropping triggers from opted-in peers; with the flag unset on every instance the triggers keep appending to `resource_type_count_deltas` and nothing compacts it, so drop `trg_hfs_rtc_*`, `resource_type_count_deltas` and `resource_type_counts*` to retire the feature |
| `HFS_S3_TENANCY` | `prefix-per-tenant` | `prefix-per-tenant` (one shared bucket, tenant key prefixes) or `bucket-per-tenant` (a dedicated bucket per mapped tenant) |
| `HFS_S3_BUCKET` | `hfs` | The shared bucket (prefix-per-tenant only) |
| `HFS_S3_TENANT_BUCKETS` | *(none)* | Bucket-per-tenant: `tenant=bucket,…`, required; must include `HFS_DEFAULT_TENANT` |
| `HFS_S3_SYSTEM_BUCKET` | *(none)* | Bucket-per-tenant: optional tenant-independent bucket for the tenant registry, user settings, login sessions, the bulk-submit worker index and AuditEvents |
| `HFS_S3_REGION` | *(AWS chain)* | AWS region override |
| `HFS_S3_PREFIX` | *(none)* | Optional key prefix for all S3 object keys |
| `HFS_S3_VALIDATE_BUCKETS` | `true` | Validate bucket access on startup |
| `HFS_S3_KEYSPACE_LAYOUT` | `v1` | `v1` (flat) or `v2` (sharded by id hash, no `history/system/`): the layout **new, empty tenants** get; fixed per tenant by a marker object once chosen (see S3 keyspace layout) |
| `HFS_S3_SCAN_CONCURRENCY` | `32` | The most `GetObject` requests S3 reads may have in flight at once, shared by every request on the S3 store: SQL-on-FHIR scans and by-id reads (`$sql-run`, previews, SQL Query, `$sql-export`), type counts, conditional-create and SearchParameter scans, and `_history`. A whole number of at least 1. Writes (startup seeding, bulk writes) are unaffected |

## Multi-Tenancy

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_DEFAULT_TENANT` | `default` | Default tenant ID |
| `HFS_TENANT_ROUTING_MODE` | `header_only` | Routing mode: `header_only`, `url_path`, `both` |
| `HFS_TENANT_STRICT_VALIDATION` | `false` | Error if URL and header tenant disagree |
| `HFS_TENANT_REQUIRE_PROVISIONED` | `false` | Reject (`404`) a request for a tenant that was not provisioned through the admin API (backends that keep a tenant registry). While this and authentication are both off, a caller chooses its tenant, so per-tenant caps do not bound it: only the shared `HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS`, `HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS` and `HFS_EXPORT_MAX_JOBS_ANONYMOUS` budgets do, and startup logs a warning saying so |
| `HFS_AUTH_TENANT_CLAIM` | `tenant_id` | JWT claim carrying the tenant id when authentication is enabled |
| `HFS_AUTH_REQUIRE_TENANT_CLAIM` | `false` | Never serve a token without the tenant claim from the default tenant: a user token is refused `401`; a token whose scopes are all `system/` scopes keeps the cross-tenant admin API and is refused `403` on tenant-scoped routes |

## Behavior

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_DEFAULT_FHIR_VERSION` | `R4` (a build without `R4` uses its only enabled version, and refuses to start without this setting if it enables more than one) | Default FHIR version: `R4`, `R4B`, `R5`, `R6` |
| `HFS_ENABLE_REQUEST_ID` | `true` | Enable request ID tracking |
| `HFS_RETURN_GONE` | `true` | Return 410 Gone for deleted resources (vs 404) |
| `HFS_ENABLE_VERSIONING` | `true` | Enable ETag versioning |
| `HFS_REQUIRE_IF_MATCH` | `false` | Require `If-Match` header for updates and deletes |
| `HFS_UPDATE_CREATE` | `true` | Whether a `PUT` may create a resource under the id the client chose (update as create): `true` (every resource type), `false` (none), `only:Patient,Group` (the listed types) or `except:Patient,Group` (every type but those). Where it is off, a `PUT` that finds no current resource to update answers `405 Method Not Allowed`, a deleted resource is not restored by a `PUT`, `/metadata` reports `updateCreate: false` for the type, and `POST` is the way to create it. Applies to `PUT [type]/[id]`, to a conditional `PUT` whose body names an id, and to `PUT` entries of batch and transaction Bundles; `$bulk-submit` loads keep the ids of their source |

## Natural-Language Search

Translates plain-language descriptions into FHIR search queries. Off unless an
API key is set, and removable entirely. See
[Natural-Language Search](../components/natural-language-search.md) for what is
sent to the model (never patient data), cost, and abuse prevention.

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_NL_SEARCH_ENABLED` | `true` | Master switch. `false` removes the feature: no endpoint, no UI, no mention |
| `HFS_NL_SEARCH_API_KEY` | *(unset)* | LLM provider API key. Unset → the UI advertises the feature and how to enable it, but it does not function |
| `HFS_NL_SEARCH_MODEL` | `claude-opus-4-8` | Model used for translation |
| `HFS_NL_SEARCH_BASE_URL` | `https://api.anthropic.com` | Provider endpoint (proxy or self-hosted). No redirect from it is followed: a `3xx` answer fails the translation. An answer over 4 MiB is not read past that size and fails the translation |
| `HFS_NL_SEARCH_RATE_LIMIT` | `10` | Requests per window, per caller |
| `HFS_NL_SEARCH_RATE_WINDOW_SECS` | `60` | Rate-limit window (seconds) |
| `HFS_NL_SEARCH_DAILY_LIMIT` | `200` | Requests per caller per UTC day |
| `HFS_NL_SEARCH_GLOBAL_DAILY_LIMIT` | `10000` | LLM calls per UTC day for the whole server, across all callers. `0` disables the ceiling |
| `HFS_NL_SEARCH_MAX_CHARS` | `500` | Maximum input length (characters) |
| `HFS_RATE_LIMIT_IPV6_PREFIX` | `64` | Prefix length (0–128) an unauthenticated IPv6 client is rate limited by, for natural-language search and bulk-submit status polls; IPv4 clients are limited per address |
| `HFS_RATE_LIMIT_IPV6_WIDE_PREFIX` | `48` | Shorter prefix length (0–128) an unauthenticated IPv6 client is also rate limited by, together with every other client in it; not applied unless shorter than `HFS_RATE_LIMIT_IPV6_PREFIX` |
| `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR` | `16` | Multiple of the per-client limits (per window and per day) that all clients in one wide network have together; `0` disables the wider limit |
| `HFS_TRUSTED_PROXIES` | (unset) | Comma-separated CIDR blocks or addresses of the reverse proxies in front of the server. Only a connection from one of them has its `X-Forwarded-For` read, and the per-address rate limits (`$nl-search`, bulk-submit status polls) and the bound on failed-authentication log lines and AuditEvents then count the right-most address in it that is not itself a trusted proxy. Unset, the header is never read, so behind a proxy every anonymous client shares the proxy's bucket |
