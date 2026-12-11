---
name: work-with-audit
description: Work on HFS audit logging. Use for FHIR AuditEvent, IHE BALP profiles, audit sinks (database/file/CloudWatch), path exclusions, and HFS_AUDIT_* configuration.
---

# Audit Logging

Use this when working in `helios-audit`. The crate emits FHIR `AuditEvent` records (IHE BALP profiles) for HFS interactions. It is consumed by `helios-rest`, `helios-hfs`, and `helios-persistence`; middleware records request/response activity and writes to a configured sink.

## Behavior

- Off by default (`HFS_AUDIT_BACKEND=none`). Choose a backend to enable auditing.
- BALP AuditEvents use the R4-family `AuditEvent` model. R5/R6 builds alias to R4B as the BALP baseline (R5/R6 restructured `AuditEvent`).
- Paths can be excluded (e.g. `/health`, `/metadata`) via `HFS_AUDIT_EXCLUDE_PATHS`.
- A scope refusal a handler decides (`RestError::Forbidden`) leaves one outcome-`8` event with the reason (#3500). The reason travels in the `ForbiddenReason` response extension. `audit_middleware` puts it in the `outcomeDesc` of its own event and marks the response `DenialRecorded`. Where that middleware records nothing (a `POST` without a resource type: `/$reindex`, `/$bulk-submit`, `/$export`, a transaction refused whole), `authz_middleware` in `helios-rest` records `Forbidden: {method} {path}: {reason}`, unless the handler recorded its own denial (`$sql-run`, `$sql-export`) or the path is excluded.
- `AuditEvent.source.observer` defaults to `Device/hfs` (`HFS_AUDIT_SOURCE_OBSERVER`).
- In `hfs` every real sink is wrapped in `QueuedSink` (`sinks/queued.rs`): a bounded queue drained by `HFS_AUDIT_WRITERS` tasks. The middleware awaits `sink.record` inline (no per-request `tokio::spawn`, #2234), so under `HFS_AUDIT_OVERFLOW=block` a full queue is backpressure on the response. `flush()` drains the queue.
- Lost events are counted, not just logged: `audit_events_dropped_total{sink,reason}`, `audit_write_retries_total{sink}`, `audit_queue_depth{sink}` (`metrics.rs`). `DatabaseSink` retries `AuditStorageError::transient` (hfs maps `StorageError::is_unavailable()`) up to `HFS_AUDIT_WRITE_RETRIES`.
- Event size is bounded (`limits.rs`, constants, no env var): the builder caps `outcome_desc` and `detail` names/values at 4 KiB (`cap_value`), and the file/database/CloudWatch sinks reduce a serialized event over 64 KiB (`bound_event`) instead of dropping it; both count in `audit_events_truncated_total{stage}`. `CloudWatchLogsSink` retries a refused batch one event per call.

## Persistence-layer operation events

Beyond the request/response events the middleware records, three long-running or
destructive operations emit their own lifecycle events through helpers in
`helios-persistence` (`core::bulk_export::audit::record_export_event`,
`core::storage::audit::record_purge_event`,
`search::reindex::audit::record_reindex_event`). Every event carries an
`audit-operation` detail naming the operation:

| `audit-operation` | Emitted at | Outcome codes | Other details |
|---|---|---|---|
| `bulk-export` | REST kick-off, and the worker's terminal transition (complete / cancel / fail) | `0` / `4` / `8` | `bulk-export-operation` (the phase), `job-id`, `export-level`, `resource-types` |
| `purge` | handler, on success **and** on failure | `0` / `8` | `count`, `resource-type` |
| `reindex` | job start, and its terminal state (complete / cancel / fail) | `0` / `4` / `8`; `complete` is `4` when the job recorded resource errors | `phase`, `job-id`, `resources-processed`, `resource-types` |

The SQL-on-FHIR operations record their own scope decision from the handler
(`helios-rest`, `handlers::sof::authz::authorize_reads`), because neither
middleware audits them: the authorization middleware leaves them to the
handler, and the audit middleware leaves every `POST` without a resource type
to the batch handler.

| `audit-operation` | Emitted at | Outcome codes | Other details |
|---|---|---|---|
| `sql-run`, `sql-export` | the handler's scope check, on a grant **and** on a refusal | `0` / `8` | `resource-type` (one per type the subject reads), `subject` (its canonical, else `type/id`), each cut to 256 characters since both come from the request body; `subject-source` (`inline`, `canonical` or `reference`: an inline subject's `subject` is only what the request claims); `subject-version` (`type/id/_history/versionId`) for a stored subject, or `subject-digest` (`sha256:` and the hex SHA-256 of the resource as compact JSON) for an inline one; for a Library subject, one `dependency-version` per stored ViewDefinition or Library in its dependency graph and one `dependency-digest` per dependency that came from the request's inline `context` (no `dependency-digest` means every dependency was stored; at most 64 are listed, those from `context` first, and `dependencies-omitted` counts the rest; terminology dependencies are not listed); `outcomeDesc` is `Granted: $sql-run reading Observation` or `Forbidden: …` |

Note the phase detail is keyed `bulk-export-operation` for export but `phase`
for reindex — the former predates the shared helper and is kept for consumers
already parsing it.

Two things to know when touching these:

- `helios-audit` is a **required** (non-optional) dependency of
  `helios-persistence`. It used to sit behind an `audit` cargo feature, which
  made the shared helpers unreachable from `helios-rest` — so REST hand-rolled a
  duplicate export-event emitter, and the coverage CI job (which does not enable
  the feature) built a different crate than CI did.
- The test double for asserting on emitted events is a `CollectorSink` defined
  **in test code** (`crates/rest/tests/persistence_operations.rs`, and inline in
  the persistence unit tests). Do not add an in-memory sink to `sinks/`: CI
  builds `--all-features --release`, so a feature-gated test sink ships in the
  release binary.

## Backends (`HFS_AUDIT_BACKEND`)

| Value | Sink |
|---|---|
| `none` (default) | disabled (`NullSink`) |
| `file` | NDJSON to `HFS_AUDIT_FILE_PATH` |
| `database` / `db` | `DatabaseSink` — `HFS_AUDIT_DATABASE_URL` (SQL); MongoDB via `HFS_AUDIT_MONGODB_DATABASE` |
| `cloudwatch` / `cloudwatch-logs` / `cwl` | CloudWatch Logs — requires `--features cloudwatch` |

## Environment

| Variable | Default | Description |
|---|---|---|
| `HFS_AUDIT_BACKEND` | `none` | Sink selection (see table) |
| `HFS_AUDIT_FILE_PATH` | none | File sink output path. On Unix the file is created `0600` and missing parent directories `0700`; existing ones keep their mode, so a log shipper that reads the file as another user needs the file or directory pre-created with the mode it wants. When an existing file is accessible to group or others, the server logs one warning at startup with the path and the mode and leaves the mode unchanged; run `chmod 600` on a log left by an older version unless another account must read it. |
| `HFS_AUDIT_DATABASE_URL` | none | Database sink connection |
| `HFS_AUDIT_MONGODB_DATABASE` | none | MongoDB database name for the database sink |
| `HFS_AUDIT_EXCLUDE_PATHS` | none | Comma-separated paths to skip |
| `HFS_AUDIT_SOURCE_OBSERVER` | `Device/hfs` | `AuditEvent.source.observer` reference |
| `HFS_AUDIT_QUEUE_CAPACITY` | `10000` | Write-queue capacity |
| `HFS_AUDIT_WRITERS` | 4 × cores (4–64) | Writer tasks (max concurrent audit writes) |
| `HFS_AUDIT_OVERFLOW` | `block` | Full queue: `block` or `drop` (counted) |
| `HFS_AUDIT_WRITE_RETRIES` | `5` | Database-sink retries of transient failures |
| `HFS_AUDIT_CLOUDWATCH_LOG_GROUP` / `_LOG_STREAM` / `_REGION` | none | CloudWatch Logs target |
| `HFS_AUDIT_S3_BUCKET` / `_PREFIX` / `_REGION` / `_VALIDATE_BUCKETS` | none | S3-related sink fields |

## Features

`default = ["R4"]`; `R4`/`R4B`/`R5`/`R6` select the FHIR `AuditEvent` model (R5/R6 pull the R4B baseline). `cloudwatch` enables the CloudWatch Logs sink.

## Key API

`AuditConfig` / `AuditBackend`, `AuditEventBuilder`, `AuditMiddlewareState` / `AuditAgent` / `AuditResponseContext`, `AuditSink` (`DatabaseSink`, `FileSink`, `CloudWatchLogsSink`, `NullSink`), `ExclusionFilter`, `AuditCorrelation` / `BundleAuditEntry`, `AuditAction`.

## Code map / tests

`config.rs`, `middleware.rs`, `balp.rs`, `builder.rs`, `sinks/` (database, file, cloudwatch, null, queued), `metrics.rs`, `exclusion.rs`, `correlation.rs`, `lifecycle.rs`, `patient.rs`. CI: `.github/workflows/audit-events.yml`. Unit tests inline in `src/`; integration tests under `crates/audit/tests/` where present.
