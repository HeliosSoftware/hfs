---
name: work-with-sof
description: Work on SQL-on-FHIR, ViewDefinition processing, sof-cli, sof-server, SOF HTTP configuration, output formats, or parquet export. Use for helios-sof changes, ViewDefinitionTrait behavior, transformation tests, and SOF server endpoints.
---

# SQL-on-FHIR

Use this when working in `helios-sof`, `sof-cli`, `sof-server`, or ViewDefinition transformation code.

## Server Environment

| Variable | Default | Description |
|---|---|---|
| `SOF_SERVER_PORT` | `8080` | Server port |
| `SOF_SERVER_HOST` | `127.0.0.1` | Host to bind. A non-loopback bind logs a startup warning unless `SOF_SERVER_API_TOKEN` is set |
| `SOF_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to (comma-separated, `*` for any); others get 421. More than one `Host` header gets 400, whatever this is set to. Empty: loopback names on a loopback bind, no check on any other bind. Does not stop cross-origin reads while `SOF_CORS_ORIGINS` is `*` |
| `SOF_SERVER_API_TOKEN` | none | Shared bearer token (`--api-token`). When set, every route but `/health` and `/metrics` needs `Authorization: Bearer <token>`, else `401` with `WWW-Authenticate: Bearer` and an OperationOutcome; CORS preflights still answered. Unset or empty: every route open. Compared in constant time, never logged (`helios_observability::api_token`) |
| `SOF_LOG_LEVEL` | `info` | Log level |
| `SOF_MAX_BODY_SIZE` | `10485760` | Max request body size in bytes, applied after decompression |
| `SOF_REQUEST_TIMEOUT` | `30` | Request timeout in seconds |
| `SOF_ENABLE_CORS` | `true` | Enable CORS |
| `SOF_CORS_ORIGINS` | `*` | Allowed origins |
| `SOF_TERMINOLOGY_SERVER` | none | Terminology server URL for FHIRPath memberOf and subsumes |
| `SOF_SERVER_SOURCE_PREFIXES` | none | URL prefixes a `$sql-run` `source` may name, comma-separated; unset, `source` is refused with 501. Matches scheme, user info, host, port and a whole-segment path; `file:` sources are checked on their symlink-resolved path; no HTTP redirects (`SourcePolicy` in `data_source.rs`) |
| `SOF_SERVER_SOURCE_MAX_BYTES` | `104857600` | Largest `source` loaded, in bytes; larger is a 400; `0` is no limit |
| `FHIRPATH_TERMINOLOGY_MAX_CALLS` | `1000` | (helios-fhirpath setting) Max remote terminology calls per ViewDefinition run: each distinct lookup, plus each identical lookup re-sent after a transient failure; a rate-limited answer (429, or 503 with `Retry-After`) is held, after the client's own back-off, until the server's retry time (default 1 s, at most 60 s); cache hits do not count (`0` disables) |

All rows, where clauses, forEach/repeat items and streamed chunks of one view run share one FHIRPath `TerminologySession` (held by the public `PreparedViewDefinition`), so identical `memberOf()` lookups are sent once per run and the cap bounds the run, not each row. Raise the cap or set it to `0` for views that check many distinct codes. Any terminology error (cap, no server, failed request) fails the run in where clauses, top-level columns and forEach/forEachOrNull/unionAll/repeat item columns alike; `evaluate_path_on_item` detects it with `helios_fhirpath::evaluate_expression_typed` + `ExpressionError::is_terminology_error()`, not message text. Deterministic failures (4xx, invalid body) are cached for the run; transient ones (timeout, connection error, unreadable response body, 408, 5xx except 501 and except a 503 with `Retry-After`) are not cached, so the next identical lookup sends the request again and counts against the cap again. A rate-limited answer (429, or 503 with `Retry-After`) is held instead, after the client's own back-off: until the server's retry time (default 1 s, at most 60 s) it is served from the cache without a request or a charge, and the first identical lookup after that time re-sends it. The run never waits for the retry time.

## API Endpoints

- `GET /metadata`: return CapabilityStatement.
- `GET /health`: health check.
- `POST /$sql-run`: execute ViewDefinition transformation.

`$sql-run` accepts these parameters in the request body or query:

- `_format`: csv, ndjson, json, or parquet.
- `header`: CSV header control, true or false.
- `subjectResource`: ViewDefinition resource.
- `resource`: FHIR resources to transform.
- `patient`: filter by patient reference.
- `group`: filter by Group reference (members' compartments).
- `_limit`: limit results, 1 to 10000.
- `_since`: filter by modification time.

On the HFS server, `patient`/`group`/`_since` also apply to every dependency view of a Library (SQLQuery/SQLView) subject, and `_limit` caps only the final rows.

Scopes on the HFS server (`crates/rest/src/handlers/sof/authz.rs`, `authorize_reads`): with authentication on, the token needs an unrestricted Search grant (not one resting on a `patient/` scope) on every resource type the subject reads. A request that names a `patient` also needs it on `Patient`, and one that names a `group` on `Group` and `Patient` (#3482, `compartment_filter_types`); otherwise `403`, before the named Patient or Group is read, so an existing and a missing id answer alike. A `$sql-export` job records those types and its result and files need the same grants. Inline `resource` runs read no server data and are not checked. Tests: `crates/rest/tests/sql_resolve_scopes.rs`.

Where a Library's SQL runs depends on the backend (#2902). SQLite and PostgreSQL run it inside the primary database, as one read-only statement (on PostgreSQL with `HFS_SOF_PG_DECORRELATE=true`, if SELECT-subquery decorrelation rewrote the statement and PostgreSQL raises an eligible, settled SQL or data error, HFS rolls back a savepoint and retries the original SQL once within the same read-only transaction and remaining timeout; timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running): each `depends-on` ViewDefinition is a CTE holding the view's compiled SQL, each SQL View a CTE holding its SQL, and nothing is materialized (`SofRunner::native_sql_dialect` / `run_sql_query`; composer in `crates/persistence/src/sof/native_query.rs`, executors in `sqlite_native.rs` and `postgres_native.rs`). The SQL is in the database's dialect: a PostgreSQL server reads the `application/sql;dialect=postgresql` attachment or a bare `application/sql`, and refuses (`422`) a Library that offers only another dialect. All caller-written SQL passes `helios_sof::sqlquery::prepare_native_sql_with_options` first (`crates/sof/src/sqlquery/native.rs`): only declared labels and the query's own CTEs can be read, functions are allow-listed per database (`POSTGRES_FUNCTIONS`, `SQLITE_FUNCTIONS`; the SQLite authorizers of the primary and of the embedded path apply the same list through `sqlite_function_allowed`), and the statement that runs is the re-serialized parse tree. That check is what keeps the SQL away from the `resources` table, so extend it (and its tests) rather than work around it. MongoDB and S3 have no SQL engine and keep the embedded per-request SQLite (`InMemorySqlEngine`, SQLite dialect, dependencies materialized in full). Shared suite for the native path: `crates/persistence/tests/common/sof_native_sql.rs`. PostgreSQL primary startup also idempotently drops any legacy 0.2.12 stored-view objects (`hfs_sof_views_*` triggers on `resources`, `hfs_sof_views_maintain()`/`hfs_sof_views_truncated()`, `hfs_sof_views` schema, and `sof_stored_view*` catalog tables, waiting for or retrying with backoff on lock contention or a concurrent 0.2.12 install); finish the rollout so no 0.2.12 node starts again (restarting 0.2.12 with `HFS_SOF_MATERIALIZED_VIEWS=false` only makes one best-effort removal attempt, while a running 0.2.12 node falls back to live compilation), and note that leftover `HFS_SOF_MATERIALIZED_VIEWS*` env vars now trigger the "set but no Helios component reads it" startup warning.

A Library `depends-on` may name a `ValueSet` or `ConceptMap` (#1824; every SOF-capable backend since #2185); its label then selects the spec's fixed-column relation. On `POST`/`PUT` of the Library, the terminology server (`HFS_TERMINOLOGY_SERVER`) expands the value set (paged `$expand`) or returns the map (`GET /ConceptMap?url=`), and the rows go into the primary backend's `SofTerminologyStore`, one relation per tenant and canonical (SQLite: a `sof_term_<id>` table; PostgreSQL: chunked JSONB rows; MongoDB/S3: immutable generations behind a compare-and-swapped per-tenant registry), shared by Libraries and dropped with its last reference (Library `DELETE`, or a `PUT` without the dependency). A terminology dependency that cannot be materialized is a `422` on the write. `$sql-run`/`$sql-export` read the stored rows into the request (bound as one JSON parameter of the statement on SQLite and PostgreSQL, copied into the embedded engine on MongoDB and S3), so the terminology server is not on the query path; an inline (never-written) Library is expanded for that request only. Code: `crates/rest/src/handlers/sof/terminology.rs`, `crates/sof/src/sqlquery/terminology.rs`, `crates/persistence/src/backends/{sqlite,postgres,mongodb,s3}/sof_terminology.rs`, `crates/persistence/src/backends/sof_terminology_cas.rs`. Contract suite: `crates/persistence/tests/common/sof_terminology_suite.rs`; e2e: `crates/rest/tests/common/sof_terminology_e2e.rs` (one `sof_sqlquery_terminology*.rs` binary per backend).

When changing HFS stored-data SQL row order, collection cells or preview
limits, read the
[stored-data ordering contract](../../../book/src/ch06-sql-on-fhir.md#hfs-stored-data-ordering).
For `$sql-run` `Prefer: peek` on ViewDefinitions and SQL Query / SQL View
Libraries — RowWise vs OneShot ladder modes, positive-allowlist shape
classification (`crates/sof/src/sqlquery/shape.rs`, semi-joins / `DISTINCT` /
deduplicating `UNION` → `estimate`, `UNION ALL` stays monotone, volatile and
`resolve()` caveats), receipt fields (`complete`, `stop`, `basis`,
`fidelity`, `joins=unaligned`), canonical peek ordering
(`ROW(__hfs_peek_q.*)::text COLLATE "C"` with
`SET LOCAL max_parallel_workers_per_gather = 0` on PostgreSQL; `ORDER BY 1..n`
on SQLite) and G4 determinism conditions — see the
[Peek subsection](../../../book/src/ch06-sql-on-fhir.md#peek-prefer-peek).

For selective `search_index` code prefiltering on SQLite and PostgreSQL (dialect-aware single-table SQL `WHERE` extraction inside `native_query.rs` and malformed-code `search_index_dirty` guards), see [Code filters and the search index](../../../book/src/ch06-sql-on-fhir.md#code-filters-and-the-search-index). Installations upgrading with pre-existing non-string FHIR `code`/`vaccineCode` values should run `$reindex` on affected resource types before relying on expanded SQL prefiltering (`HFS_SOF_MULTITABLE_PREFILTER`).

Parameter precedence is request body, then query params, then Accept header.

## `resolve()` in views

The pool is the input bundle (or the NDJSON chunk / scanned batch) plus external resources (`ExternalResource`: remote prefetch, storage prefetch), held by `ResolutionScope` in `crates/sof/src/lib.rs` and installed on each context. Absolute references (#3214):

- An absolute URL or `urn:` resolves to the bundle entry whose `fullUrl` equals it (`BundleTrait::entry_full_urls`), or to the remote resource fetched from that exact URL (`ExternalResource::full_url`); its trailing `Type/id` never matches a local resource.
- `<base>/Type/id` reads as `Type/id` only when the run knows the server's base URL: `PreparedViewDefinition::with_local_base_url`. HFS passes it for storage runs through `ViewFilters::local_base_url` (`AppState::public_base_url_for_request`, tenant segment included); the in-process runner also storage-prefetches such references (`collect_missing_references_under`). `sof-cli`, `sof-server`, `pysof` and HFS inline `resource` runs have no base, so only `fullUrl` matches apply there.
- `resolves_in_bundle` (remote prefetch skip) follows the same rule, so a local same-`Type/id` resource no longer stops a trusted remote fetch.

## Structural Validation (Lint) — the Single Source of Truth (#821)

`helios_sof::lint::lint_view_definition` is the one engine that answers "is
this JSON document a well-formed ViewDefinition": it walks a raw
`serde_json::Value` (never a typed `helios_fhir` resource — a document being
edited is often not valid enough to deserialize) and returns every problem it
finds, located by RFC 6901 JSON pointer — unknown/missing/wrong-typed/empty
keys, a `select` with no output or more than one iteration directive,
duplicate column names, FHIRPath syntax errors, and undeclared `%constant`
references. It is deliberately structural and syntactic only; it never
evaluates FHIRPath, resolves terminology, or touches storage.

Every `Diagnostic` carries `args` (the values its English `message`
interpolates — `message` itself is always English, never localized here) and
`fixes` (structural, pointer-addressed edits a client believes resolve it —
`rename-key`/`remove-key`/`set-string`; never a text position, since this
module never sees source text). `node_keys` exposes the same key model these
checks are built on, for anything that wants "what keys are valid here" (the
`helios-ui` completion endpoint, below).

`$sql-run` lints the inline ViewDefinition JSON as received, before any typed
parse — a round-trip through the typed `Parameters`/`ViewDefinition` structs
would silently drop unknown keys, since no generated struct denies them, so
linting *after* that parse would never catch `unknown-key` at all. A lint
failure responds `422` with one `OperationOutcome.issue` per diagnostic,
`issue.expression` carrying the pointer and `issue.details.coding` a code
under `http://heliossoftware.com/fhir/CodeSystem/view-definition-lint`
matching `Diagnostic::code`. The crate's own `validate_view_definition`
delegates to the same lint (serializing the typed struct back to JSON first),
so `sof-cli` and `pysof` see identical rules and messages — one engine, not
three. A few checks that depend on evaluation context rather than structure
(`collection: false` outside `forEach`, cross-branch column consistency in
`unionAll`) stay as `validate_view_definition`'s own residual checks; the
lint does not model them.

