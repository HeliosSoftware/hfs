---
name: bulk-data-submit
description: Work on HFS Bulk Data Submit $bulk-submit. Use for Data Consumer ingestion, submit kick-off, status polling, manifests, file fetching, OAuth/private_key_jwt, JWE fileEncryptionKey behavior, submit worker leases, and bulk submit configuration.
---

# Bulk Data Submit

HFS implements the FHIR Bulk Data Submit operation from the Argo25 branch as the Data Consumer. A Data Provider POSTs `$bulk-submit` referencing a Bulk Export Manifest. HFS asynchronously fetches the manifest and NDJSON files, ingests them, and exposes results through a status manifest. The synchronous ingestion engine, `BulkSubmitProvider`, is reused; an async worker, lease, and fencing layer mirrors `$export`.

## Endpoints

| Operation | Method | URL | Response |
|---|---|---|---|
| kick-off | POST | `/$bulk-submit` | `200` sync accept; queues ingestion; `429` if blocking; `4XX` plus OperationOutcome on validation error |
| status kick-off | POST | `/$bulk-submit-status` | `202` plus `Content-Location` poll URL |
| poll or manifest | GET | `/bulk-submit-status/{poll_token}` | `202` in-progress with `X-Progress` and `Retry-After`; `200` plus status manifest when done; `429` plus `Retry-After` when rate-limited; `404` after delete |
| cancel | DELETE | `/bulk-submit-status/{poll_token}` | `202`; subsequent poll returns `404` |
| HFS-served artifact | GET | `/bulk-submit-file/{poll_token}/{part}` | `200` `application/fhir+ndjson` |

