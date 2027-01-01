# helios-rest

FHIR RESTful API implementation for the Helios FHIR Server.

## Overview

This crate provides a complete implementation of the [FHIR RESTful API](https://hl7.org/fhir/http.html) specification, including:

- **Full CRUD Support**: Create, Read, Update, Delete for all FHIR resource types
- **Versioning**: Version history with vread and history interactions
- **Conditional Operations**: Conditional create, update, delete, and patch
- **Search**: Type-level search with modifiers (system-level search, `GET [base]?params` / `POST [base]/_search`, is refused with `501`)
- **Batch/Transaction**: Bundle processing with atomic transaction support
- **Content Negotiation**: JSON format support with proper MIME types
- **Multi-Tenant**: Built-in tenant isolation for multi-tenant deployments
- **Bulk Data Export**: Asynchronous [FHIR Bulk Data Access](https://hl7.org/fhir/uv/bulkdata/export.html) `$export` (system / Patient / Group) with poll, manifest, download, and cancel
- **Bulk Data Submit**: Asynchronous [FHIR Bulk Data Access **Submit**](https://build.fhir.org/ig/HL7/bulk-data/en/submit.html) `$bulk-submit` — HFS as Data Consumer fetches and ingests a provider's manifest/NDJSON, with poll, status manifest, and cancel

## Quick Start

```rust
use helios_rest::{create_app_with_config, ServerConfig};
use helios_persistence::backends::sqlite::SqliteBackend;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Create a storage backend
    let backend = SqliteBackend::new("fhir.db")?;
    backend.init_schema()?;

    // Configure the server
    let config = ServerConfig::default();

    // Create the Axum application
    let app = create_app_with_config(backend, config.clone());

    // Start the server
    let listener = tokio::net::TcpListener::bind(config.socket_addr()).await?;
    axum::serve(listener, app).await?;

    Ok(())
}
```

## Running the Server

```bash
# Run with default settings (SQLite, port 8080)
cargo run --bin rest-server

# Configure via environment variables
HFS_SERVER_PORT=3000 HFS_LOG_LEVEL=debug cargo run --bin rest-server

# Or via command line arguments
cargo run --bin rest-server -- --port 3000 --log-level debug
```

## API Endpoints

| Interaction | Method | URL Pattern |
|------------|--------|-------------|
| read | GET | `/[type]/[id]` |
| vread | GET | `/[type]/[id]/_history/[vid]` |
| update | PUT | `/[type]/[id]` |
| patch | PATCH | `/[type]/[id]` |
| delete | DELETE | `/[type]/[id]` |
| create | POST | `/[type]` |
| search | GET/POST | `/[type]?params` or `/[type]/_search` |
| capabilities | GET | `/metadata` |
| history (instance) | GET | `/[type]/[id]/_history` |
| history (type) | GET | `/[type]/_history` |
| history (system) | GET | `/_history` |
| batch/transaction | POST | `/` |
| bulk export (system) | GET/POST | `/$export` |
| bulk export (patient) | GET/POST | `/Patient/$export` |
| bulk export (group) | GET/POST | `/Group/[id]/$export` |
| export status / manifest | GET | `/export-status/[job_id]` |
| export cancel + delete | DELETE | `/export-status/[job_id]` |
| export file download | GET | `/export-file/[job_id]/[type]-[part]` |
| bulk submit kick-off | POST | `/$bulk-submit` |
| bulk submit status kick-off | POST | `/$bulk-submit-status` |
| bulk submit poll / manifest | GET | `/bulk-submit-status/[poll_token]` |
| bulk submit cancel | DELETE | `/bulk-submit-status/[poll_token]` |
| bulk submit file download | GET | `/bulk-submit-file/[poll_token]/[part]` |
| purge (instance) | DELETE | `/[type]/[id]/$purge` |
| purge (type) | POST | `/[type]/$purge` |
| reindex (system) | POST | `/$reindex` |
| reindex (type) | POST | `/[type]/$reindex` |
| reindex status | GET | `/$reindex-status/[job_id]` |
| reindex cancel | DELETE | `/$reindex-status/[job_id]` |

History reads (instance, type and system `_history`) accept `_count` (capped at `HFS_MAX_PAGE_SIZE`), `_since` (an RFC 3339 instant with a time zone, such as `2024-01-01T00:00:00Z`; only versions created at or after it are returned) and `_format`, each at most once. FHIR's general parameters `_pretty`, `_summary` and `_elements` are accepted but not applied to history. The other history parameters FHIR defines, `_at`, `_list` and `_sort`, are not implemented. They are refused with `400 Bad Request` and an OperationOutcome with issue code `not-supported`, whatever their value and whatever `Prefer: handling` the request sends, because answering with the unfiltered, default-ordered history would look like a filtered or sorted answer. Use `_since` to narrow a history read by time. Any other parameter is refused with `400` (issue code `invalid`) under `Prefer: handling=strict` and ignored otherwise: unlike a searchset, a history Bundle has nowhere to report an ignored parameter. A `_count` that is not a non-negative integer, a `_since` that is not an instant, or a repeated `_count`, `_since` or `_format` is a `400` with issue code `invalid`. History Bundles carry a `self` link and, when there is another page, a `next` link that carries the effective `_count` (the default when the request sent none, capped at `HFS_MAX_PAGE_SIZE`) plus the request's `_since` and `_format`: follow `next` to read the following page. A `_count=0` page has no `next`. Its `_cursor` is opaque, so use the link as given; a `_cursor` that does not decode, or a repeated one, is a `400` with issue code `invalid`.

With auth enabled, instance history and vread need the SMART `r` permission on the type, type history needs `s` on the type, and system history `s` on every type (a wildcard such as `system/*.s`), directly and as a Bundle `GET` entry (#2980, SMART App Launch 2.2). See the [operation-to-permission mapping](../auth/README.md#operation-to-permission-mapping).

A token search with `:in`, or with `:below` / `:above` on a `system|code` value, is expanded by the terminology server set in `HFS_TERMINOLOGY_SERVER` (`POST ValueSet/$expand`) before the search runs, also when the parameter ends a chain (`subject.gender:in=…`) or a `_has`. This applies to type-level searches (`GET [type]?…` and `POST [type]/_search`) and to search entries in a batch or transaction Bundle; compartment and system-level searches do not expand these modifiers. When the expansion fails, `Prefer: handling` decides what happens (#3466); a Bundle search entry follows the Bundle request's `Prefer: handling` (before #3466 it was always lenient). Under `Prefer: handling=strict` the search fails with an OperationOutcome instead of running without the filter: `400 Bad Request` (issue code `invalid`) when the terminology server answers `404` (it does not know the ValueSet) or another `4xx` such as `400` or `410`; `422 Unprocessable Entity` (issue code `processing`) when it answers `422` or reports `too-costly` (HTS does so above `HTS_MAX_EXPANSION_SIZE`, default 3500, and also answers `422` for, for example, a circular ValueSet reference); `501 Not Implemented` when it answers `501`; and `503 Service Unavailable` (issue code `transient`, with `Retry-After`) when it cannot be reached, answers `401`, `403`, `429` or another `5xx`, or answers something that is not an expansion. A redirect from the terminology server to another scheme, host or port is not followed, and its `3xx` is handled like a `5xx` answer (#3639). The error names the parameter as the client wrote it (for example `subject.gender:in`); it does not echo the terminology server's answer or connection details. Under lenient handling (the default) the parameter is dropped and the searchset carries one `search.mode = outcome` entry (severity `warning`, code `incomplete`) naming each dropped parameter as written and why, so a client can tell the result is wider than it asked for. That entry is on the first page only: the `self` and `next` links leave the dropped parameter out, so later pages are the wider search without the warning. It is not added to a `_summary=count` answer, which has no entries, so a client that counts and must not over-count should send `handling=strict`. Once the terminology server is found unreachable in a request, the request's remaining terminology parameters are dropped without calling it again. An expansion with no codes (an empty `contains`, or an `expansion` without `contains`) is not a failure: the parameter then matches nothing. `:not-in` is not implemented and is answered `501 Not Implemented`, as is every terminology modifier when `HFS_TERMINOLOGY_SERVER` is unset.

A `DELETE [type]/[id]` of a resource that never existed, or that is already deleted, is a successful no-op (#2523): `204 No Content`, or `200 OK` with an informational OperationOutcome (`severity` `information`, `code` `informational`, saying nothing was deleted) when the request sends `Prefer: return=OperationOutcome` — the answer a conditional `DELETE [type]?criteria` that matches nothing already gives. FHIR R4, R4B and R5 ([http.html#delete](https://hl7.org/fhir/R4/http.html#delete)) say a server should answer `200` or `204` "if the resource does not exist at all", and that deleting a resource that is already deleted "has no effect". Nothing is written for it — no history version, no tombstone, no `lastUpdated` change — and no subscription notice is sent; the AuditEvent records a successful delete of the addressed `Type/id`. A batch or transaction `DELETE` entry answers the same `204`, and the rest of the transaction commits. This holds on every storage backend, S3 included (S3 refuses transaction Bundles outright, so there it covers the plain delete and batch entries). With `If-Match` (or a Bundle entry's `ifMatch`) an absent or deleted resource is still `412 Precondition Failed`, and a read of a deleted resource is still `410 Gone`. Until #2523 the answer was `404 Not Found` (`410 Gone` on S3 for an already-deleted id), and a transaction entry failed the whole Bundle with `400`: a client that read the `404` as "it was not there" now gets `204`, or `200` with the OperationOutcome above.

The same URLs in a batch or transaction `GET` entry are answered like the direct requests (#2380): a vread entry carries the requested version (or is a `404` / `410` entry), and a history entry carries the `history` Bundle, with the parameters, refusals and links above and the Bundle request's `Prefer: handling`; `_format` in an entry URL is ignored. In a transaction they run after the writes, as search entries do: a refused or malformed parameter fails the whole transaction before anything is written, while a missing or deleted version is that entry's own error.

All `$export` kick-offs require `Prefer: respond-async` and return `202 Accepted`
with a `Content-Location` status URL. See [Bulk Data Export](#bulk-data-export)
for configuration; the storage-layer job/output internals are documented in the
[helios-persistence README](../persistence/README.md).

`Patient/$export` and `Group/[id]/$export` decide compartment membership from
the spec `CompartmentDefinition`, the same table `GET /Patient/[id]/*` and
`$everything` use, so the three agree on what belongs to a patient: a resource
joins through any of its type's compartment parameters (`Observation.performer`,
`AllergyIntolerance.recorder`, `Patient.link`, …), not only `subject`/`patient`.

### Administrative Operations

`$purge` and `$reindex` are **not** part of the FHIR specification. Both are
gated on their own operation scope — `system/purge` and `system/reindex` — and
**not** on ordinary resource scopes, following the `system/bulk-submit`
precedent. A token that may soft-delete a Patient must not thereby be able to
destroy it irrecoverably, and a token that may write a resource must not be able
to rebuild the whole tenant's search index. As with `system/bulk-submit`, a
`system/*` wildcard also grants them, but only when it carries the permission
bit the operation implies: `d` for `$purge`, `u` for `$reindex`, `c` for
`$bulk-submit`. A read-only `system/*.rs` grants none of them.

Polling and cancelling a reindex job need the same scope as starting one:
`GET` and `DELETE` on `/$reindex-status/[job_id]` answer `403` to a token
without `system/reindex` (or a `system/*` wildcard carrying `u`), a read-only
`system/*.rs` included. A client that polls must hold the scope that started
the job.

**`$purge`** permanently deletes a resource and all of its versions. This is not
the FHIR `delete` interaction: an ordinary `DELETE` is a *soft* delete that
writes a tombstone version, keeps the resource in `_history`, and answers reads
with `410 Gone`. `$purge` removes the bytes, which is what erasure requirements
(GDPR Article 17 and similar) actually need. It is irreversible.

- `AuditEvent` can **never** be purged, whatever scope the caller holds. A caller
  who can erase the audit trail can erase the evidence of their own actions.
- On a composite deployment the purge targets the *composite*, so it reaches the
  Elasticsearch secondary too — a resource purged only from the primary would
  remain searchable, with its full content, in the index. Secondaries are purged
  first; if any of them fails the primary is left untouched and the operation
  reports `500` with a failure `AuditEvent` (outcome `8`) naming the backend, so
  the purge stays retryable rather than destroying the system of record while
  leaving a searchable copy behind.
- On a SQLite primary, an instance `$purge` and a type `$purge` erase to the
  same standard as a tenant purge (`DELETE /admin/tenants/{id}?purge=true`):
  SQLite's `secure_delete` and the FTS5 `secure-delete` option are on for the
  purge, so the deleted rows and full-text entries are overwritten with zeros,
  and the write-ahead log is folded back and truncated after the commit
  (#3821). The checkpoint waits up to 5 seconds for other readers and writers.
  If it cannot finish, the purge still answers `200`, a `warn` is logged, and
  the purged rows stay in the `-wal` file until the next checkpoint.

**`$reindex`** rebuilds the search index from the stored resources, which is
needed after a `SearchParameter` is added or changed — existing resources were
indexed under the old definition and will not match the new one until they are
re-extracted. Kick-off returns `202 Accepted` with a job id; the rebuild runs in
the background and is polled via `/$reindex-status/[job_id]`.

- It writes to **every** search index in the deployment, including the
  Elasticsearch secondary. Rebuilding only the primary on a deployment where
  Elasticsearch serves search would rebuild an index nothing queries.
- Job state is held **in memory on the node that accepted the kick-off**, so
  `/$reindex-status/[job_id]` returns `404` from any other node. In a multi-node
  deployment, poll the node you kicked off against.
- Terminal status is retained for up to **24 hours**, subject to a limit of the
  **most recent 1024 statuses** whose tasks have exited. Expiration is swept once
  per minute. Under high job volume, the count limit can evict a status earlier;
  an evicted status returns `404`. Tasks still executing, including cancellation
  in progress, are protected. Cancellation channels are released when tasks exit.
- A resource a search index rejects does not fail the job: it is counted in
  `errorCount`, stays stored and readable by id, and is listed as an `error`
  parameter (`resourceType`, `resourceId`, `message`, `retryable`) for the first
  100 failures, with `errorsOmitted` counting the rest. `retryable` is `true`
  when the index was unavailable, timed out or pushed back, and `false` when it
  rejected the document itself — for Elasticsearch, a resource over
  `HFS_ELASTICSEARCH_NESTED_OBJECTS_LIMIT` (#1050) — which a rerun cannot fix.
  A job that fails as a whole also carries `errorMessage`.
- `startedAt` and `completedAt` (`valueDateTime`) appear once the job has
  started and ended; their difference is how long the rebuild took. The same
  applies to the automatic rebuild after a deferred-indexing `$bulk-submit`.
- The `s3` backend standalone has no search index of any kind, so `$reindex`
  there returns `501`. Every other backend and composite supports it.
- On standalone PostgreSQL, `$reindex` rewrites the index in groups of up to
  128 resources with up to `W` groups in flight, where `W` is the smaller of
  the effective `HFS_BULK_SUBMIT_FILE_CONCURRENCY` and the pool's
  `max_connections` (at least 1; the default configuration stays serial at
  `W = 1`). There is no separate reindex-concurrency setting. Each group
  holds the same transaction-scoped write locks ordinary writes take, so a
  group touching a resource under write waits for it (and vice versa) while
  disjoint resources keep flowing. Composite deployments, including
  PostgreSQL plus Elasticsearch, keep the previous serial scheduling.
  Before enabling a value above 1 across multiple nodes, set file concurrency
  to 1 fleet-wide and upgrade every PostgreSQL writer sharing the database,
  including serial and composite nodes. Restore the desired value only after
  all writers use the advisory-lock protocol. Older builds and direct SQL
  maintenance do not acquire these locks.
- On standalone PostgreSQL, a transaction Bundle takes those same locks
  instead of locking the whole tenant (#1637): the tenant gate shared, plus
  one lock for each resource it addresses by id (`PUT`, `PATCH`, `DELETE` or
  `GET` of `Type/id`), so Bundles that touch different resources run at the
  same time. A `POST` whose id the server assigns needs no lock. The
  transaction is pinned to `READ COMMITTED`, whatever
  `default_transaction_isolation` the server or role sets. A conditional create
  (`ifNoneExist`) that finds no match first takes a lock on its criteria and
  searches again, so two Bundles with the same criteria create one resource.
  When another Bundle holds that lock, the Bundle waits for it to finish
  without taking the lock and searches again, and takes the lock only if it
  still finds nothing (#1747): Bundles that all need a resource one of them is
  creating carry on together once it commits, instead of one after another.
  A Bundle that took the lock still keeps it until it commits, even when its
  search then finds a match, and when the Bundle holding the lock rolls back,
  the Bundles waiting on it take the lock one after another, as before.
  A Bundle that writes a `SearchParameter`, addresses an entry by search
  criteria (`PUT`, `PATCH` or `DELETE` of `Type?query`), names more than 128
  distinct ids or carries more than 128 conditional creates still takes the
  whole tenant exclusively.

  The criteria lock does not make an `ifNoneExist` search exclusive of every
  writer, as the exclusive gate did for Bundles. A concurrent writer that does
  not take the criteria lock can create a matching resource, or turn one into
  a match, while the Bundle's search runs, and the Bundle then creates a
  duplicate. That covers a plain `POST` or `PUT` in another Bundle, and a
  single-resource create, update or `PATCH` through the CRUD API. It is the
  same class of race as two Bundles whose criteria differ but match the same
  resource (`identifier=...` against `name=...`), which the lock also leaves
  open, and as the one that existed before #1487 took any lock. A resource the
  search matched can also be deleted by a concurrent Bundle before this one
  commits.

  Only a lock wait that PostgreSQL ends answers `503` with `Retry-After`: a
  deadlock victim, `lock_timeout`, `HFS_PG_STATEMENT_TIMEOUT_MS` expiring while
  the Bundle waits for the tenant gate, a resource key or a criteria lock, or
  the server's lock table being full (SQLSTATE `53200`, see
  `max_locks_per_transaction`). A planned Bundle holds at most one gate lock,
  128 resource keys and 128 criteria locks, so 257 advisory locks, and each
  takes a slot in that table. A statement timeout on any other statement of a
  Bundle, such as a search-index or full-text write, is not a lock wait: it
  fails the transaction as it did before the lock plan and is not a `503`.
- The same applies after a **server upgrade that adds a parameter to the
  built-in set**, not just after an operator edits one. Resources written
  before the upgrade were extracted under the old definitions and have no index
  rows for the new parameter, so it matches nothing on that older data until a
  `$reindex` runs. Three current cases: `_source` (`meta.source`), which no
  version of the server indexed before [#523]; `_language`
  (`Resource.language`) on R5/R6; and the `ViewDefinition` SearchParameters
  from the SQL-on-FHIR IG (`url`, `name`, `status`, `date`, `context`, …)
  added in [#570] — `ViewDefinition` resources created before that upgrade are
  not searchable by those parameters until `POST /ViewDefinition/$reindex` (or
  a system-wide `$reindex`) runs. None of these return an error on stale
  data — they simply under-match, which is the failure mode a reindex exists
  to clear.

[#523]: https://github.com/HeliosSoftware/hfs/issues/523
[#570]: https://github.com/HeliosSoftware/hfs/issues/570

Both operations emit BALP `AuditEvent`s — purge on completion or failure,
reindex at start and at its terminal state (complete / cancel / fail, outcome
`0` / `4` / `8`) — each attributed to the requesting principal.

### `Patient/$everything`

`GET|POST /Patient/{id}/$everything` and `GET|POST /Patient/$everything`.

Returns a `searchset` Bundle with the Patient, every resource in the
patient's compartment (membership from the spec `CompartmentDefinition`, the
same table `GET /Patient/{id}/*` uses), and the supporting resources those
reference (Practitioner, Organization, Location, Medication, …) as
`search.mode = include`.

Parameters: `start`, `end` (clinical dates, applied to each member type's
clinical date search parameter), `_since` (`meta.lastUpdated`), `_type`
(comma-separated, repeatable), `_count`, `_cursor` (server-issued). Without
`_count` the whole result is returned in one bundle up to
`HFS_EVERYTHING_MAX_UNPAGED`, after which it is paged. Paging is forward-only.

When the bearer token carries a SMART `patient` launch context (the claim named
by `HFS_AUTH_PATIENT_CLAIM`, default `patient`, as a bare `<id>` or
`Patient/<id>`), type-level `Patient/$everything` answers for that patient alone,
exactly as `Patient/<id>/$everything` does: a missing patient is 404, a deleted
one 410, and next links stay on the type-level URL. Without the claim, or with a
value of any other form (ignored, logged at debug), every patient the caller can
see is walked. Narrowing applies whatever the token's scope context; the
instance-level operation is unchanged.

The authorization boundary is the scope context (#1618): when the token's
grant rests on a `patient/` scope, `Patient/{id}/$everything` for any other
patient is `403`, and a token whose `patient` claim is missing or unusable is
refused rather than widened. A `user/` or `system/` grant is not confined, and
for it an unusable `patient` value still falls back to walking every patient.
See [Patient scopes in the auth README](../auth/README.md#patient-scopes).

Within that boundary the result is narrowed per resource type, as SMART grants
are: the walk searches only the compartment member types the token may search
and resolves only the supporting resource types it may read. A `user/Patient.rs
user/Observation.rs` token gets the patient, its observations and nothing else,
and the bundle carries an `information` OperationOutcome entry naming the
omitted types. An explicit `_type` naming a member type the token may not
search is `403`. Wildcard grants (`patient/*.rs`, `user/*.rs`, `system/*.rs`)
are not narrowed. A `patient/` grant covers only the launch patient's
compartment, so a token that pairs `user/Patient.rs` with `patient/` grants
gets another patient's `$everything` without the types those grants cover.

Supported on every backend that supports search (SQLite, PostgreSQL,
MongoDB, Elasticsearch, and composites); S3 standalone returns 501, and its
`/metadata` does not list Patient `everything` (#3015).

## Configuration

The server is configured via environment variables:

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_SERVER_PORT` | 8080 | Server port |
| `HFS_SERVER_HOST` | 127.0.0.1 | Host to bind. With authentication off (`HFS_AUTH_ENABLED`), any other address than loopback is logged as a warning at startup: any peer that can reach the listener can read and write every tenant's resources |
| `HFS_LOG_LEVEL` | info | Log level |
| `HFS_MAX_BODY_SIZE` | 134217728 | Max request body (bytes; applies to the decompressed body for compressed requests). 128 MiB covers the largest per-patient Synthea Bundle (#1662); lower it on small hosts. Large bundles take minutes to process, so raise `HFS_REQUEST_TIMEOUT` too |
| `HFS_LARGE_BUNDLE_CONCURRENCY` | `2` on SQLite, off elsewhere | Most Bundle requests with bodies of 8 MiB or more parsed and executed at once; further ones queue (#2020). A SQLite setting: unset, the gate is on (2) only when the primary backend is SQLite, where it stops write-lock timeouts under concurrent large imports; other backends handle that concurrency well, so it stays off there unless set. `0` disables it. The permit is taken after the body is buffered, so it bounds parse-and-execute memory, not the buffered bodies themselves, and time spent queued counts toward `HFS_REQUEST_TIMEOUT` — queued Bundles can time out without running if that is set tightly. |
| `HFS_REQUEST_TIMEOUT` | 30 | Request timeout (seconds). For most requests it bounds the handler. A `$sql-run` (ViewDefinition subject) that streams its body (ndjson, parquet, arrow, json, csv or fhir) is bounded as a whole: a body that is not complete this long after the request started is ended as an aborted chunked transfer, and the statement behind it is stopped (#3778). Use `$sql-export` for results that take longer. A streamed `$sql-run` body is also ended, the same way, when the client takes nothing of it for this long, so a reader that stalls does not keep a pooled storage connection. A client that disconnects stops the statement at once. A client that reads steadily but slowly is ended as well, because the limit is on how long the server waits to hand over the next part of the body: measured on loopback at the default, a reader at 30 kB/s was ended and one at 60 kB/s was not. Raise this value for slow consumers |
| `HFS_DASHBOARD_RECONCILE_SECS` | 30 | Seconds between dashboard count reconcile passes (whole seconds, > 0; `0` or non-numeric fails startup) |
| `HFS_DASHBOARD_REFRESH_SECS` | 5 | Seconds between refreshes of a Home dashboard whose figures are moving (whole seconds, > 0, <= `HFS_DASHBOARD_IDLE_REFRESH_SECS`) |
| `HFS_DASHBOARD_IDLE_REFRESH_SECS` | 10 | Seconds between watch ticks of a Home dashboard whose figures are settled (whole seconds, > 0, >= `HFS_DASHBOARD_REFRESH_SECS`) |
| `HFS_BATCH_MAX_CONCURRENCY` | 16 | Ceiling on concurrent entries within one `batch` Bundle (see below) |
| `HFS_EVERYTHING_MAX_UNPAGED` | 10000 | Ceiling on `match` entries for an unpaged `Patient/$everything`; when reached the response is paged and carries a `next` link. |
| `HFS_ENABLE_CORS` | true | Enable CORS |
| `HFS_DEFAULT_TENANT` | default | Default tenant ID |
| `HFS_DATABASE_URL` | - | Database connection string |
| `HFS_TENANT_ROUTING_MODE` | header_only | Tenant routing mode |
| `HFS_TENANT_STRICT_VALIDATION` | false | Error on tenant mismatch |
| `HFS_TENANT_REQUIRE_PROVISIONED` | false | Reject (`404`) a request for a tenant that was not provisioned through the admin API (backends that keep a tenant registry). While this and authentication are both off, a caller chooses its tenant, so per-tenant caps do not bound it: only the shared `HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS`, `HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS` and `HFS_EXPORT_MAX_JOBS_ANONYMOUS` budgets do, and startup logs a warning saying so |
| `HFS_AUTH_TENANT_CLAIM` | tenant_id | JWT claim carrying the tenant id (read by `helios-auth`) |
| `HFS_AUTH_REQUIRE_TENANT_CLAIM` | false | Never serve a token without the tenant claim from the default tenant: a user token is refused `401`; a token whose scopes are all `system/` scopes keeps the cross-tenant admin API and is refused `403` on tenant-scoped routes (read by `helios-auth`) |

### Batch entry concurrency

Entries of a `batch` Bundle execute concurrently, bounded by whatever the
storage backend declares it tolerates (`ResourceStorage::bulk_write_concurrency`)
capped by `HFS_BATCH_MAX_CONCURRENCY`. The setting is a **ceiling**: it can
lower a backend's declared tolerance but never raise it, because only the
backend knows what its connection pool absorbs. A composite reports its
primary's value, raised to at least 8 when search is synced synchronously
(each write then waits on the secondary, and those waits overlap). Raise throughput by raising the
backend's own limit — pool size, for instance — not this one.

The bound exists so a large bundle finishes inside `HFS_REQUEST_TIMEOUT`. At a
bound of 1 the wall clock is the *sum* of every entry's storage round trips, so
against a latency-bound backend a few hundred entries will exceed the timeout
and the client receives a 408 with no body — while the entries that already
committed stay committed.

Points worth knowing before raising it:

- **It multiplies per concurrent request.** Twenty simultaneous batches at a
  bound of 16 put 320 storage operations in flight. This is a per-request bound,
  not a server-wide budget.
- **Entries are not ordered relative to one another.** FHIR states that a server
  may process batch entries in any order, and at a bound above 1 it does. Two
  entries writing the same id, or an entry reading what another entry in the
  same bundle writes, resolve by timing. Put ordered work in a `transaction`, or
  in separate requests. Timing decides *which* entry wins, never whether an
  `ifMatch` is honoured: two entries that carry the same `ifMatch` for one id
  write once (#2527). The other answers `409 Conflict` if it was checked before
  the winner wrote, or `412` if it was checked after (always the case at a bound
  of 1, as on SQLite).
- **Response entries stay positional** regardless: response entry *i* always
  answers request entry *i*.
- **A bundle that writes a `StructureDefinition` drops to sequential**
  automatically, because later entries validate against profiles earlier entries
  register.
- **Auditing amplifies with it.** Per-entry audit events are emitted as the
  entries complete, so a database or S3 audit sink sees the same event count
  compressed into a much shorter window.

### HTTP Compression

Request bodies sent with `Content-Encoding: gzip` (also `deflate`, `br`,
`zstd`) are decompressed transparently before parsing; unsupported encodings
are rejected with `415 Unsupported Media Type`. Responses are compressed when
the client advertises support via `Accept-Encoding`, with `Content-Encoding`
and `Vary: Accept-Encoding` set accordingly.

### Bulk Data Export

The `$export` subsystem is configured via `HFS_BULK_EXPORT_*` environment
variables. Job state reuses the same storage backend that holds FHIR resources
(SQLite or PostgreSQL) — there is no separate job-store connection to configure.
Bulk export is available on the `sqlite`, `postgres`, `sqlite-elasticsearch`, and
`postgres-elasticsearch` backends.

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_BULK_EXPORT_ENABLED` | `true` | Master switch — when `false`, all `$export` endpoints return `501` and `/metadata` lists none of them. |
| `HFS_BULK_EXPORT_OUTPUT_BACKEND` | `local-fs` | Output store: `local-fs` or `s3`. |
| `HFS_BULK_EXPORT_OUTPUT_DIR` | `${HFS_DATA_DIR}/exports` | Local-FS output root. Job directories and output files created under it are owner-only (`0700` / `0600`) on Unix. With `OUTPUT_BACKEND=s3`, parts not yet uploaded are buffered in `export-s3-scratch` under it; that directory is emptied at startup and removed on a graceful shutdown, so each running instance needs its own (#3196). If it cannot be created, a private temporary directory is used, which a crash leaves behind. |
| `HFS_BULK_EXPORT_S3_BUCKET` | *(none)* | S3 bucket — required when `OUTPUT_BACKEND=s3`. |
| `HFS_BULK_EXPORT_S3_ENDPOINT` | *(AWS)* | S3-compatible endpoint URL (e.g. MinIO). |
| `HFS_BULK_EXPORT_S3_FORCE_PATH_STYLE` | `false` | Path-style addressing for S3-compatible providers. Forced on when `HFS_BULK_EXPORT_S3_ENDPOINT` is set. |
| `HFS_BULK_EXPORT_S3_REGION` | *(falls back to `HFS_S3_REGION`, then AWS chain)* | AWS region override for export output. |
| `HFS_BULK_EXPORT_REQUIRES_ACCESS_TOKEN` | `auto` | Manifest posture: `auto` / `true` / `false`. **`false` is invalid with `local-fs`** (no pre-signed URLs). |
| `HFS_BULK_EXPORT_FILE_URL_TTL` | `3600` | Pre-signed download-URL lifetime, seconds. |
| `HFS_BULK_EXPORT_OUTPUT_TTL` | `86400` | Output retention after job completion, seconds. |
| `HFS_BULK_EXPORT_WORKER_CONCURRENCY` | `2` | In-process worker pool size. |
| `HFS_BULK_EXPORT_DISABLE_LOCAL_WORKER` | `false` | Disable in-pod workers (use a separate exporter deployment). |
| `HFS_BULK_EXPORT_MAX_CONCURRENT_PER_TENANT` | `4` | Per-tenant active-job cap (kick-off returns `429` if exceeded). |
| `HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS` | `16` | Server-wide active-job cap, counted across all tenants, applied to a kick-off without an authenticated principal (must be ≥ 1; kick-off returns `429` if exceeded). With authentication off the tenant is whatever the caller names, so the per-tenant cap alone does not bound one caller. With authentication off and `HFS_TENANT_REQUIRE_PROVISIONED=false`, startup logs a warning that this shared budget is the only bound on such callers. |
| `HFS_BULK_EXPORT_MAX_ATTEMPTS` | `3` | How many times one job may be claimed before it is failed as abandoned. A run that meets a transient storage failure (an error answered with `503`) leaves its lease to lapse; the next claim restarts the export from scratch and spends one of these. A transient failure on the last attempt fails the job with `export failed: storage temporarily unavailable; retry the export` (#2384). |
| `HFS_BULK_EXPORT_BATCH_SIZE` | `1000` | Resources per export batch. |
| `HFS_BULK_EXPORT_LEASE_DURATION` | `60` | Initial lease length, seconds. Must be greater than the heartbeat interval. |
| `HFS_WORKER_SHUTDOWN_TIMEOUT` | `20` | Seconds a graceful shutdown waits for the bulk export and submit workers to stop and release their leases (#1531). A released export is claimable by another instance at once, without spending one of its `HFS_BULK_EXPORT_MAX_ATTEMPTS`, and restarts from scratch. Past the deadline, leases lapse after the lease duration as before. |
| `HFS_BULK_EXPORT_HEARTBEAT_INTERVAL` | `20` | Lease-keeper renewal cadence, seconds. A background task renews the lease at this cadence for the whole run, so long batches do not let it expire. Must be less than the lease duration. |
| `HFS_BULK_EXPORT_CLEANUP_INTERVAL` | `300` | Cleanup-task scan interval, seconds. Each pass drains every expired submission in batches. |
| `HFS_BULK_EXPORT_SINCE_NEWLY_ADDED` | `include` | Group-export `_since` toggle: `include` or `exclude`. |

A runnable multi-instance stack (HFS + PostgreSQL + MinIO + Keycloak) is provided
as a compose example in [`docker/bulk-export/`](../../docker/bulk-export/README.md).

On a MongoDB or S3 primary, export job state is not in the primary: it is in a
SQLite file local to each HFS instance (`bulk_export.db` in
`HFS_BULK_EXPORT_OUTPUT_DIR`, else in `HFS_DATA_DIR`, else in `./data/exports`).
With more than one instance, an export job exists only on the instance that
accepted the kick-off: a status poll or cancel that reaches another instance
answers `404`, and a tenant purge removes the tenant's export jobs only on the
instance that handles it (#3179). Run a single instance on these primaries, or
use a PostgreSQL primary, where export job state is shared. With bulk export
enabled, the server logs a warning about this at startup.

Under a `patient/` scope (#1618) only `Patient/$export` is available, pinned to
the token's launch patient: a `patient` parameter naming anyone else is `403`,
as are system-level `/$export`, `Group/{id}/$export` and a `_type` outside the
Patient compartment. See [Patient scopes in the auth
README](../auth/README.md#patient-scopes).

### Bulk Data Submit

HFS implements the HL7 FHIR Bulk Data Access **Submit** operation
([`submit.html`](https://build.fhir.org/ig/HL7/bulk-data/en/submit.html)) in the
**Data Consumer** role: a Data Provider `POST`s `$bulk-submit` referencing a Bulk
Export Manifest, HFS asynchronously fetches the manifest and NDJSON files, ingests
them, and exposes results through a status manifest.

- **Endpoints**: `POST /$bulk-submit` (kick-off, `200`), `POST /$bulk-submit-status`
  (`202` + `Content-Location`), `GET`/`DELETE /bulk-submit-status/{poll_token}`
  (poll / cancel), and `GET /bulk-submit-file/{poll_token}/{part}` (HFS-hosted
  status artifacts). See the [API Endpoints](#api-endpoints) table.
- **Scope**: every surface requires the `system/bulk-submit` SMART scope when auth is
  enabled; status, cancel and file surfaces, and a kick-off or status kick-off that
  names an existing submission, also enforce submission ownership.
- **Submitter binding**: with `HFS_BULK_SUBMIT_SUBMITTERS` set, a kick-off or status
  kick-off may name only a submitter Identifier mapped to its client; see
  [Binding submitters to clients](#binding-submitters-to-clients).
- **Provider clients**: with `HFS_BULK_SUBMIT_PROVIDER_CLIENTS` set, HFS uses its
  outbound identity at a listed Data Provider location only for the clients listed
  for it; see [Restricting providers to clients](#restricting-providers-to-clients).
- **Poll pacing**: an in-progress poll advertises `Retry-After`
  (`HFS_BULK_SUBMIT_RETRY_AFTER`). While the submission is still pre-ingest — queued,
  reading the remote manifest, sizing or downloading files — the shorter
  `HFS_BULK_SUBMIT_PRE_INGEST_RETRY_AFTER` is advertised instead, so those short-lived
  phase reports are actually observed; it is clamped to the ingest cadence and to the
  poll rate limit. A client that ignores it and hammers the poll URL
  is throttled with `429` plus a `Retry-After` pointing at the end of the rate window
  (`HFS_BULK_SUBMIT_POLL_RATE_LIMIT` / `_POLL_RATE_WINDOW`). Buckets are per client
  (principal, else peer address, an IPv6 peer by its /64 network per
  `HFS_RATE_LIMIT_IPV6_PREFIX` and, at `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR` (16) times
  the limit, by its /48 per `HFS_RATE_LIMIT_IPV6_WIDE_PREFIX`; behind a reverse proxy
  listed in `HFS_TRUSTED_PROXIES`, the client address it reports in `X-Forwarded-For`)
  per poll token. A poll that answers `404` (a token
  that resolves to nothing, or to a submission the client may not see) also spends
  one of the client's `HFS_BULK_SUBMIT_POLL_RATE_LIMIT` misses per window, shared by
  all its tokens and checked before the lookup, so inventing tokens earns a `429`
  instead of a fresh bucket and a database read each time. Cancel
  (`DELETE /bulk-submit-status/{poll_token}`) and artifact download
  (`GET /bulk-submit-file/{poll_token}/{part}`) take the same token and spend the same
  misses: a `404` for the token on either route counts, and once the budget is spent
  they answer `429` before the lookup too. An unknown `{part}` of a submission the
  client may read is not a miss. A caller with neither a
  principal nor a peer address is not billed for misses. Each limiter holds at most
  100,000 buckets; a new key past that is refused with `429` for a window.
- **Backends**: available on `sqlite`, `postgres`, and their `-elasticsearch`
  composites; other backends return `501`. Job state reuses the FHIR-resource
  backend — no separate job store to configure.
- **Status manifest**: emits `output[]`, `outcome[]`, and `deleted[]` arrays (each
  entry carries `url`, `count`, and `fileSize`), plus `requiresAccessToken`,
  `transactionTime`, and `link[]`.
- **Status pagination**: entries are split across pages of
  `HFS_BULK_SUBMIT_MANIFEST_PAGE_SIZE` (default `1000`); when more remain, `link[]`
  carries one `{"relation": "next", "url": ".../bulk-submit-status/{token}?page=N"}`
  entry and every other manifest field repeats identically on each page. Pages are
  fetched from the same status URL with `?page=N` (1-based); an out-of-range page is
  `404` and a malformed one `400`. Set the page size to `0` to disable pagination.
- **Incomplete files fail the manifest**: a body that breaks mid-stream is resumed
  with `Range: bytes=<n>-` and `If-Range`, at most 3 times with 1/2/4 s backoff, and
  each break is logged at `WARN` with its full error chain. A file that still cannot
  be read to its end, or cannot be fetched at all, publishes the manifest as `failed`
  rather than `completed`; the batches committed before the break stay stored and
  the receipts and `error` artifact are still published. Per-entry errors stay
  partial success. Input URLs are redacted (query, fragment, credentials) in every
  error message, artifact and log line.
- **`fileRequestHeader`**: sent on the manifest, size-probe and file requests, after
  the headers HFS sets, so a provider credential (`Authorization`) wins. A header
  that routes the request or frames the transfer is refused with `400` on the
  kick-off: `Host`, `Range`, `If-Range`, `Accept-Encoding`, `Content-Length`,
  `Transfer-Encoding`, `Connection`, `TE`, `Trailer`, `Upgrade`, `Keep-Alive`,
  `Proxy-*`, `Forwarded`, `X-Forwarded`, `X-Forwarded-*`, `X-Host`,
  `X-Original-Host`, `X-Original-Forwarded-For`, `X-Real-IP`, `X-Client-IP`,
  `True-Client-IP`, `X-Cluster-Client-IP`, `CF-Connecting-IP`,
  `Fastly-Client-IP`, `X-Envoy-*`, `X-Original-URL`, `X-Rewrite-URL`,
  `X-Original-Method`, `X-HTTP-Method-Override`, `X-HTTP-Method` and
  `X-Method-Override`. `_` in a name is read as `-`. The trusted-provider check
  judges the URL, and `Host` or a forwarding or rewrite header would otherwise
  pick the backend, path or method that answers on an origin that trusts it. The
  list names the spellings in common use and is not complete: a provider behind
  a proxy that trusts another header has to strip it there.
- **Resume after a lease reclaim**: every backend records each output file the
  worker walked to its end, and the run that reclaims the manifest skips those
  files; the file that was in flight resumes past the lines its committed batches
  charged on SQLite, PostgreSQL and MongoDB, and is re-walked from the top on S3
  (#1610). A file whose stream was cut short is never recorded as completed.
- **Replays and status polls**: manifest counters are kept per file, so a re-walked
  file counts its entries once, and the submission summary is read from those
  counters rather than by scanning every receipt, so a status poll costs the same at
  any import size. `HFS_BULK_SUBMIT_SKIP_UNCHANGED` makes a replay write no new
  versions.
- **Index during ingest**: on an `-elasticsearch` composite,
  `HFS_BULK_SUBMIT_DEFER_INDEXING=false` indexes each batch right after it commits,
  through bounded writer queues, and drains them before writing receipts, so a
  `success` receipt is searchable when the manifest ends. A rejected or timed-out
  batch is marked unindexed and only its types are reindexed. Measured on 228,580
  Synthea resources: search complete at 225 s, against a deferred rebuild that gave up
  at 995 s with 2,500 resources unindexed.

Configured via `HFS_BULK_SUBMIT_*` environment variables:

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_BULK_SUBMIT_ENABLED` | `true` | Master switch — when `false`, all `$bulk-submit` endpoints return `501`. |
| `HFS_BULK_SUBMIT_OUTPUT_BACKEND` | `local-fs` | Status-artifact store: `local-fs` or `s3`. |
| `HFS_BULK_SUBMIT_OUTPUT_DIR` | `${HFS_DATA_DIR}/submit` | Local-FS artifact root. Job directories and artifact files created under it are owner-only (`0700` / `0600`) on Unix. With `OUTPUT_BACKEND=s3`, artifacts not yet uploaded are buffered in `submit-s3-scratch` under it; that directory is emptied at startup and removed on a graceful shutdown, so each running instance needs its own (#3196). If it cannot be created, a private temporary directory is used, which a crash leaves behind. |
| `HFS_BULK_SUBMIT_S3_BUCKET` | *(none)* | S3 bucket — required when `OUTPUT_BACKEND=s3`. |
| `HFS_BULK_SUBMIT_S3_ENDPOINT` | *(AWS)* | S3-compatible endpoint URL (e.g. MinIO). Blank is treated as unset. |
| `HFS_BULK_SUBMIT_S3_FORCE_PATH_STYLE` | `false` | Path-style addressing for S3-compatible providers; forced on when `HFS_BULK_SUBMIT_S3_ENDPOINT` is set. |
| `HFS_BULK_SUBMIT_S3_REGION` | *(falls back to `HFS_S3_REGION`, then AWS chain)* | AWS region override for submit artifacts. |
| `HFS_BULK_SUBMIT_REQUIRES_ACCESS_TOKEN` | `auto` | Manifest posture: `auto` / `true` / `false`. **`false` is invalid with `local-fs`.** |
| `HFS_BULK_SUBMIT_FILE_URL_TTL` | `3600` | Pre-signed artifact-URL lifetime, seconds. |
| `HFS_BULK_SUBMIT_OUTPUT_TTL` | `86400` | Retention, seconds after a submission's last activity. An aborted submission older than this, or a completed one with no pending or processing manifest, is purged whole (output files, manifests, receipts, change records); an idle `in-progress` one with no pending work is aborted first and purged one TTL later; any submission with pending or processing manifests is never purged, so an import may run longer than the TTL. Neither is one, aborted or not, while a manifest of it still owes its search-index rebuild. A purged `submissionId` can be reused by a new kickoff. |
| `HFS_BULK_SUBMIT_RETRY_AFTER` | `120` | `Retry-After` (seconds) advertised on an in-progress status poll once ingestion has started. |
| `HFS_BULK_SUBMIT_PRE_INGEST_RETRY_AFTER` | `10` | `Retry-After` (seconds) advertised while the submission is pre-ingest (queued / reading manifest / sizing / downloading). Never above `RETRY_AFTER`, never below `POLL_RATE_WINDOW / POLL_RATE_LIMIT`. |
| `HFS_BULK_SUBMIT_MANIFEST_PAGE_SIZE` | `1000` | Max `output` + `outcome` + `deleted` entries per status-manifest page; further pages are chained by `link[]` `next`. `0` disables pagination. |
| `HFS_BULK_SUBMIT_POLL_RATE_LIMIT` | `10` | Status polls allowed per client, per submission, per rate window, and poll, cancel and file requests answering `404` for their token allowed per client across all tokens per window. `0` disables poll rate limiting. |
| `HFS_BULK_SUBMIT_POLL_RATE_WINDOW` | `60` | Sliding window for the poll rate limit, seconds. |
| `HFS_BULK_SUBMIT_WORKER_CONCURRENCY` | `2` | In-process submit-worker pool size. The same value bounds automatic deferred-reindex generations to `W` active jobs and `2W` resident tenants per `ReindexOperation`; there is no separate reindex-concurrency setting. |
| `HFS_BULK_SUBMIT_FILE_CONCURRENCY` | `1` | How many of a single manifest's files one worker ingests at once (fan-out). **SQLite always runs at `1` regardless of the configured value** because it serialises writers; a higher fan-out queues batch writes behind one lock until they outlast `busy_timeout` and abort the import (#942). On standalone PostgreSQL, an effective value above `1` runs admitted output files in independent Tokio tasks. Existing standalone PostgreSQL deployments configured above `1` change scheduling on upgrade. Setting `1` restores inline scheduling and also reduces concurrency to one; there is no switch that keeps inline scheduling above `1`. Every other mode, including PostgreSQL plus Elasticsearch, keeps inline scheduling at its current effective concurrency. |
| `HFS_BULK_SUBMIT_BATCH_WRITERS` | `4` | How many batches of one output file are written concurrently. The next batch is always parsed while the current one writes; above `1`, up to this many batches are in flight on PostgreSQL (capped at half of `HFS_PG_MAX_CONNECTIONS`), MongoDB and S3, while the file watermark and manifest counters (and PostgreSQL's `COMMIT`) still advance in file order, so receipts, resume after a crash, rollback and cancellation keep their semantics. **SQLite always writes one batch at a time.** Forced to `1` for a manifest whose `max_errors` / `continue_on_error = false` can stop a file mid-way. On PostgreSQL every in-flight batch holds a pooled connection, so keep `HFS_BULK_SUBMIT_FILE_CONCURRENCY × HFS_BULK_SUBMIT_BATCH_WRITERS` well below the pool size. Measured on the 72k mix: PostgreSQL deferred ingest 7.0 s → 2.5 s (4) / 2.05 s (8), MongoDB inline 31.2 s → 10.4 s (4) / 7.7 s (8), S3 89 s → 37 s (4). |
| `HFS_BULK_SUBMIT_DISABLE_LOCAL_WORKER` | `false` | Disable in-pod workers. |
| `HFS_BULK_SUBMIT_MAX_CONCURRENT_PER_TENANT` | `4` | Per-tenant active-submission cap (kick-off returns `429` if exceeded). |
| `HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS` | `16` | Server-wide active-submission cap, counted across all tenants, applied to a kick-off without an authenticated principal (must be ≥ 1; kick-off returns `429` if exceeded). With authentication off the tenant is whatever the caller names, so the per-tenant cap alone does not bound one caller. With authentication off and `HFS_TENANT_REQUIRE_PROVISIONED=false`, startup logs a warning that this shared budget is the only bound on such callers. |
| `HFS_BULK_SUBMIT_MAX_QUEUED_MANIFESTS_PER_SUBMISSION` | `16` | Manifests one submission may have queued (`pending` or `processing`) at a time (must be ≥ 1). A kick-off that would add one more returns `429` with `Retry-After` and changes nothing; the same kick-off is accepted once a queued manifest finishes. A manifest the kick-off replaces with `replacesManifestUrl` is not counted. A submission holds one place under the two caps above however many manifests it carries, so this is what bounds the work one open submission can queue. |
| `HFS_BULK_SUBMIT_BATCH_SIZE` | `1000` | Resources per ingestion batch, one database transaction each. Was `100` before #945. Honoured by the worker since #1127 (before, every run used `100` whatever this said). An older measurement (index-during-ingest on, before the Elasticsearch recipe below) found `1000` slower than `100`. The recipe below, measured later on the same 133,527-resource slice, uses `1000` as part of a combined setting and was the better combination; batch size alone was not isolated again. |
| `HFS_BULK_SUBMIT_MAX_LINE_BYTES` | `134217728` | Longest line of an NDJSON input file the ingest buffers before parsing it (bytes). A longer line is rejected like a malformed one, its bytes are discarded up to the next newline, and the file continues or aborts under the `max_errors` rules, so one provider-served line can never take more than this much memory in the server process. The default is the REST API body ceiling, so a submitted resource may be as large as one the API accepts. |
| `HFS_BULK_SUBMIT_FETCH_READ_TIMEOUT` | `60` | Seconds the input-file fetcher waits for the next bytes before treating the body as broken and resuming it with `Range`. Connecting is capped at 10 s. |
| `HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT` | `600` | Wall-clock budget, in seconds, for downloading one JWE-encrypted input file, which is buffered whole before it can be decrypted. Past it the file fails and is not fetched again. Unencrypted files stream and are bounded by the read timeout and the resume limit instead. Must be `> 0`. |
| `HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET` | `1800` | Wall-clock budget, in seconds, one run of a manifest may spend on input files that could not be fetched, added up across its `output` and `deleted` files. A file that could not be opened is charged the time the open took; a file that opened and then failed mid-stream (a stalled or dropped connection) is charged the whole time from the start of its fetch to the failure. A JWE-encrypted file is downloaded whole as part of opening it, so each one that runs out of `HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT` is charged its full time. The time a file waited for `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES` is not charged: it was spent queued behind other files, not fetching this one. Once the sum reaches the budget the files not yet started are not fetched: each is recorded as a failed file whose error names this setting, and the manifest ends `failed`. Files read to their end are never charged, however large or slow. Must be `> 0`. |
| `HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC` | `1024` | Floor, in bytes per second as received on the wire, on the average rate of a streamed (unencrypted) input file. The read timeout only bounds idle time and the resume limit only counts failures, so neither ends a body that keeps arriving a little at a time; a file whose origin averages below this floor over a window (next row) fails with an error naming this setting and is not fetched again, and the worker moves on. Only time spent waiting on the origin counts, so a slow database does not fail a fast origin. `0` sets no floor. The floor bounds the rate, not the time: an origin sending just above it, with a body that never ends or a manifest of many such files, still holds a worker for as long as it likes. `HFS_BULK_SUBMIT_MAX_MANIFEST_SECS` bounds that time. |
| `HFS_BULK_SUBMIT_MIN_STREAM_WINDOW` | `120` | Seconds spent waiting on the origin over which `HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC` is averaged. Each window is judged on its own, so a fast start buys no credit for a later crawl. Must be `> 0`. |
| `HFS_BULK_SUBMIT_MANIFEST_FETCH_TIMEOUT` | `600` | Wall-clock budget, in seconds, for fetching one remote Bulk Export manifest. The read timeout above only bounds idle time, so a body that keeps producing bytes never trips it; past this budget the manifest fails with a fetch error and the worker moves on to the next claim. The claim itself prefers tenants holding no live lease, so one tenant cannot take every worker while another tenant waits. |
| `HFS_BULK_SUBMIT_SIZING_TIMEOUT` | `60` | Wall-clock budget, in seconds, for sizing a manifest's output files (one `HEAD` each) before the ingest. Sizing only feeds the progress percentage, and a slow answer to a `HEAD` is not an error, so nothing else bounds the phase. Past this budget the worker stops sizing, logs a warning naming this setting, and ingests; the manifest does not fail, and its byte total is learned file by file, so the percentage may be missing or move backwards until every file has been opened. Must be `> 0`. |
| `HFS_BULK_SUBMIT_MAX_ATTEMPTS` | `3` | Claims one manifest may use in a row without making progress. A run that crashes the worker, hangs, or loses its lease leaves the manifest to be claimed again; the claim past this cap fails it, with an error artifact saying it was abandoned after N attempts when the output store accepts that write, instead of running it again. A graceful-shutdown release gives its claim back, so rolling restarts do not count. A run that walks an input file to its end, or commits entries beyond the lines an earlier run of that file reached, clears the count, so only consecutive runs that advance nothing reach the cap (on the S3 backend only a finished file counts as progress). Must be at least 1. |
| `HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES` | `67108864` (64 MiB) | Ceiling, in decoded bytes, on a Bulk Export manifest the worker fetches; the manifest is read whole, and a body that passes the ceiling fails the manifest as soon as it does. |
| `HFS_BULK_SUBMIT_MAX_MANIFEST_FILES` | `10000` | Most files one manifest may list, `output` and `deleted` together. A manifest listing more fails with one error naming this setting, before any of its files is sized or fetched. Each file that fails or is skipped writes its own error artifact, status-manifest `error` entry and progress update, so this is also the most of each that one run of a manifest can cause, whatever the submitter sends. Must be at least 1. |
| `HFS_BULK_SUBMIT_MAX_MANIFEST_SECS` | unset (no ceiling) | Wall-clock ceiling, in seconds, on one run of a manifest, counted from the moment a worker starts the run (the manifest fetch and the sizing included). Opt-in: unset, a run may take as long as its files take, so a large healthy import is never stopped. Set, it is the longest an origin can hold a worker, whatever its rate. Past it the request in flight is stopped: a file being read fails like one that could not be read to its end, after the batches already read from it are written. The files not yet started are not fetched: each is recorded as a failed file whose error names this setting, and the manifest ends `failed`. It is not run again, since a second run would meet the same ceiling. Resources already stored stay stored, and the search sync, receipts and error artifacts are still written afterwards, which the ceiling does not bound. Choose a value above the longest import you expect. Must be `> 0` when set. |
| `HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES` | `1073741824` (1 GiB) | Ceiling, in decoded bytes, on a JWE-encrypted input file, which is buffered whole (the authentication tag trails the ciphertext). Unencrypted NDJSON streams and has no ceiling. Memory per file is about 3.6 times its size; the budget below bounds the total. |
| `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES` | `0` (four times the ceiling above: 4 GiB) | Memory, in bytes, that the JWE-encrypted input files in flight may hold together across every worker of the process; size the pod from this. A file is held in memory about 3.6 times over while it is downloaded and decrypted (the compact body, the decoded ciphertext and the plaintext at once), so it is charged four times its declared length before its body is read. A body of undeclared length (a `gzip` or chunked transfer) is charged four times what has arrived, 64 KiB of body at a time as it is read, so a slow body holds what it has received and not the budget (#3541); a payload that may inflate (a `zip` JWE, the JSON serialization) is charged four times the ceiling above once it is downloaded. Once decrypted a file keeps the size of its plaintext until it has been read. A file whose charge is not free drops its response, waits for the others holding nothing, whatever `HFS_BULK_SUBMIT_WORKER_CONCURRENCY` and `HFS_BULK_SUBMIT_FILE_CONCURRENCY` say, and is requested again once it holds the charge; a body of undeclared length that cannot grow by a step gives back what it holds, drops what it has read, and waits for the charge of a file at the ceiling. Under contention a file is therefore requested twice, or three times when both waits fall on one file, which a Data Provider serving single-use file URLs would refuse. Must be `0` or at least four times the ceiling above, so that one file at the ceiling fits; lower the ceiling to lower the budget. |
| `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT` | `600` | Seconds one JWE-encrypted input file may wait for the budget above, all its waits together. Past it the file fails with an error naming this setting and is not fetched again, so its worker is not held for as long as other files keep the budget. The default is the download budget of one file (`HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT`), so a file queued behind one download is not failed by it. The wait is not charged to `HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET`. Must be `> 0`. |
| `HFS_BULK_SUBMIT_SKIP_UNCHANGED` | `false` | SQLite and PostgreSQL: leave a stored resource untouched when the submitted one is identical apart from `meta.versionId`/`meta.lastUpdated`, so replaying a manifest writes no new versions. |
| `HFS_BULK_SUBMIT_RECEIPT_MODE` | `all` | PostgreSQL: which per-entry receipts a submission stores in `bulk_entry_results` (`all` or `errors_only`; the parser also accepts `errors-only` and any letter case). `all` (the default) stores one for every entry, as before. `errors_only` (opt-in) stores one only for an entry that did not succeed (`validation-error`, `processing-error`, `skipped`) or that carries an `OperationOutcome`: entry counts are derived from `bulk_manifests.total_entries` minus stored non-success receipts, an error receipt is deleted when a retry of its line succeeds (probed once at stream start; stale-error cleanup may be skipped if a concurrent worker writes an error receipt after that probe under lease overlap), secondary-index rejections record synthetic error receipts for unmatched entries, and the deferred reindex falls back to type- and time-scoping. What it gives up is the record of which resources succeeded, so the status manifest's `output` files list none of them. Refused at startup on an Elasticsearch composite with `HFS_BULK_SUBMIT_DEFER_INDEXING=true` and no automatic reindex hook (whose post-ingest sync reads stored success receipts). Do not switch modes in the middle of an active manifest (mixing modes leaves a partial receipt ledger). The other primaries ignore the setting. |
| `HFS_BULK_SUBMIT_RECORD_CHANGES` | `true` | PostgreSQL records creates and updates for rollback. With `false`, the first batch creates `bulk_submissions_untracked_changes` if needed. Batches mark submissions there instead of recording changes. Readers configured with `false` reject marked submissions with `InvalidState` (conflict). Default readers do not check the marker. Use the same setting across instances and keep it until the affected submissions expire. |
| `HFS_BULK_SUBMIT_CHUNKED_PURGE` | `false` | PostgreSQL expires a submission with one atomic cascading delete by default. With `true`, it commits a `purging` status, then deletes changes and receipts in keyset-guided batches of up to 10,000 rows serialized per chunk by a 56-bit tagged transaction-scoped `pg_try_advisory_xact_lock` paired with a parent-status recheck and non-blocking `FOR UPDATE SKIP LOCKED` on claim and final parent deletion (no session lock held across transactions; lock contention only skips until the next sweep without losing work). Concurrent child `UPDATE`s (such as resource purges clearing `previous_content`) retry the chunk instead of exiting early; rows concurrently inserted behind an already-advanced cursor (e.g., direct SQL or zombie ingest) are still removed by the parent `ON DELETE CASCADE` with no orphans. Direct SQL readers can see intermediate states while it is enabled. PG14: before `ANALYZE` runs on `bulk_entry_results`, the planner may pick `idx_bulk_entry_results_outcome` + `Sort` (`O(N)` per chunk) when `bulk_entry_results_pkey` is taller; PG15+ and analyzed tables stay on `bulk_entry_results_pkey`. Use the same setting on every instance. **Rollout caveat:** before disabling `HFS_BULK_SUBMIT_CHUNKED_PURGE`, let the expiry sweep finish all interrupted `purging` rows — default sweeps ignore `purging` rows and default rollback methods have no parent-status check to detect partial logs. |
| `HFS_BULK_SUBMIT_SKIP_NULL_PURGE_UPDATES` | `false` | PostgreSQL resource and type purges can skip updating change rows whose prior content is already NULL. This also skips the corresponding row locks and row triggers. |
| `HFS_BULK_SUBMIT_INDEX_QUEUE` | `16` | Committed batches each index-during-ingest writer may hold queued. |
| `HFS_BULK_SUBMIT_INDEX_CONCURRENCY` | `4` | Index-during-ingest writer tasks; a resource always goes to the same writer, so its versions are indexed in order. |
| `HFS_BULK_SUBMIT_INDEX_COALESCE` | `4` | Queued batches one writer merges into a single write to the secondary. Raising it to `16` measured 34 % slower. |
| `HFS_BULK_SUBMIT_INDEX_MAX_WAIT` | `30` | Seconds the ingest waits for room in a writer queue while the secondary accepts no write at all, and the longest one write may take. As long as writes keep completing the ingest waits, so a slow secondary slows it down; past the limit the batch is marked unindexed and repaired by the deferred reindex, so a stalled secondary never blocks the ingest. |
| `HFS_BULK_SUBMIT_INDEX_PAGE_BYTES` | `33554432` | Most bytes of resource content one write to the secondary carries; a larger coalesced page goes out in several writes, each within its own `HFS_BULK_SUBMIT_INDEX_MAX_WAIT`. `0` = unbounded. Measured (#939): 4 × 1,000 Provenance (~100 KB each) made one 400 MB page that timed out although Elasticsearch applied it. |
| `HFS_BULK_SUBMIT_INDEX_QUEUE_BYTES` | `67108864` | Most bytes of resource content each index-during-ingest writer holds, queued and being written, before the ingest waits for it; it bounds memory where `HFS_BULK_SUBMIT_INDEX_QUEUE` only counts batches. `0` = unbounded (#1640). |
| `HFS_BULK_SUBMIT_INDEX_IN_FLIGHT_BYTES` | `33554432` | Most bytes of resource content all writers together have in writes to the secondary at once; it also caps `HFS_BULK_SUBMIT_INDEX_PAGE_BYTES`. A write's `HFS_BULK_SUBMIT_INDEX_MAX_WAIT` starts when it has its share. `0` = unbounded (#1640). |
| `HFS_BULK_SUBMIT_S3_INGEST_CONCURRENCY` | `64` | S3 only: entries one batch writes at once (serial when the batch repeats an id or `maxErrors` is set). Was `8`; on single-node MinIO 71,704 resources took 87–91 s at `8` and 36–40 s at `64`. Raise it against AWS S3, which is latency-bound. |
| `HFS_BULK_SUBMIT_DEFER_INDEXING` | `true`; `false` on Elasticsearch composites | Bulk fast-load (#903), the default where the primary owns search. On `*-elasticsearch` modes the default is `false` (index each committed batch into Elasticsearch during the ingest, #1749): the primary extracts nothing there either way, so deferring only moved the whole Elasticsearch write after the ingest as a single-stream rebuild (measured 73 s against 9.8 s on the 72k mix on pg-es). Fast-load itself: ingest without search-index/FTS writes, then rebuild them after each manifest. Compatible automatic requests for one tenant share one active generation and one pending type set (#1087), so manifest overlap does not start concurrent full-type scans. The coordination is process-local and does not include explicit `$reindex`. If the server stops before a rebuild finishes, the next start runs it again (#1125) and continues from its last checkpoint (#4342) on SQLite, PostgreSQL and MongoDB job stores; on S3 it needs a manual `$reindex`. See [`crates/hfs/tests/bulk_submit/REINDEX_COORDINATION_BENCHMARK.md`](../hfs/tests/bulk_submit/REINDEX_COORDINATION_BENCHMARK.md) for the exact lifecycle, limits, and PostgreSQL measurement protocol. Which value to run per backend: see [`$bulk-submit` indexing mode per storage backend](#bulk-submit-indexing-mode-per-storage-backend). Set `false` to close the post-publication window at the cost measured by `crates/hfs/tests/bulk_submit/run_defer_indexing_benchmark.sh`. On a composite with Elasticsearch, `false` selects index-during-ingest (#1127): each committed batch reaches the secondary through the `HFS_BULK_SUBMIT_INDEX_*` writers below, and the deferred reindex runs only for types with rejected entries. The former `HFS_BULK_SUBMIT_INDEX_DURING_INGEST` was folded into this switch (#1242); a server started with it set refuses to start and names the replacement. |
| `HFS_BULK_SUBMIT_LEASE_DURATION` | `60` | Initial manifest lease length, seconds. Must exceed the heartbeat interval. |
| `HFS_WORKER_SHUTDOWN_TIMEOUT` | `20` | Seconds a graceful shutdown waits for the bulk export and submit workers to stop and release their leases (#1531). A released manifest is claimable by another instance at once; the next run skips the output files this one walked to their end and re-walks only the rest (#1610), whose committed entries upsert idempotently. Past the deadline, leases lapse after the lease duration as before. |
| `HFS_BULK_SUBMIT_HEARTBEAT_INTERVAL` | `20` | Worker heartbeat cadence, seconds. |
| `HFS_BULK_SUBMIT_CLEANUP_INTERVAL` | `300` | Cleanup-task scan interval, seconds. Each pass drains every expired submission in batches. |
| `HFS_BULK_SUBMIT_CLIENT_ID` | *(none)* | OAuth `client_id` for fetching protected provider files. |
| `HFS_BULK_SUBMIT_PRIVATE_KEY` | *(none)* | PEM key for the `private_key_jwt` client assertion. With `ES384` its public half is published, unauthenticated, at `GET /.well-known/bulk-submit-jwks.json` (see below). |
| `HFS_BULK_SUBMIT_SIGNING_ALG` | `ES384` | Client-assertion signing algorithm: `ES384` or `RS384`. With `RS384` no key is published and assertions carry no `kid`. |
| `HFS_BULK_SUBMIT_OUTBOUND_SCOPE` | `system/*.rs` | Read scope requested for file-retrieval tokens (never `system/bulk-submit`). |
| `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` | *(none)* | Comma-separated entries naming the origins (`scheme://host[:port]`) trusted as Data Providers: a bare origin, or `provider=>destination1\|destination2`, the origin of a provider's token endpoint followed by the origins that may receive the tokens it issues. Unset, `$bulk-submit` fetches from any public origin the submitter names (see `HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS`), a file-retrieval token is sent only to the origin of the token endpoint that issued it, and the HTTP status, transport error or body detail (a manifest parse error, a failed decryption, a body above its ceiling) of a failed fetch stays in the server log rather than in the submitter's error artifact. A body that is not a JSON object with an `output` array is not a manifest and fails the manifest instead of completing it empty. Set, the `manifestUrl`, the `oauthMetadataUrl`, the token endpoint it names, every manifest output URL and every redirect must be at listed origins (a bare origin, or either side of a `=>` entry); the `oauthMetadataUrl`, each redirect of it and the token endpoint must be at a provider origin, that is a bare origin or the left of `=>`, so an origin named only as a destination is fetched from and receives the named provider's tokens but is never an authorization server (**behaviour change**: an origin on the right of `=>` that also serves metadata or a token endpoint must be listed bare as well); a file-retrieval token is sent only to the origin of the token endpoint that issued it and to the destinations named for that origin, never to another listed origin (**breaking change**: a bare list no longer lets one listed origin receive a token issued at another); a kick-off naming another origin is refused with `400`, and fetch failures then carry their detail. An entry with a path, query or fragment, or with `=>` and no destination, fails startup. The web UI's Import page presents the server's bulk-submit client assertion only to token endpoints at provider origins (not at an origin named only as a destination); unset, its backend-services authentication is refused. |
| `HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS` | `false` | With no `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` listed, lets `$bulk-submit` reach loopback, private, link-local, shared and reserved addresses. Off, a kick-off naming such an address literally is `400`, and a fetch whose host resolves only to such addresses fails. For local development and CI fixtures; list an internal provider's origin in `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` instead. No effect when that list is set. |
| `HFS_BULK_SUBMIT_PROVIDER_TENANTS` | *(none)* | Comma-separated `location=tenant1|tenant2` entries: the Data Provider locations each tenant may have HFS fetch from with its outbound client identity. A location is an origin (`scheme://host[:port]`), or an origin and a path prefix (`https://ehr.example/org-a`, matched by whole path segments) when several providers share one origin. The `oauthMetadataUrl`, the token endpoint it names, the `manifestUrl` and every manifest output URL must each be at a location mapped to the submission's tenant, so a provider whose authorization server and data are at different locations is listed under each, and a mapping to an authorization server that several providers share grants nothing at their data locations. With `HFS_BULK_SUBMIT_CLIENT_ID` and `HFS_BULK_SUBMIT_PRIVATE_KEY` set, a kick-off naming an `oauthMetadataUrl` is refused with `403` when that URL or the `manifestUrl` is not at a location mapped to its tenant, and the worker refuses the token request the same way for each URL it fetches. The mapping is checked for the URL a token is requested for, so a request that carries the token is not redirected within the host and port it was sent to: that manifest or file fails with an error naming the redirect, and a redirect to another host is followed without the token (#3733). Unset maps no provider, so every such kick-off is refused (**breaking change**, see below). Tokens are cached per tenant. An entry that is not `location=tenant`, or whose location has a query, a fragment, or a path with a percent-encoded slash or backslash, a `;` or `%25`, fails startup. No effect without outbound OAuth. |
| `HFS_BULK_SUBMIT_PROVIDER_CLIENTS` | *(none)* | Comma-separated `location=client1\|client2` entries: the Data Provider locations at which HFS uses its outbound client identity only for the listed authenticated clients (the access token's `sub`, byte for byte). A location is written as in `HFS_BULK_SUBMIT_PROVIDER_TENANTS`; when several listed locations cover a URL, the one with the longest path decides, and a location no entry covers is not restricted. Because an uncovered URL is open, a URL path is also matched as a lenient server might read it (percent-decoded, empty, dot and `;` segments resolved, any case), so `/org-%61` or `//ORG-A` is covered by `/org-a`. The list is server-wide and matches `sub` only, not the issuer. It narrows the tenant mapping, it does not replace it. With outbound OAuth configured, a kick-off naming an `oauthMetadataUrl` is refused with `403`, before anything is stored, when that URL or the `manifestUrl` is at a listed location that does not list its client; the worker checks the metadata URL, the token endpoint, the manifest and every output URL again against the submission's recorded owner (#3249). Unset restricts no location, as before. With authentication disabled there is no client, so a listed location admits no submission, and the server warns at startup; it also warns when outbound OAuth is not configured. A malformed entry fails startup. See [Restricting providers to clients](#restricting-providers-to-clients). |
| `HFS_BULK_SUBMIT_SUBMITTERS` | *(none)* | Comma-separated `client=system\|value` entries: the submitter Identifiers each authenticated client may use. The client is the access token's `sub`; list a client once per Identifier. Set, a `$bulk-submit` or `$bulk-submit-status` kick-off whose `submitter` the client is not mapped to is refused with `403` before any submission is looked up or created (#2701). Unset, any `system/bulk-submit` client may name any submitter, as before, and the server warns at startup when authentication is on. A malformed entry fails startup. No effect with authentication disabled. See [Binding submitters to clients](#binding-submitters-to-clients). |
| `HFS_BULK_SUBMIT_ALLOW_OUTBOUND_OAUTH_WITHOUT_AUTH` | `false` | Lets the outbound client identity be used while authentication is disabled (`HFS_AUTH_ENABLED`). Off, a server with `HFS_BULK_SUBMIT_CLIENT_ID` and `HFS_BULK_SUBMIT_PRIVATE_KEY` set and authentication disabled refuses to start (**breaking change**, see below): the tenant of a request is then whatever the caller sends, so `HFS_BULK_SUBMIT_PROVIDER_TENANTS` confines nothing. On, the server starts and logs a warning. For local development and CI only. No effect with authentication enabled or without outbound OAuth. |
| `HFS_BULK_SUBMIT_DECRYPTION_KEY` | *(none)* | P-256/P-384 private key(s) for `ECDH-ES*` JWE key management — PEM (PKCS#8/SEC1) or a JWK / JWK Set. |
| `HFS_BULK_SUBMIT_SECRETS_KEY` | *(none)* | Key material the server seals each manifest's stored `fileRequestHeader` values and `fileEncryptionKey` under (AES-256-GCM): any random secret of at least 32 characters, for example the output of `openssl rand -base64 32`. Set the same value on every instance and keep it across restarts. Unset, they are sealed under a key the process keeps in memory only, and the server warns the first time it stores one: a manifest that carries either and is unfinished at a restart, or is claimed by another instance, fails and must be submitted again (**behaviour change**). A value shorter than 32 characters fails startup. See [Stored fetch credentials](#stored-fetch-credentials). |

##### `$bulk-submit` indexing mode per storage backend

This is the single source of truth for which indexing mode to run; other documents point here. Deferred = ingest first, then one search-index rebuild. Inline = each committed batch is indexed while it is ingested. Every figure below is the seconds or ratio until all resources are searchable, on one slice of 133,527 resources, from single runs (except the cells that list two or three runs; run-to-run spread is large, e.g. 18-52 s for identical Elasticsearch settings).

| Backend | Mode | Settings | Measured |
|---|---|---|---|
| `sqlite` | deferred | `HFS_BULK_SUBMIT_DEFER_INDEXING=true` (the default). `HFS_BULK_SUBMIT_FILE_CONCURRENCY` has no effect: SQLite always ingests one file at a time | 26-27 % faster than inline |
| `postgres` | deferred | `HFS_BULK_SUBMIT_DEFER_INDEXING=true` (the default) | 26-27 % faster than inline |
| `mongodb` | deferred | `HFS_BULK_SUBMIT_DEFER_INDEXING=true` (the default) | a tie with inline |
| `sqlite` + Elasticsearch | inline | recipe below (`HFS_BULK_SUBMIT_FILE_CONCURRENCY` has no effect here either: the primary is SQLite) | 24.0 s and 18.0 s in two runs (defaults inline: ~80-82 s) |
| `postgres` + Elasticsearch | inline | recipe below | 24.1 s and 24.1 s in two runs (defaults inline: ~80-82 s); a 3.7x larger slice: 203.5 s, peak RSS 2.97 GB against 2.15 GB |
| `mongodb` + Elasticsearch | inline | recipe below | 32.2 s and 52.1 s in two runs (defaults inline: ~80-82 s) |

The Elasticsearch recipe (code defaults in parentheses; since #945 only `HFS_BULK_SUBMIT_FILE_CONCURRENCY` differs from them, the "defaults inline" figures above were measured with the former defaults):

```bash
HFS_BULK_SUBMIT_DEFER_INDEXING=false     # (false on *-elasticsearch modes, formerly true) index inline with the ingest
HFS_BULK_SUBMIT_FILE_CONCURRENCY=4       # (1)
HFS_BULK_SUBMIT_BATCH_SIZE=1000          # (1000, formerly 100)
HFS_ELASTICSEARCH_BULK_CONCURRENCY=4     # (4, formerly 1)
```

The measurements also kept `HFS_ELASTICSEARCH_WRITE_REFRESH=wait_for`, a 200 ms refresh interval (the CI benchmark's value at the time; it uses 50 ms since #2558), `HFS_ELASTICSEARCH_REINDEX_REFRESH=false` for the rebuild and 32-connection database pools; those are the benchmark's own settings, not part of the recipe.

What was measured and did **not** help: raising the Elasticsearch refresh interval from the 200 ms these measurements used to 1 s (about twice as slow with `HFS_ELASTICSEARCH_WRITE_REFRESH=wait_for`, about equal with `false`); a longer index queue with 8 index workers (unstable on `postgres` + Elasticsearch: 18, 132 and 64 s in three runs); and the earlier #941 recipe on `mongodb` + Elasticsearch (40 s). Deferred indexing also exists on Elasticsearch composites (`HFS_BULK_SUBMIT_DEFER_INDEXING=true`), but it is not recommended there. An earlier full-corpus measurement (18.96 M resources, #939) took 1 h 45 min inline against more than 7 h deferred. Leave `HFS_BULK_SUBMIT_INDEX_COALESCE`, `HFS_BULK_SUBMIT_INDEX_MAX_WAIT`, `HFS_BULK_SUBMIT_INDEX_PAGE_BYTES`, `HFS_BULK_SUBMIT_INDEX_QUEUE_BYTES` and `HFS_BULK_SUBMIT_INDEX_IN_FLIGHT_BYTES` at their defaults. Plan for about 11 GB of HFS memory while a file of large resources (~100 KB each) is ingested: before the sink was bounded in bytes (#1640), 6,000 Provenance (623 MB) followed by 18,000 smaller resources peaked at 18 GB in `bulk_submit_bench` on `sqlite` + Elasticsearch with 3,000 resources rejected; with the bounds, 11 GB and none.

Leave `HFS_ELASTICSEARCH_REFRESH_INTERVAL` at its `1s` code default (the benchmark sets a short interval, 50 ms since #2558 and 200 ms before, together with `HFS_ELASTICSEARCH_WRITE_REFRESH=wait_for` in synchronous mode; `1s` with `wait_for` was slower, 46-50 s against 24 s, and `1s` with `false` was about equal to the recipe; the recommendation stands: do not tune it for bulk submit). An earlier version of this block set it to `30s`, but the 1 h 45 min figure above came from a run that also carried other import fixes, so it was never isolated. Measured in isolation (#1749; `pg-es`, PostgreSQL 16, Elasticsearch 8.15.0, 8 CPU / 23 GB, 919,752 resources, 3 runs per value), the interval does not change the import time: `1s` 223 s, `5s` 220 s, `30s` 220 s on average (under 2 % apart, which is within run-to-run noise). It only lowers Elasticsearch's CPU (about 95 % at `1s`, about 40 % at `30s`). A long interval has a cost: with `HFS_ELASTICSEARCH_WRITE_REFRESH=wait_for` every interactive write waits for the next refresh, and the server itself takes about 200 s to start on an empty cluster at `30s`, against 10 s at `1s`, because seeding the search parameters waits for refreshes too. `-1` together with `wait_for` never became ready in 10 minutes (three runs). The measurement at the full 18.96 M-resource scale is still open on #1749. Resources the index rejects under load are marked unindexed and rebuilt one by one when the manifest completes. They are stored, so the completion manifest lists them in its `outcome` file as `warning`s (`incomplete`, "HFS starts a reindex that rebuilds its search index entries once the manifest completes; no manual $reindex is needed"), not as errors, and they are not counted in `failed_entries`; only a server without an automatic reindex reports them as `error`s asking for `POST /{type}/$reindex` (#1666). The warning points at `GET /$reindex-status/{job_id}` to follow that repair; the job id is in the `deferred reindex generation started` log line. Only if no such job started is a manual `POST /{type}/$reindex` needed. The log says `rebuilding search index entries for the resources the index rejected during ingest`, or `indexed every resource during ingest; no deferred reindex needed` when there were none.

For protected provider files (`requiresAccessToken`), HFS acquires a read-scoped
token via SMART Backend Services (`client_credentials` + `private_key_jwt`) when
`HFS_BULK_SUBMIT_CLIENT_ID` and `HFS_BULK_SUBMIT_PRIVATE_KEY` are set. An
authorization server metadata document or a token response over 1 MiB is not
read past that size: no token is obtained and the file fetch fails.

That token is obtained with HFS's own client identity, at a provider the
submitter names, and what it fetches is ingested into the submitter's tenant.
So HFS presents its identity at a provider only for the tenants the operator
mapped to it in `HFS_BULK_SUBMIT_PROVIDER_TENANTS`:

```bash
HFS_BULK_SUBMIT_PROVIDER_TENANTS="https://ehr.example.org=clinic-a|clinic-b,https://auth.lab.example=lab"
```

A kick-off whose `oauthMetadataUrl` is at a provider not mapped to the
request's tenant is refused with `403`; the OperationOutcome names the origin
and the entry to add. The worker checks again when it asks for a token, for the
metadata URL and for the token endpoint that the metadata names, so a
submission queued before the mapping changed is refused too, with a
manifest-level error. A token is cached per tenant, never shared between
tenants.

**Breaking change (outbound OAuth without authentication).** With
authentication disabled the tenant of a request is whatever the caller sends,
so any caller could kick off a submission for a mapped tenant, have HFS fetch
from that tenant's Data Providers with its client identity, and read the
result. A server with `HFS_BULK_SUBMIT_CLIENT_ID` and
`HFS_BULK_SUBMIT_PRIVATE_KEY` set and authentication disabled therefore
refuses to start, with an error naming the three ways out: enable
authentication, unset the outbound identity, or accept the exposure for local
development and CI:

```bash
HFS_BULK_SUBMIT_ALLOW_OUTBOUND_OAUTH_WITHOUT_AUTH=true
```

With the opt-in set the server starts and logs a warning.

The mapping covers where the data is fetched from as well as where the token is
obtained. An authorization server often issues tokens for more than one
provider, and the token it issues to HFS is good at all of them, so a tenant
mapped to the authorization server alone could otherwise name another tenant's
provider as its `manifestUrl`. The token is therefore attached only to a
request at a location mapped to the submission's tenant: the kick-off refuses a
`manifestUrl` elsewhere with `403` when it names an `oauthMetadataUrl`, and the
worker refuses the manifest and each output URL the same way. List the
authorization server and the data location of each provider:

```bash
# One authorization server, two providers on their own origins.
HFS_BULK_SUBMIT_PROVIDER_TENANTS="https://auth.example=clinic-a|clinic-b,https://a.data.example=clinic-a,https://b.data.example=clinic-b"
```

Providers that share one origin (a vendor-hosted EHR, the realms of one
identity provider) are told apart by a path prefix. A prefix matches whole path
segments (`/org-a` covers `/org-a/bulk/x.ndjson`, not `/org-a-2/...`), after
`.` and `..` segments are resolved. A URL is never below a prefix when its
path has any of these, because some servers read such a path as another one:

- a percent-encoded slash or backslash (`%2F`, `%5C`);
- a `;` in any segment. Servers that support path parameters remove
  `;name=value` first, so `/org-a/..;/org-b` becomes `/org-a/../org-b`;
- a percent-encoded percent sign (`%25`). A server or gateway that decodes
  twice reads `%252F` as `/`.

HFS refuses such a URL like any other URL outside the tenant's locations. This
includes harmless ones, for example a file URL that ends in
`;jsessionid=...` or a file name with an encoded `%`. The query string is not
part of the path, so `?a=1;b=2` and `?x=%252F` are accepted. An entry without
a path does not have this restriction: to fetch such URLs, map the whole
origin, which is only safe when every provider on it belongs to the listed
tenants.

```bash
HFS_BULK_SUBMIT_PROVIDER_TENANTS="https://ehr.example/oauth=clinic-a|clinic-b,https://ehr.example/org-a=clinic-a,https://ehr.example/org-b=clinic-b"
```

An entry without a path maps the whole origin: every path on it, and so every
provider hosted there, to the listed tenants.

**Behavior change (redirects of a request that carries the token, #3733).**
The mapping and `HFS_BULK_SUBMIT_PROVIDER_CLIENTS` are checked for the URL a
token is requested for. A provider could answer that URL with a redirect to
another path of the same host, and the token went with it. A manifest GET, size
probe or file GET that carries the token now follows no redirect within the
host and port it redirects from. The manifest or file fails with an error
naming the redirect; the size probe reports no size. A redirect to another
host (a presigned storage URL) is followed as before, without the token, and a
further redirect within that host is not followed. Requests without a token
follow redirects as before. A provider that redirects token-protected URLs
within its own host must list the final URLs in its manifest.

**Breaking change (data on another origin than the authorization server).**
A deployment whose provider serves its manifest or files from an origin that
was listed in `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` but not in
`HFS_BULK_SUBMIT_PROVIDER_TENANTS` must now add that origin to the mapping
with the tenants that pull from it. Until then a kick-off whose `manifestUrl`
is there is refused with `403`, and a file there fails with a manifest-level
error.

The mapping covers where the data is fetched from as well as where the token is
obtained. An authorization server often issues tokens for more than one
provider, and the token it issues to HFS is good at all of them, so a tenant
mapped to the authorization server alone could otherwise name another tenant's
provider as its `manifestUrl`. The token is therefore attached only to a
request at a location mapped to the submission's tenant: the kick-off refuses a
`manifestUrl` elsewhere with `403` when it names an `oauthMetadataUrl`, and the
worker refuses the manifest and each output URL the same way. List the
authorization server and the data location of each provider:

```bash
# One authorization server, two providers on their own origins.
HFS_BULK_SUBMIT_PROVIDER_TENANTS="https://auth.example=clinic-a|clinic-b,https://a.data.example=clinic-a,https://b.data.example=clinic-b"
```

Providers that share one origin (a vendor-hosted EHR, the realms of one
identity provider) are told apart by a path prefix. A prefix matches whole path
segments (`/org-a` covers `/org-a/bulk/x.ndjson`, not `/org-a-2/...`), after
`.` and `..` segments are resolved, and never a path with a percent-encoded
slash or backslash:

```bash
HFS_BULK_SUBMIT_PROVIDER_TENANTS="https://ehr.example/oauth=clinic-a|clinic-b,https://ehr.example/org-a=clinic-a,https://ehr.example/org-b=clinic-b"
```

An entry without a path maps the whole origin: every path on it, and so every
provider hosted there, to the listed tenants.

**Breaking change (data on another origin than the authorization server).**
A deployment whose provider serves its manifest or files from an origin that
was listed in `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` but not in
`HFS_BULK_SUBMIT_PROVIDER_TENANTS` must now add that origin to the mapping
with the tenants that pull from it. Until then a kick-off whose `manifestUrl`
is there is refused with `403`, and a file there fails with a manifest-level
error.

**Breaking change (outbound OAuth without a mapping).** Before this mapping
existed, a server with `HFS_BULK_SUBMIT_CLIENT_ID` and
`HFS_BULK_SUBMIT_PRIVATE_KEY` set used its identity at any provider for any
tenant. It now maps no provider until `HFS_BULK_SUBMIT_PROVIDER_TENANTS` is set:
every kick-off that names an `oauthMetadataUrl` is refused with `403`, and
the server logs a startup warning saying so. To upgrade, list each Data Provider
origin with the tenants that pull from it.

A server that does not use multi-tenancy has one tenant, the default one
(`HFS_DEFAULT_TENANT`, `default` unless set), so its providers are mapped to
that id:

```bash
HFS_BULK_SUBMIT_PROVIDER_TENANTS="https://ehr.example.org=default"
```

The `oauthMetadataUrl`, the `manifestUrl` and the file URLs all come from the
submitter, so the token never leaves for a host the submitter chose: it is
attached only to a request whose origin is the token endpoint's own, or one
that `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` names as a destination of that token
endpoint's origin, and which is at a location mapped to the tenant (above).
Any other request fails with a manifest-level error that names the entry to
add. A provider whose files live on a different host from
its authorization server (a separate FHIR server, a file host of its own) is
therefore listed with its destinations:

```bash
HFS_BULK_SUBMIT_TRUSTED_PROVIDERS="https://auth.a.example=>https://fhir.a.example|https://files.a.example,https://ehr.b.example"
```

A token issued at `auth.a.example` goes to `auth.a.example`,
`fhir.a.example` and `files.a.example`; a token issued at `ehr.b.example`
goes to `ehr.b.example` only. Neither provider's token is sent to the other's
origins, although all four are listed and may be fetched from. A bare origin
receives only the tokens of a token endpoint on that same origin.

An origin named only on the right of `=>` (`fhir.a.example` and
`files.a.example` above) is a file host. HFS fetches from it and sends it the
named provider's tokens, but does not accept it as an authorization server:
an `oauthMetadataUrl` there is refused at kick-off with `400`, the worker
reads no metadata from it (a redirect of the metadata GET included) and
presents no client assertion to a token endpoint there, and the web UI's
Import page signs no assertion for a token URL there. Only a provider origin,
one listed bare or on the left of `=>`, has those roles. To give a destination
both roles, list it bare as well:

```bash
HFS_BULK_SUBMIT_TRUSTED_PROVIDERS="https://auth.a.example=>https://fhir.a.example,https://fhir.a.example"
```

**Behaviour change (#3632).** Every listed origin, destinations included, used
to qualify as a metadata origin and token endpoint. A deployment whose `=>`
entry names as a destination an origin that also serves the provider's
metadata or token endpoint must now list that origin bare as well; until it
does, a kick-off with an `oauthMetadataUrl` there is refused with `400`, and a
token endpoint there fails the fetch with a manifest-level error.

**Breaking change.** A list of bare origins used to let a token issued at any
listed origin travel to every other one. A deployment whose provider serves
its files from another origin than its token endpoint must now name that
origin as a destination (`token-endpoint-origin=>file-origin`); until it does,
those fetches fail with a manifest-level error naming the entry to add.

Name as a destination only an origin the provider alone controls. Whoever can
serve content from a destination receives that provider's tokens, so never
name a shared, multi-customer origin such as path-style
`https://s3.amazonaws.com` or `https://storage.googleapis.com`, where anyone
can host a manifest. Presigned URLs carry their own credential and need no
bearer token: their host is no reason for a `=>` entry.

The same list confines the fetches themselves. With it set, HFS sends no
request, redirects included, to an origin that is not listed: a kick-off whose
`manifestUrl` or `oauthMetadataUrl` is elsewhere is refused with `400`, and a
manifest output URL elsewhere fails that file with a manifest-level error.
Without it, HFS fetches from any public origin the submitter names, but the
detail of a failed fetch then goes to the server log only: the HTTP status,
the transport error, a manifest that does not parse, a file that is not the
JWE its `fileEncryptionKey` promises, an unsupported `Content-Encoding`, or a
body above its byte ceiling. The submitter's error artifact says that the
fetch failed, not what the address answered, so `$bulk-submit` cannot be used
to map the network around HFS. Nor can it reach that network: without a list,
no request (the manifest, the metadata document, the token endpoint it names,
a file, or a redirect hop) goes to a loopback, private (RFC 1918 / RFC 4193,
and the deprecated IPv6 site-local `fec0::/10`),
link-local (cloud instance metadata included), shared (`100.64.0.0/10`) or
unspecified address, nor to the reserved and special-purpose ranges
(`0.0.0.0/8`, `192.0.0.0/24`, `198.18.0.0/15`, the IPv4 documentation ranges,
multicast, `240.0.0.0/4`, NAT64 `64:ff9b:1::/48`, IPv6 discard-only
`100::/64`, benchmarking `2001:2::/48`, the non-routable identifier ranges
`2001:10::/28`, `2001:20::/28` and `2001:30::/28`, the IPv6 documentation
ranges `2001:db8::/32` and `3fff::/20`, SRv6 SIDs `5f00::/16`, and every
other IPv6 address outside global unicast `2000::/3`, which is unallocated or
reserved space). An IPv6
address that carries an IPv4 address (IPv4-mapped, IPv4-compatible,
IPv4-translated `::ffff:0:0:0/96`, NAT64 `64:ff9b::/96`, 6to4, Teredo, or an
ISATAP interface identifier `0:5efe:a.b.c.d` / `200:5efe:a.b.c.d` under any
prefix) is judged by that IPv4 address. Outside `2000::/3` only the
IPv4-mapped, IPv4-compatible, IPv4-translated and NAT64 `64:ff9b::/96` forms
can pass, so a NAT64 address that carries a public IPv4 address stays
reachable. A URL whose host is such an address is refused before any
request, a kick-off naming one is `400`, and a host name is resolved through a
resolver that drops those addresses, so a name that points inward, or rebinds
to an inward address, has nothing to connect to. The submitter reads the same
error for such a name as for one that does not resolve; which name resolved
inward is in the server log. Set
`HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS=true` for local development and for
test fixtures or a Data Provider served from `127.0.0.1`; for a provider
inside your own network, list its origin instead.

When `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` is set, these requests go
through that proxy and the proxy resolves the host name. HFS then resolves the
name itself before each request, and before following a redirect to another
host, and refuses it when any address it resolves to is such an address: the
proxy, not HFS, picks the address it connects to, so a Data Provider whose
name carries both a public and a private record is refused behind a proxy. The
submitter reads the same error for that name as for any other failed fetch;
which name was refused is in the server log at `warn`. The name is checked
last, after the `fileEncryptionKey` is resolved and the access token is
obtained, so a request refused for its key or its token reads the same
whatever its host resolves to. A token may therefore be requested for a file
whose host is then refused; that token is not sent. HFS cannot check what
the proxy resolves: a name only the proxy can resolve, or one that answers
differently the second time, is the proxy's to refuse, and startup logs a
`warn` saying so. The proxy's own host may be on a private address.

HFS publishes the public half of that key at
`GET /.well-known/bulk-submit-jwks.json`, which needs no authentication. A
recipient's authorization server can register that URL as the client's
`jwks_uri`. Every assertion HFS signs, whether the bulk-submit consumer's or
the web UI Import page's, carries a `kid` header that is the key's
[RFC 7638](https://www.rfc-editor.org/rfc/rfc7638) thumbprint, so the server
can pick the matching key from the set. Two limits:

- With `HFS_BULK_SUBMIT_SIGNING_ALG=RS384` the key set is empty and assertions
  carry no `kid`: HFS does not derive an RSA public key (RUSTSEC-2023-0071). An
  RS384 deployment still registers its public key with the recipient out of
  band.
- One key is published, so there is no overlap window in which an old and a
  new key are both served.

#### Restricting providers to clients

`HFS_BULK_SUBMIT_PROVIDER_TENANTS` decides which tenants may have HFS use its
outbound identity at a provider, but every client of a mapped tenant that may
kick off `$bulk-submit` may then name every provider mapped to that tenant. In a
tenant with several Data Providers, provider A's client could name provider B's
`oauthMetadataUrl` and manifest, and what B releases to HFS would be ingested
under a submission A owns and can poll. `HFS_BULK_SUBMIT_PROVIDER_CLIENTS`
restricts a provider location to the clients allowed to use it (#3249):

```bash
HFS_BULK_SUBMIT_PROVIDER_TENANTS="https://ehr.example/oauth=clinic,https://ehr.example/org-a=clinic,https://ehr.example/org-b=clinic"
HFS_BULK_SUBMIT_PROVIDER_CLIENTS="https://ehr.example/org-a=org-a-client,https://ehr.example/org-b=org-b-client|org-b-backup"
```

- **Entries** are comma-separated `location=client1|client2`. The location is
  parsed and matched exactly like a `HFS_BULK_SUBMIT_PROVIDER_TENANTS` location:
  an origin, or an origin and a path prefix matched by whole path segments. A
  location listed twice admits the clients of both entries.
- **The client** is the access token's `sub`, compared byte for byte, as in
  `HFS_BULK_SUBMIT_SUBMITTERS` (see below for what `sub` holds on common
  authorization servers). It is also the identity recorded as the submission's
  owner.
- **Matching**: a URL at a listed location is admitted only for a client listed
  there. When several listed locations cover a URL (an origin and a path under
  it), the one with the longest path decides, so
  `https://ehr.example=ops,https://ehr.example/org-b=org-b-client` admits only
  `org-b-client` under `/org-b` and only `ops` elsewhere on the origin, an
  authorization server there included; give that server its own entry
  (`https://ehr.example/oauth=ops|org-b-client`) when both use it. A URL no
  entry covers is not restricted. The tenant mapping still applies to every
  URL.
- **Other spellings of a listed path** are matched too, because a URL no entry
  covers is open here (unlike the tenant mapping, where it is refused). The
  path is read each way a lenient server might read it: as written, and
  percent-decoded once, twice and so on, each time with backslashes as slashes,
  `;` parameters dropped, empty and dot segments resolved, and without regard
  to case. Each reading's most specific covering entry must list the client.
  So with `https://ehr.example/org-a=org-a-client`, `/ORG-A/`, `/org-%61/`,
  `//org-a/`, `/org-a;v=1/` and `/org-b%2F..%2Forg-a/` are all `/org-a` (#3249).
- **Scope of an entry**: the list is server-wide and matches `sub` only, not the
  token's issuer or tenant; a client listed at a location is listed in every
  tenant its token admits it to (the tenant mapping still decides which tenants
  may use the location). A `sub` containing `|` or `,` cannot be listed.
- **Kick-off**: with outbound OAuth configured, a kick-off that names an
  `oauthMetadataUrl` is refused with `403` when that URL or the `manifestUrl` is
  at a listed location that does not list the caller. The OperationOutcome names
  the location and the entry to add, never the clients already listed. The
  check runs before anything is stored.
- **Worker**: before it obtains or attaches a token, the worker checks the
  metadata URL, the token endpoint the metadata names, the manifest and each
  output URL against the owner recorded on the submission, so a submission
  queued before the setting changed is refused with a manifest-level error, and
  no client assertion is spent. A submission with no recorded owner matches no
  listed location.
- **Without authentication** there is no client: a listed location admits no
  kick-off and no submission, and the server warns at startup. It also warns
  when outbound OAuth is not configured, since the setting then has no effect.
- **Unset** (the default) restricts no location, as before. A malformed entry
  (no `=`, no client, or a location with a query, a fragment or a
  percent-encoded slash) fails startup.

#### Binding submitters to clients

A submission is keyed on the `submitter` Identifier and the `submissionId` in
the kick-off body, and the first client to kick off a key owns it. Both values
are chosen by the client, so without a binding a second `system/bulk-submit`
client of the same tenant can name a Data Provider's submitter and claim its
`submissionId` first; the real provider then gets `404` for its own key (#2701).
`HFS_BULK_SUBMIT_SUBMITTERS` maps each client to the submitter Identifiers it
may use:

```bash
HFS_BULK_SUBMIT_SUBMITTERS="ehr-client=http://ehr.example.org|ehr-1,ehr-client=http://ehr.example.org|ehr-2,lab-client=|lab"
```

- **Entries** are comma-separated `client=system|value`. A client that uses
  several submitters is listed once per Identifier. Whitespace around an entry,
  the client, the system or the value is ignored.
- **The client** is the access token's `sub` claim, compared byte for byte. It
  is the identity HFS records as the owner of the submissions it creates, so
  the client that may name a submitter is the one that owns its submissions.
  For a SMART Backend Services (`client_credentials`) token the `sub` is the
  client: on many authorization servers (Okta among them) it is the
  `client_id`, on Keycloak the
  client's service-account user id, on Microsoft Entra ID the service
  principal's object id. Read it from a token the client obtained. A token
  issued to a signed-in user (the web UI's Import page submitting to this
  server) carries the user's `sub`, so map that user.
- **The Identifier** is split at the first `|`: the system before it, the value
  after it, so a value may contain `|` but not `,`. A kick-off's `submitter`
  matches when its `system` and `value` are equal to the entry's, byte for byte
  (no URL normalisation, no case folding). `client=|value` matches a `submitter`
  with no `system`, or an empty one. There are no wildcards.
- **Enforcement**: a `$bulk-submit` or `$bulk-submit-status` kick-off whose
  client is not mapped to the `submitter` it names is refused with `403` and an
  OperationOutcome naming the client and the entry to add. The check runs
  before any submission is looked up or created, so a refused client cannot
  claim a key and learns nothing about whether it exists. It applies to every
  client, a system wildcard scope included. The poll, cancel and file URLs name
  no submitter; they stay limited to the submission's owner.
- **Unset** (the default), any `system/bulk-submit` client may name any
  submitter, as before, and with authentication enabled the server logs a
  warning at startup that submitters are not bound to clients. With
  authentication disabled there is no client to bind, so the setting has no
  effect, and the server warns if it is set.
- A malformed entry (no `=`, no client, no `|`, or no value) fails startup.

#### Encrypted submissions (`fileEncryptionKey`)

JWE decryption is built unconditionally — the old `bulk-submit-jwe` feature is a
deprecated no-op. When a submission carries a `fileEncryptionKey`, both the
manifest and every output/deleted file are decrypted by the
[`jwe`](src/jwe.rs) module (pure RustCrypto, no OpenSSL):

| Layer | Supported |
|-------|-----------|
| `alg` | `dir`, `A128KW`/`A192KW`/`A256KW`, `A128GCMKW`/`A192GCMKW`/`A256GCMKW`, `ECDH-ES`, `ECDH-ES+A128KW`/`+A192KW`/`+A256KW` |
| `enc` | `A128GCM`/`A192GCM`/`A256GCM`, `A128CBC-HS256`/`A192CBC-HS384`/`A256CBC-HS512` |
| Serialization | compact, flattened JSON, general JSON |
| Compression | `zip: "DEF"` |

Deliberately unsupported, each rejected with an error naming the reason:

- **`RSA-OAEP` / `RSA-OAEP-256`.** The only pure-Rust RSA implementation (the
  `rsa` crate) carries [RUSTSEC-2023-0071] — the Marvin Attack, key recovery
  through a decryption timing sidechannel — with no fixed release. Rather than
  take a knowingly vulnerable RSA implementation into a server that handles PHI,
  the RSA arms are refused; use the `ECDH-ES` family to deliver a
  content-encryption key asymmetrically. RSA private keys are likewise rejected
  by `HFS_BULK_SUBMIT_DECRYPTION_KEY` rather than silently ignored.
- **`RSA1_5`.** RFC 8017 §7.2 padding-oracle exposure; deprecated for JOSE by
  RFC 8725.
- **`PBES2-*`.** Password-based — the submit flow has no shared password.

Any other unknown `alg` or `enc` is rejected with the offending value in the
message.

[RUSTSEC-2023-0071]: https://rustsec.org/advisories/RUSTSEC-2023-0071

`fileEncryptionKey.value` is accepted as base64url key material, an `oct` JWK, or
— matching the spec's "JSON Web Encryption structure to deliver a Content
Encryption Key" — a JWE that wraps the CEK. That last form, and any file using
`ECDH-ES*` directly, needs a local P-256/P-384 private key in
`HFS_BULK_SUBMIT_DECRYPTION_KEY`; `dir` and the `A*KW` families work from the
provider-supplied symmetric key alone and need no configuration.

A file that arrives in cleartext despite a `fileEncryptionKey` is rejected. A
cleartext *manifest* is accepted with a warning, since manifests carry URLs
rather than PHI and providers commonly leave them unencrypted.

#### Stored fetch credentials

A kick-off's `fileRequestHeader` values (for example an `Authorization` bearer
for the Data Provider's file server) and its `fileEncryptionKey` (which may be
the raw content-encryption key of the submitted files) are kept with the
manifest until a worker has fetched it, possibly on another instance. On every
storage backend (SQLite, PostgreSQL, MongoDB, S3) they are:

- **Sealed at rest.** Each value is encrypted with AES-256-GCM under a key
  derived from `HFS_BULK_SUBMIT_SECRETS_KEY`, which is never written to the job
  store, and is bound to its tenant, submitter, submission and manifest: a
  sealed value copied onto another manifest does not open there. A read of the
  `bulk_manifests` table, collection or state objects no longer yields a
  provider's credentials or a file key.
- **Dropped when the manifest settles.** A manifest that completes, fails, is
  aborted or is replaced loses both values in the same write. On SQLite,
  PostgreSQL and MongoDB, startup also removes the values earlier releases
  left, in plain JSON, on manifests that had already finished. An S3 state
  object of a manifest that finished under an earlier release keeps them until
  the submission is purged (`HFS_BULK_SUBMIT_OUTPUT_TTL`).

Set `HFS_BULK_SUBMIT_SECRETS_KEY` to the same random value on every instance.
Without it each process seals under its own in-memory key: nothing is stored in
the clear, but a manifest carrying a header or a key that is still unfinished
when the process stops, or that another instance claims, cannot be opened. It
fails with "the file request headers or file encryption key stored for this
manifest can no longer be read by the server; submit the manifest again", and
the server log names the manifest. Changing the key has the same effect on the
manifests in flight at that moment. Manifests without either parameter are not
affected.

A manifest that was accepted by an earlier release and is still unfinished at
the upgrade keeps its plain-JSON values until it settles; the worker reads them
as before.

### SQL-on-FHIR Async Export

`$sql-run` requires every `patient` or `group` body entry to contain a nonblank
`valueReference.reference` or `valueString`, and trims that text. Identifier-only
or display-only references, empty values, and unsupported value fields return
`400` with an OperationOutcome naming the parameter. This applies to inline
resources, stored ViewDefinitions and Library subjects, and is shared with
`$sql-export`.

With authentication enabled, `$sql-run` and `$sql-export` need an unrestricted
search grant (one that does not rest on a `patient/` scope) on every resource
type the subject reads: a ViewDefinition's `resource`, and for a Library the
`resource` of each ViewDefinition it depends on. The `patient` and `group`
parameters read as well (#3482): a request that names a `patient` also needs
that grant on `Patient`, and one that names a `group` needs it on `Group` and
on `Patient`, for its members. Without it the request is `403` before the
named Patient or Group is looked up, so the answer is the same for an id that
exists and one that does not. A `$sql-run` over inline `resource` data reads
nothing from the server and is not checked.

SQLite, PostgreSQL and S3 stored-data SOF runners use `HFS_DEFAULT_FHIR_VERSION`
for cardinality and compartment metadata. Results on a server configured for
another version can change when earlier runs incorrectly used R4 metadata.
SQLite and PostgreSQL refuse computed iteration sources they cannot lower:
a direct ViewDefinition `$sql-run` returns `422` for a NUL literal in a nested
focus rather than executing an empty source. Non-path `forEach` sources remain
unsupported. A dependency compilation error in a SQL Query or SQL View subject
still surfaces as `500`, pending [#1864](https://github.com/HeliosSoftware/hfs/issues/1864).

A SQL Query or SQL View can depend on a `unionAll` ViewDefinition. Its dependency
table keeps one column per distinct name, using the first declaration's position
and type, and retains all branch rows including duplicates. SQL compilation
continues to require the same branch column order.

For HFS stored-data row order, collection cells and preview limits, see the
[stored-data ordering contract](../../book/src/ch06-sql-on-fhir.md#hfs-stored-data-ordering).

Separate from Bulk Data Export, the SQL-on-FHIR `$sql-export` and
`$sql-export` operations run asynchronously and write their tabular output
to a dedicated *export sink*, configured via `HFS_EXPORT_*`. The whole subsystem
is gated by `HFS_SOF_ENABLED` (which also enables `$sql-run`); when
enabled, the storage backend must provide an in-DB SOF runner (`sqlite` or
`postgres`).

A failed job's result URL (`GET [base]/export/{id}/result`) answers with the
failure's own status, the `4xx` that `$sql-run` gives for the request's own
fault (a documented limit, a subject the runner refuses) or `500` for a server
fault, and an `OperationOutcome`. A `4xx` keeps its specific `diagnostics`. A
`500`'s `diagnostics` are generic and name the job, whose underlying error is
in the server log. Either way, `issue[0].expression` carries the output name of
the subject that failed (for example `["patients_flat"]`), so a client can tell
which subject failed without parsing the message.

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_SOF_ENABLED` | `true` | Master switch for SQL-on-FHIR operations (`$sql-run`, `$sql-export`). When `false`, `/metadata` lists neither. |
| `HFS_SOF_SQLQUERY_MAX_ROWS` | `100000` | Maximum rows in a SQL Query's own result (`$sql-run`, `$sql-export`). Rows beyond it are silently dropped, not an error. |
| `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` | `1000000` | MongoDB and S3 only: maximum rows materialized per SQL Query dependency (a `depends-on` ViewDefinition or SQL View). There each dependency is materialized before the query's `WHERE` runs; one that produces more fails the request with a `422` naming it (narrow the view with its own `where`, or raise this limit). Not used on SQLite and PostgreSQL, which run the query inside the primary database and materialize nothing |
| `HFS_SOF_SQLQUERY_MAX_VDS` | `16` | Maximum nodes in a SQL Query's resolved dependency graph: every ViewDefinition and SQL View Library reached, not just the direct `depends-on` entries. Resolution stops with a `422` at the first node past this limit, before any further dependency is fetched. A Library may also declare at most 4 × this many `depends-on` entries (64 by default); one that declares more can still be created or updated, but the write resolves none of its dependencies and materializes no terminology table for it. |
| `HFS_SOF_SQLQUERY_TIMEOUT_SECS` | `30` | Timeout, seconds, for a SQL Query. On SQLite and PostgreSQL the query runs as one read-only statement in the primary database and this bounds it (on PostgreSQL as `SET LOCAL statement_timeout`, so `HFS_PG_STATEMENT_TIMEOUT_MS` does not cut it short; with `HFS_SOF_PG_DECORRELATE=true`, if a decorrelated rewrite fails with an eligible, settled SQL or data error, HFS rolls back a savepoint and retries the original SQL once within the remaining budget; timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running). On MongoDB and S3 it bounds each step: the query's own SQL, each SQL View's, and the materialization of each ViewDefinition it depends on; a `$sql-export` job there bounds each statement but not the read of a dependency as a whole. Exceeding it answers `504` with code `timeout` |
| `HFS_SOF_MULTITABLE_PREFILTER` | `false` | SQLite and PostgreSQL only, opt-in: extend selective `search_index` clinical code prefiltering (`code` / `vaccineCode`) to multi-table joins, CTEs, subqueries, `IN (...)` lists, and ViewDefinition `where` `or` disjunctions, raising the candidate cap from `2000` to `20000` (validating SQL before running any probe). Unset or `false`, only the default single-table / view-`where` equality path (cap `2000`) runs. Known limits when enabled: row order without `ORDER BY` may differ; depends on `search_index` completeness so a store written without `SearchParameter` definitions or upgraded with pre-existing non-string codes must be reindexed before enabling it; a row the prefilter excludes is never evaluated, so an expression error that only that row would raise (such as division by zero) does not occur (on the default path, whether it occurs already depends on the plan). |
| `HFS_SOF_PG_DECORRELATE` | `false` | PostgreSQL only, opt-in: when `true`, decorrelate eligible correlated `EXISTS` and scalar aggregate subqueries in full-mode (non-peek, non-export, non-sliced) SQL Query `SELECT` projections into hash-joinable CTEs. A rewrite can raise a data error the original would not; on an eligible, settled SQL or data error HFS logs a warning, rolls back a savepoint, and re-runs the original statement once within the same read-only transaction and remaining timeout (timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running), so results are unchanged but that query costs a retry. Without `ORDER BY`, rows can come back in a different order, so a different subset may appear under `HFS_SOF_SQLQUERY_MAX_ROWS`. Requires PostgreSQL's default `NAMEDATALEN = 64` (`max_identifier_length = 63`); servers compiled with a smaller `NAMEDATALEN` are unsupported. Unset or `false`, every SQL Query runs as written, with no rewrite and no savepoint. |
| `HFS_SOF_PG_SCALAR_FOREACH_FUSION` | `false` | PostgreSQL only, opt-in: fuse statically `0..1` scalar prefixes of ViewDefinition `forEach` / `forEachOrNull` paths (such as `code.coding` on `Condition`) into a single type-guarded `LATERAL jsonb_array_elements(...)` unnest instead of one unnest per segment. Unset or `false`, every ViewDefinition compiles to the default per-segment lateral unnests. |
| `HFS_SOF_RUNNER_HEADER` | `false` | Add an `X-HFS-Runner` response header naming the runner that served a `$sql-run` ViewDefinition request (`sqlite-indb`, `postgres-indb`, `in-process`). Off by default: it discloses the storage backend; turn it on for debugging. |
| `HFS_SOF_PEEK_ENABLED` | `true` | Master switch for `$sql-run` `Prefer: peek` bounded preview mode. When `false`, `Prefer: peek` is ignored everywhere (no `Preference-Applied`, no `/metadata` extension, and `$sql-export` ignores it as well). |
| `HFS_SOF_PEEK_DEFAULT_WAIT_SECS` | `5` | Default wall-clock budget, seconds, for `$sql-run` `Prefer: peek` when the caller omits `wait=N` (must be ≥ 1 and ≤ `HFS_SOF_PEEK_MAX_WAIT_SECS`). |
| `HFS_SOF_PEEK_MAX_WAIT_SECS` | `30` | Maximum wall-clock budget, seconds, for `$sql-run` `Prefer: peek, wait=N`. Larger caller values are clamped to `min(HFS_SOF_PEEK_MAX_WAIT_SECS, HFS_REQUEST_TIMEOUT − 1)`. Must be ≥ 1 and ≤ 3600; the server refuses to start otherwise. |
| `HFS_SOF_PEEK_MAX_RESOURCES` | `50000` | Maximum live resources read per relation during a `$sql-run` peek before stopping with `stop=scan` (must be ≥ 1). |
| `HFS_SOF_PEEK_MAX_PATIENTS` | `1000` | Maximum `patients=K` value accepted on `Prefer: peek; patients=K` (must be ≥ 1). |
| `HFS_EXPORT_SINK` | `fs` | Output sink for finished shards: `fs` (local filesystem) or `s3`. Any other value fails startup, and `s3` fails startup on a build without the `s3` feature. Not checked when `HFS_SOF_ENABLED=false`. |
| `HFS_EXPORT_DIR` | `./exports` | Root directory for the `fs` sink. Job directories and output files are created owner-only (`0700` / `0600`) on Unix. |
| `HFS_EXPORT_S3_BUCKET` | *(none)* | S3 bucket — required when `HFS_EXPORT_SINK=s3`; startup fails without it. |
| `HFS_EXPORT_S3_REGION` | *(AWS chain)* | AWS region override for the `s3` sink. Defaults to `us-east-1` when `HFS_EXPORT_S3_ENDPOINT` is set. |
| `HFS_EXPORT_S3_ENDPOINT` | *(AWS)* | Custom S3 endpoint URL for the `s3` sink (e.g. MinIO). Must be an `http(s)` URL with a host, or startup fails. Setting it forces path-style addressing. |
| `HFS_EXPORT_S3_FORCE_PATH_STYLE` | `false` | Use path-style S3 addressing for the `s3` sink. Forced on when `HFS_EXPORT_S3_ENDPOINT` is set. |
| `HFS_EXPORT_PRESIGN_TTL_SECS` | `86400` | Pre-signed download-URL lifetime for the `s3` sink, seconds (spec requires ≥ 24h). Each URL is capped at the job's remaining `HFS_EXPORT_OUTPUT_TTL` retention (never below 60 s), so a late poll does not hand out a URL that outlives the object. |
| `HFS_EXPORT_MAX_CONCURRENCY` | `4` | Maximum concurrent export jobs. |
| `HFS_EXPORT_MAX_JOBS_PER_TENANT` | `8` | Maximum export jobs one tenant may have queued or running at once (must be ≥ 1). A job counts from kick-off until its worker ends, so a job cancelled while it waits for an `HFS_EXPORT_MAX_CONCURRENCY` slot counts until its turn comes. Beyond it `$sql-export` answers `429 Too Many Requests` with `Retry-After: 5`. |
| `HFS_EXPORT_MAX_JOBS_ANONYMOUS` | `32` | Maximum export jobs that requests without an authenticated principal may have queued or running at once, counted across all tenants (must be ≥ 1). With authentication off the tenant is whatever the caller names, so the per-tenant limit alone does not bound one caller. Beyond it `$sql-export` answers `429 Too Many Requests` with `Retry-After: 5`. With authentication off and `HFS_TENANT_REQUIRE_PROVISIONED=false`, startup logs a warning that this shared budget is the only bound on such callers. |
| `HFS_EXPORT_MAX_RUNNING_JOBS_PER_TENANT` | one less than `HFS_EXPORT_MAX_CONCURRENCY`, at least `1` | Maximum export jobs one tenant runs at once (must be ≥ 1). Its further jobs stay queued without taking an `HFS_EXPORT_MAX_CONCURRENCY` slot, so with the default one tenant cannot hold every slot. A single-tenant deployment can set it to `HFS_EXPORT_MAX_CONCURRENCY` to use them all. |
| `HFS_EXPORT_VIEW_TIMEOUT_SECS` | `3600` | Time limit, seconds, for the ViewDefinition subjects of one export job together, counted from when the job starts running (time spent queued does not count). A job past it fails, its result URL answers `504` with code `timeout`, its partial shards are deleted and its slot is freed. `0` disables the limit. SQL Query subjects are bounded by `HFS_SOF_SQLQUERY_TIMEOUT_SECS` instead. |
| `HFS_EXPORT_SHARD_ROWS` | `500000` | Target rows per output shard; larger result sets are split across files. A ViewDefinition subject's rows are encoded as they arrive and written as each shard fills, so it holds at most one encoded shard in memory (the buffer can briefly reach about twice that while it grows by doubling). With `0` the whole output is one shard and stays in memory. A running view job keeps its row stream, and the storage connection or cursor behind it, open while it writes each shard, so keep `HFS_EXPORT_MAX_CONCURRENCY` below the storage connection pool size. |
| `HFS_EXPORT_CONTROLLER` | `memory` | Job-controller backend (`memory`, in-process; `kafka`/`sqs` reserved for future use). |
| `HFS_EXPORT_OUTPUT_TTL` | `86400` | Retention for a finished job's output and bookkeeping, seconds. After this the cleanup reaper deletes the shards and drops the job, so later polls/downloads return `404`; a failed delete is retried on the next sweep. Aligns with the manifest's advertised 24h `Expires`. |
| `HFS_EXPORT_CLEANUP_INTERVAL` | `300` | How often the cleanup reaper scans for expired jobs, seconds (clamped to ≥ 1). |

`$sql-run` and `$sql-export` both accept a repeating `context` parameter
carrying ViewDefinitions or SQLView Libraries inline, matched to the
subject's dependency graph by canonical URL at any depth. Resolution is
**server-first**: for each dependency, storage is checked before `context`,
so `context` only applies to URLs the server cannot resolve on its own — a
`context` entry that duplicates an artifact the server already has is
silently ignored (there is no channel to attach a warning to a streamed
`$sql-run`/`$sql-export` response).

Fixed request limits (not configurable) bound the size of a request's inputs:

- at most 64 `subject` entries per `$sql-export`;
- at most 1000 `patient` plus `group` values per `$sql-run` / `$sql-export`;
- at most 256 `context` entries per request;
- at most 4 × `HFS_SOF_SQLQUERY_MAX_VDS` `relatedArtifact` `depends-on` entries per
  Library (the subject and every SQL View it reaches).

Each is a `400` that names the limit. It is returned before the work it bounds
(subject resolution, `patient`/`group` lookups, dependency fetches) starts.

Where a SQL Query runs in SQLite (the primary database of a SQLite server, the
embedded engine on MongoDB and S3), fixed limits of the SQLite connection also
bound one statement, and are in force for that statement only:

- a string, BLOB or row of at most 128 MiB (`SQLITE_LIMIT_LENGTH`);
- a statement of at most 8 MiB (`SQLITE_LIMIT_SQL_LENGTH`); on a SQLite server
  that is the Library's SQL together with the SQL compiled for every
  ViewDefinition and SQL View it reaches;
- a `LIKE` or `GLOB` pattern of at most 1,024 bytes
  (`SQLITE_LIMIT_LIKE_PATTERN_LENGTH`);
- at most 128 `SELECT`s in one `UNION`, `INTERSECT` or `EXCEPT` chain
  (`SQLITE_LIMIT_COMPOUND_SELECT`).

A statement past one is a `422` carrying SQLite's message. SQLite's other
limits keep their defaults; the values and the reasons are documented on
`MAX_SQL_VALUE_BYTES` in `crates/sof/src/sqlquery/engine.rs`. PostgreSQL is
not affected.

The rows read from one such statement (the query's own, and each SQL View the
embedded engine runs) may hold at most 256 MiB in total
(`MAX_SQL_RESULT_BYTES`, not configurable). Every cell counts 72 bytes, a NULL
and a number included; text adds its bytes and a BLOB the bytes of its base64
form. A result of NULLs or numbers so ends at about 3.7 million cells, 37
columns at the default 100,000 rows. A result past it is a `422` that
names the limit (`result exceeds the limit of 268435456 bytes of values for one
SQL statement`); unlike the row limit it does not cut the result. This bounds
what the server buffers of a result. It does not bound what SQLite holds while
the statement runs (a sort or a materialised subquery over large values);
that is bounded by the row limits and `HFS_SOF_SQLQUERY_TIMEOUT_SECS`.

Cancelling a job (`DELETE` on the status URL) deletes its already-written
partial shards immediately and stops the job. A job still waiting for an
`HFS_EXPORT_MAX_CONCURRENCY` slot never starts. A running job stops at its next
checkpoint (before each subject, before each shard, and every 4096 rows it
reads) and frees its slot. On SQLite a SQL statement that is already executing
in the primary database is interrupted; elsewhere it is not, and
`HFS_SOF_SQLQUERY_TIMEOUT_SECS` bounds it. A mid-run failure also deletes the
partial shards.

A job nobody cancels does not run for ever: its ViewDefinition subjects have
`HFS_EXPORT_VIEW_TIMEOUT_SECS` between them, after which the job fails with a
`504` `timeout`. One tenant runs at most `HFS_EXPORT_MAX_RUNNING_JOBS_PER_TENANT`
jobs at once, so its jobs leave a slot for other tenants.

The reaper reclaims every finished job (completed, failed or cancelled) once it
ages past `HFS_EXPORT_OUTPUT_TTL`. If deleting a job's output fails, the job
stays unreachable to clients (`404`), but the reaper retries the delete on every
sweep (`HFS_EXPORT_CLEANUP_INTERVAL`), logging a warning each time, until it
succeeds.

A tenant purge (`DELETE /admin/tenants/{id}?purge=true`, or the purge on the
`/ui/tenants` page) does not wait for the reaper: it cancels the tenant's
queued and running export jobs and deletes the output and bookkeeping of all of
its jobs before the tenant's data is purged. If an output delete fails the purge
fails before any data is removed, the affected jobs stay unreachable to clients
(`404`), and repeating the purge retries the delete. Job state is per process,
so this reaches the jobs known to the instance that handles the purge.

A completed job survives a server restart on both sinks. On completion the server stores the job's record, `job.json`, next to its output (`$HFS_EXPORT_DIR/{job_id}/job.json`, or `exports/{job_id}/job.json` in the `s3` bucket) and reloads those records at startup (on `s3`, by paging through the whole `exports/` listing), so the status, result and download URLs keep working; `s3` download URLs are signed afresh on every poll. Retention still counts from the original completion, and the reaper then deletes the output and the record. A job that was still running when the server stopped has no record, so it is never served or reaped, and, after a restart, an output prefix without a `job.json` is ignored and never deleted by the server (within a running process, cancel and failure still delete partial output, as above); on `s3`, a bucket lifecycle rule scoped to the `exports/` prefix that expires objects some time after `HFS_EXPORT_OUTPUT_TTL` removes that leftover output. The server does not create that rule; it is up to the operator to configure it. On `s3` the server's credentials need `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject` and `s3:ListBucket`. Because the startup reload lists every key under `exports/`, give the export sink a dedicated bucket.

In `$sql-run` and `$sql-export` CSV output, a text cell that starts with `=`, `+`, `-`, `@`, a tab or a carriage return is written with a leading `'` so a spreadsheet shows it as text rather than running it as a formula; a cell holding a plain number (for example `-5`) is written unchanged.

## Multi-Tenancy

The server supports multiple methods for tenant identification, configurable via the `HFS_TENANT_ROUTING_MODE` environment variable.

### Tenant Routing Modes

| Mode | Description |
|------|-------------|
| `header_only` | Tenant from X-Tenant-ID header (default, backward compatible) |
| `url_path` | Tenant from URL path prefix: `/{tenant}/Patient/123` |
| `both` | Both supported; URL takes precedence over header |

### Resolution Priority

When authentication is enabled, the tenant comes from the JWT claim named by `HFS_AUTH_TENANT_CLAIM` and overrides the URL path and header (see [crates/auth/README.md](../auth/README.md#tenant-resolution)). Without authentication, sources resolve in this priority order:

1. **URL path prefix** (highest) - `/{tenant}/...`
2. **X-Tenant-ID header**
3. **Default tenant** (lowest) - from configuration

### Strict Validation

When `HFS_TENANT_STRICT_VALIDATION=true`, the server returns an error if the URL path and X-Tenant-ID header specify different tenants. This helps catch configuration issues early.

### Examples

```bash
# Header-based (default mode)
curl -H "X-Tenant-ID: acme" http://localhost:8080/Patient/123

# URL-based (requires HFS_TENANT_ROUTING_MODE=url_path or both)
curl http://localhost:8080/acme/Patient/123

# With URL routing, the CapabilityStatement includes the tenant in the base URL
curl http://localhost:8080/acme/metadata
# Returns implementation.url: "http://localhost:8080/acme"
```

All advertised URLs use `HFS_BASE_URL`, unless `HFS_PUBLIC_URL_FROM_REQUEST`
is on and the request names a host the server answers to. Set it to the public origin and any
reverse-proxy prefix, such as `https://fhir.example.com/fhir`. URL-routed
requests append the selected tenant after that prefix. Header-routed requests
keep the configured base unchanged. Forwarding headers never override it;
with `HFS_PUBLIC_URL_FROM_REQUEST` on they are read from proxies in
`HFS_TRUSTED_PROXIES` only.

### URL-Based Routing Setup

To enable URL-based tenant routing:

```bash
# URL paths only (header ignored)
HFS_TENANT_ROUTING_MODE=url_path cargo run --bin hfs

# Both URL and header (URL takes precedence)
HFS_TENANT_ROUTING_MODE=both cargo run --bin hfs
```

When using `url_path` or `both` mode, routes are structured as:
- `/{tenant}/Patient/123` - Read patient in tenant
- `/{tenant}/metadata` - Tenant-specific CapabilityStatement
- `/health` - Health check (not tenant-scoped)
- `/_liveness` - Liveness probe (not tenant-scoped)

## Features

Enable different FHIR versions and backends via Cargo features:

```toml
[dependencies]
helios-rest = { version = "0.1", features = ["R4", "sqlite"] }
```

### FHIR Versions
- `R4` (default) - FHIR R4 (4.0.1)
- `R4B` - FHIR R4B (4.3.0)
- `R5` - FHIR R5 (5.0.0)
- `R6` - FHIR R6 (6.0.0-snapshot1)

### Backends
- `sqlite` (default) - SQLite (great for development)
- `postgres` - PostgreSQL (recommended for production)
- `mongodb` - MongoDB

## Batch and Transaction Bundles

The server supports FHIR [batch](https://hl7.org/fhir/http.html#batch) and [transaction](https://hl7.org/fhir/http.html#transaction) bundles via `POST /`.

> **Backend Support:** Transaction bundles require a backend with ACID transaction support. SQLite fully supports transactions. Some backends (Cassandra, Elasticsearch, S3) only support batch bundles. See the persistence crate documentation for the full capability matrix.

### Transaction (Atomic)

All entries succeed or all fail together. Entries are processed in FHIR-specified order:
1. DELETE operations
2. POST (create) operations
3. PUT/PATCH (update) operations
4. GET (read) operations

**Reference Resolution:** `urn:uuid:` references in resources are automatically resolved to assigned IDs after creates. This allows referencing newly-created resources within the same transaction.

```bash
curl -X POST http://localhost:8080/ \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Bundle",
    "type": "transaction",
    "entry": [
      {
        "fullUrl": "urn:uuid:new-patient",
        "resource": {"resourceType": "Patient", "name": [{"family": "Smith"}]},
        "request": {"method": "POST", "url": "Patient"}
      },
      {
        "resource": {
          "resourceType": "Observation",
          "subject": {"reference": "urn:uuid:new-patient"}
        },
        "request": {"method": "POST", "url": "Observation"}
      }
    ]
  }'
```

### Batch (Independent)

Each entry is processed independently. Failures in one entry don't affect others.

```bash
curl -X POST http://localhost:8080/ \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Bundle",
    "type": "batch",
    "entry": [
      {"request": {"method": "GET", "url": "Patient/123"}},
      {"request": {"method": "DELETE", "url": "Patient/456"}}
    ]
  }'
```

### Entry Methods

`Bundle.entry.request.method` is matched **case-sensitively** in both bundle types.
It is a `code` with a required binding to `http://hl7.org/fhir/ValueSet/http-verb`,
whose concepts are `caseSensitive: true` and uppercase in every supported FHIR
version — so a lowercase `"post"` is invalid instance data and is refused with
`400`, not silently accepted. `GET`, `POST`, `PUT`, `PATCH` and `DELETE` dispatch;
`HEAD` is refused as described under Current Limitations.

A `PATCH` entry's `resource` is a FHIRPath Patch `Parameters` resource in every
version, or, from R5, a `Binary` carrying a JSON Patch
(`contentType: application/json-patch+json`). A `Binary` patch in an R4/R4B
bundle is `501 not-supported`. A Bundle has no encoding for JSON Merge Patch.
The patched resource goes through the same write-path validation as a `PUT`.

Every patch, a Bundle entry's or a direct or conditional `PATCH`, is refused with
`400` when an operation would nest the resource more than 127 levels deep, the
limit of a JSON request body (#3999), or when the JSON Patch `copy` operations,
with each `move` to a deeper path, add up to more than the size of the resource or
1 MiB, whichever is more (#3998).

### Per-entry outcomes

A failed entry's `response.outcome` carries the **same issue code the equivalent
single-resource request would return**, because both are rendered by one mapping
(`RestError::client_outcome`). A batch `GET Patient/missing` and
`GET [base]/Patient/missing` produce byte-identical OperationOutcomes, and so do a failed
search entry and the same search at `GET [base]/[type]?…`.

| Entry failure | Status | `issue.code` |
|---|---|---|
| `request` absent | 400 | `required` |
| `request.method` absent | 400 | `required` |
| `request.method` not an `http-verb` code | 400 | `value` |
| `request.url` absent | 400 | `required` |
| `request.url` names nothing | 400 | `value` |
| `request.url` has a `$` path segment before its last one | 400 | `value` |
| `resource` absent on `POST`/`PUT` | 400 | `invalid` |
| `PUT`/`PATCH`/`DELETE` URL names no instance | 400 | `value` |
| criteria in a `POST` entry's URL | 400 | `value` |
| URL criteria that decode to nothing | 400 | `value` |
| `ifMatch` beside `ifNoneExist` | 400 | `invalid` |
| insufficient scope | 403 | `forbidden` |
| target not found | 404 | `not-found` |
| search entry failed (`_query`, `:not-in`, …) | per class | `invalid`, `not-supported`, … |
| `HEAD` | 405 | `not-supported` |
| `ifMatch` precondition failed | 412 | `conflict` |
| write validation failed | 422 | the validator's own issues |
| `request.url` names an operation a Bundle entry does not run (`$lookup`, `[type]/$expand`, `[type]/[id]/$purge`, …; see [Operation entries](#operation-entries)), on any method | 501 | `not-supported` |
| `Binary` JSON Patch in an R4/R4B bundle | 501 | `not-supported` |
| storage error | per class | `deleted`, `conflict`, `multiple-matches`, `transient`, `timeout`, `exception`, … |

An entry that fails enforce-mode write validation carries the validator's **full
multi-issue outcome** — per-issue `code`, `severity` and `expression` (the
FHIRPath location of the failing element) — exactly as `POST [base]/[type]` does.
A `PATCH` entry from a caller without `read` on the patched type keeps those
three and has a fixed sentence as the text of every issue (#3743), as a direct
`PATCH` does: the validated resource is mostly stored content, and the
validator's text can quote it.

`required` and `value` are both children of `invalid` in the `issue-type`
hierarchy, and `invalid` is used where the distinction between an absent element
and an unusable value does not apply.

### Conditional Operations in Bundles

- `ifMatch` — **supported.** ETag for optimistic locking on `PUT`, `PATCH` **and
  `DELETE`** entries, in both `batch` and `transaction` bundles. Parsed as the comma-separated
  list RFC 9110 §13.1.1 defines: satisfied when any supplied entity-tag matches.
  A tag that does not match is a `412` entry. In a `batch`, an instance entry whose
  `ifMatch` holds writes against the version it was checked against, as the
  single `PUT`, `PATCH` and `DELETE` with `If-Match` do (#2527): if another writer
  changed the resource after the check, the entry is `409 Conflict` and that
  writer's version survives, and a `PUT` on a resource deleted after the check is
  `404` and the resource stays deleted. Before #2527 a batch `PUT` or `DELETE`
  wrote over whatever was current then, so it could overwrite or delete a version
  the client never saw, or bring a deleted resource back (`201`). Entries without
  `ifMatch` are unchanged: last writer wins, and a `PUT` on a deleted resource
  brings it back.
- `ifNoneMatch` — **supported on `GET [type]/[id]` entries,** in both `batch` and
  `transaction` bundles: the conditional read, answered as `GET [type]/[id]`
  answers `If-None-Match`. A tag naming the current version (weak or strong form,
  any member of a comma-separated list, or `*`) answers `304 Not Modified` with no
  resource; any other tag, or a value that is not a list of entity-tags, answers
  the full `200`. A read of a missing resource is the same `404` it is without the
  tag. Search, vread and history `GET` entries ignore it, as their direct
  endpoints do, and it has no meaning on a write entry (conditional creates use
  `ifNoneExist`).
- `ifNoneExist` — **supported** on `POST` entries, in both `batch` and
  `transaction` bundles, on every backend that implements `ConditionalStorage`
  (SQLite, PostgreSQL, MongoDB; on S3 only `_id` and `identifier` criteria, by
  scan — anything else is a `400` per entry, #1435). The value is passed to storage verbatim, as the `If-None-Exist`
  header is. No match creates (`201`); one match answers `200` with the existing
  resource and its `location`, so a `urn:uuid` reference to that entry resolves to
  the match; several matches answer `412 multiple-matches`. In a transaction the
  criteria are resolved inside the open transaction, so two entries with the same
  criteria in one bundle yield one resource. When search is offloaded to a
  secondary backend (composite SQLite/PostgreSQL + Elasticsearch) the local index
  is empty, so a transaction `ifNoneExist` entry is refused with `501` and the
  bundle fails at that entry rather than creating a duplicate.

Conditional interactions expressed in the entry URL (`PUT [type]?[criteria]`,
`DELETE [type]?[criteria]`, `PATCH [type]?[criteria]`):

- In a `batch`, they are **resolved** with the status mapping the resource
  endpoints use. `PUT`: one match updates (`200`, `location` = the updated version,
  `[type]/[id]/_history/[vid]`, as in a transaction), no match creates (`201`), several matches `412`. `DELETE`: deleted or no match
  `204`, several matches `412` (`/metadata` elects `conditionalDelete: "single"`).
  `PATCH`: one match is patched (`200`), no match `404`, several matches `412`.
  The criteria are percent-decoded like a request URL's query, with repeated
  parameters kept. A bundle carrying a conditional entry runs its entries
  serially, because the backends resolve criteria as read-then-write rather than
  compare-and-swap. `ifMatch` on a conditional entry is evaluated against the
  resource the criteria resolve to (#1381): an unsatisfied tag is `412`, and so
  is any `ifMatch` on a `PUT` or `DELETE` whose criteria matched nothing, so a
  guarded `PUT` never falls through to a create. `ifMatch` beside `ifNoneExist`
  is `400`. Criteria on a `POST` are `400`; a conditional create is expressed
  through `ifNoneExist`.
- In a `transaction`, they are **resolved inside the open transaction** (#859).
  Before anything executes, the criteria are parsed by the same builder the batch
  arm and the resource endpoints use (`search::build_conditional_query`), so a
  transaction admits what a batch admits: an unknown parameter, a registered
  parameter no backend evaluates (`_query`, `_type`, `_filter`, a `special`-typed
  one such as `Location.near`; #866), a modifier the parameter's type does not
  define, or a valueless criterion is a `400` for the
  whole bundle, a chain is `501`, and result parameters (`_format`, `_count`,
  `_sort`, …) are dropped. Criteria that leave nothing to match on are a `400`
  rather than "matches nothing", which on a `PUT` would create. The typed
  criteria reach the
  backend on `BundleEntry.criteria` and are resolved through the
  `ConditionalTransaction` trait, the search surface design discussion #28
  proposed. Every conditional entry is resolved against the transaction's
  starting view **before any entry is written**, per the R4 transaction
  processing rules, and the outcome is pinned: `PUT` updates the match (`200`,
  `location` = the updated version) or creates (`201`); `DELETE` deletes the match
  (`204`, `location` = the deleted version, so the AuditEvent and a composite's
  secondaries can name it) or is a no-op `204`; `PATCH` patches the match (`200`)
  or, when nothing matched, fails the bundle with the `404` `PATCH [type]/[id]`
  answers (#1535). Several matches fail the whole
  bundle with `412 multiple-matches`. Per R4 §3.1.0.11.2, a resolved identity that
  another entry also addresses — an instance-addressed `PUT`/`DELETE`, or another
  conditional entry resolving to the same resource — fails the bundle with `400`
  naming both entries. Because resolution precedes execution, a conditional entry
  does not see a sibling `POST`'s write (unlike `ifNoneExist`, which resolves in
  entry order); a conditional `PUT` that matched can be referenced by `urn:uuid`
  from any entry, whatever its position. `ifMatch` on a conditional entry is
  evaluated against the resolved match before anything is written (#1381): an
  unsatisfied tag, or any `ifMatch` when nothing matched, fails the bundle with
  `412 conflict`, so a guarded `PUT` never falls through to a create (a `PATCH`
  that matched nothing is the `404` above either way). Criteria on
  a `POST` are `400`, as in a batch. A control parameter on an
  instance URL (`PUT Patient/123?_format=json`) is dropped; the entry addresses
  the instance either way.
- Each conditional entry first passes the per-interaction check `/metadata` is
  built from (`ConditionalStorage::supports_conditional`, #1384): `ifNoneExist`
  is a conditional create, URL criteria a conditional update, delete or patch. An
  interaction the backend does not declare declines the bundle with `501`, as it
  does a batch entry.
- A backend also answers `BundleProvider::supports_conditional_in_transaction`.
  When it is `false` — search offloaded to a secondary (composite SQLite/PostgreSQL +
  Elasticsearch), whose local index is empty — a transaction carrying URL criteria
  or `ifNoneExist` is declined intact with `501` before anything executes, rather
  than failing at the entry.

`/metadata` advertises `conditionalCreate`, `conditionalUpdate`,
`conditionalDelete` and (from R5) `conditionalPatch` from what the storage
backend really serves (`ConditionalStorage::supports_conditional`, #1384). A
conditional `batch` entry for an interaction the backend does not serve is `501`.

Likewise `search-type` and the `searchParam`, `searchInclude` and
`searchRevInclude` lists are advertised only where the storage searches
(`SearchProvider::supports_search`, #514): a standalone S3 deployment answers
every search `501`, and its `/metadata` lists none of them. A composite answers
for the provider its search reaches, so `s3-elasticsearch` advertises search.

Where the storage searches, `searchParam` lists only the parameters it serves
(`SearchProvider::serves_search_param`, #2593), the common `_text` and
`_content` included, and `searchInclude` / `searchRevInclude` drop each
`Type:code` whose reference parameter it does not serve. `_list` and `_in`,
which this layer resolves into an `_id` filter, are listed where the storage
serves `_id`. A composite is listed only when each of its components is in the
registry and served. No backend evaluates `Location.near` (or, from R5,
`Location.contains` and `Composition.section-text`), so none lists them, and
MongoDB, which answers `_text` and `_content` with `501`, lists neither.

The operations that a deployment may not serve are listed only where it serves
them, from the same thing each handler checks before answering `501` (#3015):
- `export`, `patient-export`, `group-export`, the Patient and Group `export`
  entries, and `instantiates` (the bulk-data CapabilityStatement): where
  `HFS_BULK_EXPORT_ENABLED` is on and a bulk-export job store is wired. Standalone
  S3 has none, and neither does a build without the `sqlite` feature on the
  backends whose job store is a SQLite sidecar;
- `bulk-submit` and `bulk-submit-status`: where `HFS_BULK_SUBMIT_ENABLED` is on
  and a bulk-submit job store is wired (not on S3 in `bucket-per-tenant` mode
  without `HFS_S3_SYSTEM_BUCKET`);
- Patient `everything`: where the storage searches, as for `search-type`;
- CodeSystem `lookup`, `validate-code` and `subsumes`, ValueSet `expand` and
  `validate-code`, ConceptMap `translate`: where `HFS_TERMINOLOGY_SERVER` is set
  (#4230). The terminology server itself is not asked what it supports;
- `sql-run`: where a SOF runner is wired, that is where `HFS_SOF_ENABLED` is on,
  and `sql-export` where its export controller is; `reindex` where there is an
  index to rebuild.

### Terminology Operations

HFS evaluates no terminology itself. It forwards these operations to the
terminology server set in `HFS_TERMINOLOGY_SERVER` (HTS, or any FHIR terminology
server) and answers with that server's answer (#4230):

| Route (`GET` and `POST`) | Forwarded to | Scope |
|---|---|---|
| `CodeSystem/$lookup`, `CodeSystem/$validate-code`, `CodeSystem/$subsumes` | the same URL | search on `CodeSystem` |
| `ValueSet/$expand`, `ValueSet/$validate-code` | the same URL | search on `ValueSet` |
| `ConceptMap/$translate` | the same URL | search on `ConceptMap` |
| `ValueSet/$lookup` | `CodeSystem/$lookup` | search on `CodeSystem` |
| `ValueSet/[id]/$expand`, `ValueSet/[id]/$validate-code` | the type-level URL, with the ValueSet stored in HFS as the `valueSet` parameter | read on `ValueSet` |

- `ValueSet/$lookup` is not a FHIR operation, but the specification's own example
  transaction uses it, so it is accepted as another name for
  `CodeSystem/$lookup`. `/metadata` does not list it.
- A type-level request is answered from the terminology server's content only: a
  ValueSet stored in HFS alone is not found by `ValueSet/$expand?url=…`. Use the
  instance-level form, which sends it along. The code systems it refers to must
  still be known to the terminology server. `url`, `valueSet` and
  `valueSetVersion` are refused there with `400`.
- The other instance-level forms (`CodeSystem/[id]/$…`, `ConceptMap/[id]/$translate`)
  and `$closure` are not served.
- The terminology server is one for all tenants, and receives the operation's
  inputs and the `Accept-Language` header. The caller's credentials and tenant are
  not sent. A `patient/` scope does not reach these operations.
- `POST` takes a `Parameters` body or none; parameters in the URL are added to it.
- The answer is in the FHIR version the terminology server speaks, in the format
  the client asked for.

| Terminology server | HFS answers |
|---|---|
| not configured | `501 not-supported`, naming `HFS_TERMINOLOGY_SERVER` |
| `400`, `404`, `409`, `410`, `422`, `501` | the same status, with the issues of its OperationOutcome |
| unreachable, no answer in 30 seconds, `429`, `503`, `504` | `503`, with `Retry-After` |
| any other status, a redirect to another origin, or a body that is not the operation's answer | `502`; the body is not passed on |
| a body over `HFS_TERMINOLOGY_MAX_RESPONSE_BYTES` | `422 too-costly` |

### Operation Entries

A `batch` or `transaction` entry may invoke these operations (#868). They run
through the same code as the direct request, with the same inputs, scopes and
limits:

| Entry | Inputs |
|---|---|
| `POST [type]/$validate`, `POST [type]/[id]/$validate` | the entry's `resource` (the resource itself, or a `Parameters`), and `mode` / `profile` in the URL |
| `GET [type]/[id]/$validate` | the stored resource; `mode` / `profile` in the URL |
| `GET`/`POST Patient/$everything`, `GET`/`POST Patient/[id]/$everything` | the URL's query and, on `POST`, a `Parameters` in the entry's `resource` |
| the [terminology operations](#terminology-operations), `GET`/`POST` | the URL's query and, on `POST`, a `Parameters` in the entry's `resource` |

The entry answers `200` with the operation's result as its `resource`: an
`OperationOutcome` for `$validate`, also when the resource is invalid, a
`searchset` Bundle for `$everything`, and the terminology server's answer for a
terminology operation.

- In a `batch`, a refused operation is that entry's own outcome.
- In a `transaction`, missing scope or unusable inputs fail the whole bundle
  before anything is written. The operation itself runs after the commit, as
  searches do, so it sees what the bundle wrote; a failure at that point (a
  missing patient, say) is the entry's own outcome, because the writes have
  committed.
- A type-level terminology operation in a `transaction` is the exception. Its
  answer cannot depend on what the bundle writes, so it runs before anything is
  written, and its failure fails the whole bundle, naming the entry. The
  instance-level forms read a stored ValueSet and run after the commit.
- The Bundle request's `Accept-Language` is not applied to a terminology entry;
  use the `displayLanguage` parameter.

Any other operation URL (`POST ConceptMap/$closure`, `GET Patient/123/$meta`,
`POST $diff`) is refused with `501 not-supported`,
naming the operation and the entry's index: as that entry's outcome in a `batch`,
and as the whole bundle's error in a `transaction`. An absolute URL and a
percent-encoded `%24` are read as the same operation. A `$` in the query string
is not an operation, and a `$` in a segment before the last is a `400 value`.

### Current Limitations

The following FHIR transaction features are not yet implemented:
- **Conditional reference resolution in batches** - a `transaction` resolves references like `Patient?identifier=12345` in its resources (#459): one match rewrites the reference to `Type/id`, and zero or several fail the bundle. A `batch` leaves them as written
- **HEAD entries** - refused with `405 not-supported`. `HEAD` is a legal `http-verb` code and is served on the instance-read route, but not inside a Bundle
- **Operation entries** - only `$validate`, `Patient/$everything` and the terminology operations run from an entry; every other operation is refused with `501 not-supported` (see [Operation entries](#operation-entries))
- **Prefer header** - `return=minimal` and `return=OperationOutcome` not honored
- **Duplicate detection** - Same resource appearing twice in a transaction is not detected
- **Transaction entry failures after dispatch** - a transaction entry that fails once the backend is executing it is still collapsed to `400 processing`, with the real status stringified into the message (`Entry failed with status 404`). The backends discard the entry result at their `status >= 400` guard and return `TransactionError::BundleError`, which carries neither. Tracked separately; the per-entry codes above are the `batch` arm and the transaction refusals raised *before* dispatch

## HTTP Headers

The server supports standard FHIR HTTP headers:

| Header | Purpose |
|--------|---------|
| `Accept` | Content negotiation |
| `Content-Type` | Request body format |
| `ETag` / `If-Match` | Optimistic locking on `PUT`, `PATCH` and `DELETE` |
| `If-None-Match` | Conditional read |
| `If-None-Exist` | Conditional create |
| `If-Modified-Since` | Conditional read by date |
| `Prefer` | Response preference |
| `X-Tenant-ID` | Multi-tenant identification |

## Error Handling

All errors are returned as FHIR OperationOutcome resources:

```json
{
  "resourceType": "OperationOutcome",
  "issue": [{
    "severity": "error",
    "code": "not-found",
    "details": {
      "text": "Resource Patient/123 not found"
    }
  }]
}
```

The same shape is used for a failed Bundle entry, placed at
`Bundle.entry.response.outcome` — see [Per-entry outcomes](#per-entry-outcomes).
Both are built by `RestError::client_outcome`, so an error is described
identically wherever it surfaces.

## Testing

Tests use a JSON-driven specification format:

```bash
# Run all tests
cargo test -p helios-rest

# Run with specific backend
cargo test -p helios-rest --features sqlite
```

### Test Specifications

Tests are defined in JSON files under `tests/specs/`:

```json
{
  "name": "Patient Read Tests",
  "tests": [
    {
      "name": "read_existing_patient",
      "request": {
        "method": "GET",
        "path": "/Patient/123"
      },
      "expect": {
        "status": 200,
        "body": {
          "resourceType": "Patient",
          "id": "123"
        }
      }
    }
  ]
}
```

## Architecture

```
src/
├── lib.rs          # Crate entry point
├── config.rs       # Server configuration
├── error.rs        # Error types → OperationOutcome
├── state.rs        # Application state
├── handlers/       # HTTP request handlers
├── middleware/     # Axum middleware
├── extractors/     # Axum extractors
├── responses/      # Response formatting
├── routing/        # Route configuration
└── tenant/         # Multi-source tenant resolution
    ├── mod.rs      # Module exports
    ├── source.rs   # TenantSource enum
    ├── resolver.rs # TenantResolver and extractors
    └── validation.rs # Strict mode validation
```

## License

MIT