`validate_view_definition` also refuses a view whose rows cross more than
`MAX_CROSSED_ITERATIONS` (8) iterations: sibling `forEach`/`forEachOrNull`/
`repeat` clauses, counted by `helios_sof::crossed_iterations` (nested
iterations count as their innermost ones, a `unionAll` as its widest branch)
(#3130). A nested iteration counts in addition to its parent when its path
is not a plain navigation from the parent element: anything but member
steps, `$this`, indexers, `as`/`is` and the functions in
`NAVIGATION_FUNCTIONS` (`where`, `ofType`, `extension`, `first`, ...). So
`%resource.name`, a literal collection or a union nested in a `forEach`
multiplies like a sibling (#3777). The in-DB compiler's `build_plan` (`helios-persistence`) calls the
same `check_crossed_iterations`, so SQLite, PostgreSQL, MongoDB and the
in-process engine refuse the same views with the same `InvalidViewDefinition`
message (`422`). Raising the limit means changing that one constant; the
largest view in the repository's fixtures (`ConditionFlat`) crosses four.

That count does not see the data. At run time `RunLimits`
(`crates/sof/src/run_limits.rs`) bounds it: every combination the `expand_*`
functions build is charged with `run_limits::charge_row_combination`, counted
per resource (`resource_scope` in `generate_row_combinations`), and a resource
past `MAX_ROW_COMBINATIONS_PER_RESOURCE` (1,000,000) fails the run with
`InvalidViewDefinition` (#3776). The same call checks for cancellation. Only
runs with `RunLimits` installed are affected: `run_blocking` (inline runs,
`sof-server`) and `InProcessSofRunner` in `helios-persistence` (stored data on
S3), which cancels its limits when the caller drops the row stream. A new
caller that awaits the engine from a server must install `RunLimits` and
cancel them when its request ends; `sof-cli` and `pysof` install none.

The ViewDefinition editor's own `POST /ui/sql/view-definitions/lint` and
`POST /ui/sql/view-definitions/complete` endpoints (`helios-ui`, see
`/work-with-ui`) build directly on this module — `/lint` translates `code` +
`args` into the negotiated locale and adds a translated `label` to each fix;
`/complete` answers "what fits here" from the same key model plus
`helios_fhirpath`'s function/constant/variable catalogs, re-exported through
`helios_sof::lint` so `helios-ui` never takes a direct `helios-fhirpath`
dependency of its own.

## Parquet Export

```bash
# CLI
cargo run --bin sof-cli -- --view view.json --bundle data.json --format parquet

# Server
curl -X POST http://localhost:8080/\$sql-run \
  -H "Content-Type: application/json" \
  -d '{"_format": "parquet", "subjectResource": {...}, "resource": [...]}'
```

Parquet / Arrow types follow the SQL-on-FHIR 3.0.0-ballot default mappings (shared resolver: `crates/sof/src/column_types.rs`):

| SOF type | Parquet type |
|---|---|
| boolean | BOOLEAN |
| integer, positiveInt, unsignedInt | INT32 |
| integer64 | INT64 |
| decimal | UTF8 (digits preserved, trailing zeros stripped) |
| instant | TIMESTAMP (µs, UTC) |
| base64Binary | BINARY |
| date, dateTime, time, string, code, uri, other | UTF8 |

A column `tag` named `ansi/type` (element `tag`, singular; the spec prose's `tags` is a typo and is not read) overrides the default; an unknown or incompatible value is rejected (error names the column). Columns without a `type` are inferred from values. JSON/NDJSON/CSV keep their shape (decimal stays a JSON number, deliberately). The per-emitter comparison is in `crates/sof/README.md` → "Column Type Mapping". Collection columns map to Arrow List of the element type. All fields are OPTIONAL. Snappy compression is the default.

Parquet/Arrow are encoded incrementally (`helios_sof::columnar_stream`): schema fixed up front, 8,192-row batches, row groups cut by encoded bytes (`row_group_size_mb`), and the `$sql-run` response streams with an aborted body on a mid-stream error. File splitting by size is per batch, so a file can overshoot by one batch plus the footer. Streamed responses have no `Content-Length` (chunked), the timeout layer does not cover the body (`end_stalled_stream` applies the request deadline to it), Arrow stays compressible, and a client disconnect stops the encoder and drops the `RowStream` (test: `streaming_columnar_client_disconnect_drops_the_row_stream`). `$sql-run` with a ViewDefinition subject also streams `json`, `csv` and `fhir` (`RowStreamEncoder`, `streaming_rows_response`) once a result has more than 100 rows (test: `streaming_rows_client_disconnect_drops_the_row_stream`); SQLQuery (Library) subjects still buffer, a row error after the first 100 rows aborts the body, and a streamed body (ndjson included) that is not complete `HFS_REQUEST_TIMEOUT` after the request started is aborted and its `RowStream` dropped, which stops the statement (#3778); a streamed body whose client takes nothing for `HFS_REQUEST_TIMEOUT` is aborted the same way (`end_stalled_stream`, tests in `stalled_stream_tests`); the ndjson streamer also drops the `RowStream` when the client leaves while the runner is silent between rows (test: `streaming_ndjson_client_disconnect_drops_a_silent_row_stream`); a client that reads steadily but slowly is aborted too (loopback, default 30 s: 30 kB/s ended, 60 kB/s not). A value that does not fit a declared type is an error naming the column (an out-of-range integer is not nulled or wrapped); the Postgres runner's text cells are parsed by the builders (unit-tested, not run against a live Postgres). Peak-memory evidence: `crates/sof/examples/parquet_peak_memory.md` (`cargo run -p helios-sof --example parquet_peak_memory`). Row groups are cut at `row_group_size_mb` encoded bytes (REST/CLI minimum 64 MB), so per-request peak memory is about 3x that (~190 MB at the minimum). The first split file keeps the plain name and later files are `_002`, `_003` (no `_001`).

## Async Export in the HFS Server

The `hfs` binary embeds SQL-on-FHIR via `helios-rest` and exposes the async
`$sql-export` operation. These run in the
background and write tabular shards to an *export sink*, configured with the
`HFS_EXPORT_*` variables below (distinct from the standalone `sof-server`
`SOF_*` vars above, and from Bulk Data Export's `HFS_BULK_EXPORT_*`).

The subsystem is gated by `HFS_SOF_ENABLED`, and the configured storage backend
must provide an in-DB SOF runner (`sqlite` or `postgres`) — there is no
in-process fallback.

| Variable | Default | Description |
|---|---|---|
| `HFS_SOF_ENABLED` | `true` | Master switch for SQL-on-FHIR ops (`$sql-run`, `$sql-export`) |
| `HFS_SOF_SQLQUERY_MAX_ROWS` | `100000` | Maximum rows in a SQL Query's own result (`$sql-run`, `$sql-export`); rows beyond it are silently dropped, not an error |
| `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` | `1000000` | MongoDB and S3 only: maximum rows materialized per SQL Query dependency (a `depends-on` ViewDefinition or SQL View). There each dependency is materialized before the query's `WHERE` runs; one that produces more fails the request with a `422` naming it (narrow the view with its own `where`, or raise this limit). Not used on SQLite and PostgreSQL, which run the query inside the primary database and materialize nothing |
| `HFS_SOF_SQLQUERY_MAX_VDS` | `16` | Maximum nodes in a SQL Query's resolved dependency graph: every ViewDefinition and SQL View reached, not just the direct `depends-on` entries |
| `HFS_SOF_SQLQUERY_TIMEOUT_SECS` | `30` | Timeout, seconds, for a SQL Query. On SQLite and PostgreSQL the query runs as one read-only statement in the primary database and this bounds it (on PostgreSQL as `SET LOCAL statement_timeout`, so `HFS_PG_STATEMENT_TIMEOUT_MS` does not cut it short; with `HFS_SOF_PG_DECORRELATE=true`, any decorrelation fallback retry on an eligible, settled SQL or data error shares the remaining time limit; timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running). On MongoDB and S3 it bounds each step: the query's own SQL, each SQL View's, and the materialization of each ViewDefinition it depends on; a `$sql-export` job there bounds each statement but not the read of a dependency as a whole. Exceeding it answers `504` with code `timeout` |
| `HFS_SOF_MULTITABLE_PREFILTER` | `false` | SQLite and PostgreSQL only, opt-in: extend selective `search_index` clinical code prefiltering (`code` / `vaccineCode`) to multi-table joins, CTEs, subqueries, `IN (...)` lists, and ViewDefinition `where` `or` disjunctions, raising the candidate cap from `2000` to `20000` (validating SQL before running any probe). Unset or `false`, only the default single-table / view-`where` equality path (cap `2000`) runs. Known limits when enabled: row order without `ORDER BY` may differ; depends on `search_index` completeness so a store written without `SearchParameter` definitions or upgraded with pre-existing non-string codes must be reindexed before enabling it; a row the prefilter excludes is never evaluated, so an expression error that only that row would raise (such as division by zero) does not occur (on the default path, whether it occurs already depends on the plan) |
| `HFS_SOF_PG_DECORRELATE` | `false` | PostgreSQL only, opt-in: when `true`, decorrelate eligible correlated `EXISTS` and scalar aggregate subqueries in full-mode (non-peek, non-export, non-sliced) SQL Query `SELECT` projections into hash-joinable CTEs. A rewrite can raise a data error the original would not; on an eligible, settled SQL or data error HFS logs a warning, rolls back a savepoint, and re-runs the original statement once within the same read-only transaction and remaining timeout (timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running), so results are unchanged but that query costs a retry. Without `ORDER BY`, rows can come back in a different order, so a different subset may appear under `HFS_SOF_SQLQUERY_MAX_ROWS`. Requires PostgreSQL's default `NAMEDATALEN = 64` (`max_identifier_length = 63`); servers compiled with a smaller `NAMEDATALEN` are unsupported. Unset or `false`, every SQL Query runs as written, with no rewrite and no savepoint |
| `HFS_SOF_PG_SCALAR_FOREACH_FUSION` | `false` | PostgreSQL only, opt-in: fuse statically `0..1` scalar prefixes of ViewDefinition `forEach` / `forEachOrNull` paths (such as `code.coding` on `Condition`) into a single type-guarded `LATERAL jsonb_array_elements(...)` unnest instead of one unnest per segment. Unset or `false`, every ViewDefinition compiles to the default per-segment lateral unnests |
| `HFS_SOF_PEEK_ENABLED` | `true` | Master switch for `$sql-run` `Prefer: peek` bounded preview mode for ViewDefinitions and SQL Query / SQL View Libraries (adaptive id-ordered prefix slices for ViewDefinitions and RowWise plain single-leaf `SELECT`s; OneShot patient-cohort slices via `ViewSlice::Ids` and `SofRunner::cohort_resource_ids` on SQLite/PostgreSQL/standalone MongoDB for non-RowWise Library queries over Patient-compartment leaves, falling back to OneShot prefix growth ladder when cohort is unavailable, search is offloaded, `Patient` scope is missing, or lookups time out; returns `Preference-Applied`, `X-HFS-Peek`, `Cache-Control: no-store`, and `Vary: Prefer`; advertises `prefix` + `cohort` in `/metadata` when supported; `$sql-export` rejects `Prefer: peek` with `400` when enabled) |
| `HFS_SOF_PEEK_DEFAULT_WAIT_SECS` | `5` | Default wall-clock budget (seconds) for `$sql-run` `Prefer: peek` when `wait=N` is omitted (≥ 1 and ≤ `HFS_SOF_PEEK_MAX_WAIT_SECS`) |
| `HFS_SOF_PEEK_MAX_WAIT_SECS` | `30` | Maximum wall-clock budget (seconds) for `$sql-run` `Prefer: peek, wait=N` (≥ 1 and ≤ 3600, refused at startup otherwise; clamped to `min(max, HFS_REQUEST_TIMEOUT − 1)`) |
| `HFS_SOF_PEEK_MAX_RESOURCES` | `50000` | Maximum live resources read per relation during a `$sql-run` peek before `stop=scan` |
| `HFS_SOF_PEEK_MAX_PATIENTS` | `1000` | Maximum patient cohort size for `Prefer: peek; patients=K` (default `50`) and caller `group`/`patient` truncation under cohort peek |
| `HFS_EXPORT_SINK` | `fs` | Output sink: `fs` (local filesystem) or `s3`. Any other value fails startup; `s3` fails startup on a build without the `s3` feature. Not checked when `HFS_SOF_ENABLED=false` |
| `HFS_EXPORT_DIR` | `./exports` | Root directory for the `fs` sink |
| `HFS_EXPORT_S3_BUCKET` | *(none)* | S3 bucket — required when `HFS_EXPORT_SINK=s3`; startup fails without it |
| `HFS_EXPORT_S3_REGION` | *(AWS chain)* | AWS region override for the `s3` sink; defaults to `us-east-1` when `HFS_EXPORT_S3_ENDPOINT` is set |
| `HFS_EXPORT_S3_ENDPOINT` | *(AWS)* | Custom S3 endpoint URL for the `s3` sink (e.g. MinIO); must be an `http(s)` URL with a host. Setting it forces path-style addressing |
| `HFS_EXPORT_S3_FORCE_PATH_STYLE` | `false` | Use path-style S3 addressing for the `s3` sink; forced on when `HFS_EXPORT_S3_ENDPOINT` is set |
| `HFS_EXPORT_PRESIGN_TTL_SECS` | `86400` | Pre-signed download-URL lifetime for `s3`, seconds (spec requires ≥ 24h) |
| `HFS_EXPORT_MAX_CONCURRENCY` | `4` | Maximum concurrent export jobs |
| `HFS_EXPORT_MAX_RUNNING_JOBS_PER_TENANT` | `HFS_EXPORT_MAX_CONCURRENCY` − 1 (min `1`) | Maximum export jobs one tenant runs at once; the rest stay queued without taking a concurrency slot |
| `HFS_EXPORT_VIEW_TIMEOUT_SECS` | `3600` | Time limit for the ViewDefinition subjects of one export job, from when it starts running; past it the job fails with `504` `timeout`. `0` disables it |
| `HFS_EXPORT_MAX_JOBS_PER_TENANT` | `8` | Maximum queued + running export jobs per tenant; beyond it `$sql-export` returns `429` with `Retry-After: 5` |
| `HFS_EXPORT_MAX_JOBS_ANONYMOUS` | `32` | Maximum queued + running export jobs, across all tenants, for requests without an authenticated principal; beyond it `$sql-export` returns `429` with `Retry-After: 5` |
| `HFS_EXPORT_SHARD_ROWS` | `500000` | Target rows per output shard; larger results split across files; `0` = a single shard held fully in memory |
| `HFS_EXPORT_CONTROLLER` | `memory` | Job-controller backend (`memory` in-process; `kafka`/`sqs` reserved) |
| `HFS_EXPORT_OUTPUT_TTL` | `86400` | Retention (seconds) for a finished job's output + bookkeeping; the cleanup reaper then deletes shards and drops the job (later polls/downloads → `404`) |
| `HFS_EXPORT_CLEANUP_INTERVAL` | `300` | Cleanup-reaper scan interval, seconds (clamped to ≥ 1) |

Cancelling a job (`DELETE` on the status URL) deletes its partial shards
immediately and stops it: a queued job never starts, a running one stops at its
next checkpoint (before each subject and shard, every 4096 rows) and frees its
slot. On SQLite a SQL statement already executing in the primary database is
interrupted; elsewhere it is not, and `HFS_SOF_SQLQUERY_TIMEOUT_SECS` bounds it. A mid-run failure also deletes the
partial shards. The reaper reclaims every finished job (completed, failed or
cancelled) once it ages past `HFS_EXPORT_OUTPUT_TTL`; a failed delete leaves the
job unreachable (404) and is retried, with a warning, on every sweep. Request
inputs have fixed limits, each a `400` naming the limit: 64 `subject` entries,
1000 `patient` plus `group` values, 256 `context` entries, and 4 ×
`HFS_SOF_SQLQUERY_MAX_VDS` `depends-on` entries per Library. Full
`HFS_EXPORT_*` reference lives in the
[helios-rest README](../../../crates/rest/README.md#sql-on-fhir-async-export).

## Testing

- Unit tests live in `src/` files.
- Integration tests live in `tests/`.
- ViewDefinition examples are embedded in test files.
- For version-independent logic, use enum wrappers such as `SofViewDefinition` and traits such as `ViewDefinitionTrait`, `BundleTrait`, and `ResourceTrait`.

## Columnar fast path (#1813)

`SofRunner::run_view_columnar` (default `Ok(None)` = unsupported) lets the SQLite and PostgreSQL
in-DB runners emit Arrow `RecordBatch`es directly via `helios_sof::columnar::ColumnarBatchBuilder`,
used by `$viewdefinition-run` for Parquet/Arrow IPC: the handler streams the batches through the
same blocking encoder as the row path (`columnar_stream::{ParquetStreamWriter, ArrowIpcStreamWriter}::write_batch`).
Column kinds come from `ColumnDecode::column_kind`; `pin_declared_types` then gives declared columns
the row path's Arrow type (`integer64` → Int64, `collection` → `List<Utf8>`), and the remaining
`Json`/`Auto` columns stay `Deferred` (inferred at first flush).
Profile with `crates/persistence/tests/sof_columnar_profile.rs` (`--ignored --nocapture`,
`HFS_TEST_COLUMNAR_PROFILE_ROWS`).
