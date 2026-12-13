---
name: bulk-data-export
description: Work on HFS FHIR Bulk Data Access $export. Use for export kick-off, polling, manifests, downloads, job state, output storage, S3/local export configuration, Inferno bulk data workflow, _typeFilter, _elements, and group export behavior.
---

# Bulk Data Export

HFS implements the FHIR Bulk Data Access `$export` family asynchronously: kick-off, poll, manifest, download, delete.

## Endpoints

| Operation | Method | URL |
|---|---|---|
| system kick-off | GET/POST | `/$export` |
| patient kick-off | GET/POST | `/Patient/$export` |
| group kick-off | GET/POST | `/Group/{id}/$export` |
| status or manifest | GET | `/export-status/{job_id}` |
| cancel and delete | DELETE | `/export-status/{job_id}` |
| HFS-served download | GET | `/export-file/{job_id}/{type}-{part}` |

All kick-offs require `Prefer: respond-async`. The default response is `202 Accepted` with a `Content-Location` status URL.

## Environment

| Variable | Default | Description |
|---|---|---|
| `HFS_BULK_EXPORT_ENABLED` | `true` | Master switch; false returns `501` for all export endpoints |
| `HFS_BULK_EXPORT_OUTPUT_BACKEND` | `local-fs` | Output store: `local-fs` or `s3` |
| `HFS_BULK_EXPORT_OUTPUT_DIR` | `${HFS_DATA_DIR}/exports` | Local filesystem output root. With the s3 output backend, holds `export-s3-scratch` (unuploaded parts; emptied at startup, removed on graceful shutdown, one per running instance) |
| `HFS_BULK_EXPORT_S3_BUCKET` | none | S3 bucket, required when output backend is s3 |
| `HFS_BULK_EXPORT_S3_ENDPOINT` | AWS | S3-compatible endpoint URL, such as MinIO |
| `HFS_BULK_EXPORT_S3_FORCE_PATH_STYLE` | `false` | Path-style addressing for S3-compatible providers; forced on when `HFS_BULK_EXPORT_S3_ENDPOINT` is set |
| `HFS_BULK_EXPORT_REQUIRES_ACCESS_TOKEN` | `auto` | Manifest posture: auto, true, or false; false is invalid with local-fs |
| `HFS_BULK_EXPORT_FILE_URL_TTL` | `3600` | Pre-signed download URL lifetime in seconds |
| `HFS_BULK_EXPORT_OUTPUT_TTL` | `86400` | Output retention after job completion in seconds |
| `HFS_BULK_EXPORT_WORKER_CONCURRENCY` | `2` | In-process worker pool size |
| `HFS_BULK_EXPORT_DISABLE_LOCAL_WORKER` | `false` | Disable in-pod workers for separate exporter deployments |
| `HFS_BULK_EXPORT_MAX_CONCURRENT_PER_TENANT` | `4` | Per-tenant active job cap; kick-off returns `429` if exceeded |
| `HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS` | `16` | Server-wide active-job cap, counted across all tenants, for kick-offs without an authenticated principal; kick-off returns `429` if exceeded |
| `HFS_BULK_EXPORT_MAX_ATTEMPTS` | `3` | Claims allowed per job; a job reclaimed past this is failed as abandoned. A run that meets a transient storage failure spends one too (see Behavior Notes) |
| `HFS_BULK_EXPORT_BATCH_SIZE` | `1000` | Resources per `fetch_export_batch` |
| `HFS_BULK_EXPORT_LEASE_DURATION` | `60` | Initial lease length in seconds; must exceed heartbeat interval |
| `HFS_WORKER_SHUTDOWN_TIMEOUT` | `20` | Seconds a graceful shutdown waits for the bulk export and submit workers to stop and release their leases (#1531). A released export is claimable by another instance at once, without spending one of its `HFS_BULK_EXPORT_MAX_ATTEMPTS`, and restarts from scratch. Past the deadline, leases lapse after the lease duration as before |
| `HFS_BULK_EXPORT_HEARTBEAT_INTERVAL` | `20` | Lease-keeper renewal cadence in seconds; a background task renews the lease at this cadence while a job runs; must be below the lease duration |
| `HFS_BULK_EXPORT_CLEANUP_INTERVAL` | `300` | Cleanup scan interval in seconds |
| `HFS_BULK_EXPORT_SINCE_NEWLY_ADDED` | `include` | Group export `_since` toggle: include or exclude |

Job-state storage reuses the same backend and connection pool that holds FHIR resources. SQLite deployments share `./data/hfs.db`. PostgreSQL deployments share `HFS_DATABASE_URL`. There is no separate job-store configuration.

Bulk export is currently available on `sqlite`, `postgres`, `sqlite-elasticsearch`, `postgres-elasticsearch`, `mongodb`, and `s3-elasticsearch` — the last two through a SQLite sidecar job store. The composite `mongo-elasticsearch` and standalone `s3` return `501` until job-state implementations exist there.

The sidecar is `bulk_export.db` in `HFS_BULK_EXPORT_OUTPUT_DIR`, else in `HFS_DATA_DIR`, else in `./data/exports`, so job state survives a restart. On Unix the file is created `0600`, and an existing one is tightened to `0600` at startup. The main SQLite database (`HFS_DATABASE_URL`) is treated differently: an existing file keeps its mode and the server only logs a startup warning (#3746), because another account may read it on purpose. No other account is expected to read the job store. It is never placed in the temp directory; `hfs-bulk-export-*.db*` files left there by older versions can be deleted.

The sidecar is local to each HFS instance, although the MongoDB or S3 primary is shared (#3179). With more than one instance, an export job exists only on the instance that accepted the kick-off: a status poll or cancel that reaches another instance answers `404`, and a tenant purge removes the tenant's export jobs only on the instance that handles it. Run a single instance on these primaries, or use a PostgreSQL primary, where export job state is shared. With bulk export enabled, the server logs a warning about this at startup.

## Single-instance Recipe

```bash
cargo run --bin hfs
```

This starts HFS with bulk export enabled, job state in the same SQLite database as FHIR resources, NDJSON output under `./data/exports/`, and an in-process worker pool.

```bash
curl -H 'Prefer: respond-async' http://localhost:8080/Patient/\$export
```

## Multi-instance Recipe

PostgreSQL plus S3 or MinIO:

```bash
HFS_STORAGE_BACKEND=postgres \
HFS_DATABASE_URL=postgresql://hfs:hfs@localhost/hfs \
HFS_BULK_EXPORT_OUTPUT_BACKEND=s3 \
HFS_BULK_EXPORT_S3_BUCKET=hfs-export \
HFS_BULK_EXPORT_S3_ENDPOINT=http://localhost:9000 \
HFS_BULK_EXPORT_S3_FORCE_PATH_STYLE=true \
HFS_BULK_EXPORT_REQUIRES_ACCESS_TOKEN=false \
cargo run --bin hfs --features postgres,s3
```

The full local stack is in `docker/bulk-export/docker-compose.yml`: HFS, Postgres, MinIO, and Keycloak. GitHub Actions does not use this compose file for bulk export tests. The manual conformance workflow is `.github/workflows/inferno-bulk-data.yml`.

## Behavior Notes

- `_typeFilter` is validated against the search parameter registry at kick-off (unknown parameters or invalid values → `400`, regardless of `Prefer: handling`) and applied by the worker per batch.
- Unsupported result-control params inside `_typeFilter` are rejected with `400` regardless of `Prefer: handling`: `_sort`, `_include`, `_revinclude`, `_count`, `_elements`.
- `_elements` is implemented: subset to listed paths plus `id`, `resourceType`, and `meta`, with a `SUBSETTED` `meta.tag` added.
- Unsupported parameters `includeAssociatedData`, `organizeOutputBy`, and `allowPartialManifests` return `400` when `Prefer: handling=strict` is set. Without strict handling, or with lenient handling, they are ignored and a warning is logged.
- Group export `_since` late membership uses `include` by default, returning pre-`_since` resources for patients added after `_since`.
- `exclude` is reserved for a follow-up that requires group-membership-history tracking.
- Group export flattens nested `Group/` members iteratively with a visited-set cycle guard.
- Patient and Group export decide compartment membership with the spec `CompartmentDefinition` (`helios_fhir::get_compartment_params`), the same table `GET /Patient/{id}/*` and `$everything` use, evaluated on the stored payload so it also holds when search is offloaded (#1122). A resource joins through any of its type's compartment parameters (`Observation.performer`, `AllergyIntolerance.recorder`, `Coverage.beneficiary`, `Patient.link`, …), not only `subject`/`patient`; the parameters come from the server's search-parameter registry, so a server started without the spec SearchParameters under `HFS_DATA_DIR` exports no compartment members.
- On PostgreSQL, Patient and Group export narrow compartment candidates with the GIN index `idx_resources_patient_refs_v1` on Patient references (#1594), controlled by `HFS_PG_PATIENT_EXPORT_INDEX` (`eager` [default], `deferred`, or `on_demand`). In the default `eager` mode, `init_schema` builds it on `postgres` and on `postgres-elasticsearch` alike (because `$export` reads compartments from PostgreSQL even when search is offloaded; before #1663 `pg-es` skipped it and fell back to a full-scan JSON-path predicate that hit the 30 s `HFS_PG_STATEMENT_TIMEOUT_MS` on a large corpus) and every write maintains it. The first startup against an existing database without the index builds it with `CREATE INDEX CONCURRENTLY` under the schema-migration lock, before the server answers requests: #1594 measured about 6 min 40 s and 57 MB on a 19M-resource corpus. With `HFS_PG_PATIENT_EXPORT_INDEX=deferred` (opt-in), qualifying `$bulk-submit` ingests drop the index under `lock_timeout = 2 s` per attempt (up to 3 attempts with 250 ms / 500 ms backoff, queueing `resources` traffic for at most 2 s per attempt behind a long reader before rolling back and keeping the index active; waiting at most 30 s for another process's exclusive lock) and rebuild it with `CREATE INDEX CONCURRENTLY` when the ingest ends (if that rebuild fails, it is not retried in the background; it stays recorded and is retried at the end of the next qualifying bulk ingest or on server restart). With `HFS_PG_PATIENT_EXPORT_INDEX=on_demand` (opt-in), startup skips creating the index and the first Patient or Group `$export` builds it with `CREATE INDEX CONCURRENTLY` (backing off on repeated failures and coordinating across processes via an advisory lock). While the index is absent, deferred, or still building, exports use the tenant-scoped JSON predicate (same rows, slower on large corpora). All HFS instances sharing a PostgreSQL database must use the same `HFS_PG_PATIENT_EXPORT_INDEX` mode (an `eager` instance caches readiness at startup and does not re-check the catalog if another instance drops the index). Rollback: default `eager` deployments require no rollback steps because `schema_version` is unchanged and no bookkeeping table is created; if rolling back a `deferred` or `on_demand` deployment to an older binary predating `search_index_deferred_indexes.scope`, ensure no `patient_export_index` row remains in `search_index_deferred_indexes` first (an older binary's startup heal ignores `scope` and would rebuild any recorded row with a blocking `CREATE INDEX`). Only the audit-only PostgreSQL store always skips the index.
- A storage read that exceeds the backend's statement timeout fails the job with `export failed: storage query timed out` (status poll `500`), distinct from `export failed: internal storage error` for other storage faults. Neither message carries SQL; the server log keeps the full error. Raising `HFS_PG_STATEMENT_TIMEOUT_MS` is the workaround while an index is missing or still building.
- A transient storage failure (the class REST answers with `503`, `StorageError::is_unavailable`: SQLite busy/locked, a PostgreSQL connection that cannot be checked out or a data read that loses its connection, a lost MongoDB connection, an exhausted pool) does not fail the job while it has attempts left (#2384). A PostgreSQL connection lost during one of the worker's own job-store writes (`record_export_file`, `update_export_type_progress`, `set_export_current_type`, `finish_export_job`) is reported as an internal storage error instead, so it still fails the job. The run stops, audits nothing and leaves its lease to lapse. Within `HFS_BULK_EXPORT_LEASE_DURATION` the job is claimed again, spending one of `HFS_BULK_EXPORT_MAX_ATTEMPTS`, and restarts from scratch. The claim wipes the run's progress and file rows, and new parts carry a new fencing token, so the manifest holds no duplicates; the old parts stay on disk/S3 until the output TTL sweep. A transient failure on the last attempt fails the job with `export failed: storage temporarily unavailable; retry the export`. The worker counts claims by fencing token, so each shutdown release (#1531) before a transient failure leaves one fewer re-run, never more than the cap.
- `DELETE /export-status/{job_id}` is the whole teardown, and the UI's **Cancel** sends exactly that request; the UI's later **Delete** gets `404` and only drops the card. The handler cancels an active job, deletes its outputs, deletes the job row, then deletes the outputs again. Cancellation is cooperative and nothing waits for the worker, so the second sweep reclaims a part a still-running worker finalized in between; a worker that writes after the row is gone finds the job missing on its way out and deletes the outputs itself (#1272). The first sweep runs while the row still exists and may lose the race to a part being finalized into the directory: the local-FS store retries `remove_dir_all` on `ENOTEMPTY` (20 × 50 ms), and if it still fails the handler logs a warning and carries on to the row delete and the second sweep instead of answering `500` (#1549). The response is `202` whenever the row is gone; only a failure of the second sweep surfaces. `BulkExportStorage::delete_export` only removes rows — outputs are always the caller's job.
- Status poll `202`: `X-Progress` is the percentage of resource types fully written; the body is a `Parameters` with `typesTotal`, `typesDone` and `currentType` (the type in flight), like `$sql-export`.
- Transient storage failures on any export route answer `503` with `Retry-After: 5` and an `OperationOutcome` whose issue code is `transient`, not `500`. The usual cause on SQLite is a foreground write losing the race with a background search-index rebuild: the single writer lock is held elsewhere, the connection exhausts its `busy_timeout` (default 30 s) and the driver reports `database is locked`. Kick-off is the visible case because it is the first write of a job. A `503` here means retry shortly, not that the export is broken.