All surfaces require the `system/bulk-submit` SMART scope when auth is enabled. Status, cancel and file endpoints, and a kick-off or status kick-off that names an existing submission, also enforce submission ownership through `owner_subject` or a system wildcard scope; a non-owner is answered `404`. With `HFS_BULK_SUBMIT_SUBMITTERS` set, a kick-off or status kick-off whose client (token `sub`) is not mapped to the `submitter` it names is answered `403` before any lookup or create, wildcard scopes included (#2701). With `HFS_BULK_SUBMIT_PROVIDER_CLIENTS` set and outbound OAuth configured, a kick-off naming an `oauthMetadataUrl` whose client is not listed for the location of that URL or of the `manifestUrl` is answered `403` before anything is stored (#3249).

## Kick-off Parameters

The kick-off `Parameters` resource supports:

- `submitter`: Identifier, required.
- `submissionId`: string, required.
- `submissionStatus`: Coding `http://hl7.org/fhir/event-status`; `in-progress` default, `completed`, or `stopped`.
- `manifestUrl`.
- `replacesManifestUrl`.
- `outputFormat`.
- `fhirBaseUrl`: required when `manifestUrl` is present.
- `fileRequestHeader`: part. Applied after the headers HFS sets, so `Authorization` wins; `Host`, `Range`, `If-Range`, `Accept-Encoding`, `Content-Length`, `Transfer-Encoding`, `Connection`, `TE`, `Trailer`, `Upgrade`, `Keep-Alive`, `Proxy-*`, `Forwarded`, `X-Forwarded`, `X-Forwarded-*`, `X-Host`, `X-Original-Host`, `X-Original-Forwarded-For`, `X-Real-IP`, `X-Client-IP`, `True-Client-IP`, `X-Cluster-Client-IP`, `CF-Connecting-IP`, `Fastly-Client-IP`, `X-Envoy-*`, `X-Original-URL`, `X-Rewrite-URL`, `X-Original-Method`, `X-HTTP-Method-Override`, `X-HTTP-Method` and `X-Method-Override` are refused with `400` (they would route the request, rewrite its path or method, or reframe the transfer). `_` in a name is read as `-`. The list is not complete: a provider behind a proxy that trusts another header has to strip it there.
- `oauthMetadataUrl`.
- `fileEncryptionKey`: part.
- `metadata` / `import`: parts (`parameterUrl` + `parameterValue`, both required; `parameterUrl` SHALL be absolute).

At least one of `submissionStatus` or `manifestUrl` must be populated.

## Pre-coordinated `import` / `metadata` Directives

Both are persisted with the manifest they accompany and applied at ingestion. On a
status-only kick-off (no `manifestUrl`) they have nothing to attach to and are ignored with a warning.

| Directive | `parameterUrl` | Values | Effect |
|---|---|---|---|
| import mode | `https://helios.software/import-mode` | `replace` (default), `merge` | How a submitted resource is applied when one with the same id already exists |

- `replace`: upsert-by-id, last-write-wins — the submitted resource replaces the stored one wholesale.
- `merge`: RFC 7396 JSON Merge Patch of the submission onto the stored resource — elements absent from the submission are retained, present elements overwrite, arrays are replaced wholesale, and a `null` member removes the stored element. The stored `id` is always preserved.
- A recognized directive with an unusable value (e.g. `import-mode=upsert`) is always `400`.
- Unrecognized `import` `parameterUrl`s are `400` under `Prefer: handling=strict` and ignored with a warning otherwise.
- `metadata` parts carry no processing semantics: HFS retains all of them verbatim on the manifest and logs them at ingestion, so none are rejected under strict handling. They are not echoed into the status manifest, whose schema defines no slot for them.

## Environment

| Variable | Default | Description |
|---|---|---|
| `HFS_BULK_SUBMIT_ENABLED` | `true` | Master switch; false returns `501` |
| `HFS_BULK_SUBMIT_OUTPUT_BACKEND` | `local-fs` | Status-artifact store: `local-fs` or `s3` |
| `HFS_BULK_SUBMIT_OUTPUT_DIR` | `${HFS_DATA_DIR}/submit` | Local filesystem artifact root. With the s3 output backend, holds `submit-s3-scratch` (unuploaded artifacts; emptied at startup, removed on graceful shutdown, one per running instance) |
| `HFS_BULK_SUBMIT_S3_BUCKET` | none | S3 bucket, required when output backend is s3 |
| `HFS_BULK_SUBMIT_S3_ENDPOINT` | AWS | S3-compatible endpoint URL, such as MinIO; blank is treated as unset |
| `HFS_BULK_SUBMIT_S3_FORCE_PATH_STYLE` | `false` | Path-style addressing for S3-compatible providers; forced on when `HFS_BULK_SUBMIT_S3_ENDPOINT` is set |
| `HFS_BULK_SUBMIT_REQUIRES_ACCESS_TOKEN` | `auto` | Manifest posture; false is invalid with local-fs |
| `HFS_BULK_SUBMIT_WORKER_CONCURRENCY` | `2` | In-process submit worker count |
| `HFS_BULK_SUBMIT_FILE_CONCURRENCY` | `1` | Files of one manifest ingested at once. SQLite always uses `1`. Standalone PostgreSQL uses independent file tasks only when the effective value exceeds `1`; all other modes remain inline |
| `HFS_BULK_SUBMIT_BATCH_WRITERS` | `4` | Batches of one file written concurrently (parse of the next batch always overlaps). PostgreSQL (≤ pool/2), MongoDB, S3; SQLite always `1`; forced `1` when `max_errors`/`continue_on_error=false` can stop a file. The file watermark, manifest counters (and PG `COMMIT`) advance in file order via `core::bulk_submit_stream::BatchSequencer` |
| `HFS_BULK_SUBMIT_DISABLE_LOCAL_WORKER` | `false` | Disable in-pod workers |
| `HFS_BULK_SUBMIT_MAX_CONCURRENT_PER_TENANT` | `4` | Per-tenant active submission cap; returns `429` |
| `HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS` | `16` | Server-wide active-submission cap, counted across all tenants, for kick-offs without an authenticated principal; returns `429` |
| `HFS_BULK_SUBMIT_MAX_QUEUED_MANIFESTS_PER_SUBMISSION` | `16` | Manifests one submission may have `pending` or `processing` at a time; a kick-off adding one more returns `429` and changes nothing. A manifest named by `replacesManifestUrl` is not counted |
| `HFS_BULK_SUBMIT_BATCH_SIZE` | `1000` | Resources per ingestion batch, one database transaction each. Reaches the worker since #1127; before that it was parsed and ignored, and every run used `100` whatever it said. The default was `100` until the deferred-rebuild measurements showed `1000` ingesting 19 % faster on SQLite (72k Synthea resources, 3.77 s at 100 against 3.05 s at 1000) and inline indexing ordering the same way (23.4 s against 19.7 s); the older 382 s-against-252 s figure was taken with the Elasticsearch index-during-ingest sink on, where the batch also sizes the sink's hand-off. Memory per in-flight batch grows with it (~5 MB per batch of Observations) |
| `HFS_BULK_SUBMIT_MAX_LINE_BYTES` | `134217728` | Longest line of an NDJSON input file the ingest buffers before parsing it (bytes). A longer line is rejected like a malformed one, its bytes are discarded up to the next newline, and the file continues or aborts under the `max_errors` rules, so one provider-served line can never take more than this much memory in the server process. The default is the REST API body ceiling, so a submitted resource may be as large as one the API accepts. |
| `HFS_BULK_SUBMIT_FETCH_READ_TIMEOUT` | `60` | Seconds the input-file fetcher waits for the next bytes of a response before treating the body as broken and resuming it with `Range`; connecting is capped separately at 10 s. Must be `> 0` |
| `HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT` | `600` | Wall-clock budget, in seconds, for downloading one JWE-encrypted input file (buffered whole before decryption); past it the file fails and is not fetched again. Unencrypted files stream and are bounded by the read timeout and the resume limit. Must be `> 0` |
| `HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET` | `1800` | Wall-clock budget, in seconds, one run of a manifest may spend on input files that could not be fetched, added up across its files: a file that could not be opened (an encrypted file that runs out of its own budget is charged in full; the time a file waited for `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES` is not charged), and a file that opened and then failed mid-stream, charged from the start of its fetch to the failure. Once spent, the files not yet started are not fetched and the manifest ends `failed`, with errors naming this setting. Files read to their end are never charged. Must be `> 0` |
| `HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC` | `1024` | Floor, in wire bytes per second, on the average rate of a streamed (unencrypted) input file; a file whose origin averages below it over a window fails with an error naming this setting and is not fetched again. Only time spent waiting on the origin counts, so a slow database does not fail a fast origin. `0` sets no floor. It bounds the rate, not the time: an origin sending just above it still holds a worker for as long as it likes, which `HFS_BULK_SUBMIT_MAX_MANIFEST_SECS` bounds |
| `HFS_BULK_SUBMIT_MIN_STREAM_WINDOW` | `120` | Seconds spent waiting on the origin over which the floor above is averaged; each window is judged on its own. Must be `> 0` |
| `HFS_BULK_SUBMIT_MANIFEST_FETCH_TIMEOUT` | `600` | Wall-clock budget, in seconds, for fetching one remote Bulk Export manifest. The read timeout above only bounds idle time, so a body that keeps producing bytes never trips it; past this budget the manifest fails with a fetch error and the worker moves on to the next claim. The claim itself prefers tenants holding no live lease, so one tenant cannot take every worker while another tenant waits. |
| `HFS_BULK_SUBMIT_SIZING_TIMEOUT` | `60` | Wall-clock budget, in seconds, for sizing a manifest's output files (one `HEAD` each) before the ingest. Sizing only feeds the progress percentage, and a slow answer to a `HEAD` is not an error, so nothing else bounds the phase. Past this budget the worker stops sizing, logs a warning naming this setting, and ingests; the manifest does not fail, and its byte total is learned file by file, so the percentage may be missing or move backwards until every file has been opened. Must be `> 0`. |
| `HFS_BULK_SUBMIT_MAX_ATTEMPTS` | `3` | Claims one manifest may use in a row without making progress. A run that crashes the worker, hangs, or loses its lease leaves the manifest to be claimed again; the claim past this cap fails it, with an error artifact saying it was abandoned after N attempts when the output store accepts that write, instead of running it again. A graceful-shutdown release gives its claim back, so rolling restarts do not count. A run that walks an input file to its end, or commits entries beyond the lines an earlier run of that file reached, clears the count, so only consecutive runs that advance nothing reach the cap (on the S3 backend only a finished file counts as progress). Must be at least 1. |
| `HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES` | `67108864` | Ceiling in decoded bytes on a fetched manifest, which is read whole; a larger body fails the manifest as soon as it passes the ceiling. Must be `> 0` |
| `HFS_BULK_SUBMIT_MAX_MANIFEST_FILES` | `10000` | Most files one manifest may list, `output` and `deleted` together; a manifest listing more fails with one error naming this setting, before any file is sized or fetched. Each failed or skipped file writes its own error artifact, status-manifest `error` entry and progress update, so this also bounds those per run of a manifest. Must be at least 1 |
| `HFS_BULK_SUBMIT_MAX_MANIFEST_SECS` | unset (no ceiling) | Opt-in wall-clock ceiling, in seconds, on one run of a manifest, from the moment a worker starts it. Past it the file being read fails like one that could not be read to its end (the batches already read from it are written), the files not yet started are not fetched and are recorded as failed files whose errors name this setting, and the manifest ends `failed` and is not run again. Resources already stored stay stored; the search sync, receipts and error artifacts are still written afterwards. Must be `> 0` when set |
| `HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES` | `1073741824` | Ceiling in decoded bytes on a JWE-encrypted input file, which is buffered whole; unencrypted NDJSON streams and has no ceiling. Memory per file is about 3.6 times its size; the budget below bounds the total. Must be `> 0` |
| `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES` | `0` | Memory in bytes that the JWE-encrypted input files in flight may hold together across every worker of the process; `0` is four times the ceiling above (4 GiB by default). A file is charged four times its declared length before its body is read; a body of undeclared length (`gzip`, chunked) is charged four times what has arrived, 64 KiB of body at a time (#3541), and a `zip` JWE or the JSON serialization four times the ceiling once downloaded. It keeps the size of its plaintext until it has been read. A file whose charge (or next step) is not free gives back what it holds, drops its response, waits holding nothing and is requested again, so under contention a file is requested twice or three times (a problem for single-use file URLs). Must be `0` or at least four times the ceiling above |
| `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT` | `600` | Seconds one JWE-encrypted input file may wait for the budget above, all its waits together; past it the file fails with an error naming this setting and is not fetched again, so its worker is not held. The wait is not charged to `HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET`. Must be `> 0` |
| `HFS_BULK_SUBMIT_SKIP_UNCHANGED` | `false` | SQLite and PostgreSQL: leave a stored resource untouched when the submitted one is identical to it apart from `meta.versionId`/`meta.lastUpdated`, so replaying a manifest writes no new versions, history rows or index rows. The entry's receipt still reads `success` |
| `HFS_BULK_SUBMIT_RECEIPT_MODE` | `all` | PostgreSQL: which per-entry receipts are stored in `bulk_entry_results` (`all` or `errors_only`; the parser also accepts `errors-only` and any letter case). `all` (default) stores one for every entry with unchanged `COUNT(*)` entry counts and unchanged `mark_entries_unindexed` updates. `errors_only` (opt-in) stores one only for entries that did not succeed (or carry an `OperationOutcome`): entry counts derive `success` from `bulk_manifests.total_entries` less non-success rows, a retry deletes stale error receipts for lines that now succeed (checked once per file via an `EXISTS` probe when the stream starts; stale-error cleanup may be skipped if a concurrent worker writes an error receipt after that probe under lease overlap), `mark_entries_unindexed` records synthetic error receipts for unmatched entries, the deferred reindex falls back to type- and time-scoping, and the status manifest's `output` lists no ingested resource. Refused at startup on an Elasticsearch composite with `HFS_BULK_SUBMIT_DEFER_INDEXING=true` and no automatic reindex hook (post-ingest ES sync reads stored success receipts). Do not switch modes in the middle of a manifest (leaves a partial receipt ledger). Unfiltered `get_entry_results_page` keyset walks use a `(manifest_id, file_url, line_number)` row comparison paired with `manifest_id <= $4` and `ORDER BY manifest_id, file_url, line_number` so PostgreSQL stays on `bulk_entry_results_pkey` even before `ANALYZE` runs |
| `HFS_BULK_SUBMIT_RECORD_CHANGES` | `true` | PostgreSQL records creates and updates for rollback. With `false`, the first batch creates `bulk_submissions_untracked_changes` if needed. Batches mark submissions there instead of recording changes. Readers configured with `false` reject marked submissions with `InvalidState` (conflict). Default readers do not check the marker. Use the same setting across instances and keep it until the affected submissions expire. |
| `HFS_BULK_SUBMIT_CHUNKED_PURGE` | `false` | PostgreSQL expires a submission with one atomic cascading delete by default. With `true`, it commits a `purging` status, then deletes changes and receipts in keyset-guided batches of up to 10,000 rows serialized per chunk by a 56-bit tagged transaction-scoped `pg_try_advisory_xact_lock` paired with a parent-status recheck and non-blocking `FOR UPDATE SKIP LOCKED` on claim and final parent deletion (no session lock held across transactions; lock contention only skips until the next sweep without losing work). Concurrent child `UPDATE`s retry the chunk instead of exiting early; rows concurrently inserted behind an already-advanced cursor are still removed by the parent `ON DELETE CASCADE` with no orphans. Direct SQL readers can see intermediate states while it is enabled. PG14: before `ANALYZE` runs on `bulk_entry_results`, the plan may differ (`idx_bulk_entry_results_outcome` + `Sort`); PG15+ and analyzed tables stay on `bulk_entry_results_pkey`. Use the same setting on every instance. Before disabling it, let the expiry sweep finish all interrupted `purging` rows — default sweeps ignore them and default rollback methods cannot detect partial logs. |
| `HFS_BULK_SUBMIT_SKIP_NULL_PURGE_UPDATES` | `false` | PostgreSQL resource and type purges can skip updating change rows whose prior content is already NULL. This also skips the corresponding row locks and row triggers. |
| `HFS_BULK_SUBMIT_INDEX_QUEUE` | `16` | Committed batches each index-during-ingest writer may hold queued. Measured: a queue of `32` on top of coalesce `16` made ingest a further 65 % slower |
| `HFS_BULK_SUBMIT_INDEX_CONCURRENCY` | `4` | Index-during-ingest writer tasks. A resource always goes to the same writer, chosen by a hash of type and id, so its versions reach the secondary in order |
| `HFS_BULK_SUBMIT_INDEX_COALESCE` | `4` | Queued batches one writer merges into a single write to the secondary. Measured: `16` made ingest 34 % slower |
| `HFS_BULK_SUBMIT_INDEX_MAX_WAIT` | `30` | Seconds the ingest waits for room in a writer's queue while the secondary accepts no write at all, and the longest one write may take. While writes keep completing the ingest waits (backpressure, #1640); past the limit the batch is marked unindexed and left to the deferred reindex |
| `HFS_BULK_SUBMIT_INDEX_PAGE_BYTES` | `33554432` | Most bytes of resource content one write to the secondary carries; a larger page goes out in several writes, each within its own `INDEX_MAX_WAIT`. `0` = unbounded (#939) |
| `HFS_BULK_SUBMIT_INDEX_QUEUE_BYTES` | `67108864` | Most bytes of resource content each index-during-ingest writer holds, queued and being written, before the ingest waits for it; it bounds memory where `HFS_BULK_SUBMIT_INDEX_QUEUE` only counts batches. `0` = unbounded (#1640) |
| `HFS_BULK_SUBMIT_INDEX_IN_FLIGHT_BYTES` | `33554432` | Most bytes of resource content all writers together have in writes to the secondary at once; it also caps `HFS_BULK_SUBMIT_INDEX_PAGE_BYTES`. A write's `HFS_BULK_SUBMIT_INDEX_MAX_WAIT` starts when it has its share. `0` = unbounded (#1640) |
| `HFS_BULK_SUBMIT_S3_INGEST_CONCURRENCY` | `64` | S3 only: entries one batch writes at once (serial when the batch repeats an id or `max_errors` > 0). Was `8`: 71,704 resources on single-node MinIO 87–91 s at `8`, 36–40 s at `64`. Raise it for AWS S3 (latency-bound) |
| `HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY` | `4` | MongoDB inline indexing only: concurrent `search_index` inserts per batch. 71,704 resources: 31.4 s before the parallel batch path, 13.3 s at `4`, 21.5 s at `1`, ~12 s at `8` |
| `HFS_BULK_SUBMIT_DEFER_INDEXING` | `true`; `false` on `*-elasticsearch` modes | Default `false` on Elasticsearch composites since #1749 (index each committed batch during the ingest; the deferred reindex repairs only what the sink rejected). Where the primary owns search: bulk fast-load (#903): ingest without search-index/FTS writes, then rebuild with an automatic per-type reindex when each manifest finishes. Default since #946; honoured on MongoDB only since #1000, where it was silently inert. Read once at startup, not per submission. A restart before that rebuild lands leaves the data stored but not fully searchable until startup re-fires it, continuing from its last checkpoint (#1125, #4342; SQLite, PostgreSQL and MongoDB job stores, not S3 — #1283); set `false` to close that window — see Ingest performance. On a composite with Elasticsearch, `false` selects index-during-ingest (#1127) through the `HFS_BULK_SUBMIT_INDEX_*` writers below; the former `HFS_BULK_SUBMIT_INDEX_DURING_INGEST` was folded into this switch (#1242) and a server started with it refuses to start, naming the replacement |
| `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD` | `false` | SQLite: the deferred rebuild drops the seven large `search_index` value indexes (`idx_search_token`, `_string`, `_string_folded`, `_reference`, `_reference_display`, `_date`, `_date_end` — ~97 % of value-index entries) for its duration and builds them once, sorted, at the end; the eight small ones stay maintained, because each `CREATE INDEX` is a full scan of the table whatever the index's size (8.3 s each on a 12 M-row table under a 3 GB cap). Searches on the dropped indexes run unindexed for every tenant while a rebuild runs, and the final build holds the write lock. Stays off by default: with the set-based page write the default mode rebuilt 900k resources under a 3 GB memory cap in 134 s against 150 s in this mode (the tail re-reads the table once per dropped index: 22 GB of reads there); this mode only wins on small loads (8.3 s against 10.2 s at 72k), where it buys seconds at the cost of unindexed search. For an initial load on a server not serving traffic. Self-heals at startup if a process died inside the window. PostgreSQL too: write side of a 72k rebuild ~27% faster at width 1 (~5% at width 8), 31% less WAL at 300k (wall within noise there); the window is shared across processes (session advisory lock) and dropped index definitions are recorded in `search_index_deferred_indexes` |
| `HFS_SQLITE_INDEX_BUILD_THREADS` | `4` | SQLite: `PRAGMA threads` for the `CREATE INDEX` tail of `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD`, on the building connection only (sorter worker threads; `0` = SQLite's single-threaded sort). Reset afterwards |
| `HFS_SQLITE_INDEX_BUILD_CACHE_KB` | `262144` | SQLite: `PRAGMA cache_size` (KiB) of that building connection for the tail; it also sizes the sorter's in-memory runs, of which up to `threads + 1` are held, so the tail's memory is about `(threads + 1) × min(cache, 512 MiB)` — 1.25 GB with the defaults. Reset to the pool's 64 MiB afterwards |
| `HFS_PG_BULK_INDEX_BUILD_CONCURRENCY` | `4` | PostgreSQL bulk index rebuild: `search_index` indexes built at once when the window closes |
| `HFS_PG_BULK_INDEX_MAINTENANCE_WORK_MEM` | `256MB` | PostgreSQL bulk index rebuild and concurrent `idx_resources_patient_refs_v1` rebuild: `maintenance_work_mem` for each index build; plain sizes only (`512MB`, `2GB`, `65536kB`) |
| `HFS_PG_PATIENT_EXPORT_INDEX` | `eager` | PostgreSQL: controls when `idx_resources_patient_refs_v1` (the GIN index on `resources` read only by Patient/Group `$export`) is built and maintained. `eager` (default) maintains it on every write, matching existing behavior with no schema version bump. `deferred` (opt-in) drops it around qualifying `$bulk-submit` ingests (`HFS_BULK_SUBMIT_DEFER_INDEXING=true`, taking `ACCESS EXCLUSIVE` on `resources` under `lock_timeout = 2 s` per attempt for up to 3 attempts with 250 ms / 500 ms backoff — queueing `resources` traffic for at most 2 s per attempt behind a long reader before rolling back and keeping the index active — waiting at most 30 s for another process's exclusive lock; skipped for manifests under 5% of tables over 100k rows) and rebuilds it with `CREATE INDEX CONCURRENTLY` when the window closes (recorded in `search_index_deferred_indexes` with `scope = 'patient_export_index'`; if a rebuild fails it is not retried in the background, staying recorded for the next qualifying ingest end or server restart). `on_demand` (opt-in) skips the startup build and creates it `CONCURRENTLY` on the first Patient or Group `$export` (clearing any orphaned defer record on startup and backing off exponentially on repeated build failures). While absent, patient-scoped `$export` falls back to the tenant-scoped JSON predicate. All instances sharing a database must use the same mode (an `eager` instance caches readiness at startup and does not re-check the catalog if another instance drops the index). Rollback: default `eager` needs no rollback steps; before rolling back a `deferred`/`on_demand` deployment to an older binary predating `search_index_deferred_indexes.scope`, ensure no `patient_export_index` row remains in `search_index_deferred_indexes` (an older binary's startup heal ignores `scope` and would rebuild it with a blocking `CREATE INDEX`) |
| `HFS_BULK_SUBMIT_REINDEX_SINCE_MARGIN` | `900` | Seconds subtracted from a manifest's registration time to get the `last_updated` floor its deferred rebuild starts at (#945 L3): the rebuild after a manifest walks only resources of its types stored since then instead of the types whole, tenant-wide, so a 5,000-resource increment into a tenant of millions costs the 5,000. Clock skew between the node that registered the manifest and the one that ingested it must stay within the margin, or rows stamped before the floor stay unindexed until a manual `$reindex` of their type. A source without a time index (S3) falls back to the whole types. The restart resume (#1125) uses the same floor, and a rebuild continued from a checkpoint keeps the floor it began with (#4342) |
| `HFS_BULK_SUBMIT_REINDEX_IDS_MAX` | `50000` | Up to this many entries, a finished manifest's receipts (`bulk_entry_results`, every `success` line) name the resources its deferred rebuild fetches one by one — exact on every backend, S3 included (point GETs, no LIST). Above it, or at `0`, the rebuild is scoped by time instead. A manual `$reindex` without `updatedSince` still walks the whole scope |
| `HFS_REINDEX_BATCH_SIZE` | `1000` | Page size of the automatic deferred rebuild (`DEFERRED_REINDEX_BATCH_SIZE`), reaching `ReindexOnFinish`. `POST $reindex` keeps its own `batchSize` (default 100), capped at 10,000 |
| `HFS_REINDEX_STREAMS` | `auto` | Page streams per resource type of the automatic search-index rebuild: each type is split into that many id ranges, fetched and written at once. `auto` is half the cores, at most 8; `1` keeps one serial page loop. Every writer caps it: SQLite runs one stream (one writer), standalone PostgreSQL at most `HFS_POSTGRES_REINDEX_WIDTH`, MongoDB at most 8 (and its pool), Elasticsearch 8. Manual `POST $reindex` runs use `auto` |
| `HFS_POSTGRES_REINDEX_WIDTH` | `auto` | Concurrent write groups of the search-index rebuild on the standalone `postgres` backend. `auto` is a quarter of the connection pool, at most 8 (pools of 32 and more reach 8); an explicit value is capped by the pool. No longer follows `HFS_BULK_SUBMIT_FILE_CONCURRENCY`. Ignored on composites (pg-es), where PostgreSQL is not a rebuild writer |
| `HFS_ELASTICSEARCH_BULK_MAX_BYTES` | `10485760` | ES composites: byte cap per `_bulk` request body (10 MiB), on top of the 500-operation cap. Applies to the ingest sync and to every rebuild |
| `HFS_ELASTICSEARCH_REQUEST_TIMEOUT_MS` | `30000` | ES composites: timeout of every Elasticsearch request, `_bulk` included. A timed-out `_bulk` is split in half and resent, down to one document |
| `HFS_ELASTICSEARCH_REINDEX_REFRESH` | unset | ES composites: `refresh` for `$reindex` and deferred-rebuild writes (`false`/`wait_for`/`true`); unset = no per-request refresh on those bulk writes, whatever `HFS_ELASTICSEARCH_WRITE_REFRESH` says (#1749) |
| `HFS_BULK_SUBMIT_LEASE_DURATION` | `60` | Manifest lease length in seconds; must exceed heartbeat |
| `HFS_WORKER_SHUTDOWN_TIMEOUT` | `20` | Seconds a graceful shutdown waits for the bulk export and submit workers to stop and release their leases (#1531). A released manifest is claimable by another instance at once; the next run skips the output files this one walked to their end and re-walks only the rest (#1610), whose committed entries upsert idempotently. Past the deadline, leases lapse after the lease duration as before |
| `HFS_BULK_SUBMIT_HEARTBEAT_INTERVAL` | `20` | Worker heartbeat cadence in seconds |
| `HFS_BULK_SUBMIT_CLEANUP_INTERVAL` | `300` | Cleanup scan interval in seconds |
| `HFS_BULK_SUBMIT_OUTPUT_TTL` | `86400` | Retention in seconds, measured from a submission's last activity (`updated_at`); see the retention rule under Notes |
| `HFS_BULK_SUBMIT_FILE_URL_TTL` | `3600` | Pre-signed artifact URL lifetime in seconds |
| `HFS_BULK_SUBMIT_MANIFEST_PAGE_SIZE` | `1000` | Max entries per status-manifest page; `0` disables pagination |
| `HFS_BULK_SUBMIT_CLIENT_ID` | none | OAuth client_id for fetching protected provider files |
| `HFS_BULK_SUBMIT_PRIVATE_KEY` | none | PEM key for `private_key_jwt` client assertion; with `ES384` its public half is served, unauthenticated, at `GET /.well-known/bulk-submit-jwks.json` |
| `HFS_BULK_SUBMIT_SIGNING_ALG` | `ES384` | `ES384` or `RS384`; with `RS384` no key is published and assertions carry no `kid` |
| `HFS_BULK_SUBMIT_OUTBOUND_SCOPE` | `system/*.rs` | Read scope requested for file-retrieval tokens; never `system/bulk-submit` |
| `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` | none | Comma-separated entries naming the origins (`scheme://host[:port]`) trusted as Data Providers: a bare origin, or `provider=>destination1\|destination2` (a token endpoint's origin and the origins that may receive its tokens). A token goes only to its token endpoint's origin and to the destinations named for it, never to another listed origin (breaking change for bare lists that relied on any listed origin receiving any token). Set, every `$bulk-submit` fetch (`manifestUrl`, `oauthMetadataUrl`, the token endpoint, manifest output URLs, redirects) must be at a listed origin and a kick-off naming another one is `400`. The `oauthMetadataUrl`, each redirect of it and the token endpoint must be at a provider origin (a bare origin or the left of `=>`): an origin named only as a destination is fetched from and receives the named provider's tokens, but is not accepted as a metadata origin or token endpoint (behaviour change, #3632: list it bare as well to give it both roles). Unset, any public origin is fetched (no loopback, private or link-local address unless `HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS=true`), a token goes only to its token endpoint's origin, and the status, transport error or body detail (manifest parse error, failed decryption, body above its ceiling) of a failed fetch stays in the server log; a body that is not a JSON object with an `output` array fails the manifest. An entry with a path, query or fragment, or with `=>` and no destination, fails startup. The web UI Import page signs the bulk-submit client assertion only for token endpoints at provider origins, not at an origin named only as a destination; unset, it refuses backend-services authentication |
| `HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS` | `false` | With no trusted providers listed, lets `$bulk-submit` reach loopback, private (RFC 1918 / RFC 4193), link-local (cloud metadata) and shared addresses. Off, such a literal host is refused before any request (kick-off `400`) and a name is resolved through a resolver that drops them. Local development and CI fixtures only; no effect with `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` set |
| `HFS_BULK_SUBMIT_PROVIDER_TENANTS` | none | Comma-separated `location=tenant1|tenant2` entries mapping each Data Provider location to the tenants that may have HFS use its outbound identity there. A location is an origin, or an origin and a path prefix (`https://ehr.example/org-a`, whole segments) for providers sharing one origin. Under a path prefix, a URL whose path has a percent-encoded slash or backslash, a `;` (path parameter, for example `;jsessionid=`) or `%25` is refused, because some servers read it as another path; an origin-only entry has no such restriction. The `oauthMetadataUrl`, the token endpoint, the `manifestUrl` and every output URL must each be at a location mapped to the tenant, so the authorization server and the data location are both listed. With outbound OAuth configured, a kick-off naming an `oauthMetadataUrl` is `403` when that URL or the `manifestUrl` is unmapped, and so is the worker's token request for any unmapped URL; unset maps none (breaking change for deployments that already used outbound OAuth). Tokens are cached per tenant. Malformed entries fail startup; no effect without `HFS_BULK_SUBMIT_CLIENT_ID` + `HFS_BULK_SUBMIT_PRIVATE_KEY` |
| `HFS_BULK_SUBMIT_PROVIDER_CLIENTS` | none | Comma-separated `location=client1\|client2` entries restricting Data Provider locations to the authenticated clients (token `sub`, byte for byte) for which HFS may use its outbound identity there (#3249). Locations are parsed as in `HFS_BULK_SUBMIT_PROVIDER_TENANTS`; the longest covering listed location decides, an uncovered URL is unrestricted, and the tenant mapping still applies. Since uncovered is open, a path is matched under every lenient reading (`path_readings`: as written and percent-decoded until stable, segments resolved, lower case), so `/org-%61` and `//ORG-A` count as `/org-a`. Server-wide, `sub` only (no issuer). With outbound OAuth configured, a kick-off naming an `oauthMetadataUrl` is `403` when that URL or the `manifestUrl` is at a listed location not listing its client; the worker re-checks the metadata URL, token endpoint, manifest and output URLs against the submission's recorded owner (`ManifestWorkerView::owner_subject`) and fails the manifest before any token request. Unset restricts nothing. Auth disabled: no client, so a listed location admits nothing (startup warning); also warns without outbound OAuth. Malformed entries fail startup |
| `HFS_BULK_SUBMIT_SUBMITTERS` | none | Comma-separated `client=system\|value` entries binding each authenticated client (the token's `sub`, byte for byte) to the submitter Identifiers it may use; a client using several is listed once per Identifier. The Identifier splits at the first `\|`; it matches a kick-off's `submitter` when `system` and `value` are byte-equal, and `client=\|value` matches a submitter with no or an empty `system`. Set, a `$bulk-submit` or `$bulk-submit-status` kick-off naming an unmapped submitter is `403` with an OperationOutcome, before any submission is looked up or created (#2701). Unset, any client may name any submitter (unchanged) and, with auth on, the server warns at startup. Malformed entries fail startup; no effect with auth disabled (warns if set) |
| `HFS_BULK_SUBMIT_ALLOW_OUTBOUND_OAUTH_WITHOUT_AUTH` | `false` | Lets the outbound identity be used while authentication is disabled. Off, a server with `HFS_BULK_SUBMIT_CLIENT_ID` + `HFS_BULK_SUBMIT_PRIVATE_KEY` set and authentication disabled refuses to start (breaking change): the tenant is then whatever the caller sends, so the provider mapping confines nothing. On, it starts and warns. Local development and CI only; no effect with authentication enabled or without outbound OAuth |
| `HFS_BULK_SUBMIT_RETRY_AFTER` | `120` | `Retry-After` seconds advertised on an in-progress status poll once ingestion has started |
| `HFS_BULK_SUBMIT_PRE_INGEST_RETRY_AFTER` | `10` | `Retry-After` seconds advertised while pre-ingest (queued / reading manifest / sizing / downloading); clamped to `RETRY_AFTER` and to `POLL_RATE_WINDOW / POLL_RATE_LIMIT` |
| `HFS_BULK_SUBMIT_POLL_RATE_LIMIT` | `10` | Status polls per client, per submission, per window, and `404`s for the token on poll, cancel and file per client across all its tokens (checked before the lookup); `0` disables |
| `HFS_BULK_SUBMIT_POLL_RATE_WINDOW` | `60` | Sliding window for the poll rate limit, in seconds |
| `HFS_BULK_SUBMIT_BLOCK_CONCURRENT_SUBMISSION` | `false` | Reject a new submission while one is in-progress; returns `429` |
| `HFS_BULK_SUBMIT_DECRYPTION_KEY` | none | P-256/P-384 private key(s) for `ECDH-ES*` `fileEncryptionKey` unwrapping — PEM (PKCS#8/SEC1) or a JWK / JWK Set |
| `HFS_BULK_SUBMIT_SECRETS_KEY` | none | Key material (any random secret of 32+ characters, e.g. `openssl rand -base64 32`) the stored `fileRequestHeader` values and `fileEncryptionKey` are sealed under; same value on every instance. Unset: sealed under a per-process in-memory key, so such a manifest fails if unfinished at a restart or claimed by another instance |

`HFS_COMPOSITE_SYNC_MODE` (documented in `/run-hfs-server`) also affects bulk submit on composite deployments: `asynchronous` (default) queues the secondary sync; the bulk-submit receipt then cannot reflect search-index failures and the drift check is skipped.

Job state reuses the same backend as the FHIR resources — unlike bulk *export*, which sidecars its job store on MongoDB and S3. Every backend that runs `$bulk-submit` hosts its own: SQLite shares `./data/hfs.db`, PostgreSQL shares `HFS_DATABASE_URL`, MongoDB uses its own `bulk_*` collections, and S3 keeps the lease and artifact state in the same objects its ingestion engine already writes (compare-and-swapped against the object ETag). Bulk submit is therefore available on `sqlite`, `postgres`, `mongodb`, `s3`, and their `-elasticsearch` composites; other backends return `501`.

The backend capability splits into `BulkSubmitIngest` (the synchronous `BulkSubmitProvider` ingestion engine) and `BulkSubmitRestWorker` (full `$bulk-submit` REST worker/job-store). All four advertise both, with one exception: an S3 backend in `BucketPerTenant` mode with no `default_system_bucket` has nowhere tenant-independent to keep the worker's claim queue and poll-token index, so it advertises only `BulkSubmitIngest` and `$bulk-submit` reports `501` — the same axis that gates the per-user settings store. In the `hfs` binary that is `HFS_S3_TENANCY=bucket-per-tenant` without `HFS_S3_SYSTEM_BUCKET` (#1598).

## Behavior Notes

- HFS is the Data Consumer: it fetches the provider's `manifestUrl` and files; it does not receive pushed data inline.
- A status-only kick-off (no `manifestUrl`, no `replacesManifestUrl`) that restates the terminal status a submission already has — `completed` on a `complete` submission, `stopped` on an `aborted` one — answers `200` again (#998): a Data Provider whose first close-out timed out client-side while the server committed it can only re-send, and a `409` would read as a refusal. Anything else against a terminal submission (a manifest, a replacement, the other terminal status) is still `409`.
- `BulkSubmitProvider::get_submission_status` is a point read of the submission row/document on every backend (PostgreSQL since #1154, MongoDB and SQLite since #998); `get_submission` is the one that aggregates receipts, so never call it on a status poll, a status-only kick-off, or the lease keeper's abort watch. `complete_submission` returns `()` for the same reason — it no longer re-reads the summary. Measured at 11M receipts on MongoDB, the aggregation was ~26s per call.
- The Import page (`crates/ui/src/bulk_import.rs`) keeps a status change the recipient never *answered* (timeout, refused connection) as `pendingStatus` on the submission and re-sends it from the status card's refresh every 15s, up to 10 attempts, while the page is open; a refusal (any non-2xx answer) is never retried. Operator writes go through a compare-and-swap that re-loads and re-applies on a version conflict, so a *Mark completed* pressed during a live ingest no longer loses the race to the 5s status poll.
- For `requiresAccessToken` files, HFS acquires a read-scoped token via SMART Backend Services using `client_credentials` and `private_key_jwt` when `HFS_BULK_SUBMIT_CLIENT_ID` and `HFS_BULK_SUBMIT_PRIVATE_KEY` are set. An authorization server metadata document or a token response over 1 MiB is not read past that size: no token is obtained and the file fetch fails (#3682).
- HFS publishes the public half of that signing key at `GET /.well-known/bulk-submit-jwks.json` (no authentication), so a recipient's authorization server can register the URL as the client's `jwks_uri`. Assertions, from the bulk-submit consumer and from the Import page, carry a `kid` header that is the key's RFC 7638 thumbprint. With `RS384` the key set is empty and assertions carry no `kid` (RSA key derivation is not offered: RUSTSEC-2023-0071), so an RS384 deployment registers its public key with the recipient out of band. One key is published, so there is no rotation overlap window.
- HFS presents that identity at a provider only for tenants mapped to it in `HFS_BULK_SUBMIT_PROVIDER_TENANTS`: the kick-off refuses an unmapped `oauthMetadataUrl` with `403` (the OperationOutcome names the origin and the entry to add), the worker refuses the token request for an unmapped metadata URL or token endpoint, and the token cache key is `(tenant, token_endpoint, scope)`. The mapping also binds where the token goes: with an `oauthMetadataUrl` the kick-off refuses an unmapped `manifestUrl` with `403`, and the worker attaches the token only to a manifest or output URL at a location mapped to the tenant, so a tenant mapped to an authorization server that several providers share cannot pull another provider's data. The token source (`FileTokenProvider::token`) sees only the URL a token is requested for, so the fetcher sends a token-bearing manifest GET, size probe (`HEAD`) or file GET with clients built on `TrustedProviders::token_redirect_policy` (#3733): a redirect within the host and port it redirects from, the only hop reqwest keeps `Authorization` on, is not followed and fails the request with an error naming the redirect (the probe returns no size). A redirect to another host is followed without the token; requests without a token follow redirects as before. An origin-only entry maps every path, and so every provider, on that origin. With no mapping every such kick-off is refused and the server warns at startup. With authentication disabled the server refuses to start while the outbound identity is configured, unless `HFS_BULK_SUBMIT_ALLOW_OUTBOUND_OAUTH_WITHOUT_AUTH=true` (it then warns).
- `HFS_BULK_SUBMIT_PROVIDER_CLIENTS` narrows that mapping to clients (#3249): at a listed location HFS uses its identity only for a listed client. The kick-off checks the caller (`principal.subject`, as `HFS_BULK_SUBMIT_SUBMITTERS` does); the worker checks the submission's recorded owner, which `get_manifest_for_worker` reads from the submission row on every backend into `ManifestWorkerView::owner_subject` and which reaches `FileTokenProvider::token` through the `owner` argument of every `SubmitInputFetcher` method. A refusal is `FileTokenError::UnboundClient`, raised before discovery, the token request and the cache. A missing owner (auth off, or none recorded) matches no listed location. A new `SubmitInputFetcher` or `FileTokenProvider` wrapper must forward `owner`.
- If credentials are absent for `requiresAccessToken` files, fetches record a manifest-level error.
- The token is attached only to a request whose origin is the token endpoint's own or one that `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` names as a destination of that token endpoint's origin (`https://auth.a.example=>https://fhir.a.example|https://files.a.example`); the submitter chooses the metadata, manifest and file URLs, so a token minted at one provider's endpoint must not travel to a host the submitter picked, another listed provider's included. Any other request fails with a manifest-level error naming the `=>` entry to add, so a provider whose files live on another host than its authorization server needs that host named as its destination. A destination is a file host only: `TrustedProviders` keeps the provider origins (bare entries and left sides of `=>`) apart from the origins named only as a destination, and only a provider origin may serve the `oauthMetadataUrl` (kick-off `400` otherwise), be a hop of the metadata GET, be the token endpoint, or be handed to the Import page (`TrustedProviders::providers`) (#3632). Never name a shared, multi-customer origin (path-style `https://s3.amazonaws.com`, `https://storage.googleapis.com`) as a destination: whoever can host content there receives the provider's tokens. Presigned URLs carry their own credential and need no bearer, so their host needs no `=>` entry. The same list confines the fetches: with it set HFS sends no request, redirects included, outside the listed origins; without it the HTTP status, transport error or body detail (manifest parse error, failed decryption, unsupported `Content-Encoding`, body above its ceiling, a transfer that broke mid-body) of a failed fetch is logged, not written to the submitter's error artifact.
- `deleted` files, either transaction Bundles or resource refs, are applied as deletes.
- Partial success remains `200` with a populated `error[]` array of OperationOutcome NDJSON. Per-entry errors leave the manifest `completed`; a file that could not be read to its end makes it `failed` (see below).
- Per-resource issues carry the `artifact-relatedArtifact` extension.
- Resources are ingested per the submission's import mode (`replace` by default); see the directives section above.
- NDJSON files stream to the ingestion engine; JWE-encrypted files are the exception and are buffered whole, since the authentication tag trails the ciphertext.
- JWE decryption for `fileEncryptionKey` is built unconditionally; the `bulk-submit-jwe` feature is a deprecated no-op.
- Both the manifest and each output/deleted file are decrypted. A plaintext file is rejected when a key was supplied; a plaintext manifest is tolerated with a warning.
- Supported `alg`: `dir`, `A128KW`/`A192KW`/`A256KW`, `A128GCMKW`/`A192GCMKW`/`A256GCMKW`, `ECDH-ES` and `ECDH-ES+A128KW`/`+A192KW`/`+A256KW`.
- Supported `enc`: `A128GCM`/`A192GCM`/`A256GCM`, `A128CBC-HS256`/`A192CBC-HS384`/`A256CBC-HS512`. `zip: "DEF"` is inflated. Compact plus flattened/general JSON serializations are accepted.
- `RSA-OAEP`/`RSA-OAEP-256` are deliberately rejected: the only pure-Rust RSA implementation carries RUSTSEC-2023-0071 (Marvin Attack timing sidechannel) with no fix. Use `ECDH-ES` for asymmetric CEK delivery. RSA private keys are rejected by the config loader too.
- `RSA1_5` and `PBES2-*` are also rejected; every error names the algorithm and the reason.
- `fileRequestHeader` values and `fileEncryptionKey` are sealed at rest on every backend (AES-256-GCM, `crates/persistence/src/core/bulk_submit_secrets.rs`, bound to tenant/submitter/submission/manifest) and dropped in the write that makes a manifest terminal. A backend must store them through `seal_fetch_secrets` / read through `open_fetch_secrets`, never as plain JSON; a value that does not open sets `ManifestWorkerView::fetch_secrets_error` and the worker fails the manifest before fetching.
- `fileEncryptionKey.value` may be base64url key material, an `oct` JWK, or itself a JWE delivering the CEK. The last form needs `HFS_BULK_SUBMIT_DECRYPTION_KEY` (P-256/P-384 PEM or JWK/JWK Set) — as do `ECDH-ES*` files.
- Status `link` and pagination: the status manifest is paginated at `HFS_BULK_SUBMIT_MANIFEST_PAGE_SIZE`
  entries (`output` + `outcome` + `deleted` combined). When more remain, `link` carries a single
  `{relation: next, url: .../bulk-submit-status/{token}?page=N}` entry; every other manifest field repeats
  identically on each page. Fetch pages from the status URL with `?page=N` (1-based) — out of range is `404`,
  malformed is `400`. Page size `0` disables pagination and yields one manifest with an empty `link`.
- Status-poll pacing: the `202` advertises `HFS_BULK_SUBMIT_RETRY_AFTER` once bytes or entries are being counted, and the shorter `HFS_BULK_SUBMIT_PRE_INGEST_RETRY_AFTER` before that (so the #953 phase reports `Queued - starting shortly` / `Reading manifest` / `Sizing N of M files` / `Downloading file N of M` are seen rather than slept through; once every file is pulled the counter line carries a trailing ` - Downloaded N of N files`, #1218), and a client that polls past `HFS_BULK_SUBMIT_POLL_RATE_LIMIT` within the window gets `429` plus a `Retry-After` pointing at the end of that window. Buckets are keyed by a SHA-256 digest of the poll token plus principal, falling back to peer address (an IPv6 peer by its /64 network, `HFS_RATE_LIMIT_IPV6_PREFIX`, and by its /48 at 16 times the limit, `HFS_RATE_LIMIT_IPV6_WIDE_PREFIX` / `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR`); the check runs before any job-store work, so throttled polls stay cheap, and a bucket whose window has lapsed is pruned rather than kept for the day.
- File fan-out is backend-aware. `HFS_BULK_SUBMIT_FILE_CONCURRENCY` is honoured as configured on PostgreSQL, MongoDB, and S3. SQLite does not support file fan-out: `effective_file_concurrency` returns `1` there whatever the operator configured, and a `WARN` at startup names the configured and effective values. SQLite serialises writers, so fan-out above one queues batch writes behind one exclusive lock until they outlast `busy_timeout` and abort the manifest. On exact standalone PostgreSQL, an effective value above `1` runs admitted output files in independent Tokio tasks. Existing standalone PostgreSQL deployments configured above `1` change scheduling on upgrade. Setting `1` restores inline scheduling and also reduces file concurrency to one; there is no switch that keeps inline scheduling above `1`. MongoDB, S3, and every Elasticsearch composite, including PostgreSQL plus Elasticsearch, keep inline scheduling at their current effective concurrency.
- **An `output` file of an unknown type is refused without being fetched.** The `type` the manifest declares for a file must be, exactly (case-sensitively), a resource type of the submission's FHIR version. A file declaring anything else, or declaring no `type`, gets no size probe and no download; it writes a file-level `error` line quoting the type, and the manifest is published `failed`, like a file that could not be fetched. The other files are ingested. Files listed under `deleted` carry no `type` and are not judged by this check.
- **A file that cannot be read to its end fails the manifest (#1127).** Before #1127 a body that broke mid-stream abandoned the rest of that file, wrote one file-level `error` line, and still published the manifest `completed`, with nothing logged at `WARN` — measured at 4–8 truncated files per run against `python -m http.server`. Now any `output` or `deleted` file that cannot be fetched, or cannot be read to its end after the retries below, publishes the manifest as `failed`. The batches committed before the break stay stored, the receipts and the `error` artifact are still published, and the deferred reindex still runs, so what was stored becomes searchable. Per-entry problems (validation errors, processing errors, resources the secondary did not index) do not fail the manifest; they stay partial success. Consumers that read the manifest's status must treat `failed` as "some files are incomplete", not as "nothing was imported".
- **A broken body is resumed with `Range` before the file is given up.** The fetcher counts the bytes it has received on the wire. On a body error or read timeout it re-requests the file with `Range: bytes=<n>-` and `If-Range` set to the first response's `ETag` or `Last-Modified`, at most 3 times, backing off 1, 2 and 4 s. A `206` whose `Content-Range` starts at `n` continues the file where it broke. A `200` to a request that carried no validator is read from the start and its first `n` bytes are skipped. A `200` answering an `If-Range` means the file changed and fails it, as does a `416`. A response sent with `Content-Encoding` is not resumed by `Range`, since the offset would not match; it is retried whole only when no bytes had been handed to the ingest yet. JWE files are buffered whole anyway, so they retry the whole `GET`. Every break is logged at `WARN` with the redacted URL, the bytes consumed, the attempt and the error's full source chain — the plain `error decoding response body` that reached the artifact before hid the actual `ConnectionReset`.
- **Input URLs are redacted wherever HFS reports them (#1127).** The query string, the fragment and any `user:password@` are stripped before a manifest or file URL goes into an error message, the manifest's `error` artifact or the log, so a presigned URL's signature does not leak into artifacts other principals can read.
- **A lost lease is never silent (#1127).** On SQLite the worker renews the lease *before* the between-files WAL checkpoint, which now runs `PRAGMA wal_checkpoint(PASSIVE)` and then `TRUNCATE` under a 1 s busy timeout, logging WAL frames, bytes and duration at `info` (`WARN` past 5 s). Each heartbeat attempt runs on a blocking thread, so the lease keeper's timeout can fire while SQLite is locked. `LeaseLost`, a heartbeat that timed out and a manifest reclaimed from another worker's expired lease are each logged at `WARN`. Before #1127 a multi-gigabyte `TRUNCATE` or a slow secondary could hold the write lock until the lease expired unseen, and the sibling worker re-read every file from the first: +11 h on the 19M-resource run (measured, older code).
- **A reclaimed manifest resumes at the file boundary (#1610).** Every backend records each output file the worker walked to its end (`completed` on the per-file progress row on SQLite and PostgreSQL, on the `file_progress` entry on MongoDB, `completed_output_files` in the S3 manifest state), and the run that reclaims the manifest skips those files: they are neither sized nor fetched, and still count as done in the phase counters. The file in flight when the lease was lost is resumed past the highest line a committed batch charged (`max_line` on its progress row on SQLite, PostgreSQL and MongoDB): those lines are read but neither parsed nor ingested again, so the resources they carry keep their version. S3 keeps no per-file line progress, so its in-flight file is walked again from the top. A file whose stream was cut short (fetch or ingest failure, abort, shutdown) is never recorded as completed. Before this, a manifest replayed every file from the first after any reclaim, and a fault that recurred kept it replaying.
- **Re-walking a file does not inflate the manifest counters (#1127).** Progress is recorded per file and the manifest's counters are the sum over its files, so a file ingested again — after a reclaim, or on a replay — counts its entries once instead of once per pass (#998 saw `total_entries` 17.9 M for 11.2 M resources; the 19M run reported 37,911,730 for 18,955,865 receipts). Combined with `HFS_BULK_SUBMIT_SKIP_UNCHANGED` a replay leaves the database size and `resource_history` unchanged; without it every identical resource still becomes a new version.
- **The submission summary no longer scans the receipts (#1127, #998).** `get_submission` — read on every `$bulk-submit-status` poll and every few seconds by each running worker's lease keeper — is served from the manifest counters on SQLite, PostgreSQL and MongoDB instead of aggregating `bulk_entry_results`, which grows to one row per ingested resource. Its cost no longer grows with the import. The per-entry detail stays in the receipts and the status manifest's artifacts, which remain authoritative.
- **Elasticsearch `_bulk` requests are capped by bytes as well as operations.** A request holds at most 500 operations and 10 MiB, whichever comes first; an operation larger than the cap goes alone. Before #1127 only the count was capped, and a page of large `Provenance` documents failed chunk-wide as `backend unavailable` (most plausibly the client's 30 s request timeout), which made the deferred rebuild of the 1 % cut give up with 2,500 resources unindexed.
- The manifest bookkeeping and resource writes retry with bounded exponential backoff when SQLite reports the database busy or locked, instead of failing the ingest. The retry budget is an elapsed-time deadline bounded by the manifest lease, so a retrying write can never outlive the lease it holds. Every other error still surfaces on the first attempt.
- With `HFS_BULK_SUBMIT_DEFER_INDEXING=true` (bulk fast-load, #903 — **the default since #946**) ingestion skips the search-index and FTS writes and an automatic per-type reindex rebuilds them when each manifest finishes. Reads and history are complete throughout; search sees a manifest's resources once its reindex lands. That rebuild is started *after* the manifest is already terminal and is fire-and-forget (`bulk_submit_worker.rs` → `reindex.rs`, `tokio::spawn`), so `$bulk-submit-status` answers `200` while search is still incomplete, and the job itself lives only in an in-memory map. What survives a restart is the `index_pending` marker on the manifest, which startup re-fires, and the rebuild's checkpoint, which it continues from (both below); on a job store that cannot keep it (S3) a restart in that window is not recoverable on its own.
- Automatic deferred reindex requests share the coordinator owned by their `ReindexOperation` (#1087). One tenant has one active generation plus one pending, deduplicated type set. The process runs at most `W` automatic generations and retains at most `2W` tenant entries, where `W` is the existing `HFS_BULK_SUBMIT_WORKER_CONCURRENCY` value. Admission applies backpressure before it adds another tenant. HFS has no separate bulk-submit reindex-concurrency variable.
- The coordinator releases and reacquires its execution permit between generations so another admitted tenant can progress. Separate `ReindexOperation` instances remain independent because they can have different writer and registry sets. Explicit `$reindex` jobs bypass this coordinator and can overlap automatic work.
- Coordination and reindex job state are in memory and local to one HFS process. A restart loses the job ids and the queue; startup rebuilds the queue from the `index_pending` markers and continues an interrupted rebuild from its checkpoint (below; not on S3). Separate processes do not coordinate: a second instance that starts on the same database runs the same rebuild (#4032). Full-type scans remain in use for each first attempt, so a finite burst can still cause one active scan and one accumulated follow-up. Limiting work to successful manifest IDs was evaluated and deferred because the generic path lacks bounded receipt deduplication, current-resource handling for missing or deleted IDs, and consistent semantics for every composite target.
- The coordination logic is common to standalone SQLite, PostgreSQL, and MongoDB plus the Elasticsearch composites that wire reindex. Current performance evidence is PostgreSQL-only; do not claim equivalent latency or database-work improvements for the other backends without measuring them. See `crates/hfs/tests/bulk_submit/REINDEX_COORDINATION_BENCHMARK.md`.
- MongoDB ingests a batch, not an entry: one `find` resolves which of the batch's ids already exist, then one `insert` or `update` command per collection writes the whole batch (`backends/mongodb/bulk_ingest.rs`). Before #1000 each entry cost ~9 round trips of its own — a `read`, `create`'s second existence probe, the resource and history inserts, a search-index delete and insert, a transaction commit, the rollback record and the receipt — which pinned ingest at ~60–76 resources/s with `mongod` two-thirds idle. The batch flush is a sequence of commands rather than one transaction. Every command is retried on a transient driver error (`RetryableError`/`RetryableWriteError` label, I/O error, cleared pool — not a server-selection timeout) with 100 ms doubling backoff capped at 1 s over six attempts, checking the submission's cancel token before each sleep; a retry never duplicates what an earlier attempt landed (resources are re-read and matched on version + the batch's own `last_updated` + content, history and rollback rows dedupe on their unique keys, the search index is cleared before re-insert). When a stage outlives its retries the batch's entries get `processing-error` receipts with issue code `transient` and the file continues with its next batch, so `max_errors`/`continue_on_error` govern backend failures too (#1001); re-submitting the file converges. Only a receipt write that itself fails after retries still aborts the file. The manifest counters are a `$inc` and may over-count one batch if a retried attempt had actually landed — the receipts are authoritative.
- **On a composite deployment (primary + Elasticsearch), the ingest engine does not reach the secondary by itself.** Ingestion runs on the *primary's* engine, and the primary deliberately skips its own indexing when search is offloaded — so `main.rs` wraps the primary's job store in `CompositeSubmitJobs`, which syncs each manifest's ingested resources into the secondary. Under the default deferred path (`HFS_BULK_SUBMIT_DEFER_INDEXING=true` with a reindex hook) the wrapper stays in the chain in `with_ingest_sync(false)` mode: its per-resource manifest sync is off, because the post-manifest rebuild fills Elasticsearch, but `rollback_change` still mirrors each revert to the secondaries and the #1125 ledger methods reach the primary. Before #1161 that path handed the worker the raw primary, so a rolled-back create stayed in Elasticsearch as an orphan that search matched and `GET` by id answered `404`. Abort does not delete ingested resources from the primary (#968), so it does not touch Elasticsearch either. Every composite mode must call `composite_submit_jobs(...)`; `mongo-es` and `s3-es` did not, and a completed import there was readable by id and invisible to every search — 15.27M of 15.28M resources on the reported deployment, with `GET` by id passing every smoke test (#1021). `crates/hfs/tests/bulk_submit/run_composite_es_index_check.sh` asserts the searchable count, not just readability, and is the guard against a fourth composite backend repeating it.
- The sync itself runs *before* the manifest's receipt is written (#1007), as an explicit worker step — not at `finish_manifest`, which no longer syncs by itself, so a manifest that already reached a terminal state is never re-synced by a restart; repair it with `$reindex`. A resource the secondary still rejects after its retries gets an entry result of `processing-error` in the receipt, carrying an OperationOutcome (`incomplete`) that names the `Type/id`, the rejecting backend, and `POST /{type}/$reindex` as the repair; the resource itself stays stored and readable by id, and the status's `failed_entries` counts it. If the rejection is Elasticsearch's nested-object limit (`The number of nested documents has exceeded the allowed limit`), `$reindex` fails the same way until `HFS_ELASTICSEARCH_NESTED_OBJECTS_LIMIT` (default 50000, raised on existing indices at startup) is above that resource's nested value count (#1050). Raising the limit is necessary but not sufficient: `$reindex` sends the same documents through the same `_bulk` path, and on `sqlite-elasticsearch` before #1125 every 500-document `Provenance` request failed as a whole at the transport level (`backend unavailable: elasticsearch`, `retryable: true`), so `$reindex` indexed none of them. Treat `$reindex` as the repair only once its status reports `errorCount` 0 for the type. Each failed resource is listed, with its error and whether it is retryable, in `GET /$reindex-status/{job_id}`.
- **Deferred rebuild survives a restart (#1125).** A manifest ingested with `HFS_BULK_SUBMIT_DEFER_INDEXING=true` records that it still owes a search-index rebuild (`bulk_manifests.index_pending`, SQLite schema v30). The write that makes the manifest terminal sets it too (`publish_manifest_artifacts` with `index_pending`: one transaction on SQLite and PostgreSQL, one document update on MongoDB), so a hard stop cannot leave a finished manifest without it. Before #4342 it was a second write, and a stop between the two lost the rebuild. A manifest that fails before its ingest starts sets no marker: what an earlier, interrupted run of it stored needs a manual `$reindex`. It is cleared when a rebuild finishes clean or with only permanent errors; one that failed twice or was cancelled keeps it, so the next start tries again. On startup the server scans for those manifests and re-fires the same hook, logging `resuming search-index rebuilds left outstanding by an earlier run`. PostgreSQL (schema v52: `bulk_manifests.index_pending` plus `index_pending_types`) and MongoDB (schema v15: the same two fields on `bulk_manifests` documents) record it too, storing the rebuild's types on the manifest rather than deriving them from one-row-per-resource entry results; a partial index on `index_pending` serves the startup scan on all three (#1283). The S3 job store does not record it, and with fast-load on HFS warns at startup that a restart mid-rebuild needs a manual `POST /$reindex`. `SubmitWorkerStorage::records_index_pending` says which store is which; a wrapper store must forward it with the three ledger methods and the five checkpoint methods, or the defaults silently store nothing.
- **An interrupted rebuild continues from its checkpoint (#4342).** While an automatic rebuild walks whole types (or a type from its time floor), it stores its progress in `search_reindex_checkpoints` next to the job store: one row or document per tenant with the scope (types, floor, manifests, fingerprint) and, per type and page stream, the cursor, the resources processed and whether it is done. Before #4342 every restart began again at 0 %.
  - **When it is written:** after the index rows it describes, never before: after the first page, then at most every 2 s, and at the end of each stream. A hard stop therefore repeats about 2 s of work. A page that leaves a resource to retry freezes the stored cursor of its stream there, so a restart cannot skip that resource. On SQLite a page that finds the database locked waits up to 5 times `busy_timeout` (5 x 30 s) before it counts as failed, so a run that stops after 3 failed pages in a row does so after about 450 s, and a cancellation waits for the page.
  - **What a restart logs:** `search index rebuild resuming from checkpoint`, once per type that was done (`done=true`) or under way (`done=false`), with `processed`. The `/ui` percentage continues from there. If every type was done and only the marker was left, the run reads no page and clears the marker. On SQLite that clear commits with `synchronous=FULL`, so a power loss does not bring the marker back.
  - **When it starts over:** `search index rebuild checkpoint discarded; starting over`, with a `reason`: the rebuild now covers a manifest the checkpoint does not name, the search parameters or the server build (version and git commit) changed, so an upgrade mid-rebuild repeats it, the floor is earlier, or the source rejected a stored cursor or id range (only that stream or type restarts). With Elasticsearch also when an index it was written to was replaced or lost writes (below). A tenant purge, purging a type, clearing the search index (`$reindex` with `clearOnly`, also when only Elasticsearch is cleared), or marking a covered manifest as pending again deletes the checkpoint; that also holds between a run reading the checkpoint and taking it over.
  - **Several manifests pending:** a manifest the checkpoint does not name does not discard it. The interrupted rebuild continues first (`continuing the interrupted search index rebuild first`), then the other manifests get a generation of their own, from its beginning.
  - **After running an older build (before #4342) on the same database: delete the checkpoint rows before starting the newer build.** The older build does not know the table, so its `$reindex` with `clearOnly` and its purges leave the rows, and nothing in the database tells the newer build. It then skips resources whose index rows are gone, and searches miss them (11,450 to 12,050 of 33,000 in a test). SQLite and PostgreSQL: `DELETE FROM search_reindex_checkpoints;`. MongoDB: `db.search_reindex_checkpoints.deleteMany({})`. If it already happened, run `$reindex`. For the same reason stop every replica to upgrade or to go back: do not mix both builds on one database.
  - **MongoDB permissions:** `readWrite` on the database is enough. A role that lists collections needs `find`, `insert`, `update` and `remove` on `search_reindex_checkpoints`; without them nothing else fails, the marker is still recorded, HFS logs a warning, and an interrupted rebuild starts over.
  - **Two servers on one database:** the last to start takes the checkpoint over, also when it rebuilds another manifest (there is one checkpoint per tenant); the other logs `the search index rebuild checkpoint was removed or taken over; continuing without it` and finishes its own walk. Both still do the work (#4032).
  - **Not covered:** `POST $reindex`; rebuilds by resource id (complete receipts, up to `HFS_BULK_SUBMIT_REINDEX_IDS_MAX`), which have no cursor: a generation takes whole manifests up to 50,000 resources and clears their markers when it ends, so a restart repeats at most the generation under way (more only if one manifest alone has more) and not the manifests before it; the type in progress when `HFS_REINDEX_TIME_SCOPED_PARALLEL=true` split it by time on PostgreSQL: those partitions cannot be set up again, so that type goes back to 0 % (finished types are still skipped; a single-type rebuild starts over); and S3, which keeps neither marker nor checkpoint.
  - **PostgreSQL statistics:** a rebuild of whole types, or of more than 50,000 resources by type and time, ends with an `ANALYZE` of `resources` and `search_index` (only `resources` on `postgres-elasticsearch`), because a crash of PostgreSQL resets the counters autovacuum decides by, and counts on a table with no statistics, or with those from before a large load of other types, hit the 30 s `statement_timeout`. A restarted server runs it once, after the last of the rebuilds it resumes, whatever their sizes and tenants. After any other rebuild (by resource id, or up to 50,000 resources by type and time, as with `errors_only` receipts) a table is analyzed only if it has no statistics or more than twice the pages in `pg_class.relpages`: on a large table it takes far longer than the submission. `VACUUM` and `CREATE INDEX` also update `relpages`, so this can miss growth, which is left to autovacuum. Small rebuilds that follow each other share one check. No `statement_timeout`, at most 30 s waiting for a lock; a failure only logs `could not refresh the planner statistics after a search index rebuild`. A crash that leaves no rebuild pending is not covered: run the `ANALYZE` by hand.
  - **With `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD`:** resuming works, but startup first rebuilds the indexes the interrupted run had dropped, and the resumed run drops and rebuilds them again unless nothing is left to do.
  - **With Elasticsearch:** the checkpoint is on the primary and the index is not, so it is only as safe as Elasticsearch's own durability. HFS leaves `index.translog.durability` at the server default (`request`, an fsync before each acknowledgement). With each save the checkpoint also records, per type, the index's `index.uuid` (and `index.history.uuid`) and the sequence number each primary shard has reached (`local_checkpoint`; `max_seq_no` with `async`). A resumed rebuild compares them and starts over if the index is another one (deleted, recreated, restored from a snapshot) or a shard went back (an older copy of the data directory put back, acknowledged writes lost with `async`). A running rebuild that notices it drops its checkpoint. If Elasticsearch cannot answer when a rebuild resumes, the run fails and the checkpoint stays; when a type starts, only that type is left out of the checkpoint, and a restart repeats it. The HFS user needs the `monitor` and `view_index_metadata` index privileges for this; without them the rebuild runs, but an interrupted one starts over. It does **not** notice a shard that went back and then took at least as many new writes before a rebuild looked at it, documents deleted by hand, nor the loss of an index that only holds `contained[]` documents of the types it rebuilds. `index.translog.durability=request` is required: what is lost with `async`, or by restoring an old snapshot or data directory, **after** a rebuild has finished is not detected; repair it with `$reindex`. Starting over also covers only what the pending manifests wrote: after losing an index, run `$reindex` for the rest.
- **Rebuild knobs (#1125, #1250).** `HFS_ELASTICSEARCH_BULK_CONCURRENCY` (default `4` since #1749; the page is cut into that many requests) sends several `_bulk` requests of one page at once; `HFS_ELASTICSEARCH_REINDEX_PREPARE_THREADS` (default `0` = cores − 1, clamped to 1–16) extracts a page's search values on a rayon pool before the `_bulk` send, and the next page is fetched from the primary while the current one is written (`HFS_REINDEX_PREFETCH`, default `true`, also honoured by `POST $reindex`) on standalone SQLite, PostgreSQL and MongoDB and on every composite (`sqlite-es`, `postgres-es`, `mongo-es`, `s3-es`; MongoDB and `mongo-es` additionally keep `HFS_MONGODB_REINDEX_PREFETCH`, no longer gated off by offloaded search); `HFS_REINDEX_BATCH_BYTES` (default `33554432` (32 MiB); `0` = count only) caps a page by bytes so ~108 KB `Provenance` resources do not make a ~108 MB page. Honoured by the SQLite source (a page may exceed the cap by one resource) and by the PostgreSQL and MongoDB sources (a page never exceeds the cap unless it holds a single resource); the Elasticsearch and S3 sources page by count only. On `sqlite-es` the recommended pair for an import is `HFS_ELASTICSEARCH_WRITE_REFRESH=wait_for` with `HFS_ELASTICSEARCH_REINDEX_REFRESH=false`: measured on a 228,580-resource cut the rebuild went from 806 s to 145 s, complete either way.
- **Elasticsearch `_bulk` shape (#1125).** The ingest sync and every rebuild (`$reindex` and the deferred post-import rebuild) send documents through one `_bulk` path, capped per request at 500 operations *and* `HFS_ELASTICSEARCH_BULK_MAX_BYTES` (default 10 MiB). A request that exceeds `HFS_ELASTICSEARCH_REQUEST_TIMEOUT_MS` (default 30000) or is answered `413` (or a proxy's `408`/`504`) is split in half and resent, recursively, down to one document; once a single document times out, the rest of the page fails as transient instead of being split further. A `429`, for the request or per item, is retried with bounded exponential back-off for the rejected items only. A per-document `4xx` stays permanent, and an `ensure_index` transport failure is transient. A connection error, a whole-request `5xx`, or a `429` that outlasts its retries fails every document of that request as transient. Every failed document is recorded by `Type/id`, with Elasticsearch's `error.type`/`reason` when it gave one. Before #1125 there was no byte cap: 500 Synthea `Provenance` resources (~108 KB each) made a ~54 MB request that timed out, all 11,704 `Provenance` of the 1 % cut failed as `backend unavailable: elasticsearch`, and the automatic retry re-ran every type and failed identically.
- A client-side timeout does not cancel the `_bulk` Elasticsearch is already executing, so a resource reported as failed may still have indexed. Confirm with `GET /{type}?_summary=count` before rebuilding again.
- On `sqlite-elasticsearch` the rebuild writes only to Elasticsearch. Before #1125 it also wrote the offloaded SQLite `search_index`/FTS, which no query there reads, and because the matching delete was a no-op those rows accumulated on every run (at least 11 KB per resource).
- A deferred rebuild generation whose resource errors include *transient* ones (#1125) retries only those resources, by id, once; a failure of the job itself (a page fetch error, a panic) still retries its types. Before #1125 any transient error re-ran every type of the generation. Every resource the rebuild fails to index is logged at `warn` with `Type/id` and the reason, rate-limited per type with a per-type summary, for transient and permanent failures alike, and both closing failure lines name up to five `Type/id`s. A SQLite row the source cannot parse is recorded as a permanent error for that resource instead of silently ending the rebuild of its type. A second consecutive failure abandons that generation and logs the manual `$reindex` repair; its marker and checkpoint stay, so the next start continues it. Independently queued work that arrived during the retry still runs as a new generation with its own retry budget. Cancellation does not retry the cancelled active types, but independently queued pending types still run after the cancelled task has stopped writing.
- The rebuild logs `reindex job started` / `reindex type started` / `reindex type finished` / `reindex job finished` at INFO, `reindex progress` every ≥60 s, and `reindex page` at DEBUG (`RUST_LOG=…,helios_persistence::search::reindex=debug`). Per-type lines carry type-scoped fetch/write/extract/delete/insert/yield milliseconds and `deleted`/`inserted`/`insert_commands` in the release build; join to the generation by `job_id` (#1403). The field contract is on the log helpers in `search/reindex.rs`. Since #1403, `fetch_wait_ms` is the driver's wait for its page (equal to `fetch_ms` unless the MongoDB source prefetched it) and `db_wait_ms` is the writer's measured database wait, or its busy delete+insert time when unmeasured; `other_ms` and `writer_other_ms` are computed from these two instead of `fetch_ms`/`delete_ms`+`insert_ms`, and are numerically identical whenever nothing was prefetched and no writer measures `db_wait`.
- After that copy, for every resource type the manifest ingested, the worker compares the primary's tenant-wide resource count against each secondary's. A mismatch is recorded as a `warning` OperationOutcome (also `incomplete`, naming both counts) in the manifest's `error` artifact and logged on the server. This check only runs when `HFS_COMPOSITE_SYNC_MODE` is `synchronous` or `hybrid`; under the default `asynchronous` mode the secondary's count reflects whatever had already drained from its queue rather than this manifest's own sync, so the check is skipped and the receipt then guarantees only that the resources committed on the primary.
- Without `HFS_ELASTICSEARCH_WRITE_REFRESH=wait_for`, a small count difference can be a write that has not become visible yet rather than a real gap; reconfirm with `GET /{type}?_summary=count` before treating it as drift. See "Verifying and repairing search drift" below.
- **Under deferred indexing the rebuild is the import.** On SQLite the fast-load
  ingest of a 72k-resource Synthea mix takes ~3s and the rebuild that follows
  took ~42s, so the rebuild is where import time goes, and it is the path the
  SQLite ingest work targets. What it does now (`storage.rs`,
  `prepare_index` / `write_prepared_index`): each page's FHIRPath extraction,
  value normalisation and parameter marshalling run on a thread pool
  (`HFS_INDEX_THREADS`, default: the machine's parallelism) *before* the
  page's transaction opens, so the single SQLite writer runs statements only;
  `search_index` rows go eight per INSERT as on the inline path; the page is
  1,000 resources (`DEFERRED_REINDEX_BATCH_SIZE`, overridable with `HFS_REINDEX_BATCH_SIZE`), not `$reindex`'s 100, since
  each page is one COMMIT; `idx_search_string_folded` is partial (schema v28)
  so 87% of rows skip a b-tree it never found them by; and `param_url` is no
  longer written (11% of a bulk-loaded database, read by nothing). The inline
  path (`HFS_BULK_SUBMIT_DEFER_INDEXING=false`) prepares each batch the same
  way. Measured with `bulk_submit_bench` on the same 72k mix, three
  interleaved rounds against `main`, medians: fast-load + rebuild 41.8s ->
  21.5s end to end (1.94x, 3 of 3 rounds), inline ingest 36.4s -> 25.0s
  (1.45x, 3 of 3), database 15% smaller; at 312k resources of the same mix,
  180.7s -> 110.1s (1.64x) — the gain narrows as the b-trees outgrow the page
  cache, which is the regime the full 19M-resource corpus lives in. Two
  later additions: composite groups missing a component are no longer
  written (`drop_incomplete_composites`; they were 46% of composite rows and
  can never match — PostgreSQL already skipped them), and the opt-in
  `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD` above, which is the lever for that
  regime: with it, 72k resources went 21.0s -> 16.3s and 312k went 110.1s ->
  69.7s end to end (2.6x over the pre-work numbers at both sizes), because
  `CREATE INDEX` builds each index from one sort instead of one random
  b-tree insertion per row per index. Priced and rejected on the same
  harness: narrowing `idx_search_composite`, FTS5 `automerge`/`pgsz`
  tuning, `wal_autocheckpoint=0`, `synchronous=OFF` (4%), dropping the two
  display-text indexes (5%, at a search cost). `perf_phases`
  says what is left is SQLite b-tree maintenance of `search_index` and its
  indexes plus the `search_index_fts` triggers (~20% of the rebuild, priced by
  dropping them; kept, since `:text-advanced` needs the FTS index).
  The page write is now set-based (`write_reindex_page_fast` in
  `sqlite/storage.rs`): one key lookup and one stale-row probe per page,
  foreign-key checks and the FTS triggers off on the writing connection
  only (a guard restores them on every exit), rows inserted in index-key
  order, one `INSERT INTO search_index_fts … SELECT` above a rowid
  watermark, and the next page read while this one is written. Same rows
  and postings (md5 over every `search_index` row matches main); the
  rebuild went 15.7s -> 10.2s at 72k and 222.8s -> 134.0s at 900k under a
  3 GB cap, which now beats the bulk mode there (149.9s), so that mode is no
  longer the lever for the out-of-cache regime. On any error the page is
  rolled back and rewritten by the old row-by-row path.
- **`HFS_BULK_SUBMIT_DEFER_INDEXING` is read once, at startup, not per submission.** `spawn_submit_workers` hands the configured value to each worker, and the worker applies it to every manifest it ingests from then on; nothing about the flag is persisted on a submission or manifest record. Restarting with a different value changes only manifests ingested *after* the restart.
- **Retention rule (#2280).** Each cleanup pass (every `HFS_BULK_SUBMIT_CLEANUP_INTERVAL`) looks at submissions whose `updated_at` is older than `HFS_BULK_SUBMIT_OUTPUT_TTL` and drains them in batches until none are left:
  - An `aborted` submission, or a `complete` one with no `pending`/`processing` manifest, is purged whole: its output files first, then the submission row and everything under it (manifests, per-line `output`/`error` receipts, change records with `previous_content`, per-file progress, submit-file rows). Files go first, so a failed file delete keeps the row and the next pass retries.
  - An **abandoned** `in-progress` submission (idle for the TTL, no `pending`/`processing` manifest) is aborted first, which resets `updated_at`; it is purged one TTL later. That second TTL is the grace period.
  - A submission with a `pending`/`processing` manifest is **never touched**, however old its `updated_at` (worker heartbeats do not bump it). That covers `complete` as well as `in-progress`: `submissionStatus=completed` only says no further manifests will come, and it is usually sent with the kickoff, long before a large manifest finishes. Purging on status alone deleted a 19M-resource import 24 hours in, mid-file.
  - Nor is one, aborted ones included, with a manifest that still owes its search-index rebuild (`index_pending`): the sweep deleted that marker with it, and a restart then resumed nothing and left the index incomplete without an error (#4342). Its receipts stay until the rebuild ends.
  - `updated_at` is not moved when a manifest finishes, so a `complete` submission whose import outlasted the TTL is purged on the first pass after its last manifest ends, status manifest included.
  - There is no separate retention variable for receipts, changes or manifests: they live exactly as long as the submission. If a longer record retention is wanted, it needs its own setting.
  - Once purged, a submission id is gone: a later kickoff with the same submitter and `submissionId` creates a new submission instead of answering 409. The poll token was already cleared, so the old status URL is 404 either way.
- Abort (`submissionStatus=stopped`) means **stop soon** — neither "stop this instant" nor "stop after the current file". It marks the submission `aborted`, moves its `pending`/`processing` manifests to `failed`, and bars further claims. A manifest already being ingested is stopped cooperatively: the lease keeper re-reads the submission's status on its flush cadence (a few seconds) and trips a cancel token the streaming engine checks between persisted batches, so the worst case is one keeper tick plus one batch, never mid-transaction (#968).
- A manifest stopped that way keeps the counts it had already recorded — the entries it ingested are **not** rolled back. It writes no `output`/`error` receipts and does not restate its own status, since the abort already owns the outcome.
- Once an abort has settled a manifest at `failed`, nothing an in-flight worker does may move it back. Three writes enforce that: `finish_manifest` and `fail_manifest` are guarded on `status = 'processing'` (a late verdict returns `LeaseLost` and is a no-op), and both `mark_manifest_processing` and the per-batch status stamp inside the ingest are guarded on `status IN ('pending','processing')` so they only ever *promote* a manifest. Without the last of those the very next batch after an abort silently reset `failed` to `processing` and the abort read as if it had never happened.

## Verifying and repairing search drift

Applies to composite deployments (`*-elasticsearch` backends) where a primary
stores and serves resources by id while an Elasticsearch secondary serves
search. A standalone backend has a single index, so there is nothing to drift.

**Verify**: fetch the finished status manifest with `GET
/bulk-submit-status/{poll_token}` and scan its `error` artifact for
OperationOutcome issues coded `incomplete` — `severity: error` names a
resource the secondary rejected (`processing-error`, still stored and
readable by id); `severity: warning` names a resource type whose tenant-wide
count disagrees between the primary and a secondary. Confirm the count
directly against the secondary with `_summary=count`, scoped to the same
tenant:

```bash
curl -H "X-Tenant-ID: clinic-a" "http://localhost:8080/Patient?_summary=count"
```

Compare that against the primary's own count for the same type and tenant
(the dashboard in the UI, or the backend's `count`). Note this is the
type's tenant-wide count, not just this manifest's entries — a drift can
predate the manifest that surfaced it.

**Repair**: rebuild the affected resource type's search index with
`$reindex`, which requires the `system/reindex` scope:

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" -H "X-Tenant-ID: clinic-a" \
  http://localhost:8080/Patient/\$reindex
# -> 202 Accepted, a Parameters resource with a "jobId" parameter

curl -H "Authorization: Bearer $TOKEN" \
  http://localhost:8080/\$reindex-status/{job_id}
```

`$reindex` rebuilds the whole resource type for the tenant, not only the
manifest's resources, and its job state is per-process — poll the node you
kicked it off against. See #1007 and `HFS_COMPOSITE_SYNC_MODE` above for why
the drift check does not always run.

`$reindex` is not a guaranteed repair on an Elasticsearch-backed composite.
When the job ends, check `errorCount` in `$reindex-status`: a resource whose
own `_bulk` request still fails after splitting is listed there with
Elasticsearch's `error.type`/`reason`, and a rerun fails the same way until its
cause is fixed. Raise `HFS_ELASTICSEARCH_NESTED_OBJECTS_LIMIT` for a
nested-object rejection, or `HFS_ELASTICSEARCH_REQUEST_TIMEOUT_MS` for a single
document that times out on its own. Before #1125, `$reindex` on
`sqlite-elasticsearch` failed every large `Provenance` chunk at the transport
level and did not repair them at all. After a failed rebuild the UI rebuild
banner stays up and points at `$reindex-status` instead of disappearing.

## Ingest performance

The lever depends on the backend, and the two are not interchangeable. On SQLite
and PostgreSQL the write path was already batched and the lever is
`HFS_BULK_SUBMIT_DEFER_INDEXING`. On MongoDB the binding constraint until #1000
was round trips, not work — see *MongoDB* below before quoting any of the SQLite
numbers at a MongoDB deployment.

`HFS_BULK_SUBMIT_DEFER_INDEXING=true` relocates search indexing to a post-ingest
reindex and is by far the biggest lever on ingestion alone; the stored resources,
history, receipts and rollback records are identical either way.

Which number you quote depends on where you stop the clock, and the two differ by
a lot. The `bulk_submit_bench` example without `--reindex` runs **no reindex at
all**, so its ~6.7x is the cost of ingestion with the indexing work removed, not
the cost of arriving at a searchable database (`--batch 100 --defer-index
--reindex` is the server's default path end to end, and it reports the two stages
separately). Measured end to end against a running server — kick-off until a
search returns the full count — the gain is far smaller, because the deferred arm
still has to pay for the rebuild:

| stop the clock at | `false` | `true` | ratio | rounds won by `true` |
|---|---|---|---|---|
| `$bulk-submit-status` returns `200` | 26.4s | 7.9s | 3.34x | 15 of 15 (p<0.0001) |
| search returns every ingested resource | 26.8s | 22.0s | **1.22x** | 15 of 15 (p<0.0001) |

(15 interleaved rounds, 10 000 Patients per arm, release build, SQLite, on an
otherwise idle machine; columns are medians and the ratio divides them. Comparing
the two arms within each round instead and taking the median of those 15 paired
ratios gives 1.19x, range 1.06x–1.42x — the sounder statistic, since it never
compares across rounds. Reproduce with
`crates/hfs/tests/bulk_submit/run_defer_indexing_benchmark.sh`.)

Quote **~1.2x**, not 6.7x and not the 1.31x an earlier contended run produced.
That earlier run had six servers from other worktrees on the box, identical
work varied ~8x round to round, and `t_search` came out 7 of 9 — inconclusive.
Re-running idle collapsed the spread to ~1.5x and made both directions
unambiguous while revising the end-to-end gain slightly *down*. Absolute times
are not comparable between the two runs; only ratios within an interleaved run
are.

The same run also prices the window this buys, which is the other half of the
trade. Time between `$bulk-submit-status` answering `200` and search actually
being complete, at 10 000 resources:

| | median | range |
|---|---|---|
| `false` | 0.4s | 0.3–0.5s |
| `true` | **14.0s** | 0.5–18.7s |

That window is when the API reports success while search is still wrong, and it
is not load-sensitive in kind, only in width: `run_defer_indexing_crash_check.sh`
restarts the server inside it, and before #1125 it found 16 000 of 20 000
resources stored, readable by id, and permanently absent from search.

**The default is `true`** — that trade was decided on #946 in favour of import
speed, with the window accepted as a documented caveat. Report both numbers when
asked about it: the gain is ~1.2x end to end, not 6.7x, and the cost is a
restart window that operators live with unless they set
`HFS_BULK_SUBMIT_DEFER_INDEXING=false`. The rebuild is now persisted on
`bulk_manifests`, re-fired at startup (#1125, #1283; not on S3) and continued
from its checkpoint (#4342), so a restart no longer loses it; surfacing it in `$bulk-submit-status` is not done,
so the API still reports success while search is incomplete.

### Index during ingest (#1127)

`HFS_BULK_SUBMIT_DEFER_INDEXING=false` is the lever for composite
deployments with an Elasticsearch secondary (the former
`HFS_BULK_SUBMIT_INDEX_DURING_INGEST` was folded into it in #1242; a server
started with the old variable refuses to start and names the replacement).
Under the default (`true`) fast-load path the secondary receives nothing while
the manifest ingests: `composite_submit_jobs` hands the worker `CompositeSubmitJobs` with its
ingest sync turned off (`with_ingest_sync(false)`, #1161), and search is filled
only by the deferred rebuild that fires after the manifest is terminal. The
wrapper stays there so rollbacks still reach the secondary. With deferral
off, the job store wraps the primary in an indexing sink instead:

- The ingest engine hands each batch to the sink **right after its transaction
  commits**, never before, so the secondary only ever sees what the primary
  durably holds.
- `HFS_BULK_SUBMIT_INDEX_CONCURRENCY` writer tasks take the batches from
  bounded queues (`_INDEX_QUEUE`). Each resource is routed by a hash of its
  type and id, so a late duplicate cannot overwrite a newer version. A writer
  merges up to `_INDEX_COALESCE` queued batches into one `_bulk` write.
- Memory and load are bounded in bytes too (#1640): each writer holds at most
  `_INDEX_QUEUE_BYTES` of content, and all writers together have at most
  `_INDEX_IN_FLIGHT_BYTES` in writes at once. A write's `_INDEX_MAX_WAIT`
  starts only when it has its share of that budget.
- Handing a batch over waits as long as the secondary keeps accepting writes,
  so a slow secondary slows the ingest down. Once none completed for
  `_INDEX_MAX_WAIT`, and for anything the secondary rejects, the entries are
  marked unindexed (`processing-error`, `incomplete`) and the ingest moves on.
  The wait holds no database transaction, and the lease is renewed by its own
  task.
- How those entries are reported depends on whether the worker has a
  deferred reindex hook (#1666). With one (the server's normal wiring), the
  OperationOutcome is a `warning` saying HFS starts a reindex that rebuilds
  the resource, pointing at `GET /$reindex-status/{job_id}` (the job id is in
  the `deferred reindex generation started` log line) and at
  `POST /{type}/$reindex` only if no job started; they stay out of the
  status's `failed_entries`, and the outcome file's `countSeverity` reads
  `warning` — so a client (the Import page included) does not count the
  submission failed for resources that are stored and being repaired. Without a hook it is an `error` naming
  `POST /{type}/$reindex`, counted in `failed_entries`.
- Error receipts name their input (#2184): each persisted per-entry error `OperationOutcome` in the `outcome` files carries an extension (`https://helios.software/StructureDefinition/bulk-submit-input`) with the manifest file URL (query string redacted) and the 1-based line number, so a Data Provider can map an error back to the exact submitted line. Receipts for failures the engine never persisted per entry (the parse/wrong-type summary, index-drift warnings) carry no attribution, and neither do receipts that kept no file URL: rows written before #457 (empty `file_url`) and S3 receipt objects written before #2184, whose key holds only a digest of the file URL — S3 now stores `file_url` on each receipt in the batch object, an optional field older readers ignore.
- Before writing receipts the worker drains the sink, within the same bound
  (#1007), so a receipt never reads `success` for a resource search cannot
  find. The deferred reindex then runs only for the resource types with
  rejected entries, and not at all when nothing was rejected.

Measured on the 1 % Synthea cut (228,580 resources, release R4-only build,
isolated Elasticsearch 8.15.0 with a 4 GB heap, on `7967a483e`, i.e. `main`
before #1109):

| Run | Ingest | Rebuild | Search complete | ES root docs at end |
|---|---|---|---|---|
| Deferred rebuild (default) | 151 s | 403 s + 441 s retry, both failed | never: gives up at 995 s | 226,080 / 228,580 |
| Index during ingest | 225 s, indexing included | none | **225 s** | **228,580 / 228,580** |

The ingest itself is slower because it now includes the indexing; the rebuild
it replaces was what never finished. The failed rebuild is the `_bulk` sizing
defect described under Behavior Notes, now capped by bytes. On older code the
same switch took the end-to-end import from ~37 min to ~4 min.

Keep the shaping knobs at their defaults unless you measure. Raising coalescing
from 4 to 16 took ingest from 245 s to 329 s, and a queue of 32 on top took it
to 548 s; raising `HFS_BULK_SUBMIT_BATCH_SIZE` from the then-default 100 to
1000 took it from 252 s to 382 s (all measured, older code; the default is
1000 since the deferred-path measurements in `rest/config.rs`, so set it to
100 explicitly to reproduce this table). An unbounded flush into a saturated
secondary is exactly what expired the lease of the 19M-resource run.

### MongoDB

MongoDB was a different problem, and the SQLite numbers above never applied to
it. Its ingest made ~9 round trips per resource, so it ran at a rate set by
network latency rather than by how much work the server had to do — #1000
measured ~60 resources/s with `mongod` at 32 % CPU and HFS idle. #1000 batches
the whole path: one `find` to resolve existing ids, then one command per
collection.

Measured on a MongoDB 7.0 single-node replica set, 4 GB WiredTiger cache, 3 000
Synthea `Condition` + 3 000 `Patient`, release build, batch 1 000:

| | resources/s | vs. before |
|---|---|---|
| before #1000 | 76 | — |
| batched | 720 | 9.5x |
| batched + `DEFER_INDEXING=true` | 3 137 | 41x |

Document counts per resource are identical before and after (1 `resources`, 1
`resource_history`, ~21 `search_index`, 1 receipt, 1 rollback record): the win is
entirely round trips removed, not work skipped. The third row is the one that
skips work, and it is the row that only exists after #1000 — the switch reached
`create`/`update`, which have no way to be told to skip indexing, so on MongoDB
it did nothing. A MongoDB deployment on the default `true` was therefore indexing
inline *and* rebuilding the same index in the post-manifest reindex: the index
work twice, for a switch whose whole point is to do it once.

Two things do **not** follow from those numbers:

- **The decay is a separate problem.** #1000 also measured throughput falling
  with corpus size — 300 resources/s at 2.5 M, 96 at 11 M — because 21
  `search_index` documents times 11 non-sparse indexes is ~230 index-key
  insertions per resource, and the resulting index set outgrows the WiredTiger
  cache (50.7 GB of `search_index` indexes against a 7 GB cache at 8.5 M
  resources). Batching does not touch that; it is a write-volume problem, and the
  fix is a narrower index set (`partialFilterExpression` on the value indexes —
  `value_number` is populated on 0 % of documents, `value_date` on 7 %,
  `value_uri` on 4 %; two of the eleven, `idx_search_composite` and
  `idx_search_identifier_type`, index fields the MongoDB search implementation
  never queries at all). That is a schema migration that rebuilds indexes on the
  largest collection in the deployment, so it is not in #1000.
- **`DEFER_INDEXING=true` buys less end to end than 41x**, for the same reason it
  does on SQLite: the rebuild still has to run. Quote the ingest number as an
  ingest number.

To find out where the rest of the time goes, profile the write path with the
phase counters in `helios_persistence::perf` and the `bulk_submit_bench`
example — both gated behind `--cfg perf_phases`, which keeps them out of
released binaries (`ci.yml` builds those with `--all-features`, so a cargo
feature could not have). See `/test-hfs` for the invocation and for the two
traps that have produced wrong numbers here (the search-parameter data
directory, and comparing runs across sessions instead of interleaving arms).
