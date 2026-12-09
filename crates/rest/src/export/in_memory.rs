//! In-memory `ExportJobController` implementation.
//!
//! Each job runs inside a `tokio::spawn` task, bounded by a `Semaphore`.
//! Results are stored in a `DashMap<JobId, JobStatus>`. A tenant may have at
//! most `max_jobs_per_tenant` jobs queued or running at once; `submit` refuses
//! the rest.
//!
//! A job carries a mixture of subjects (see [`ExportWork`]), computed against
//! one snapshot of the data and written into one manifest:
//! - **Views** — each named ViewDefinition is run through the `SofRunner` and
//!   its rows are sharded into output files.
//! - **SQL queries** — each named SQLQuery/SQLView Library's fully-resolved
//!   dependency graph ([`crate::handlers::sof::graph`]'s two-phase resolver)
//!   is materialized into an in-memory SQLite engine — leaf ViewDefinitions
//!   via the `SofRunner`, interior SQLView nodes by running their own
//!   (already-validated) SQL — then the subject's own SQL is executed and
//!   the result rows are sharded into output files.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use futures::StreamExt;
use helios_persistence::core::sof_runner::{NativeSqlQuery, RowStream, SofRunner, ViewFilters};
use helios_sof::columnar_stream::{ParquetStreamWriter, STREAM_BATCH_ROWS};
use helios_sof::parquet_schema::{SCHEMA_SAMPLE_ROWS, resolve_arrow_schema};
use helios_sof::sqlquery::engine::try_declared_columns;
use helios_sof::sqlquery::{NativeDialect, QueryResult, SqlQueryError};
use tokio::sync::Semaphore;
use tracing::{debug, warn};
use uuid::Uuid;

use super::controller::{
    CompletedFile, ExportError, ExportJobController, ExportTask, JobId, JobStatus, NamedSqlQuery,
    NamedView, SqlExportLimits, SubmitError,
};
use super::planner;
use super::sink::{ExportSink, JobManifest, MANIFEST_VERSION, ManifestFile};
use crate::error::RestError;
use crate::handlers::sof::run::map_sof_error_to_rest;
use crate::handlers::sof::sqlquery::sqlquery_err_to_rest;
use helios_persistence::core::sof_runner::SofError;
use helios_persistence::tenant::TenantContext;

/// Why a job failed and how its result endpoint reports it. Every worker
/// error funnels through here. `message` is the detailed text the
/// `export job failed` log line records, and `status` and `code` are what the
/// result endpoint answers with; what the stored result says is `wording`
/// (see [`ResultWording`]). Only a failure that is the request's own shows
/// `message` to the client: a backend's or driver's text never reaches a
/// stored result (#1703), and that includes the text of an unavailable store
/// (#2048), whose job is `503` / `transient` all the same.
#[derive(Debug)]
struct JobFailure {
    /// The detailed text for the job log. Also the stored message when
    /// `wording` is [`ResultWording::Own`].
    message: String,
    status: StatusCode,
    code: &'static str,
    wording: ResultWording,
}

/// What a failed job's stored result (and so the result endpoint and the UI)
/// says, as opposed to the detailed text the job log gets.
#[derive(Debug)]
enum ResultWording {
    /// The request's own failure: the wording `$sql-run` gives the same
    /// failure (a 4xx, or the 504 of a statement that ran out of its time
    /// limit), which names no backend detail.
    Own,
    /// The store was unavailable: fixed wording naming `prefix`, the subject
    /// (the client's own input), and nothing of the backend's error, whose
    /// text can carry hosts, bucket names or a Debug dump of a driver error.
    UnavailableStore { prefix: String },
    /// A fault of the server: generic wording that names the job.
    ServerFault,
}

impl JobFailure {
    fn server(message: String) -> Self {
        Self {
            message,
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "processing",
            wording: ResultWording::ServerFault,
        }
    }

    /// The store was unavailable: transient, so the result endpoint says `503`
    /// instead of blaming the server. `detail` is the backend's own text, kept
    /// for the job log only; the stored result gets fixed wording that names
    /// `prefix` (see [`unavailable_store_message`]).
    fn unavailable(prefix: &str, detail: String) -> Self {
        Self {
            message: format!("{prefix}: {detail}"),
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "transient",
            wording: ResultWording::UnavailableStore {
                prefix: prefix.to_string(),
            },
        }
    }

    /// The message the job stores when it is marked failed, and so the one the
    /// result endpoint returns: the request's own wording for a client
    /// failure, fixed wording for an unavailable store, generic wording that
    /// names `job_id` for a server fault. Neither of the last two echoes
    /// `self.message`, which only the job log gets.
    fn stored_message(&self, job_id: &str) -> String {
        match &self.wording {
            ResultWording::Own => self.message.clone(),
            ResultWording::UnavailableStore { prefix } => unavailable_store_message(prefix),
            ResultWording::ServerFault => server_fault_message(job_id),
        }
    }

    /// A client-attributable REST error becomes a client failure with its
    /// own wording. An unavailable store becomes a `503` and a server error a
    /// `500`; both keep `detail` for the job log (the REST wording hides
    /// backend detail from clients, the log wants it) and store fixed wording.
    fn from_rest(prefix: &str, err: RestError, detail: String) -> Self {
        let (status, code, message) = err.client_response();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            Self::unavailable(prefix, detail)
        } else if status.is_client_error() || status == StatusCode::GATEWAY_TIMEOUT {
            // A statement the store stopped at its time limit is a limit the
            // request ran into, not a server fault: 504 `timeout`, with the
            // REST wording, which names no backend (#2577).
            Self {
                message: format!("{prefix}: {message}"),
                status,
                code,
                wording: ResultWording::Own,
            }
        } else {
            Self::server(format!("{prefix}: {detail}"))
        }
    }

    /// The job's ViewDefinition subjects ran past `limit`: a limit the
    /// request ran into, so a 504 `timeout` with its own wording.
    fn view_timeout(prefix: &str, limit: Duration) -> Self {
        Self {
            message: format!(
                "{prefix}: the export's ViewDefinition subjects ran longer than their time limit of {} seconds (HFS_EXPORT_VIEW_TIMEOUT_SECS)",
                limit.as_secs()
            ),
            status: StatusCode::GATEWAY_TIMEOUT,
            code: "timeout",
            wording: ResultWording::Own,
        }
    }

    fn from_sof(prefix: &str, err: SofError) -> Self {
        let detail = err.to_string();
        Self::from_rest(prefix, map_sof_error_to_rest(err), detail)
    }

    fn from_export(prefix: &str, err: ExportError) -> Self {
        match err {
            ExportError::Client {
                status,
                code,
                message,
            } => Self {
                message: format!("{prefix}: {message}"),
                status,
                code,
                wording: ResultWording::Own,
            },
            ExportError::Unavailable(detail) => Self::unavailable(prefix, detail),
            other => Self::server(format!("{prefix}: {other}")),
        }
    }
}

/// The remedy a job that failed on an unavailable store states. A `503` with
/// the `transient` issue code means the failure may clear, but the job stays
/// failed: re-reading its result URL returns the same `503` for as long as the
/// job is kept, so only a new kick-off can succeed (#2048).
const RESUBMIT_HINT: &str = "the export did not complete, submit it again";

/// What an unavailable-store job stores and the result endpoint returns: fixed
/// wording, with the subject (`prefix`, such as `view 'x'`) which is the
/// client's own input, and none of the store's error text. That text stays in
/// the server log under the same job id, the way a server fault's does (#1703,
/// see [`server_fault_message`]).
fn unavailable_store_message(prefix: &str) -> String {
    format!("{prefix}: the store was unavailable while the export ran; {RESUBMIT_HINT}")
}

impl From<String> for JobFailure {
    fn from(message: String) -> Self {
        Self::server(message)
    }
}

/// What a server-fault job stores and the result endpoint returns. The
/// underlying (backend, driver, sink) text stays in the server log, where the
/// `export job failed` line records it under the same job id; this is the
/// split `RestError::InternalError` makes for synchronous requests (#1703).
fn server_fault_message(job_id: &str) -> String {
    format!("The export failed because of a server error; see the server log for job {job_id}.")
}

/// Default maximum number of concurrent export jobs.
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;

/// Default maximum number of export jobs one tenant may have queued or running.
pub const DEFAULT_MAX_JOBS_PER_TENANT: usize = 8;

/// Default maximum number of export jobs that tasks without an owning subject
/// may have queued or running, across all tenants.
pub const DEFAULT_MAX_JOBS_ANONYMOUS: usize = 32;

/// Rows a running export job reads from one row stream between two checks that
/// it is still `Running` (#1704). `run_view` also checks once per call, so a
/// cancelled job stops before its next stream and within this many rows of the
/// current one.
const CANCEL_CHECK_ROWS: usize = 4096;

/// Configuration for the background task that reclaims finished export jobs.
///
/// Without this, terminal jobs (and their output shards) live for the lifetime
/// of the process: the `jobs` map grows unbounded and completed output never
/// frees, even though the completion manifest advertises a 24h `Expires`.
#[derive(Debug, Clone, Copy)]
pub struct CleanupConfig {
    /// How long after a job reaches a terminal state its output and bookkeeping
    /// are retained before the reaper removes them.
    pub output_ttl: Duration,
    /// How often the reaper scans for expired jobs.
    pub interval: Duration,
}

/// Who submitted a job and what it was authorized to read: its tenant, the
/// subject of the principal that started it when auth was on, and the
/// resource types its subjects read when the job recorded them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct JobOwner {
    tenant_id: String,
    subject: Option<String>,
    read_types: Option<Vec<String>>,
}

impl From<String> for JobOwner {
    fn from(tenant_id: String) -> Self {
        Self {
            tenant_id,
            subject: None,
            read_types: None,
        }
    }
}

/// In-memory export job controller.
///
/// Jobs are tracked in a `DashMap` and execute in background `tokio` tasks,
/// bounded by a `Semaphore`.  Large result sets are split into multiple output
/// shards based on [`shard_rows`](InMemoryController::new). A tenant may have
/// at most [`with_max_jobs_per_tenant`](InMemoryController::with_max_jobs_per_tenant)
/// jobs queued or running; a job waiting for its permit holds its whole task
/// in memory, so the queue is bounded per tenant. Of those, at most
/// [`with_max_running_jobs_per_tenant`](InMemoryController::with_max_running_jobs_per_tenant)
/// run at once, and a job's ViewDefinition subjects stop at
/// [`with_view_timeout`](InMemoryController::with_view_timeout). A task without
/// an owning subject comes from a request that was not authenticated, whose
/// tenant is whatever the caller named; such tasks also share
/// [`with_max_jobs_anonymous`](InMemoryController::with_max_jobs_anonymous)
/// places across all tenants.
pub struct InMemoryController<Sink: ExportSink> {
    jobs: Arc<DashMap<String, JobStatus>>,
    /// Tenant (and subject) that submitted each job. Used to gate status /
    /// cancel / download so one tenant cannot access another tenant's exports,
    /// and the handlers admit only the owner within the tenant.
    job_tenants: Arc<DashMap<String, JobOwner>>,
    runner: Arc<dyn SofRunner>,
    sink: Sink,
    semaphore: Arc<Semaphore>,
    shard_rows: usize,
    /// Per tenant, the jobs whose worker task has not ended, queued or
    /// running. A tenant's entry is removed when its count reaches zero.
    active_jobs: Arc<DashMap<String, TenantJobs>>,
    max_jobs_per_tenant: usize,
    /// The jobs submitted without an owning subject whose worker task has not
    /// ended, across all tenants.
    anonymous_jobs: Arc<std::sync::atomic::AtomicUsize>,
    max_jobs_anonymous: usize,
    /// Most jobs one tenant runs at once; the rest of its jobs stay queued
    /// without holding a permit of `semaphore`.
    max_running_jobs_per_tenant: usize,
    /// Time limit of the ViewDefinition subjects of one job, counted from
    /// when the job starts running. `None` leaves them unbounded.
    view_timeout: Option<Duration>,
    /// Retention of a finished job's output when a reaper runs (from
    /// [`CleanupConfig::output_ttl`]); caps the lifetime of the download URLs
    /// handed out. `None` (no reaper) leaves URLs uncapped because nothing
    /// deletes the output.
    output_ttl: Option<Duration>,
}

/// One of a tenant's places in [`InMemoryController::active_jobs`], held by a
/// job's worker task from `submit` until the task ends. Dropping it, including
/// on a panic, gives the place back.
struct TenantJobSlot {
    active: Arc<DashMap<String, TenantJobs>>,
    tenant: String,
    /// The tenant's running-job permits, shared by all of its live jobs.
    running: Arc<Semaphore>,
}

/// One tenant's entry in [`InMemoryController::active_jobs`].
struct TenantJobs {
    /// Jobs whose worker task has not ended.
    count: usize,
    /// One permit per job the tenant may run at once.
    running: Arc<Semaphore>,
}

impl TenantJobSlot {
    /// Takes a place for `tenant`, or returns `None` when it already holds
    /// `max`. A tenant's first place creates its `max_running` running-job
    /// permits.
    fn acquire(
        active: &Arc<DashMap<String, TenantJobs>>,
        tenant: &str,
        max: usize,
        max_running: usize,
    ) -> Option<Self> {
        // Refuse before touching the map, so a tenant that can never hold a
        // place leaves no zero-count entry behind.
        if max == 0 {
            return None;
        }
        let running = {
            let mut jobs = active
                .entry(tenant.to_string())
                .or_insert_with(|| TenantJobs {
                    count: 0,
                    running: Arc::new(Semaphore::new(max_running)),
                });
            if jobs.count >= max {
                return None;
            }
            jobs.count += 1;
            Arc::clone(&jobs.running)
        };
        Some(Self {
            active: Arc::clone(active),
            tenant: tenant.to_string(),
            running,
        })
    }
}

impl Drop for TenantJobSlot {
    fn drop(&mut self) {
        self.active.remove_if_mut(&self.tenant, |_, jobs| {
            jobs.count = jobs.count.saturating_sub(1);
            jobs.count == 0
        });
    }
}

/// One of the places in [`InMemoryController::anonymous_jobs`], held by the
/// worker task of a job submitted without an owning subject from `submit`
/// until the task ends. Dropping it, including on a panic, gives the place
/// back.
struct AnonymousJobSlot {
    active: Arc<std::sync::atomic::AtomicUsize>,
}

impl AnonymousJobSlot {
    /// Takes a place, or returns `None` when `max` are already held.
    fn acquire(active: &Arc<std::sync::atomic::AtomicUsize>, max: usize) -> Option<Self> {
        use std::sync::atomic::Ordering;
        // `fetch_update` is deprecated from Rust 1.98 in favour of
        // `try_update`, which is unstable on the 1.90 MSRV.
        #[allow(deprecated)]
        let _ = active
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < max).then_some(n + 1)
            })
            .ok()?;
        Some(Self {
            active: Arc::clone(active),
        })
    }
}

impl Drop for AnonymousJobSlot {
    fn drop(&mut self) {
        self.active
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl<Sink: ExportSink> InMemoryController<Sink> {
    /// Creates a new `InMemoryController`.
    ///
    /// - `runner` — the `SofRunner` used to evaluate ViewDefinitions
    /// - `sink` — where output files are written
    /// - `max_concurrency` — maximum concurrent jobs (defaults to [`DEFAULT_MAX_CONCURRENCY`])
    /// - `shard_rows` — target rows per output file (defaults to
    ///   [`planner::DEFAULT_SHARD_ROWS`])
    pub fn new(runner: Arc<dyn SofRunner>, sink: Sink, max_concurrency: Option<usize>) -> Self {
        Self::with_shard_rows(runner, sink, max_concurrency, None)
    }

    /// Like [`new`](Self::new) but with an explicit shard row limit. No cleanup
    /// reaper is started; finished jobs are never reaped (on a filesystem sink
    /// they also survive restarts via their persisted manifest).
    pub fn with_shard_rows(
        runner: Arc<dyn SofRunner>,
        sink: Sink,
        max_concurrency: Option<usize>,
        shard_rows: Option<usize>,
    ) -> Self {
        Self::with_options(runner, sink, max_concurrency, shard_rows, None)
    }

    /// Full constructor. When `cleanup` is `Some`, a background task is spawned
    /// that periodically reclaims terminal jobs older than the configured TTL —
    /// deleting their output via the sink and dropping their bookkeeping. Must
    /// be called from within a Tokio runtime when `cleanup` is `Some`.
    pub fn with_options(
        runner: Arc<dyn SofRunner>,
        sink: Sink,
        max_concurrency: Option<usize>,
        shard_rows: Option<usize>,
        cleanup: Option<CleanupConfig>,
    ) -> Self {
        let concurrency = max_concurrency.unwrap_or(DEFAULT_MAX_CONCURRENCY);
        let controller = Self {
            jobs: Arc::new(DashMap::new()),
            job_tenants: Arc::new(DashMap::new()),
            runner,
            sink,
            semaphore: Arc::new(Semaphore::new(concurrency)),
            shard_rows: shard_rows.unwrap_or(planner::DEFAULT_SHARD_ROWS),
            active_jobs: Arc::new(DashMap::new()),
            max_jobs_per_tenant: DEFAULT_MAX_JOBS_PER_TENANT,
            anonymous_jobs: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_jobs_anonymous: DEFAULT_MAX_JOBS_ANONYMOUS,
            max_running_jobs_per_tenant: concurrency.max(1),
            view_timeout: None,
            output_ttl: cleanup.map(|c| c.output_ttl),
        };

        // Rehydrate jobs a previous process completed and persisted (the
        // filesystem sink; other sinks' `load_completed` returns nothing, so
        // this is a no-op for them). Without this, a restart's fresh, empty
        // `jobs`/`job_tenants` maps make every already-completed job 404 on
        // status/result/download even though its output is still on disk
        // (#1474).
        rehydrate_completed_jobs(&controller.jobs, &controller.job_tenants, &controller.sink);

        if let Some(cfg) = cleanup {
            // A rehydrated job can already be older than `cfg.output_ttl` —
            // e.g. the process was down past it — so reap once now rather
            // than waiting for the reaper's own first tick (which is skipped;
            // see `spawn_cleanup`). Otherwise it would stay servable for up
            // to `cfg.interval` longer than an in-process-only job ever
            // could.
            reap_expired(
                &controller.jobs,
                &controller.job_tenants,
                &controller.sink,
                cfg.output_ttl,
            );
            controller.spawn_cleanup(cfg);
        }
        controller
    }

    /// Sets the most export jobs one tenant may have queued or running at once
    /// (defaults to [`DEFAULT_MAX_JOBS_PER_TENANT`]). `submit` refuses a job
    /// beyond it with [`SubmitError::TenantJobLimit`].
    pub fn with_max_jobs_per_tenant(mut self, max: usize) -> Self {
        self.max_jobs_per_tenant = max;
        self
    }

    /// Sets the most export jobs that tasks without an owning subject may
    /// have queued or running at once, across all tenants (defaults to
    /// [`DEFAULT_MAX_JOBS_ANONYMOUS`]). `submit` refuses such a job beyond it
    /// with [`SubmitError::AnonymousJobLimit`]. A task with an owning subject
    /// neither counts toward the limit nor is refused by it.
    pub fn with_max_jobs_anonymous(mut self, max: usize) -> Self {
        self.max_jobs_anonymous = max;
        self
    }

    /// Sets the most export jobs one tenant runs at once (at least 1;
    /// defaults to the controller's whole concurrency). A tenant's further
    /// jobs stay queued without taking a concurrency permit, so with a value
    /// below the concurrency one tenant cannot hold every permit.
    pub fn with_max_running_jobs_per_tenant(mut self, max: usize) -> Self {
        self.max_running_jobs_per_tenant = max.max(1);
        self
    }

    /// Sets the time limit of the ViewDefinition subjects of one job, counted
    /// from when the job starts running (defaults to `None`, no limit). A job
    /// whose view subjects are not all read and written by then fails with a
    /// 504 `timeout` and its row stream is dropped, which stops the runner.
    pub fn with_view_timeout(mut self, limit: Option<Duration>) -> Self {
        self.view_timeout = limit;
        self
    }

    /// Spawns the background reaper. Holds only `Arc`/`Clone` handles so it is
    /// independent of the controller's own lifetime.
    fn spawn_cleanup(&self, cfg: CleanupConfig) {
        let jobs = Arc::clone(&self.jobs);
        let job_tenants = Arc::clone(&self.job_tenants);
        let sink = self.sink.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(cfg.interval);
            // `with_options` already ran one reap pass covering whatever this
            // constructor call starts with — rehydrated jobs included — so
            // the immediate first tick would be a no-op; skip waiting on it
            // so the cadence starts at `interval`.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                reap_expired(&jobs, &job_tenants, &sink, cfg.output_ttl);
            }
        });
    }

    /// Returns `true` if `tenant_id` matches the tenant that submitted
    /// `job_id`. Returns `false` if the job is unknown or owned by a
    /// different tenant.
    fn tenant_matches(&self, tenant_id: &str, job_id: &str) -> bool {
        self.job_tenants
            .get(job_id)
            .map(|v| v.value().tenant_id == tenant_id)
            .unwrap_or(false)
    }
}

impl<Sink: ExportSink + 'static> ExportJobController for InMemoryController<Sink> {
    fn submit(&self, task: ExportTask) -> Result<JobId, SubmitError> {
        // The place is held by the worker task until it ends, so a job that
        // is queued, running or cancelled-while-queued counts toward the limit.
        let Some(slot) = TenantJobSlot::acquire(
            &self.active_jobs,
            task.tenant.tenant_id().as_str(),
            self.max_jobs_per_tenant,
            self.max_running_jobs_per_tenant,
        ) else {
            return Err(SubmitError::TenantJobLimit {
                limit: self.max_jobs_per_tenant,
            });
        };
        let anonymous_slot = if task.owner_subject.is_none() {
            let Some(slot) =
                AnonymousJobSlot::acquire(&self.anonymous_jobs, self.max_jobs_anonymous)
            else {
                return Err(SubmitError::AnonymousJobLimit {
                    limit: self.max_jobs_anonymous,
                });
            };
            Some(slot)
        } else {
            None
        };

        let job_id = Uuid::new_v4().to_string();
        let submitted_at = Utc::now();
        let read_types = task.work.read_resource_types();

        self.job_tenants.insert(
            job_id.clone(),
            JobOwner {
                tenant_id: task.tenant.tenant_id().as_str().to_string(),
                subject: task.owner_subject.clone(),
                read_types: Some(read_types.clone()),
            },
        );

        self.jobs.insert(
            job_id.clone(),
            JobStatus::Running {
                subjects_done: 0,
                subjects_total: task.work.subject_count() as u32,
                current_subject: None,
                submitted_at,
            },
        );

        // Clone everything needed by the spawned task
        let jobs = Arc::clone(&self.jobs);
        // Every row stream the task reads goes through this wrapper, so a job
        // that is no longer Running stops reading rows (#1704).
        // A runner that scans storage per view keeps what it read for this job.
        let job_runner = self
            .runner
            .for_export_job()
            .unwrap_or_else(|| Arc::clone(&self.runner));
        let runner: Arc<dyn SofRunner> = Arc::new(StopWhenNotRunning {
            inner: job_runner,
            jobs: Arc::clone(&self.jobs),
            jid: job_id.clone(),
        });
        let sink = self.sink.clone();
        let semaphore = Arc::clone(&self.semaphore);
        let jid = job_id.clone();
        let shard_rows = self.shard_rows;
        let view_timeout = self.view_timeout;

        tokio::spawn(async move {
            let tenant_running = Arc::clone(&slot.running);
            // Held until this task ends; `let _ = slot` would drop it at once.
            let _slot = slot;
            let _anonymous_slot = anonymous_slot;
            // The tenant's own permit comes first, so a job waiting for it
            // holds no concurrency permit.
            let _tenant_permit = tenant_running.acquire().await;
            // Acquire concurrency permit (blocks if too many jobs running)
            let _permit = semaphore.acquire().await;

            // One job, one snapshot, any mixture of subjects. Views run first,
            // then queries, and their outputs are concatenated into a single
            // manifest. Progress counts every subject so the X-Progress
            // percentage tracks real work across both halves.
            let total_subjects = task.work.subject_count().max(1) as u32;
            let outcome = async {
                // A job cancelled (or already reaped) while it waited for its
                // permit never starts (#1704).
                ensure_running(&jobs, &jid)?;

                let (mut files, mut rows) = run_views_job(
                    &jobs,
                    &jid,
                    submitted_at,
                    &runner,
                    &sink,
                    shard_rows,
                    &task,
                    &task.work.views,
                    0,
                    total_subjects,
                    view_timeout,
                )
                .await?;

                let (query_files, query_rows) = run_sqlquery_job(
                    &jobs,
                    &jid,
                    submitted_at,
                    &runner,
                    &sink,
                    shard_rows,
                    &task,
                    &task.work.queries,
                    task.work.limits,
                    task.work.views.len() as u32,
                    total_subjects,
                    files.len(),
                )
                .await?;

                files.extend(query_files);
                rows += query_rows;
                Ok::<_, JobFailure>((files, rows))
            }
            .await;

            // The job's row buffers and SQL engines are gone; return the
            // freed heap to the OS once per job, not per row or shard.
            crate::memory_trim::release_free_memory();

            match outcome {
                Ok((completed_files, total_rows)) => {
                    debug!(
                        job_id = %jid,
                        total_rows,
                        shards = completed_files.len(),
                        "export job completed"
                    );
                    let completed_at = Utc::now();

                    // Persist a durable record of this completion *before*
                    // flipping the in-memory status below (#1474): the status
                    // handler only reports `Completed` — the 303 a polling
                    // client sees — once this write has landed, so by the
                    // time any client has observed the job as `Completed`,
                    // its manifest is already on disk and a restart after
                    // that point still serves the job. Only do this while
                    // the job is still `Running`: if a cancel already won
                    // the race, its cleanup (`cancel`/`submit`'s post-task
                    // block) deletes the whole job directory — best-effort,
                    // so on a failed delete a manifest written here would
                    // outlive it and resurrect the cancelled job as
                    // `Completed` on the next rehydration.
                    if is_running(&jobs, &jid) {
                        let manifest = JobManifest {
                            version: MANIFEST_VERSION,
                            job_id: jid.clone(),
                            tenant_id: task.tenant.tenant_id().as_str().to_string(),
                            format: task.format.clone(),
                            files: completed_files
                                .iter()
                                .map(|f| ManifestFile {
                                    view_name: f.view_name.clone(),
                                    filename: f.filename.clone(),
                                    row_count: f.row_count,
                                })
                                .collect(),
                            submitted_at,
                            completed_at,
                            client_tracking_id: task.client_tracking_id.clone(),
                            owner_subject: task.owner_subject.clone(),
                            read_types: Some(read_types.clone()),
                        };
                        if let Err(e) = sink.persist_completion(&jid, &manifest) {
                            // Degrade to pre-fix behaviour: the job still
                            // completes and stays servable for the rest of
                            // this process's life, it just won't survive a
                            // restart.
                            warn!(job_id = %jid, error = %e, "failed to persist export completion manifest; job will not survive a restart");
                        }
                    }

                    set_status_if_running(
                        &jobs,
                        &jid,
                        JobStatus::Completed {
                            files: completed_files,
                            submitted_at,
                            completed_at,
                            format: task.format.clone(),
                            client_tracking_id: task.client_tracking_id.clone(),
                        },
                    );
                }
                // Whatever stopped the task (a checkpoint, or an error raised
                // while it was being stopped) is not a failure to report: the
                // status is already Cancelled or gone.
                Err(failure) if !is_running(&jobs, &jid) => {
                    debug!(job_id = %jid, reason = %failure.message, "export job stopped: it is no longer running");
                }
                Err(failure) => {
                    warn!(
                        job_id = %jid,
                        error = %failure.message,
                        status = %failure.status,
                        "export job failed"
                    );
                    // Only the request's own failure keeps its wording. The
                    // text of an unavailable store or a server fault stays in
                    // the log line above; the stored result gets fixed
                    // wording instead (#1703, #2048).
                    let message = failure.stored_message(&jid);
                    // The failure belongs to the subject in flight, which the
                    // worker recorded as `current_subject` before running it.
                    // Its output name is the client's own input, so the result
                    // reports it even when `message` is generic (#1800). The
                    // read guard is dropped at the end of this statement,
                    // before `set_status_if_running` takes the entry to write.
                    let subject = match jobs.get(&jid).as_deref() {
                        Some(JobStatus::Running {
                            current_subject, ..
                        }) => current_subject.clone(),
                        _ => None,
                    };
                    set_status_if_running(
                        &jobs,
                        &jid,
                        JobStatus::Failed {
                            message,
                            status: failure.status,
                            code: failure.code,
                            subject,
                            submitted_at,
                            failed_at: Utc::now(),
                        },
                    );
                }
            }

            // Clean up output for any job that won't serve it:
            // - Cancelled: a concurrent DELETE set this state; shards this task
            //   wrote before observing it are orphaned (the cancel handler
            //   cleaned up whatever existed at DELETE time — this covers the race).
            // - Failed: the result URL returns the failure's status with no manifest, so the
            //   partial shards are unreachable and just waste storage.
            // - Gone: the reaper already removed the entry (the job was cancelled or
            //   failed and aged past `HFS_EXPORT_OUTPUT_TTL` while this task still
            //   waited or ran), so nothing else will ever delete what this task wrote.
            //   When the entry is already gone, a failed delete here is not
            //   retried: with no status entry left there is no retry handle for
            //   the reaper. This is an accepted limit (#1704).
            // A job can't be Running here: every outcome arm leaves it Completed,
            // Failed, Cancelled or absent.
            if !matches!(jobs.get(&jid).as_deref(), Some(JobStatus::Completed { .. })) {
                if let Err(e) = sink.delete_job(&jid) {
                    warn!(job_id = %jid, error = %e, "failed to delete partial export output of unfinished job");
                }
            }
        });

        Ok(job_id)
    }

    fn owner_subject(&self, tenant_id: &str, job_id: &str) -> Option<String> {
        self.job_tenants
            .get(job_id)
            .filter(|owner| owner.tenant_id == tenant_id)
            .and_then(|owner| owner.subject.clone())
    }

    fn read_types(&self, tenant_id: &str, job_id: &str) -> Option<Vec<String>> {
        self.job_tenants
            .get(job_id)
            .filter(|owner| owner.tenant_id == tenant_id)
            .and_then(|owner| owner.read_types.clone())
    }

    fn get_status(&self, tenant_id: &str, job_id: &str) -> Option<JobStatus> {
        if !self.tenant_matches(tenant_id, job_id) {
            return None;
        }
        self.jobs.get(job_id).map(|v| v.clone())
    }

    fn cancel(&self, tenant_id: &str, job_id: &str) -> bool {
        if !self.tenant_matches(tenant_id, job_id) {
            return false;
        }
        // Only an in-progress job is cancellable. A DELETE on an already-finished
        // job is a no-op that still reports "found" (the handler 202s), but it
        // must NOT overwrite the terminal state: a completed job's status URL
        // keeps redirecting to its result manifest. Completed output is reclaimed
        // later by the cleanup reaper, not here.
        //
        // The lock is held only for the state change; deletion happens after.
        let now_cancelled = if let Some(mut entry) = self.jobs.get_mut(job_id) {
            match &*entry {
                JobStatus::Running { .. } => {
                    *entry = JobStatus::Cancelled {
                        cancelled_at: Utc::now(),
                    };
                    true
                }
                // Already done/failed/cancelled — found, but left untouched.
                _ => false,
            }
        } else {
            return false;
        };

        // Spec (operations-common, HL7/sql-on-fhir#365): SHOULD clean up partial
        // results on cancel. Drop any shards written so far. The job's task
        // notices the Cancelled state at its next checkpoint (before it starts,
        // before each subject and shard, and every `CANCEL_CHECK_ROWS` rows),
        // stops and frees its concurrency slot, then deletes whatever it wrote
        // after this point (see `submit`).
        if now_cancelled {
            if let Err(e) = self.sink.delete_job(job_id) {
                warn!(%job_id, error = %e, "failed to delete partial export output on cancel");
            }
        }
        true
    }

    fn read_shard(&self, tenant_id: &str, job_id: &str, filename: &str) -> Option<Vec<u8>> {
        if !self.tenant_matches(tenant_id, job_id) {
            return None;
        }
        // Serve only a filename the job's own completion record actually
        // lists — this is what keeps a rehydrated job's directory name and
        // manifest as the sole source of truth for what's servable, rather
        // than whatever happens to exist on the sink under that job id
        // (#1474). A job that hasn't completed yet (`Running`, or the map
        // lookup racing a remove and finding nothing) has no completion
        // record to check a filename against, so it has nothing to serve
        // either — same as `Cancelled`/`Failed`.
        match self.jobs.get(job_id).as_deref() {
            Some(JobStatus::Completed { files, .. }) => {
                if !files.iter().any(|f| f.filename == filename) {
                    return None;
                }
            }
            None
            | Some(JobStatus::Running { .. })
            | Some(JobStatus::Cancelled { .. })
            | Some(JobStatus::Failed { .. }) => return None,
        }
        self.sink.read_shard(job_id, filename)
    }

    fn download_url(
        &self,
        tenant_id: &str,
        public_base_url: &str,
        job_id: &str,
        filename: &str,
    ) -> Option<String> {
        if !self.tenant_matches(tenant_id, job_id) {
            return None;
        }
        // Cap the URL at what is left of the job's retention so it does not
        // outlive the object the reaper deletes (#1706).
        let cap = self
            .output_ttl
            .zip(self.jobs.get(job_id).and_then(|s| s.terminal_at()))
            .map(|(ttl, at)| download_url_lifetime_cap(ttl, at, Utc::now()));
        let url = match cap {
            Some(max_lifetime) => {
                self.sink
                    .download_url_capped(public_base_url, job_id, filename, max_lifetime)
            }
            None => self.sink.download_url(public_base_url, job_id, filename),
        };
        match url {
            Ok(url) => Some(url),
            Err(e) => {
                warn!(%job_id, %filename, error = %e, "failed to resolve export download URL");
                None
            }
        }
    }

    fn purge_tenant(&self, tenant_id: &str) -> Result<(), ExportError> {
        // Keys first: a guard of the iterator must not be held across the
        // removals below.
        let job_ids: Vec<String> = self
            .job_tenants
            .iter()
            .filter(|e| e.value().tenant_id == tenant_id)
            .map(|e| e.key().clone())
            .collect();

        let mut first_error = None;
        for jid in job_ids {
            // Every state becomes `Cancelled` before the delete: a worker
            // stops at its next checkpoint, and a job whose delete fails below
            // serves neither status nor files while it waits for the retry.
            if let Some(mut entry) = self.jobs.get_mut(&jid) {
                if !matches!(&*entry, JobStatus::Cancelled { .. }) {
                    *entry = JobStatus::Cancelled {
                        cancelled_at: Utc::now(),
                    };
                }
            }
            match self.sink.delete_job(&jid) {
                // A worker still stopping finds its entry gone and deletes
                // whatever it wrote after this point (see `submit`).
                Ok(()) => {
                    self.jobs.remove(&jid);
                    self.job_tenants.remove(&jid);
                    debug!(job_id = %jid, %tenant_id, "tenant purge: removed export job");
                }
                // The tenant entry is kept: it is what a retried purge finds
                // the job by.
                Err(e) => {
                    warn!(
                        job_id = %jid,
                        %tenant_id,
                        error = %e,
                        "tenant purge: failed to delete export output"
                    );
                    first_error.get_or_insert(e);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

// ============================================================================
// Download URL lifetime
// ============================================================================

/// Floor for a capped download URL, so a URL handed out moments before the
/// reaper's sweep is still usable.
const MIN_DOWNLOAD_URL_LIFETIME: Duration = Duration::from_secs(60);

/// The longest a download URL may stay valid: what is left of the job's
/// retention (`output_ttl` counted from `terminal_at`, the clock the reaper
/// uses), never below [`MIN_DOWNLOAD_URL_LIFETIME`]. A `terminal_at` in the
/// future (clock skew) counts as age zero.
fn download_url_lifetime_cap(
    output_ttl: Duration,
    terminal_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Duration {
    let age = (now - terminal_at).to_std().unwrap_or(Duration::ZERO);
    output_ttl
        .saturating_sub(age)
        .max(MIN_DOWNLOAD_URL_LIFETIME)
}

// ============================================================================
// Boot-time rehydration
// ============================================================================

/// Rehydrates `jobs`/`job_tenants` from every manifest the sink reports via
/// [`ExportSink::load_completed`], so a controller built in a fresh process —
/// e.g. after a restart — can serve status/result/download for jobs an
/// earlier process already completed (#1474). A sink that doesn't persist
/// completions (in-memory, S3) reports nothing, making this a no-op.
///
/// A manifest whose own `job_id` doesn't match the storage key it was loaded
/// under (or whose key isn't a UUID at all) is skipped: serving a job's files
/// by a path that disagrees with the job's own record would let that path
/// alone — rather than the manifest — decide which job's files get served.
/// Skipped and unparsable manifests are logged and otherwise ignored, never
/// fatal: a stray or corrupt directory under the export dir must never stop
/// the server from starting.
fn rehydrate_completed_jobs<Sink: ExportSink>(
    jobs: &DashMap<String, JobStatus>,
    job_tenants: &DashMap<String, JobOwner>,
    sink: &Sink,
) {
    for (key, manifest) in sink.load_completed() {
        if !Uuid::parse_str(&key).is_ok_and(|u| u.hyphenated().to_string() == key)
            || key != manifest.job_id
        {
            warn!(
                key = %key,
                manifest_job_id = %manifest.job_id,
                "skipping export manifest whose job id doesn't match its own storage key"
            );
            continue;
        }

        let files = manifest
            .files
            .iter()
            .map(|f| CompletedFile {
                view_name: f.view_name.clone(),
                filename: f.filename.clone(),
                row_count: f.row_count,
            })
            .collect();

        job_tenants.insert(
            manifest.job_id.clone(),
            JobOwner {
                tenant_id: manifest.tenant_id.clone(),
                subject: manifest.owner_subject.clone(),
                read_types: manifest.read_types.clone(),
            },
        );
        jobs.insert(
            manifest.job_id.clone(),
            JobStatus::Completed {
                files,
                submitted_at: manifest.submitted_at,
                completed_at: manifest.completed_at,
                format: manifest.format.clone(),
                client_tracking_id: manifest.client_tracking_id.clone(),
            },
        );
        debug!(job_id = %manifest.job_id, "rehydrated completed export job from its manifest");
    }
}

// ============================================================================
// Cleanup reaper
// ============================================================================

/// Removes terminal jobs whose age exceeds `output_ttl`: deletes their output
/// via the sink and drops their status / tenant bookkeeping. A job is dropped
/// once its delete succeeds; if the delete fails its status entry is kept so the
/// next sweep retries it. A sink which keeps failing keeps the entry and is
/// retried, with a warn, on every sweep until the delete succeeds; the job stays
/// unreachable to clients throughout, because its tenant entry is dropped on the
/// first sweep. `Running` jobs are never touched
/// ([`JobStatus::terminal_at`] returns `None` for them).
fn reap_expired<Sink: ExportSink>(
    jobs: &DashMap<String, JobStatus>,
    job_tenants: &DashMap<String, JobOwner>,
    sink: &Sink,
    output_ttl: Duration,
) {
    let ttl = match chrono::Duration::from_std(output_ttl) {
        Ok(d) => d,
        // A TTL too large to represent as a chrono::Duration means "effectively
        // never expire" — nothing to reap this pass.
        Err(_) => return,
    };
    let now = Utc::now();

    // Collect keys first: holding DashMap iterator guards while calling
    // `remove` on the same map would deadlock.
    let expired: Vec<String> = jobs
        .iter()
        .filter(|e| e.value().terminal_at().is_some_and(|t| now - t > ttl))
        .map(|e| e.key().clone())
        .collect();

    for jid in expired {
        // The tenant entry is dropped either way, so an expired job stops being
        // served exactly as before (every client route is tenant-gated and 404s).
        job_tenants.remove(&jid);
        match sink.delete_job(&jid) {
            Ok(()) => {
                jobs.remove(&jid);
                debug!(job_id = %jid, "cleanup: reclaimed expired export job");
            }
            // The status entry is kept on a failed delete because it is what the
            // next sweep finds the job by (its `terminal_at` is unchanged), so
            // the delete is retried instead of the output being orphaned.
            Err(e) => warn!(
                job_id = %jid,
                error = %e,
                "cleanup: failed to delete expired export output; retrying on the next sweep"
            ),
        }
    }
}

// ============================================================================
// Job execution
// ============================================================================

/// File extension (without leading dot) for an output format.
fn ext_for(format: &str) -> &'static str {
    match format {
        "csv" => "csv",
        "parquet" => "parquet",
        "json" => "json",
        _ => "ndjson",
    }
}

/// Transitions `jid` to `status` only if the job is still `Running`.
///
/// A job cancelled mid-run keeps its `Cancelled` state: the spec requires
/// status polls after a DELETE to return 404, so a background task that
/// finishes anyway must not resurrect the job to Completed/Failed.
fn set_status_if_running(jobs: &DashMap<String, JobStatus>, jid: &str, status: JobStatus) {
    if let Some(mut entry) = jobs.get_mut(jid) {
        if matches!(&*entry, JobStatus::Running { .. }) {
            *entry = status;
        }
    }
}

/// Whether `jid` is still `Running`. A cancelled, finished, or
/// reaper-removed job is not.
fn is_running(jobs: &DashMap<String, JobStatus>, jid: &str) -> bool {
    matches!(jobs.get(jid).as_deref(), Some(JobStatus::Running { .. }))
}

/// The worker's checkpoint: fails once `jid` is no longer `Running` (it was
/// cancelled, finished, or removed by the reaper), so the task stops at its
/// next opportunity instead of doing work nobody can reach.
fn ensure_running(jobs: &DashMap<String, JobStatus>, jid: &str) -> Result<(), JobFailure> {
    if is_running(jobs, jid) {
        Ok(())
    } else {
        Err(JobFailure::server(
            "export job is no longer running".to_string(),
        ))
    }
}

/// A [`SofRunner`] that stops feeding a job once it is no longer `Running`.
///
/// It wraps every row stream the job reads: the view subjects' streams and
/// the leaf ViewDefinitions `execute_plan` materializes for a SQL subject.
/// `run_view` fails with [`SofError::Cancelled`] for a job that is not
/// `Running`, and the returned stream re-checks every [`CANCEL_CHECK_ROWS`]
/// rows and yields `Err(SofError::Cancelled)` instead of the next row. Both
/// consumers stop at the first `Err`, and dropping the stream drops the
/// inner runner's channel receiver, which stops its producer.
///
/// A SQLite statement that is already executing is not interrupted; it stays
/// bounded by its own timeout.
struct StopWhenNotRunning {
    inner: Arc<dyn SofRunner>,
    jobs: Arc<DashMap<String, JobStatus>>,
    jid: String,
}

/// How often a running export re-checks its job while the runner is still
/// starting and while its row stream is quiet (#1823). The per-row check only
/// runs when rows arrive; a runner that lists a whole resource type before
/// its first row, or a view that filters out almost everything, can go
/// minutes without one.
const CANCEL_POLL: Duration = Duration::from_millis(500);

/// Resolves once `jid` is no longer `Running`, checking every
/// [`CANCEL_POLL`].
async fn until_not_running(jobs: Arc<DashMap<String, JobStatus>>, jid: String) {
    let mut tick = tokio::time::interval(CANCEL_POLL);
    loop {
        tick.tick().await;
        if !is_running(&jobs, &jid) {
            return;
        }
    }
}

#[async_trait]
impl SofRunner for StopWhenNotRunning {
    fn native_sql_dialect(&self) -> Option<NativeDialect> {
        self.inner.native_sql_dialect()
    }

    /// A SQL query the backend runs itself is one statement: a cancel or
    /// expiry drops the call, which ends the statement's transaction, and the
    /// backend stops the statement at the query's time limit.
    async fn run_sql_query(
        &self,
        tenant: &TenantContext,
        query: NativeSqlQuery,
    ) -> Result<QueryResult, SqlQueryError> {
        let cancelled = || SqlQueryError::SourceStream(SofError::Cancelled.to_string());
        if !is_running(&self.jobs, &self.jid) {
            return Err(cancelled());
        }
        tokio::select! {
            result = self.inner.run_sql_query(tenant, query) => result,
            () = until_not_running(Arc::clone(&self.jobs), self.jid.clone()) => Err(cancelled()),
        }
    }

    async fn run_view(
        &self,
        tenant: &TenantContext,
        view_definition: serde_json::Value,
        filters: ViewFilters,
    ) -> Result<RowStream, SofError> {
        if !is_running(&self.jobs, &self.jid) {
            return Err(SofError::Cancelled);
        }
        // A cancel while the runner is still starting drops its future, which
        // stops whatever it was doing, e.g. listing every key of a type (#1823).
        let stream = tokio::select! {
            started = self.inner.run_view(tenant, view_definition, filters) => started?,
            () = until_not_running(Arc::clone(&self.jobs), self.jid.clone()) => {
                return Err(SofError::Cancelled);
            }
        };
        let jobs = Arc::clone(&self.jobs);
        let jid = self.jid.clone();
        let mut rows: usize = 0;
        let checked = stream.map(move |row| {
            rows += 1;
            if rows.is_multiple_of(CANCEL_CHECK_ROWS) && !is_running(&jobs, &jid) {
                Err(SofError::Cancelled)
            } else {
                row
            }
        });
        // A quiet stream is cut by the poll instead, and then ends with the
        // same `Cancelled` a per-row check would have yielded.
        let jobs_end = Arc::clone(&self.jobs);
        let jid_end = self.jid.clone();
        let cancelled_tail = futures::stream::once(async move {
            (!is_running(&jobs_end, &jid_end)).then_some(Err(SofError::Cancelled))
        })
        .filter_map(futures::future::ready);
        Ok(Box::pin(
            checked
                .take_until(until_not_running(Arc::clone(&self.jobs), self.jid.clone()))
                .chain(cancelled_tail),
        ))
    }

    fn runner_name(&self) -> &'static str {
        self.inner.runner_name()
    }

    /// The inner runner bounded by `budget`, still stopped with the job: a
    /// SQL query subject's dependencies run their statements under the
    /// query's time limit in a job as they do in `$sql-run` (#2577).
    fn with_statement_timeout(&self, budget: Duration) -> Option<Arc<dyn SofRunner>> {
        let inner = self.inner.with_statement_timeout(budget)?;
        Some(Arc::new(StopWhenNotRunning {
            inner,
            jobs: Arc::clone(&self.jobs),
            jid: self.jid.clone(),
        }))
    }
}

/// Awaits `fut`, or returns `None` once `deadline` has passed. The deadline
/// is checked before `fut` is polled, so a future that is always ready does
/// not outrun it.
async fn before_deadline<T>(
    deadline: Option<tokio::time::Instant>,
    fut: impl Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(at) if tokio::time::Instant::now() >= at => None,
        Some(at) => tokio::time::timeout_at(at, fut).await.ok(),
        None => Some(fut.await),
    }
}

/// Records that a subject has started: `subjects_done` is left unchanged and
/// `current_subject` is set to its output name. A job that is no longer
/// `Running` (e.g. cancelled mid-run) is left untouched — see
/// [`set_status_if_running`].
fn record_subject_started(
    jobs: &DashMap<String, JobStatus>,
    jid: &str,
    submitted_at: DateTime<Utc>,
    subjects_done: u32,
    subjects_total: u32,
    name: &str,
) {
    set_status_if_running(
        jobs,
        jid,
        JobStatus::Running {
            subjects_done,
            subjects_total,
            current_subject: Some(name.to_string()),
            submitted_at,
        },
    );
}

/// Records that a subject has finished: `subjects_done` advances to the given
/// count and `current_subject` is cleared, since nothing is in flight between
/// one subject finishing and the next one starting. A job that is no longer
/// `Running` is left untouched — see [`set_status_if_running`].
fn record_subject_finished(
    jobs: &DashMap<String, JobStatus>,
    jid: &str,
    submitted_at: DateTime<Utc>,
    subjects_done: u32,
    subjects_total: u32,
) {
    set_status_if_running(
        jobs,
        jid,
        JobStatus::Running {
            subjects_done,
            subjects_total,
            current_subject: None,
            submitted_at,
        },
    );
}

/// Hands one encoded shard to the sink and records it in `completed_files`.
#[allow(clippy::too_many_arguments)]
fn store_view_shard<Sink: ExportSink>(
    jobs: &DashMap<String, JobStatus>,
    jid: &str,
    sink: &Sink,
    name: &str,
    data: Vec<u8>,
    row_count: usize,
    ext: &str,
    completed_files: &mut Vec<CompletedFile>,
) -> Result<(), JobFailure> {
    ensure_running(jobs, jid)?;

    // Shard files are numbered by a running index across the whole
    // job so every shard gets a unique filename; for the
    // single-view case this matches the historical `shard-{N}`
    // numbering exactly.
    let shard_key = completed_files.len();
    let filename = sink
        .write_shard(jid, shard_key, data, ext)
        .map_err(|e| format!("view '{name}': {e}"))?;

    debug!(job_id = %jid, view = %name, shard = shard_key, rows = row_count, file = %filename, "shard written");
    completed_files.push(CompletedFile {
        view_name: name.to_string(),
        filename,
        row_count,
    });
    Ok(())
}

/// Encodes one view's Parquet shards incrementally: rows go straight into an
/// open Parquet writer in batches, so a subject holds at most one batch of
/// rows plus the encoded bytes of the shard being built (#1812).
///
/// The Arrow schema is fixed once per view, before the first shard is
/// written, from the view's declared column types and the first
/// [`helios_sof::parquet_schema::SCHEMA_SAMPLE_ROWS`] rows of the whole view
/// (not of each shard), so every shard of a view has the same schema. Columns
/// and their order come from the first row's keys.
struct ParquetShardEncoder {
    view: serde_json::Value,
    shard_rows: usize,
    /// Rows held back until enough have arrived to fix the schema.
    head: Vec<serde_json::Value>,
    state: Option<ParquetShardState>,
}

/// An encoded shard and its row count.
type EncodedShard = (Vec<u8>, usize);

/// Encodes one view's ndjson, json and csv shards as rows arrive, so a subject
/// holds the encoded bytes of the shard being built instead of its rows as JSON
/// values. The bytes equal `format_rows` over the same rows.
struct TextShardEncoder {
    format: String,
    header: bool,
    buf: Vec<u8>,
    rows: usize,
    /// csv only: the columns of the shard's first row.
    cols: Vec<String>,
}

impl TextShardEncoder {
    fn new(format: &str, header: bool) -> Self {
        Self {
            format: format.to_string(),
            header,
            buf: Vec::new(),
            rows: 0,
            cols: Vec::new(),
        }
    }

    fn push(&mut self, row: &serde_json::Value) -> Result<(), ExportError> {
        let ser = |e: serde_json::Error| ExportError::Serialization(e.to_string());
        match self.format.as_str() {
            "json" => {
                self.buf.push(if self.rows == 0 { b'[' } else { b',' });
                serde_json::to_writer(&mut self.buf, row).map_err(ser)?;
            }
            "csv" => {
                if self.rows == 0 {
                    self.cols = row
                        .as_object()
                        .map(|o| o.keys().cloned().collect())
                        .unwrap_or_default();
                    if self.header {
                        // Column names are the artifact author's text: write
                        // them as string cells, neutralised and quoted.
                        let header: Vec<String> = self
                            .cols
                            .iter()
                            .map(|c| csv_cell(&serde_json::Value::String(c.clone())))
                            .collect();
                        self.buf.extend_from_slice(header.join(",").as_bytes());
                        self.buf.push(b'\n');
                    }
                }
                if let Some(obj) = row.as_object() {
                    let values: Vec<String> = self
                        .cols
                        .iter()
                        .map(|c| csv_cell(obj.get(c).unwrap_or(&serde_json::Value::Null)))
                        .collect();
                    self.buf.extend_from_slice(values.join(",").as_bytes());
                    self.buf.push(b'\n');
                }
            }
            _ => {
                serde_json::to_writer(&mut self.buf, row).map_err(ser)?;
                self.buf.push(b'\n');
            }
        }
        self.rows += 1;
        Ok(())
    }

    /// Ends the current shard and returns its bytes and row count; `None`
    /// when no row arrived since the last shard.
    fn take_shard(&mut self) -> Option<EncodedShard> {
        if self.rows == 0 {
            return None;
        }
        if self.format == "json" {
            self.buf.push(b']');
        }
        self.cols.clear();
        let rows = std::mem::take(&mut self.rows);
        Some((std::mem::take(&mut self.buf), rows))
    }
}

struct ParquetShardState {
    columns: Vec<String>,
    new_writer: Box<dyn Fn() -> Result<ParquetStreamWriter<Vec<u8>>, ExportError> + Send>,
    writer: Option<ParquetStreamWriter<Vec<u8>>>,
    pending: Vec<helios_sof::ProcessedRow>,
    rows_in_shard: usize,
}

impl ParquetShardState {
    fn new(
        view: &serde_json::Value,
        first_rows: &[serde_json::Value],
    ) -> Result<Self, ExportError> {
        let columns: Vec<String> = first_rows
            .first()
            .and_then(|r| r.as_object())
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        let sample: Vec<helios_sof::ProcessedRow> = first_rows
            .iter()
            .map(|r| to_processed_row(&columns, r))
            .collect();
        let declared =
            try_declared_columns(view).map_err(|e| ExportError::Serialization(e.to_string()))?;
        let schema = Arc::new(
            resolve_arrow_schema(&columns, &declared, &sample)
                .map_err(|e| ExportError::Serialization(e.to_string()))?,
        );
        let options = helios_sof::ParquetOptions::default();
        Ok(Self {
            columns,
            new_writer: Box::new(move || {
                ParquetStreamWriter::new(Vec::new(), schema.clone(), &options)
                    .map_err(|e| ExportError::Serialization(e.to_string()))
            }),
            writer: None,
            pending: Vec::new(),
            rows_in_shard: 0,
        })
    }

    fn flush_pending(&mut self) -> Result<(), ExportError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.writer.is_none() {
            self.writer = Some((self.new_writer)()?);
        }
        if let Some(w) = self.writer.as_mut() {
            w.write_rows(&self.pending)
                .map_err(|e| ExportError::Serialization(e.to_string()))?;
        }
        self.pending.clear();
        Ok(())
    }

    fn finish_shard(&mut self) -> Result<Option<EncodedShard>, ExportError> {
        if self.rows_in_shard == 0 {
            return Ok(None);
        }
        self.flush_pending()?;
        let rows = std::mem::take(&mut self.rows_in_shard);
        let Some(w) = self.writer.take() else {
            return Ok(None);
        };
        let data = w
            .finish()
            .map_err(|e| ExportError::Serialization(e.to_string()))?;
        Ok(Some((data, rows)))
    }

    fn push(
        &mut self,
        row: &serde_json::Value,
        shard_rows: usize,
        out: &mut Vec<EncodedShard>,
    ) -> Result<(), ExportError> {
        self.pending.push(to_processed_row(&self.columns, row));
        self.rows_in_shard += 1;
        if self.pending.len() == STREAM_BATCH_ROWS {
            self.flush_pending()?;
        }
        if self.rows_in_shard == shard_rows {
            out.extend(self.finish_shard()?);
        }
        Ok(())
    }
}

fn to_processed_row(columns: &[String], row: &serde_json::Value) -> helios_sof::ProcessedRow {
    let values = columns
        .iter()
        .map(|col| row.as_object().and_then(|o| o.get(col)).cloned())
        .collect();
    helios_sof::ProcessedRow { values }
}

impl ParquetShardEncoder {
    fn new(view: &serde_json::Value, shard_rows: usize) -> Self {
        Self {
            view: view.clone(),
            shard_rows,
            head: Vec::new(),
            state: None,
        }
    }

    /// Adds one row; returns the shards completed by it (usually none).
    fn push(&mut self, row: serde_json::Value) -> Result<Vec<EncodedShard>, ExportError> {
        let mut out = Vec::new();
        if let Some(state) = self.state.as_mut() {
            state.push(&row, self.shard_rows, &mut out)?;
            return Ok(out);
        }
        self.head.push(row);
        if self.head.len() == SCHEMA_SAMPLE_ROWS {
            self.resolve(&mut out)?;
        }
        Ok(out)
    }

    /// Fixes the schema from the rows held so far and replays them.
    fn resolve(&mut self, out: &mut Vec<EncodedShard>) -> Result<(), ExportError> {
        let head = std::mem::take(&mut self.head);
        let mut state = ParquetShardState::new(&self.view, &head)?;
        for row in &head {
            state.push(row, self.shard_rows, out)?;
        }
        self.state = Some(state);
        Ok(())
    }

    /// Ends the view: returns the remaining shard, if any rows are left.
    fn finish(mut self) -> Result<Vec<EncodedShard>, ExportError> {
        let mut out = Vec::new();
        if self.state.is_none() && !self.head.is_empty() {
            self.resolve(&mut out)?;
        }
        if let Some(state) = self.state.as_mut() {
            out.extend(state.finish_shard()?);
        }
        Ok(out)
    }
}

/// The ViewDefinition half of an export job: run each named view through the
/// `SofRunner` and write its rows to output shards as the stream delivers
/// them, holding at most one shard's rows in memory. An error from a view's
/// row stream fails the whole job instead of being skipped, so a shard is
/// never published as a complete file when rows are actually missing. This
/// holds across subjects too: one failing view fails the job, the worker
/// deletes the shards of the subjects that already finished, and the other
/// subjects' outputs are not published (#1752 keeps this on purpose; reporting
/// failures per subject is a separate feature). Rows reach the shards in the
/// order the runner streams them; this function does not sort.
///
/// With a `view_timeout`, the views together have that long from this call:
/// once it has passed, the job fails with a 504 `timeout` at the next row or
/// while it waits for one, and returning drops the row stream.
#[allow(clippy::too_many_arguments)]
async fn run_views_job<Sink: ExportSink>(
    jobs: &DashMap<String, JobStatus>,
    jid: &str,
    submitted_at: DateTime<Utc>,
    runner: &Arc<dyn SofRunner>,
    sink: &Sink,
    shard_rows: usize,
    task: &ExportTask,
    views: &[NamedView],
    // `progress_offset`: subjects already finished before this half started.
    // `total_subjects`: subjects in the whole job, views and queries together.
    progress_offset: u32,
    total_subjects: u32,
    view_timeout: Option<Duration>,
) -> Result<(Vec<CompletedFile>, usize), JobFailure> {
    let format = task.format.to_lowercase();
    let ext = ext_for(&format);
    let deadline = view_timeout.map(|limit| tokio::time::Instant::now() + limit);
    let timed_out = |view: &str| {
        JobFailure::view_timeout(&format!("view '{view}'"), view_timeout.unwrap_or_default())
    };

    let mut completed_files: Vec<CompletedFile> = Vec::new();
    let mut total_rows: usize = 0;

    // Each ViewDefinition subject produces its own set of output shards, and
    // `output.name` in the manifest carries its name. Progress advances by one
    // subject per view finished.
    for (view_idx, named) in views.iter().enumerate() {
        ensure_running(jobs, jid)?;
        record_subject_started(
            jobs,
            jid,
            submitted_at,
            progress_offset + view_idx as u32,
            total_subjects,
            &named.name,
        );

        // Reject an invalid `ansi/type` tag before running the view, whatever
        // the format and whether or not the view returns rows.
        try_declared_columns(&named.view).map_err(|e| match e {
            // A bad tag is the request's own fault: keep the 4xx and the
            // column name in the job's stored result.
            helios_sof::SofError::InvalidViewDefinition(msg) => JobFailure::from_sof(
                &format!("view '{}'", named.name),
                SofError::InvalidViewDefinition(msg),
            ),
            other => JobFailure::server(format!("view '{}': {other}", named.name)),
        })?;

        let stream = before_deadline(
            deadline,
            runner.run_view(&task.tenant, named.view.clone(), task.filters.clone()),
        )
        .await
        .ok_or_else(|| timed_out(&named.name))?
        .map_err(|e| JobFailure::from_sof(&format!("view '{}'", named.name), e))?;

        // Rows are encoded as they arrive and a shard is written as soon as
        // `shard_rows` of them have, so a subject holds at most one shard's
        // encoded bytes in memory (#1705, #1812). Cutting every `shard_rows`
        // rows and once at the end gives exactly the ranges `planner::plan`
        // gives over the whole result (and `shard_rows == 0` gives one shard,
        // as there), so shard boundaries, file names and bytes are unchanged.
        // A stream error after some shards were written still fails the job,
        // and the worker deletes them.
        let mut parquet =
            (format == "parquet").then(|| ParquetShardEncoder::new(&named.view, shard_rows));
        let mut text = (format != "parquet").then(|| TextShardEncoder::new(&format, task.header));
        let mut stream = stream;
        while let Some(item) = before_deadline(deadline, stream.next())
            .await
            .ok_or_else(|| timed_out(&named.name))?
        {
            match item {
                Ok(v) => {
                    if let Some(enc) = parquet.as_mut() {
                        let done = enc
                            .push(v)
                            .map_err(|e| format!("view '{}': {e}", named.name))?;
                        for (data, rows) in done {
                            store_view_shard(
                                jobs,
                                jid,
                                sink,
                                &named.name,
                                data,
                                rows,
                                ext,
                                &mut completed_files,
                            )?;
                            total_rows += rows;
                        }
                    } else if let Some(enc) = text.as_mut() {
                        enc.push(&v)
                            .map_err(|e| format!("view '{}': {e}", named.name))?;
                        if enc.rows == shard_rows
                            && let Some((data, rows)) = enc.take_shard()
                        {
                            store_view_shard(
                                jobs,
                                jid,
                                sink,
                                &named.name,
                                data,
                                rows,
                                ext,
                                &mut completed_files,
                            )?;
                            total_rows += rows;
                        }
                    }
                }
                Err(e) => {
                    if matches!(e, SofError::Cancelled) {
                        debug!(view = %named.name, "export row stream stopped: job is no longer running");
                    } else {
                        warn!(view = %named.name, error = %e, "export row stream failed");
                    }
                    return Err(JobFailure::from_sof(&format!("view '{}'", named.name), e));
                }
            }
        }

        // Spec: `output` is 0..*. Views with zero rows simply contribute no
        // `output` entries rather than emitting an empty shard with a
        // download URL pointing at zero bytes.
        let done = match (parquet, text.as_mut()) {
            (Some(enc), _) => enc
                .finish()
                .map_err(|e| format!("view '{}': {e}", named.name))?,
            (None, Some(enc)) => enc.take_shard().into_iter().collect(),
            (None, None) => unreachable!(
                "exactly one of the parquet and text encoders exists per view (format is parquet or not)"
            ),
        };
        for (data, rows) in done {
            store_view_shard(
                jobs,
                jid,
                sink,
                &named.name,
                data,
                rows,
                ext,
                &mut completed_files,
            )?;
            total_rows += rows;
        }

        record_subject_finished(
            jobs,
            jid,
            submitted_at,
            progress_offset + (view_idx as u32) + 1,
            total_subjects,
        );
    }

    Ok((completed_files, total_rows))
}

/// The SQLQuery / SQLView half of an export job: materialize each subject's
/// table sources via the `SofRunner`, execute the pre-validated SQL, and shard
/// the result rows into output files.
#[allow(clippy::too_many_arguments)]
async fn run_sqlquery_job<Sink: ExportSink>(
    jobs: &DashMap<String, JobStatus>,
    jid: &str,
    submitted_at: DateTime<Utc>,
    runner: &Arc<dyn SofRunner>,
    sink: &Sink,
    shard_rows: usize,
    task: &ExportTask,
    queries: &[NamedSqlQuery],
    limits: SqlExportLimits,
    // `progress_offset`: subjects already finished before this half started.
    // `total_subjects`: subjects in the whole job, views and queries together.
    // `shard_offset`: shards already written by the views half, so shard
    // filenames stay unique across the whole job.
    progress_offset: u32,
    total_subjects: u32,
    shard_offset: usize,
) -> Result<(Vec<CompletedFile>, usize), JobFailure> {
    let format = task.format.to_lowercase();
    let ext = ext_for(&format);

    let mut completed_files: Vec<CompletedFile> = Vec::new();
    let mut total_rows: usize = 0;

    for (query_idx, query) in queries.iter().enumerate() {
        ensure_running(jobs, jid)?;
        record_subject_started(
            jobs,
            jid,
            submitted_at,
            progress_offset + query_idx as u32,
            total_subjects,
            &query.name,
        );

        let result = execute_sql_query(runner, task, query, limits)
            .await
            .map_err(|e| JobFailure::from_export(&format!("query '{}'", query.name), e))?;

        total_rows += result.rows.len();

        for range in planner::plan(result.rows.len(), shard_rows) {
            ensure_running(jobs, jid)?;
            let row_count = range.len();
            let data = format_query_rows(&result, range, &format, task.header)
                .map_err(|e| format!("query '{}': {e}", query.name))?;

            let shard_key = shard_offset + completed_files.len();
            let filename = sink
                .write_shard(jid, shard_key, data, ext)
                .map_err(|e| format!("query '{}': {e}", query.name))?;

            debug!(job_id = %jid, query = %query.name, shard = shard_key, rows = row_count, file = %filename, "shard written");
            completed_files.push(CompletedFile {
                view_name: query.name.clone(),
                filename,
                row_count,
            });
        }

        record_subject_finished(
            jobs,
            jid,
            submitted_at,
            progress_offset + (query_idx as u32) + 1,
            total_subjects,
        );
    }

    Ok((completed_files, total_rows))
}

/// Materializes a query's fully-resolved dependency graph (Phase 2 of the
/// two-phase resolver — [`crate::handlers::sof::graph::execute_plan`]) and
/// executes its SQL, enforcing the same row caps and timeout as the
/// synchronous `$sql-run` operation. The export operations emit flat formats
/// only (csv/ndjson/parquet/json), so the result's JSON cell values feed
/// `format_output` directly.
async fn execute_sql_query(
    runner: &Arc<dyn SofRunner>,
    task: &ExportTask,
    query: &NamedSqlQuery,
    limits: SqlExportLimits,
) -> Result<QueryResult, ExportError> {
    let exec_limits = crate::handlers::sof::graph::ExecLimits {
        max_source_rows_per_vd: limits.max_source_rows_per_vd,
        max_rows: limits.max_rows,
        timeout_secs: limits.timeout_secs,
        // A job reads a dependency for as long as it takes: its statements
        // are bounded (by the runner, see `StopWhenNotRunning`), not the
        // whole read, and a cancel or expiry stops it (#2577).
        bound_materialization: false,
        deadline: None,
        peek: false,
        peek_order: helios_persistence::core::sof_runner::PeekOrder::Preserve,
    };

    let (result, _leaf_schemas) = crate::handlers::sof::graph::execute_plan(
        runner,
        &task.tenant,
        &task.filters,
        &query.plan,
        &query.sql,
        &query.bindings,
        exec_limits,
    )
    .await
    .map_err(|e| {
        // A limit the request ran into, or a subject the engine refuses, is
        // the client's answer; so is a statement that ran out of the query's
        // time limit (504 `timeout`, #2577), whose wording names the budget
        // and no backend. The REST wording of a server fault hides the
        // backend detail, so that path keeps the engine's own text. The same
        // goes for an unavailable store: the job reports it as such (#2048),
        // but with the engine's text for the job log and fixed wording for
        // the stored result, because that text can name the backend.
        let detail = e.to_string();
        let (status, code, message) = sqlquery_err_to_rest(e).client_response();
        if status.is_client_error() || status == StatusCode::GATEWAY_TIMEOUT {
            ExportError::Client {
                status,
                code,
                message,
            }
        } else if status == StatusCode::SERVICE_UNAVAILABLE {
            ExportError::Unavailable(detail)
        } else {
            ExportError::Runner(detail)
        }
    })?;

    Ok(result)
}

// ============================================================================
// Row serialization helpers
// ============================================================================

/// Serializes a shard of view-output rows (column → value JSON objects): the
/// oracle the tests compare `TextShardEncoder`'s bytes with.
#[cfg(test)]
fn format_rows(
    rows: &[serde_json::Value],
    format: &str,
    include_csv_header: bool,
) -> Result<Vec<u8>, ExportError> {
    match format {
        "csv" => format_csv(rows, include_csv_header),
        // Parquet shards are encoded incrementally by `ParquetShardEncoder`.
        "parquet" => Err(ExportError::Serialization(
            "parquet shards are encoded incrementally".to_string(),
        )),
        "json" => format_json_array(rows),
        _ => format_ndjson(rows),
    }
}

/// Serializes a shard of SQL query result rows through
/// `helios_sof::format_output` (matching the `$sql-run` bytes). The
/// export operations support flat formats only; `fhir` is a run-operation
/// format and is rejected at kick-off.
fn format_query_rows(
    result: &QueryResult,
    range: std::ops::Range<usize>,
    format: &str,
    include_csv_header: bool,
) -> Result<Vec<u8>, ExportError> {
    let rows = &result.rows[range];
    let ct = match format {
        "csv" => {
            if include_csv_header {
                helios_sof::ContentType::CsvWithHeader
            } else {
                helios_sof::ContentType::Csv
            }
        }
        "json" => helios_sof::ContentType::Json,
        "parquet" => helios_sof::ContentType::Parquet,
        _ => helios_sof::ContentType::NdJson,
    };
    // Build a ProcessedResult directly so columns keep their SQL order
    // (mirrors the `$sql-run` handler).
    let processed = helios_sof::ProcessedResult {
        columns: result.columns.clone(),
        rows: rows
            .iter()
            .map(|r| helios_sof::ProcessedRow { values: r.clone() })
            .collect(),
    };
    // Parquet takes its column types from the query result so every shard of
    // a query has the same schema.
    let declared = helios_sof::sqlquery::engine::declared_from_query_types(
        &result.columns,
        &result.column_types,
    );
    helios_sof::format_output_with_schema(processed, ct, None, &declared)
        .map_err(|e| ExportError::Serialization(e.to_string()))
}

/// Serialises rows as a single JSON array (`_format=json`).
#[cfg(test)]
fn format_json_array(rows: &[serde_json::Value]) -> Result<Vec<u8>, ExportError> {
    serde_json::to_vec(rows).map_err(|e| ExportError::Serialization(e.to_string()))
}

#[cfg(test)]
fn format_ndjson(rows: &[serde_json::Value]) -> Result<Vec<u8>, ExportError> {
    let mut out = Vec::new();
    for row in rows {
        let line =
            serde_json::to_vec(row).map_err(|e| ExportError::Serialization(e.to_string()))?;
        out.extend_from_slice(&line);
        out.push(b'\n');
    }
    Ok(out)
}

#[cfg(test)]
fn format_csv(rows: &[serde_json::Value], include_header: bool) -> Result<Vec<u8>, ExportError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    // Collect column names from the first row
    let cols: Vec<String> = rows[0]
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();

    let mut out = Vec::new();

    // Header (only when caller opts in, per the SoF `header` parameter).
    if include_header {
        let header: Vec<String> = cols
            .iter()
            .map(|c| csv_cell(&serde_json::Value::String(c.clone())))
            .collect();
        out.extend_from_slice(header.join(",").as_bytes());
        out.push(b'\n');
    }

    // Data rows
    for row in rows {
        let obj = match row.as_object() {
            Some(o) => o,
            None => continue,
        };
        let values: Vec<String> = cols
            .iter()
            .map(|c| {
                let v = obj.get(c).unwrap_or(&serde_json::Value::Null);
                csv_cell(v)
            })
            .collect();
        out.extend_from_slice(values.join(",").as_bytes());
        out.push(b'\n');
    }

    Ok(out)
}

/// Applies the same formula guard as `helios_sof`'s CSV writer to string cells,
/// then quotes a cell that contains `,`, `"`, LF or CR. A bare CR is a line
/// break to a spreadsheet, so an unquoted one would end the row.
fn csv_cell(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => {
            let s = helios_sof::neutralize_csv_formula(s);
            if s.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s.into_owned()
            }
        }
        other => {
            let s = other.to_string();
            format!("\"{}\"", s.replace('"', "\"\""))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::controller::ExportWork;
    use crate::export::sink::InMemorySink;
    use async_trait::async_trait;
    use helios_persistence::core::sof_runner::{RowStream, SofError, ViewFilters};
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;

    /// A `SofRunner` that blocks until `release` is notified, then yields an
    /// empty row stream. Lets a test hold a job in the Running state for as
    /// long as it needs.
    struct BlockingRunner {
        release: Arc<Notify>,
    }

    #[async_trait]
    impl SofRunner for BlockingRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            self.release.notified().await;
            Ok(Box::pin(futures::stream::empty()))
        }

        fn runner_name(&self) -> &'static str {
            "blocking-test-runner"
        }
    }

    /// Spec (#363): status polls after a DELETE return 404, so a job
    /// cancelled while running must stay Cancelled — the background task
    /// finishing later must not overwrite the state with Completed.
    #[tokio::test]
    async fn cancelled_job_is_not_resurrected_by_late_completion() {
        let release = Arc::new(Notify::new());
        let runner = Arc::new(BlockingRunner {
            release: Arc::clone(&release),
        });
        let controller =
            InMemoryController::new(runner, InMemorySink::new("http://localhost"), None);

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![NamedView {
                        name: "patients".to_string(),
                        view: serde_json::json!({
                            "resourceType": "ViewDefinition",
                            "resource": "Patient",
                            "status": "active",
                            "select": [{"column": [{"name": "id", "path": "id"}]}]
                        }),
                    }],
                    ..Default::default()
                },
                tenant,
                filters: ViewFilters::default(),
                format: "ndjson".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");

        // The runner is blocked, so the job is still Running — cancel it.
        assert!(controller.cancel("t1", &job_id));
        assert!(matches!(
            controller.get_status("t1", &job_id),
            Some(JobStatus::Cancelled { .. })
        ));

        // Unblock the background task and give it time to run to completion.
        // The Cancelled state must survive.
        release.notify_one();
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            match controller.get_status("t1", &job_id) {
                Some(JobStatus::Cancelled { .. }) => {}
                other => panic!("cancelled job must stay Cancelled, got {other:?}"),
            }
        }
    }

    /// Spec (operations-common, HL7/sql-on-fhir#365): cancelling a job SHOULD
    /// clean up partial results. The shards written before the DELETE must be
    /// removed from the sink, and the download route must 404 afterwards.
    #[tokio::test]
    async fn cancel_deletes_partial_output_and_download_404s() {
        let release = Arc::new(Notify::new());
        let runner = Arc::new(BlockingRunner {
            release: Arc::clone(&release),
        });
        // Keep a handle on the sink (shares the inner Arc<DashMap>) so the test
        // can both seed a partial shard and assert it was deleted.
        let sink = InMemorySink::new("http://localhost");
        let controller = InMemoryController::new(runner, sink.clone(), None);

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![NamedView {
                        name: "patients".to_string(),
                        view: serde_json::json!({
                            "resourceType": "ViewDefinition",
                            "resource": "Patient",
                            "status": "active",
                            "select": [{"column": [{"name": "id", "path": "id"}]}]
                        }),
                    }],
                    ..Default::default()
                },
                tenant,
                filters: ViewFilters::default(),
                format: "ndjson".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");

        // Simulate a shard the running job had already streamed out. It's on
        // the sink, but the job has no completion record yet to check a
        // filename against, so the download route must not serve it while
        // still running (#1474: a job's manifest is the sole source of truth
        // for what's servable, not whatever the sink happens to hold).
        sink.write_shard(&job_id, 0, b"{\"id\":\"a\"}\n".to_vec(), "ndjson")
            .unwrap();
        assert!(
            sink.read_shard(&job_id, "shard-0.ndjson").is_some(),
            "sanity: the sink itself does hold the shard"
        );
        assert!(
            controller
                .read_shard("t1", &job_id, "shard-0.ndjson")
                .is_none(),
            "a running job serves no files until it completes"
        );

        // Cancel: partial output is dropped and the download route 404s.
        assert!(controller.cancel("t1", &job_id));
        assert!(
            sink.read_shard(&job_id, "shard-0.ndjson").is_none(),
            "cancel must delete partial shards from the sink"
        );
        assert!(
            controller
                .read_shard("t1", &job_id, "shard-0.ndjson")
                .is_none(),
            "download route must 404 for a cancelled job"
        );

        release.notify_one();
    }

    /// A `SofRunner` that reports each `run_view` call, in order, over an
    /// unbounded channel and then blocks on a shared `Notify` until the test
    /// releases it. Lets a test observe the export worker's `Running` state
    /// exactly at the boundary between two subjects, deterministically.
    struct SteppingRunner {
        called: tokio::sync::mpsc::UnboundedSender<()>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl SofRunner for SteppingRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let _ = self.called.send(());
            self.release.notified().await;
            Ok(Box::pin(futures::stream::empty()))
        }

        fn runner_name(&self) -> &'static str {
            "stepping-test-runner"
        }
    }

    /// Spec (#853): the worker records a subject's *start* (`current_subject`
    /// set, `subjects_done` unchanged) as well as its *finish*
    /// (`subjects_done + 1`, `current_subject` cleared), in kick-off order —
    /// views first, then queries. The query subject here depends on a `Leaf`
    /// ViewDefinition node, so its execution also calls `run_view`, letting
    /// the same `SteppingRunner` observe both subjects.
    #[tokio::test]
    async fn worker_records_subject_start_and_finish_in_kickoff_order() {
        let (called_tx, mut called_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let runner = Arc::new(SteppingRunner {
            called: called_tx,
            release: Arc::clone(&release),
        });
        let controller =
            InMemoryController::new(runner, InMemorySink::new("http://localhost"), None);

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let leaf_view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let query_plan = crate::handlers::sof::graph::GraphPlan {
            nodes: vec![crate::handlers::sof::graph::PlanNode::Leaf {
                internal_name: "vd_0".to_string(),
                view: leaf_view.clone(),
            }],
            dependencies: Vec::new(),
            subject_edges: Vec::new(),
        };

        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![NamedView {
                        name: "demographics".to_string(),
                        view: leaf_view,
                    }],
                    queries: vec![NamedSqlQuery {
                        name: "families".to_string(),
                        sql: "SELECT * FROM vd_0".to_string(),
                        plan: query_plan,
                        bindings: Vec::new(),
                    }],
                    limits: SqlExportLimits {
                        max_source_rows_per_vd: 1000,
                        max_rows: 1000,
                        timeout_secs: 5,
                    },
                },
                tenant,
                filters: ViewFilters::default(),
                format: "ndjson".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");

        // The view subject ("demographics") starts first, per kick-off order.
        called_rx
            .recv()
            .await
            .expect("view subject should call run_view");
        match controller.get_status("t1", &job_id) {
            Some(JobStatus::Running {
                subjects_done,
                subjects_total,
                current_subject,
                ..
            }) => {
                assert_eq!(subjects_done, 0);
                assert_eq!(subjects_total, 2);
                assert_eq!(current_subject.as_deref(), Some("demographics"));
            }
            other => panic!("expected Running with demographics in progress, got {other:?}"),
        }
        release.notify_one();

        // The query subject ("families") starts only once the view subject
        // has finished — subjects_done must already read 1.
        called_rx
            .recv()
            .await
            .expect("query subject should call run_view");
        match controller.get_status("t1", &job_id) {
            Some(JobStatus::Running {
                subjects_done,
                subjects_total,
                current_subject,
                ..
            }) => {
                assert_eq!(
                    subjects_done, 1,
                    "the view subject must be marked done before the query starts"
                );
                assert_eq!(subjects_total, 2);
                assert_eq!(current_subject.as_deref(), Some("families"));
            }
            other => panic!("expected Running with families in progress, got {other:?}"),
        }
        release.notify_one();

        // Both subjects done: the job completes with no subject in flight.
        for _ in 0..40 {
            if matches!(
                controller.get_status("t1", &job_id),
                Some(JobStatus::Completed { .. })
            ) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("job did not reach Completed after both subjects finished");
    }

    /// A `SofRunner` whose `run_view` streams 1,000 rows through a bounded
    /// `tokio::sync::mpsc` channel fed from `spawn_blocking`, mirroring how
    /// the real per-backend runners (e.g.
    /// `crates/persistence/src/sof/sqlite.rs`) produce their row streams.
    /// `helios-rest` does not depend on `tokio-stream`, so the receiver is
    /// adapted into a [`RowStream`] with `futures::stream::poll_fn` instead
    /// of `ReceiverStream`.
    struct ChannelRunner;

    #[async_trait]
    impl SofRunner for ChannelRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let (tx, mut rx) =
                tokio::sync::mpsc::channel::<Result<serde_json::Value, SofError>>(256);
            tokio::task::spawn_blocking(move || {
                for i in 0..1000i64 {
                    let row = serde_json::json!({"id": format!("p{i}")});
                    if tx.blocking_send(Ok(row)).is_err() {
                        break;
                    }
                }
            });
            Ok(Box::pin(futures::stream::poll_fn(move |cx| {
                rx.poll_recv(cx)
            })))
        }

        fn runner_name(&self) -> &'static str {
            "channel-test-runner"
        }
    }

    /// Regression test for the export-side hang this ticket fixes: the
    /// SQLQuery subject's only dependency streams past tokio's 128-item
    /// cooperative-poll budget via an `mpsc` channel fed from
    /// `spawn_blocking`, exactly like a real backend runner. Before the fix,
    /// `execute_plan`'s call into `insert_rows` never returned once the
    /// stream crossed that budget, so the export job stayed `Running`
    /// forever; with the fix it reaches `Completed` with every row written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlquery_export_completes_when_dependency_streams_past_coop_budget() {
        let runner = Arc::new(ChannelRunner);
        let controller =
            InMemoryController::new(runner, InMemorySink::new("http://localhost"), None);

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let leaf_view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let query_plan = crate::handlers::sof::graph::GraphPlan {
            nodes: vec![crate::handlers::sof::graph::PlanNode::Leaf {
                internal_name: "vd_0".to_string(),
                view: leaf_view,
            }],
            dependencies: Vec::new(),
            subject_edges: Vec::new(),
        };

        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![],
                    queries: vec![NamedSqlQuery {
                        name: "families".to_string(),
                        sql: "SELECT * FROM vd_0".to_string(),
                        plan: query_plan,
                        bindings: Vec::new(),
                    }],
                    limits: SqlExportLimits {
                        max_source_rows_per_vd: 10_000,
                        max_rows: 10_000,
                        timeout_secs: 5,
                    },
                },
                tenant,
                filters: ViewFilters::default(),
                format: "ndjson".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");

        let status = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match controller.get_status("t1", &job_id) {
                    Some(status @ JobStatus::Completed { .. })
                    | Some(status @ JobStatus::Failed { .. }) => return status,
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("export job must reach a terminal state before the timeout");

        match status {
            JobStatus::Completed { files, .. } => {
                assert_eq!(
                    files.len(),
                    1,
                    "expected exactly one output file, got {files:?}"
                );
                assert_eq!(files[0].row_count, 1000);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// A `SofRunner` whose `run_view` streams 200 rows and then fails with a
    /// backend error, simulating a Postgres `statement_timeout` or a lost
    /// connection partway through materializing a dependency.
    struct FailingRunner;

    #[async_trait]
    impl SofRunner for FailingRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let ok_rows = (0..200).map(|i| Ok(serde_json::json!({"id": format!("p{i}")})));
            let failure = std::iter::once(Err(SofError::Backend(
                "canceling statement due to statement timeout".to_string(),
            )));
            Ok(Box::pin(futures::stream::iter(ok_rows.chain(failure))))
        }

        fn runner_name(&self) -> &'static str {
            "failing-test-runner"
        }
    }

    /// A runner that refuses every ViewDefinition it is handed, the way the
    /// compilers refuse a malformed one.
    struct RefusingRunner;

    #[async_trait]
    impl SofRunner for RefusingRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            Err(SofError::InvalidViewDefinition(
                "column 'city' declares `collection: false` but path 'address.city' may yield multiple values".to_string(),
            ))
        }

        fn runner_name(&self) -> &'static str {
            "refusing-test-runner"
        }
    }

    async fn terminal_status<S: ExportSink>(
        controller: &InMemoryController<S>,
        job_id: &str,
    ) -> JobStatus {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match controller.get_status("t1", job_id) {
                    Some(status @ JobStatus::Completed { .. })
                    | Some(status @ JobStatus::Failed { .. }) => return status,
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("export job must reach a terminal state before the timeout")
    }

    /// #1570: a ViewDefinition the runner refuses is the request's fault —
    /// the job fails with the 422 `$sql-run` answers, not a 500.
    #[tokio::test]
    async fn a_refused_view_fails_the_job_as_the_clients_fault() {
        let controller = InMemoryController::new(
            Arc::new(RefusingRunner),
            InMemorySink::new("http://localhost"),
            None,
        );
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let job_id = controller.submit(ExportTask {
            work: ExportWork {
                views: vec![NamedView {
                    name: "demo".to_string(),
                    view: serde_json::json!({"resourceType": "ViewDefinition", "resource": "Patient"}),
                }],
                queries: vec![],
                limits: SqlExportLimits::default(),
            },
            tenant,
            filters: ViewFilters::default(),
            format: "ndjson".to_string(),
            header: true,
            client_tracking_id: None,
            owner_subject: None,
        })
        .expect("job accepted");
        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed {
                message,
                status,
                code,
                subject,
                ..
            } => {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(code, "processing");
                assert!(
                    message.starts_with("view 'demo': column 'city'"),
                    "{message}"
                );
                assert_eq!(
                    subject.as_deref(),
                    Some("demo"),
                    "a client fault names its subject too"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// A runner whose backend is gone before the first row.
    struct BackendDownRunner;

    #[async_trait]
    impl SofRunner for BackendDownRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            Err(SofError::Backend("connection reset by peer".to_string()))
        }

        fn runner_name(&self) -> &'static str {
            "backend-down-test-runner"
        }
    }

    /// #1570/#1703: a backend failure at kick-off stays a server fault (500),
    /// and its text stays in the job log; the stored message is generic and
    /// names the job.
    #[tokio::test]
    async fn a_backend_failure_at_kickoff_stays_a_server_fault() {
        let controller = InMemoryController::new(
            Arc::new(BackendDownRunner),
            InMemorySink::new("http://localhost"),
            None,
        );
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let job_id = controller.submit(ExportTask {
            work: ExportWork {
                views: vec![NamedView {
                    name: "demo".to_string(),
                    view: serde_json::json!({"resourceType": "ViewDefinition", "resource": "Patient"}),
                }],
                queries: vec![],
                limits: SqlExportLimits::default(),
            },
            tenant,
            filters: ViewFilters::default(),
            format: "ndjson".to_string(),
            header: true,
            client_tracking_id: None,
            owner_subject: None,
        })
        .expect("job accepted");
        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed {
                message,
                status,
                code,
                subject,
                ..
            } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(code, "processing");
                assert_eq!(message, server_fault_message(&job_id));
                assert!(!message.contains("connection reset by peer"), "{message}");
                assert_eq!(
                    subject.as_deref(),
                    Some("demo"),
                    "a server fault still names the subject that failed (#1800)"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// A runner whose store becomes unavailable after one good row, the way an
    /// S3 object read does once its retries are spent (#2048).
    struct UnavailableStoreRunner;

    const UNAVAILABLE_TEXT: &str =
        "backend unavailable: s3: failed to read object body after 3 attempts";

    #[async_trait]
    impl SofRunner for UnavailableStoreRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let rows = vec![
                Ok(serde_json::json!({"id": "p0"})),
                Err(SofError::Unavailable(UNAVAILABLE_TEXT.to_string())),
            ];
            Ok(Box::pin(futures::stream::iter(rows)))
        }

        fn runner_name(&self) -> &'static str {
            "unavailable-store-test-runner"
        }
    }

    /// What an unavailable store's stored message must not carry: the
    /// backend's own text (#1703 applies to it as it does to a server fault).
    fn assert_no_backend_text(message: &str) {
        for leaked in [UNAVAILABLE_TEXT, "after 3 attempts", "s3"] {
            assert!(
                !message.contains(leaked),
                "the stored message must not echo backend text ({leaked:?}): {message}"
            );
        }
    }

    /// #2048: a view whose store is unavailable partway through its rows fails
    /// the job as a 503 that tells the client to submit it again, not as a
    /// 500, and the stored message carries none of the backend's text (#1703).
    #[tokio::test]
    async fn an_unavailable_store_fails_a_view_job_as_a_503() {
        let controller = InMemoryController::new(
            Arc::new(UnavailableStoreRunner),
            InMemorySink::new("http://localhost"),
            None,
        );
        let job_id = controller
            .submit(view_task(&["patients"]))
            .expect("job accepted");
        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed {
                message,
                status,
                code,
                subject,
                ..
            } => {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{message}");
                assert_eq!(code, "transient");
                assert!(
                    message.starts_with("view 'patients': "),
                    "the subject is named: {message}"
                );
                assert_no_backend_text(&message);
                assert!(
                    message.ends_with("the export did not complete, submit it again"),
                    "the remedy is stated: {message}"
                );
                assert_eq!(message, unavailable_store_message("view 'patients'"));
                assert_ne!(message, server_fault_message(&job_id));
                assert_eq!(subject.as_deref(), Some("patients"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// #2048: every way a job learns its store was unavailable keeps the
    /// backend's text in the failure the job log records and stores fixed
    /// wording instead: a view's `SofError`, a SQL Query's `ExportError`, and
    /// the constructor they both go through.
    #[test]
    fn an_unavailable_store_logs_its_text_but_stores_fixed_wording() {
        let backend_text = "s3: AccessDenied for bucket phi-exports (s3.internal:9000)";
        let failures = [
            (
                "view 'v'",
                JobFailure::from_sof("view 'v'", SofError::Unavailable(backend_text.to_string())),
            ),
            (
                "query 'q'",
                JobFailure::from_export(
                    "query 'q'",
                    ExportError::Unavailable(format!(
                        "dependency source unavailable: {backend_text}"
                    )),
                ),
            ),
            (
                "view 'u'",
                JobFailure::unavailable("view 'u'", backend_text.to_string()),
            ),
        ];
        for (prefix, failure) in failures {
            assert_eq!(failure.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(failure.code, "transient");
            assert!(
                failure.message.starts_with(&format!("{prefix}: ")),
                "the job log names the subject: {}",
                failure.message
            );
            assert!(
                failure.message.contains(backend_text),
                "the job log keeps the backend text: {}",
                failure.message
            );
            let stored = failure.stored_message("job-1");
            assert_eq!(stored, unavailable_store_message(prefix));
            for leaked in ["AccessDenied", "phi-exports", "s3.internal"] {
                assert!(!stored.contains(leaked), "{leaked:?} leaked: {stored}");
            }
        }
    }

    /// The other two kinds of failure keep their stored wording: the request's
    /// own 4xx is shown as is, a server fault is generic.
    #[test]
    fn only_a_clients_own_failure_stores_its_text() {
        let client = JobFailure::from_export(
            "query 'q'",
            ExportError::Client {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                code: "processing",
                message: "row limit exceeded".to_string(),
            },
        );
        assert_eq!(
            client.stored_message("job-1"),
            "query 'q': row limit exceeded"
        );

        let server = JobFailure::from_sof("view 'v'", SofError::Backend("db.internal".to_string()));
        assert_eq!(server.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(server.message.contains("db.internal"), "{}", server.message);
        assert_eq!(
            server.stored_message("job-1"),
            server_fault_message("job-1")
        );
    }

    /// #2577: a job whose statement ran out of its time limit is a `504` /
    /// `timeout` with wording the client can act on, not a server fault, for
    /// a view subject and for a SQL Query subject; the store's text reaches
    /// neither the stored result.
    #[test]
    fn a_timed_out_statement_fails_a_job_as_a_504_timeout() {
        let view = JobFailure::from_sof(
            "view 'v'",
            SofError::Timeout("ERROR (SQLSTATE 57014): canceling statement".to_string()),
        );
        let (status, code, message) = crate::handlers::sof::sqlquery::sqlquery_err_to_rest(
            helios_sof::sqlquery::SqlQueryError::Timeout { secs: 30 },
        )
        .client_response();
        let query = JobFailure::from_export(
            "query 'q'",
            ExportError::Client {
                status,
                code,
                message,
            },
        );
        for (prefix, failure) in [("view 'v'", view), ("query 'q'", query)] {
            assert_eq!(failure.status, StatusCode::GATEWAY_TIMEOUT, "{prefix}");
            assert_eq!(failure.code, "timeout", "{prefix}");
            let stored = failure.stored_message("job-1");
            assert!(stored.starts_with(&format!("{prefix}: ")), "{stored}");
            assert!(stored.contains("time limit"), "{stored}");
            assert!(!stored.contains("57014"), "no backend text: {stored}");
        }
    }

    /// #2577: the job's runner hands the statement budget to the runner it
    /// wraps, so a SQL Query subject's dependencies are bounded per statement
    /// in a job too; a runner with no statement to bound still answers `None`.
    #[test]
    fn the_job_runner_forwards_the_statement_budget() {
        struct Budgeted(Arc<std::sync::Mutex<Option<Duration>>>);
        #[async_trait]
        impl SofRunner for Budgeted {
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: serde_json::Value,
                _filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                Ok(Box::pin(futures::stream::empty()))
            }
            fn runner_name(&self) -> &'static str {
                "budgeted-test-runner"
            }
            fn with_statement_timeout(&self, budget: Duration) -> Option<Arc<dyn SofRunner>> {
                *self.0.lock().unwrap() = Some(budget);
                Some(Arc::new(Budgeted(Arc::clone(&self.0))))
            }
        }
        let seen = Arc::new(std::sync::Mutex::new(None));
        let wrap = |inner: Arc<dyn SofRunner>| StopWhenNotRunning {
            inner,
            jobs: Arc::new(DashMap::new()),
            jid: "job-1".to_string(),
        };
        let bounded = wrap(Arc::new(Budgeted(Arc::clone(&seen))))
            .with_statement_timeout(Duration::from_secs(7))
            .expect("the inner runner bounds its statements");
        assert_eq!(bounded.runner_name(), "budgeted-test-runner");
        assert_eq!(*seen.lock().unwrap(), Some(Duration::from_secs(7)));
        assert!(
            wrap(Arc::new(UnavailableStoreRunner))
                .with_statement_timeout(Duration::from_secs(7))
                .is_none()
        );
    }

    /// #2048: the same for a SQL Query subject, whose dependency is read through
    /// the plan executor.
    #[tokio::test]
    async fn an_unavailable_store_fails_a_query_job_as_a_503() {
        let controller = InMemoryController::new(
            Arc::new(UnavailableStoreRunner),
            InMemorySink::new("http://localhost"),
            None,
        );
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let query_plan = crate::handlers::sof::graph::GraphPlan {
            nodes: vec![crate::handlers::sof::graph::PlanNode::Leaf {
                internal_name: "vd_0".to_string(),
                view: serde_json::json!({
                    "resourceType": "ViewDefinition",
                    "resource": "Patient",
                    "status": "active",
                    "select": [{"column": [{"name": "id", "path": "id"}]}]
                }),
            }],
            dependencies: Vec::new(),
            subject_edges: Vec::new(),
        };
        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![],
                    queries: vec![NamedSqlQuery {
                        name: "patient_ids".to_string(),
                        sql: "SELECT * FROM vd_0".to_string(),
                        plan: query_plan,
                        bindings: Vec::new(),
                    }],
                    limits: SqlExportLimits {
                        max_source_rows_per_vd: 10,
                        max_rows: 10_000,
                        timeout_secs: 5,
                    },
                },
                tenant,
                filters: ViewFilters::default(),
                format: "csv".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");
        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed {
                message,
                status,
                code,
                subject,
                ..
            } => {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{message}");
                assert_eq!(code, "transient");
                assert!(
                    message.starts_with("query 'patient_ids': "),
                    "the subject is named: {message}"
                );
                assert_no_backend_text(&message);
                assert!(
                    message.ends_with("the export did not complete, submit it again"),
                    "the remedy is stated: {message}"
                );
                assert_eq!(message, unavailable_store_message("query 'patient_ids'"));
                assert_eq!(subject.as_deref(), Some("patient_ids"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// #1570: a SQL Query subject that runs into the source-row limit fails
    /// the job with the 422 and wording `$sql-run` gives the same limit.
    #[tokio::test]
    async fn a_row_limit_fails_the_job_as_the_clients_fault() {
        let controller = InMemoryController::new(
            Arc::new(FailingRunner),
            InMemorySink::new("http://localhost"),
            None,
        );
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let query_plan = crate::handlers::sof::graph::GraphPlan {
            nodes: vec![crate::handlers::sof::graph::PlanNode::Leaf {
                internal_name: "vd_0".to_string(),
                view: serde_json::json!({
                    "resourceType": "ViewDefinition",
                    "resource": "Patient",
                    "status": "active",
                    "select": [{"column": [{"name": "id", "path": "id"}]}]
                }),
            }],
            dependencies: Vec::new(),
            subject_edges: Vec::new(),
        };
        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![],
                    queries: vec![NamedSqlQuery {
                        name: "tall_female_patients".to_string(),
                        sql: "SELECT * FROM vd_0".to_string(),
                        plan: query_plan,
                        bindings: Vec::new(),
                    }],
                    // The runner yields 200 rows before its own failure: the cap
                    // is what the job runs into.
                    limits: SqlExportLimits {
                        max_source_rows_per_vd: 10,
                        max_rows: 10_000,
                        timeout_secs: 5,
                    },
                },
                tenant,
                filters: ViewFilters::default(),
                format: "csv".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");
        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed {
                message,
                status,
                code,
                ..
            } => {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
                assert_eq!(code, "processing");
                assert!(message.contains("exceeds 10-row limit"), "{message}");
                assert!(
                    message.starts_with("query 'tall_female_patients'"),
                    "{message}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// #1473: a SQL Query dependency over the per-dependency cap fails the
    /// export naming the dependency, the cap and the setting; a LIMIT in the
    /// query cannot bound it, so the WHERE/LIMIT advice must not appear.
    #[tokio::test]
    async fn a_dependency_over_the_row_cap_fails_the_job_naming_it_and_the_setting() {
        let controller = InMemoryController::new(
            Arc::new(FailingRunner),
            InMemorySink::new("http://localhost"),
            None,
        );
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let query_plan = crate::handlers::sof::graph::GraphPlan {
            nodes: vec![crate::handlers::sof::graph::PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view: serde_json::json!({
                    "resourceType": "ViewDefinition",
                    "name": "observation_flat",
                    "resource": "Observation",
                    "status": "active",
                    "select": [{"column": [{"name": "id", "path": "id"}]}]
                }),
            }],
            dependencies: Vec::new(),
            subject_edges: vec![crate::handlers::sof::graph::Edge {
                label: "obs".to_string(),
                target_internal_name: "__sof_node_0".to_string(),
            }],
        };
        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![],
                    queries: vec![NamedSqlQuery {
                        name: "tall_female_patients".to_string(),
                        sql: "SELECT * FROM obs LIMIT 5".to_string(),
                        plan: query_plan,
                        bindings: Vec::new(),
                    }],
                    // The runner yields 200 rows before its own failure: the cap
                    // is what the job runs into.
                    limits: SqlExportLimits {
                        max_source_rows_per_vd: 10,
                        max_rows: 10_000,
                        timeout_secs: 5,
                    },
                },
                tenant,
                filters: ViewFilters::default(),
                format: "csv".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");
        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed {
                message,
                status,
                code,
                ..
            } => {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
                assert_eq!(code, "processing");
                assert_eq!(
                    message,
                    "query 'tall_female_patients': dependency 'obs' (ViewDefinition \
                     observation_flat) exceeds 10-row limit: SQL queries materialize each \
                     dependency in full before the query's WHERE runs. Narrow the dependency \
                     with a ViewDefinition 'where', or raise \
                     HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD."
                );
                assert!(!message.contains("WHERE/LIMIT"), "{message}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// A storage failure mid-materialization of a SQLQuery dependency must
    /// fail the export job as a server fault (500), not blame the client's
    /// Library as malformed. The real cause (the backend statement timeout)
    /// is kept in the server log, not returned (#1703).
    #[tokio::test]
    async fn sqlquery_export_fails_with_diagnostic_when_dependency_stream_errors() {
        let runner = Arc::new(FailingRunner);
        let controller =
            InMemoryController::new(runner, InMemorySink::new("http://localhost"), None);

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let leaf_view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let query_plan = crate::handlers::sof::graph::GraphPlan {
            nodes: vec![crate::handlers::sof::graph::PlanNode::Leaf {
                internal_name: "vd_0".to_string(),
                view: leaf_view,
            }],
            dependencies: Vec::new(),
            subject_edges: Vec::new(),
        };

        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![],
                    queries: vec![NamedSqlQuery {
                        name: "families".to_string(),
                        sql: "SELECT * FROM vd_0".to_string(),
                        plan: query_plan,
                        bindings: Vec::new(),
                    }],
                    limits: SqlExportLimits {
                        max_source_rows_per_vd: 10_000,
                        max_rows: 10_000,
                        timeout_secs: 5,
                    },
                },
                tenant,
                filters: ViewFilters::default(),
                format: "ndjson".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");

        let status = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match controller.get_status("t1", &job_id) {
                    Some(status @ JobStatus::Completed { .. })
                    | Some(status @ JobStatus::Failed { .. }) => return status,
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("export job must reach a terminal state before the timeout");

        match status {
            JobStatus::Failed {
                message,
                status,
                subject,
                ..
            } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, server_fault_message(&job_id));
                assert_eq!(subject.as_deref(), Some("families"));
                assert!(
                    !message.contains("statement timeout"),
                    "unexpected message: {message}"
                );
                assert!(
                    !message.contains("malformed"),
                    "a source failure must not be blamed on a malformed Library: {message}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// A storage failure mid-materialization of a ViewDefinition subject must
    /// fail the export job (a server fault, with the cause kept in the server
    /// log rather than the result, #1703), instead of silently dropping the
    /// failed rows and reporting the job as complete with a truncated file.
    #[tokio::test]
    async fn view_export_fails_with_diagnostic_when_row_stream_errors() {
        let runner = Arc::new(FailingRunner);
        let controller =
            InMemoryController::new(runner, InMemorySink::new("http://localhost"), None);

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });

        let job_id = controller
            .submit(ExportTask {
                work: ExportWork {
                    views: vec![NamedView {
                        name: "patients".to_string(),
                        view,
                    }],
                    queries: vec![],
                    limits: SqlExportLimits::default(),
                },
                tenant,
                filters: ViewFilters::default(),
                format: "ndjson".to_string(),
                header: true,
                client_tracking_id: None,
                owner_subject: None,
            })
            .expect("job accepted");

        let status = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match controller.get_status("t1", &job_id) {
                    Some(status @ JobStatus::Completed { .. })
                    | Some(status @ JobStatus::Failed { .. }) => return status,
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("export job must reach a terminal state before the timeout");

        match status {
            JobStatus::Failed {
                message,
                status,
                subject,
                ..
            } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, server_fault_message(&job_id));
                assert_eq!(subject.as_deref(), Some("patients"));
                assert!(
                    !message.contains("statement timeout"),
                    "unexpected message: {message}"
                );
            }
            other => panic!(
                "expected Failed (a mid-stream error must not be reported as a completed job \
                 with a truncated file), got {other:?}"
            ),
        }
    }

    /// The cleanup reaper deletes terminal jobs older than the TTL (output +
    /// bookkeeping) while leaving running jobs untouched.
    #[test]
    fn reap_expired_reclaims_terminal_jobs_only() {
        let sink = InMemorySink::new("http://localhost");
        let jobs: DashMap<String, JobStatus> = DashMap::new();
        let job_tenants: DashMap<String, JobOwner> = DashMap::new();

        // An old completed job with written output — should be reclaimed.
        let old = "old-completed".to_string();
        let two_hours_ago = Utc::now() - chrono::Duration::hours(2);
        jobs.insert(
            old.clone(),
            JobStatus::Completed {
                files: Vec::new(),
                submitted_at: two_hours_ago,
                completed_at: two_hours_ago,
                format: "ndjson".to_string(),
                client_tracking_id: None,
            },
        );
        job_tenants.insert(old.clone(), "t1".to_string().into());
        sink.write_shard(&old, 0, b"old\n".to_vec(), "ndjson")
            .unwrap();

        // A freshly completed job — newer than the TTL, should survive.
        let fresh = "fresh-completed".to_string();
        jobs.insert(
            fresh.clone(),
            JobStatus::Completed {
                files: Vec::new(),
                submitted_at: Utc::now(),
                completed_at: Utc::now(),
                format: "ndjson".to_string(),
                client_tracking_id: None,
            },
        );
        job_tenants.insert(fresh.clone(), "t1".to_string().into());

        // A running job — never reclaimed regardless of age.
        let running = "still-running".to_string();
        jobs.insert(
            running.clone(),
            JobStatus::Running {
                subjects_done: 1,
                subjects_total: 10,
                current_subject: Some("still-writing".to_string()),
                submitted_at: two_hours_ago,
            },
        );
        job_tenants.insert(running.clone(), "t1".to_string().into());

        // Reap anything terminal for longer than one hour.
        reap_expired(&jobs, &job_tenants, &sink, Duration::from_secs(3600));

        // Old completed job and its output are gone.
        assert!(jobs.get(&old).is_none(), "expired job should be removed");
        assert!(
            job_tenants.get(&old).is_none(),
            "tenant entry should be removed"
        );
        assert!(
            sink.read_shard(&old, "shard-0.ndjson").is_none(),
            "expired job's output should be deleted"
        );

        // Fresh completed job and the running job survive.
        assert!(jobs.get(&fresh).is_some(), "fresh job must survive");
        assert!(
            jobs.get(&running).is_some(),
            "running job must never be reaped"
        );
    }

    /// An `ExportSink` whose `load_completed` returns a fixed, test-chosen
    /// list of `(key, manifest)` pairs, standing in for whatever
    /// `FilesystemSink::load_completed` would have scanned off disk. Lets a
    /// test hand `rehydrate_completed_jobs` a manifest/key mismatch directly,
    /// without touching the filesystem.
    #[derive(Clone)]
    struct StubRehydrationSink {
        manifests: Vec<(String, JobManifest)>,
    }

    impl ExportSink for StubRehydrationSink {
        fn write_shard(
            &self,
            _job_id: &str,
            _shard_index: usize,
            _data: Vec<u8>,
            _ext: &str,
        ) -> Result<String, ExportError> {
            unimplemented!("not exercised by rehydration tests")
        }
        fn read_shard(&self, _job_id: &str, _filename: &str) -> Option<Vec<u8>> {
            None
        }
        fn download_url(
            &self,
            _public_base_url: &str,
            _job_id: &str,
            _filename: &str,
        ) -> Result<String, ExportError> {
            unimplemented!("not exercised by rehydration tests")
        }
        fn delete_job(&self, _job_id: &str) -> Result<(), ExportError> {
            Ok(())
        }
        fn load_completed(&self) -> Vec<(String, JobManifest)> {
            self.manifests.clone()
        }
    }

    /// A minimal, otherwise-valid manifest for the given job id/tenant, for
    /// tests that only care about the key/`job_id` relationship.
    fn stub_manifest(job_id: &str, tenant_id: &str) -> JobManifest {
        JobManifest {
            version: MANIFEST_VERSION,
            job_id: job_id.to_string(),
            tenant_id: tenant_id.to_string(),
            format: "ndjson".to_string(),
            files: Vec::new(),
            submitted_at: Utc::now(),
            completed_at: Utc::now(),
            client_tracking_id: None,
            owner_subject: None,
            read_types: None,
        }
    }

    /// A manifest is only rehydrated when its own `job_id` agrees with the
    /// storage key it was loaded under (the containing directory name) *and*
    /// that key is itself a UUID — otherwise a job's files could be served
    /// under a path that disagrees with the job's own record (#1474). A
    /// manifest that does agree is the working path: it must actually land
    /// in both `jobs` and `job_tenants`, so this test would still pass if
    /// rehydration were a no-op without the positive case below.
    #[test]
    fn rehydration_skips_manifests_whose_job_id_disagrees_with_their_key() {
        let uuid_a = Uuid::new_v4().to_string();
        let uuid_b = Uuid::new_v4().to_string();
        let uuid_c = Uuid::new_v4().to_string();
        let sink = StubRehydrationSink {
            manifests: vec![
                // Key isn't a UUID at all.
                ("not-a-uuid".to_string(), stub_manifest("not-a-uuid", "t1")),
                // Key is a UUID, but disagrees with the manifest's own job_id.
                (uuid_a.clone(), stub_manifest(&uuid_b, "t1")),
                // Key agrees with the manifest's own job_id — must rehydrate.
                (uuid_c.clone(), stub_manifest(&uuid_c, "t1")),
            ],
        };
        let jobs: DashMap<String, JobStatus> = DashMap::new();
        let job_tenants: DashMap<String, JobOwner> = DashMap::new();

        rehydrate_completed_jobs(&jobs, &job_tenants, &sink);

        assert!(
            jobs.get("not-a-uuid").is_none(),
            "a non-UUID storage key must never be rehydrated"
        );
        assert!(
            jobs.get(&uuid_a).is_none(),
            "a key/job_id mismatch must not be rehydrated under the key"
        );
        assert!(
            jobs.get(&uuid_b).is_none(),
            "a key/job_id mismatch must not be rehydrated under the manifest's job_id either"
        );
        assert!(
            jobs.get(&uuid_c).is_some(),
            "a matching key/job_id manifest must be rehydrated"
        );
        assert_eq!(
            job_tenants
                .get(&uuid_c)
                .map(|o| o.tenant_id.clone())
                .as_deref(),
            Some("t1"),
            "a rehydrated job's tenant must be recorded in job_tenants"
        );
    }

    /// A job rehydrated from a manifest that's already older than the
    /// configured TTL must not linger until the reaper's first scheduled
    /// tick — `with_options` runs one reap pass immediately after
    /// rehydrating, so it's gone (status and on-disk directory both) as soon
    /// as the controller is constructed.
    #[tokio::test]
    async fn startup_reap_removes_an_already_expired_rehydrated_job() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sink = crate::export::sink::FilesystemSink::new(dir.path(), "http://localhost");

        // Complete a job directly against the sink and its manifest — this
        // test only cares about what `with_options` does with an on-disk
        // manifest at startup, not about running an export.
        let job_id = Uuid::new_v4().to_string();
        sink.write_shard(&job_id, 0, b"{}\n".to_vec(), "ndjson")
            .unwrap();
        sink.persist_completion(&job_id, &stub_manifest(&job_id, "t1"))
            .unwrap();

        // Let the manifest's `completed_at` age past a 1ms TTL.
        tokio::time::sleep(Duration::from_millis(20)).await;

        let runner = Arc::new(BlockingRunner {
            release: Arc::new(Notify::new()),
        });
        let controller = InMemoryController::with_options(
            runner,
            sink,
            None,
            None,
            Some(CleanupConfig {
                output_ttl: Duration::from_millis(1),
                interval: Duration::from_secs(3600),
            }),
        );

        assert!(
            controller.get_status("t1", &job_id).is_none(),
            "an already-expired rehydrated job must be reaped at startup"
        );
        assert!(
            !dir.path().join(&job_id).exists(),
            "the startup reap must delete the expired job's directory too"
        );
    }

    #[test]
    fn csv_cell_neutralizes_formula_text_but_not_numbers() {
        use serde_json::json;
        for (input, expected) in [
            (json!("=1+2"), "'=1+2"),
            (json!("+cmd"), "'+cmd"),
            (json!("@x"), "'@x"),
            (json!("-2+3"), "'-2+3"),
            (json!("-5"), "-5"),
            (json!("+3.5"), "+3.5"),
            (json!(-5), "-5"),
            (json!(3.5), "3.5"),
            (json!("plain"), "plain"),
            (json!("=a,b"), "\"'=a,b\""),
        ] {
            assert_eq!(csv_cell(&input), expected, "input {input}");
        }
    }

    #[test]
    fn csv_cell_quotes_a_cell_that_contains_a_carriage_return() {
        use serde_json::json;
        for (input, expected) in [
            (json!("Smith\r=1+2"), "\"Smith\r=1+2\""),
            (json!("a\r\nb"), "\"a\r\nb\""),
            (json!("trailing\r"), "\"trailing\r\""),
            (json!("\r=1+2"), "\"'\r=1+2\""),
            (json!("say \"hi\"\rbye"), "\"say \"\"hi\"\"\rbye\""),
        ] {
            assert_eq!(csv_cell(&input), expected, "input {input}");
        }
    }

    /// A data cell or a column name with a bare CR stays one quoted cell, and
    /// the shard has the bytes `helios_sof::format_csv` writes for the same
    /// rows.
    #[test]
    fn text_shard_encoder_quotes_carriage_returns_like_the_query_csv_writer() {
        use serde_json::json;
        let rows = vec![
            json!({"id": "p1", "na\rme": "Smith\r=cmd|'/c calc'!A1"}),
            json!({"id": "p2", "na\rme": "\r=1+2"}),
            json!({"id": "p3", "na\rme": "a\r\nb"}),
        ];
        for header in [true, false] {
            let mut enc = TextShardEncoder::new("csv", header);
            for row in &rows {
                enc.push(row).unwrap();
            }
            let (shard, count) = enc.take_shard().unwrap();
            assert_eq!(count, rows.len());

            let head = if header { "id,\"na\rme\"\n" } else { "" };
            assert_eq!(
                String::from_utf8(shard.clone()).unwrap(),
                format!("{head}p1,\"Smith\r=cmd|'/c calc'!A1\"\np2,\"'\r=1+2\"\np3,\"a\r\nb\"\n"),
                "header={header}"
            );

            let query =
                helios_sof::format_csv(helios_sof::rows_to_processed_result(rows.clone()), header)
                    .unwrap();
            assert_eq!(shard, query, "header={header}");
        }
    }

    /// The encoder cuts a shard every `shard_rows` rows (never for 0) and once
    /// at the end; each shard's bytes equal `format_rows` over its rows.
    #[test]
    fn text_shard_encoder_matches_format_rows() {
        use serde_json::json;
        let rows = vec![
            json!({"id": "a", "n": 1, "note": "plain"}),
            json!({"id": "b", "n": 2}),
            json!({"id": "c", "n": 3, "note": "x", "extra": true}),
            json!("not an object"),
            json!({"id": "d", "n": null, "note": "say \"hi\", then\nleave"}),
            json!({"id": "=1+2", "n": 4.5, "note": "-5"}),
            json!({"id": "e", "n": 5, "note": {"nested": [1, {"k": "v,w"}]}}),
            json!({"id": "f", "n": 6, "note": ["a", "b"]}),
            json!({"id": "@SUM(A1)", "n": -7, "note": "+3.5"}),
            json!({"id": "g", "n": 8, "note": "Smith\r=1+2"}),
        ];
        for format in ["ndjson", "json", "csv"] {
            for header in [true, false] {
                for shard_rows in [0usize, 1, 2, 3, 5, 7] {
                    let mut enc = TextShardEncoder::new(format, header);
                    let mut shards = Vec::new();
                    for row in &rows {
                        enc.push(row).unwrap();
                        if enc.rows == shard_rows {
                            shards.push(enc.take_shard().unwrap());
                        }
                    }
                    shards.extend(enc.take_shard());
                    assert!(enc.take_shard().is_none(), "a taken shard leaves nothing");

                    let size = if shard_rows == 0 {
                        rows.len()
                    } else {
                        shard_rows
                    };
                    let expected: Vec<EncodedShard> = rows
                        .chunks(size)
                        .map(|c| (format_rows(c, format, header).unwrap(), c.len()))
                        .collect();
                    assert_eq!(
                        shards, expected,
                        "{format} header={header} shard_rows={shard_rows}"
                    );
                }
            }
        }
    }

    #[test]
    fn view_and_query_csv_writers_agree_on_formula_cells() {
        use serde_json::json;
        let rows = vec![
            json!({"a": "=1+2", "b": -5}),
            json!({"a": "-5", "b": "@SUM(A1)"}),
            json!({"a": "=x,y", "b": "+3.5"}),
        ];
        let view = format_csv(&rows, true).unwrap();
        assert_eq!(
            String::from_utf8(view.clone()).unwrap(),
            "a,b\n'=1+2,-5\n-5,'@SUM(A1)\n\"'=x,y\",+3.5\n"
        );
        let query =
            helios_sof::format_csv(helios_sof::rows_to_processed_result(rows.clone()), true)
                .unwrap();
        assert_eq!(view, query);
    }

    /// `TextShardEncoder` is what a `$sql-export` view job writes with;
    /// `format_csv` above is only the tests' oracle. Every shard's header
    /// goes through the same neutralisation and quoting as a data cell.
    #[test]
    fn text_shard_encoder_neutralizes_and_quotes_formula_column_names() {
        use serde_json::json;
        let rows = vec![
            json!({"=1+2": "x", "b,c": "y", "@d": "z"}),
            json!({"=1+2": "p", "b,c": "q", "@d": "r"}),
        ];
        let mut enc = TextShardEncoder::new("csv", true);
        let mut shards = Vec::new();
        for row in &rows {
            enc.push(row).unwrap();
            shards.push(String::from_utf8(enc.take_shard().unwrap().0).unwrap());
        }
        assert_eq!(
            shards,
            ["'=1+2,\"b,c\",'@d\nx,y,z\n", "'=1+2,\"b,c\",'@d\np,q,r\n"]
        );
        for (shard, row) in shards.iter().zip(&rows) {
            let oracle = format_rows(std::slice::from_ref(row), "csv", true).unwrap();
            assert_eq!(shard.as_bytes(), oracle);
            let query = helios_sof::format_csv(
                helios_sof::rows_to_processed_result(vec![row.clone()]),
                true,
            )
            .unwrap();
            assert_eq!(shard.as_bytes(), query);
        }
    }

    #[test]
    fn view_and_query_csv_writers_agree_on_formula_column_names() {
        use serde_json::json;
        let rows = vec![json!({"=1+2": "x", "b,c": "y"})];
        let view = format_csv(&rows, true).unwrap();
        assert_eq!(
            String::from_utf8(view.clone()).unwrap(),
            "'=1+2,\"b,c\"
x,y
"
        );
        let query =
            helios_sof::format_csv(helios_sof::rows_to_processed_result(rows.clone()), true)
                .unwrap();
        assert_eq!(view, query);
    }

    #[test]
    fn download_url_lifetime_cap_is_the_remaining_retention_with_a_floor() {
        let ttl = Duration::from_secs(24 * 3600);
        let now = Utc::now();
        let cap = |ttl, at| download_url_lifetime_cap(ttl, at, now);
        let secs = chrono::Duration::seconds;

        assert_eq!(cap(ttl, now), ttl);
        assert_eq!(
            cap(ttl, now - chrono::Duration::hours(1)),
            Duration::from_secs(23 * 3600)
        );
        assert_eq!(
            cap(ttl, now - secs(24 * 3600 - 10)),
            MIN_DOWNLOAD_URL_LIFETIME
        );
        assert_eq!(
            cap(ttl, now - chrono::Duration::hours(25)),
            MIN_DOWNLOAD_URL_LIFETIME
        );
        // A terminal time in the future (clock skew) counts as age zero.
        assert_eq!(cap(ttl, now + chrono::Duration::minutes(5)), ttl);
        // The floor applies even when the whole retention is shorter; the S3
        // sink still takes the minimum with its configured presign TTL.
        assert_eq!(cap(Duration::from_secs(30), now), MIN_DOWNLOAD_URL_LIFETIME);
    }

    /// Records the cap each `download_url*` call received (`None` = the
    /// uncapped `download_url`).
    #[derive(Clone)]
    struct CapRecordingSink {
        caps: Arc<std::sync::Mutex<Vec<Option<Duration>>>>,
    }

    impl ExportSink for CapRecordingSink {
        fn write_shard(
            &self,
            _job_id: &str,
            shard_index: usize,
            _data: Vec<u8>,
            ext: &str,
        ) -> Result<String, ExportError> {
            Ok(format!("shard-{shard_index}.{ext}"))
        }

        fn read_shard(&self, _job_id: &str, _filename: &str) -> Option<Vec<u8>> {
            None
        }

        fn download_url(
            &self,
            _public_base_url: &str,
            _job_id: &str,
            _filename: &str,
        ) -> Result<String, ExportError> {
            self.caps.lock().unwrap().push(None);
            Ok("https://signed.example/uncapped".to_string())
        }

        fn download_url_capped(
            &self,
            _public_base_url: &str,
            _job_id: &str,
            _filename: &str,
            max_lifetime: Duration,
        ) -> Result<String, ExportError> {
            self.caps.lock().unwrap().push(Some(max_lifetime));
            Ok("https://signed.example/capped".to_string())
        }

        fn delete_job(&self, _job_id: &str) -> Result<(), ExportError> {
            Ok(())
        }
    }

    /// With a reaper configured the controller caps the URL at the job's
    /// remaining retention; without one nothing deletes the output, so the URL
    /// is left uncapped (#1706).
    #[tokio::test]
    async fn controller_caps_download_url_lifetime_at_remaining_retention() {
        let caps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = CapRecordingSink { caps: caps.clone() };
        let runner = Arc::new(BlockingRunner {
            release: Arc::new(Notify::new()),
        });
        let completed = || {
            let at = Utc::now() - chrono::Duration::hours(1);
            JobStatus::Completed {
                files: vec![],
                submitted_at: at,
                completed_at: at,
                format: "ndjson".to_string(),
                client_tracking_id: None,
            }
        };

        let controller = InMemoryController::with_options(
            runner.clone(),
            sink.clone(),
            None,
            None,
            Some(CleanupConfig {
                output_ttl: Duration::from_secs(7200),
                interval: Duration::from_secs(3600),
            }),
        );
        controller
            .job_tenants
            .insert("job-1".to_string(), "t1".to_string().into());
        controller.jobs.insert("job-1".to_string(), completed());
        assert!(
            controller
                .download_url("t1", "https://public.example", "job-1", "shard-0.ndjson")
                .is_some()
        );
        {
            let recorded = caps.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            let d = recorded[0].expect("a reaper is configured, so the URL is capped");
            assert!(
                d >= Duration::from_secs(3590) && d <= Duration::from_secs(3600),
                "unexpected cap {d:?}"
            );
        }

        caps.lock().unwrap().clear();
        let no_reaper = InMemoryController::new(runner, sink, None);
        no_reaper
            .job_tenants
            .insert("job-1".to_string(), "t1".to_string().into());
        no_reaper.jobs.insert("job-1".to_string(), completed());
        assert!(
            no_reaper
                .download_url("t1", "https://public.example", "job-1", "shard-0.ndjson")
                .is_some()
        );
        assert_eq!(*caps.lock().unwrap(), vec![None]);
    }

    /// `write_shard` returns the shard's filename (not a URL), and the sink
    /// resolves that filename to a stable server-routed URL on demand.
    #[test]
    fn in_memory_sink_writes_filename_and_resolves_url() {
        let sink = InMemorySink::new("http://localhost/");
        let filename = sink
            .write_shard("job-1", 0, b"{}\n".to_vec(), "ndjson")
            .unwrap();
        assert_eq!(filename, "shard-0.ndjson");
        assert_eq!(
            sink.download_url("http://localhost", "job-1", &filename)
                .unwrap(),
            "http://localhost/export/job-1/shard-0.ndjson"
        );
    }

    /// An `ExportSink` whose `download_url` returns a different URL on every
    /// call, standing in for S3's per-poll re-signing.
    #[derive(Clone)]
    struct ResigningSink {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ExportSink for ResigningSink {
        fn write_shard(
            &self,
            _job_id: &str,
            shard_index: usize,
            _data: Vec<u8>,
            ext: &str,
        ) -> Result<String, ExportError> {
            Ok(format!("shard-{shard_index}.{ext}"))
        }
        fn read_shard(&self, _job_id: &str, _filename: &str) -> Option<Vec<u8>> {
            None
        }
        fn download_url(
            &self,
            _public_base_url: &str,
            job_id: &str,
            filename: &str,
        ) -> Result<String, ExportError> {
            // Each call advances the nonce, mimicking a fresh pre-signature.
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(format!(
                "https://signed.example/{job_id}/{filename}?sig={n}"
            ))
        }
        fn delete_job(&self, _job_id: &str) -> Result<(), ExportError> {
            Ok(())
        }
    }

    /// The controller re-resolves a shard's URL on every call (so each manifest
    /// poll hands out a freshly signed URL), and gates resolution by tenant.
    #[tokio::test]
    async fn controller_download_url_is_fresh_and_tenant_gated() {
        let sink = ResigningSink {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let runner = Arc::new(BlockingRunner {
            release: Arc::new(Notify::new()),
        });
        let controller = InMemoryController::new(runner, sink, None);

        // Register a job for tenant t1 (download_url only checks ownership).
        let job_id = "job-1".to_string();
        controller
            .job_tenants
            .insert(job_id.clone(), "t1".to_string().into());

        // Two polls yield two distinct URLs — proof the URL is resolved fresh
        // rather than reused from write time.
        let first = controller
            .download_url(
                "t1",
                "https://public.example/fhir/acme",
                &job_id,
                "shard-0.ndjson",
            )
            .expect("owner should resolve a URL");
        let second = controller
            .download_url(
                "t1",
                "https://public.example/fhir/acme",
                &job_id,
                "shard-0.ndjson",
            )
            .expect("owner should resolve a URL");
        assert!(first.starts_with("https://signed.example/"));
        assert_ne!(first, second, "each poll must re-resolve the download URL");

        // A different tenant cannot resolve URLs for this job.
        assert!(
            controller
                .download_url(
                    "other",
                    "https://public.example/fhir/other",
                    &job_id,
                    "shard-0.ndjson",
                )
                .is_none(),
            "cross-tenant resolution must be denied"
        );
    }

    // ------------------------------------------------------------------
    // #1704: cancel semantics. A job cancelled while queued must never
    // start, a running job must notice a cancel at its next checkpoint, a
    // job whose entry was reaped must not orphan its output, and a failed
    // reaper delete must be retried.
    // ------------------------------------------------------------------

    /// A `SofRunner` that records the `"name"` of every view it is asked to
    /// run and streams `total` rows per call, parking once at a gate (a
    /// `watch` flag the test opens) after `gate_after` rows. Rows yielded
    /// across all calls are counted in `produced`, so a test can tell how far
    /// a job read before it stopped.
    struct GateRunner {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        produced: Arc<AtomicUsize>,
        reached: tokio::sync::mpsc::UnboundedSender<String>,
        open: tokio::sync::watch::Receiver<bool>,
        gate_after: usize,
        total: usize,
    }

    /// Per-stream state of a [`GateRunner`] row stream.
    struct GateState {
        name: String,
        next: usize,
        gated: bool,
        produced: Arc<AtomicUsize>,
        reached: tokio::sync::mpsc::UnboundedSender<String>,
        open: tokio::sync::watch::Receiver<bool>,
        gate_after: usize,
        total: usize,
    }

    #[async_trait]
    impl SofRunner for GateRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let name = view_definition["name"].as_str().unwrap_or("").to_string();
            self.seen.lock().unwrap().push(name.clone());
            let state = GateState {
                name,
                next: 0,
                gated: false,
                produced: Arc::clone(&self.produced),
                reached: self.reached.clone(),
                open: self.open.clone(),
                gate_after: self.gate_after,
                total: self.total,
            };
            Ok(Box::pin(futures::stream::unfold(
                state,
                |mut s| async move {
                    if !s.gated && s.next == s.gate_after {
                        s.gated = true;
                        let _ = s.reached.send(s.name.clone());
                        let _ = s.open.wait_for(|o| *o).await;
                    }
                    if s.next >= s.total {
                        return None;
                    }
                    let row = serde_json::json!({"id": format!("p{}", s.next)});
                    s.next += 1;
                    s.produced.fetch_add(1, Ordering::SeqCst);
                    Some((Ok::<_, SofError>(row), s))
                },
            )))
        }

        fn runner_name(&self) -> &'static str {
            "gate-test-runner"
        }
    }

    /// A [`GateRunner`] plus the test-side ends of its channels.
    struct Gate {
        runner: Arc<GateRunner>,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        produced: Arc<AtomicUsize>,
        reached: tokio::sync::mpsc::UnboundedReceiver<String>,
        open: tokio::sync::watch::Sender<bool>,
    }

    impl Gate {
        /// `open == true` builds a runner whose gate never holds anything up.
        fn new(gate_after: usize, total: usize, open: bool) -> Self {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let produced = Arc::new(AtomicUsize::new(0));
            let (reached_tx, reached) = tokio::sync::mpsc::unbounded_channel();
            let (open_tx, open_rx) = tokio::sync::watch::channel(open);
            Self {
                runner: Arc::new(GateRunner {
                    seen: Arc::clone(&seen),
                    produced: Arc::clone(&produced),
                    reached: reached_tx,
                    open: open_rx,
                    gate_after,
                    total,
                }),
                seen,
                produced,
                reached,
                open: open_tx,
            }
        }

        /// Waits for a stream to park at the gate; returns the view's name.
        async fn reached(&mut self) -> String {
            tokio::time::timeout(Duration::from_secs(15), self.reached.recv())
                .await
                .expect("a view must reach the gate before the timeout")
                .expect("the runner outlives the test")
        }

        fn open(&self) {
            self.open.send(true).expect("the runner holds a receiver");
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// An [`InMemorySink`] with failure injection and write hooks.
    #[derive(Clone)]
    struct ScriptedSink {
        inner: InMemorySink,
        writes: Arc<AtomicUsize>,
        #[allow(clippy::type_complexity)]
        after_write: Arc<std::sync::Mutex<Option<Box<dyn Fn(&str) + Send + Sync>>>>,
        fail_deletes: Arc<AtomicBool>,
        deletes: Arc<AtomicUsize>,
    }

    impl ScriptedSink {
        fn new() -> Self {
            Self {
                inner: InMemorySink::new("http://localhost"),
                writes: Arc::new(AtomicUsize::new(0)),
                after_write: Arc::new(std::sync::Mutex::new(None)),
                fail_deletes: Arc::new(AtomicBool::new(false)),
                deletes: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// Runs `hook(job_id)` after every successful `write_shard`.
        fn on_write(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
            *self.after_write.lock().unwrap() = Some(Box::new(hook));
        }

        fn writes(&self) -> usize {
            self.writes.load(Ordering::SeqCst)
        }
    }

    impl ExportSink for ScriptedSink {
        fn write_shard(
            &self,
            job_id: &str,
            shard_index: usize,
            data: Vec<u8>,
            ext: &str,
        ) -> Result<String, ExportError> {
            let filename = self.inner.write_shard(job_id, shard_index, data, ext)?;
            if let Some(hook) = self.after_write.lock().unwrap().as_ref() {
                hook(job_id);
            }
            // Counted after the hook, so a test that sees the write also sees
            // the hook's effect.
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(filename)
        }

        fn read_shard(&self, job_id: &str, filename: &str) -> Option<Vec<u8>> {
            self.inner.read_shard(job_id, filename)
        }

        fn download_url(
            &self,
            public_base_url: &str,
            job_id: &str,
            filename: &str,
        ) -> Result<String, ExportError> {
            self.inner.download_url(public_base_url, job_id, filename)
        }

        fn delete_job(&self, job_id: &str) -> Result<(), ExportError> {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            if self.fail_deletes.load(Ordering::SeqCst) {
                return Err(ExportError::Sink("injected delete failure".into()));
            }
            self.inner.delete_job(job_id)
        }
    }

    /// Waits until every permit is back, i.e. no job task is still running.
    /// Only call it once the job's task is known to hold its permit.
    async fn wait_until_idle<S: ExportSink>(controller: &InMemoryController<S>, max: usize) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while controller.semaphore.available_permits() != max {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the job task must release its concurrency permit before the timeout");
    }

    /// Waits until the sink has seen at least `n` shard writes.
    async fn wait_for_writes(sink: &ScriptedSink, n: usize) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while sink.writes() < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the job must write a shard before the timeout");
    }

    fn named_view_json(name: &str) -> serde_json::Value {
        serde_json::json!({
            "resourceType": "ViewDefinition",
            "name": name,
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        })
    }

    /// The bytes a shard of `rows[range]` must have. Parquet shards share one
    /// schema per view, fixed from the whole view's first rows, and are
    /// written in `STREAM_BATCH_ROWS` batches from the start of the shard.
    fn oracle_shard_bytes(
        name: &str,
        rows: &[serde_json::Value],
        range: std::ops::Range<usize>,
        fmt: &str,
    ) -> Vec<u8> {
        if fmt != "parquet" {
            return format_rows(&rows[range], fmt, true).unwrap();
        }
        let state = ParquetShardState::new(
            &named_view_json(name),
            &rows[..rows.len().min(SCHEMA_SAMPLE_ROWS)],
        )
        .unwrap();
        let mut writer = (state.new_writer)().unwrap();
        for chunk in rows[range].chunks(STREAM_BATCH_ROWS) {
            let batch: Vec<_> = chunk
                .iter()
                .map(|r| to_processed_row(&state.columns, r))
                .collect();
            writer.write_rows(&batch).unwrap();
        }
        writer.finish().unwrap()
    }

    /// An ndjson export for tenant `t1` with one view subject per name.
    fn view_task(names: &[&str]) -> ExportTask {
        ExportTask {
            work: ExportWork {
                views: names
                    .iter()
                    .map(|n| NamedView {
                        name: n.to_string(),
                        view: named_view_json(n),
                    })
                    .collect(),
                ..Default::default()
            },
            tenant: TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access()),
            filters: ViewFilters::default(),
            format: "ndjson".to_string(),
            header: true,
            client_tracking_id: None,
            owner_subject: None,
        }
    }

    /// #1704: a job cancelled while it waited for a concurrency slot must
    /// not run once the slot frees up.
    #[tokio::test]
    async fn a_job_cancelled_while_queued_never_starts() {
        let mut gate = Gate::new(0, 0, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            Some(1),
        );

        let _a = controller.submit(view_task(&["a"])).expect("job accepted");
        assert_eq!(gate.reached().await, "a");

        // B parks on the semaphore behind A.
        let b = controller.submit(view_task(&["b"])).expect("job accepted");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(controller.cancel("t1", &b));

        gate.open();
        let c = controller.submit(view_task(&["c"])).expect("job accepted");
        terminal_status(&controller, &c).await;

        // Permits are handed out in request order, so B was decided before C.
        assert_eq!(
            gate.seen(),
            vec!["a", "c"],
            "the cancelled job must not run"
        );
        assert!(matches!(
            controller.get_status("t1", &b),
            Some(JobStatus::Cancelled { .. })
        ));
    }

    /// #1704: a running job stops at the next subject boundary once cancelled.
    #[tokio::test]
    async fn a_running_job_stops_between_subjects_once_cancelled() {
        let mut gate = Gate::new(0, 0, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            None,
        );

        let job_id = controller
            .submit(view_task(&["first", "second"]))
            .expect("job accepted");
        assert_eq!(gate.reached().await, "first");
        assert!(controller.cancel("t1", &job_id));
        gate.open();
        wait_until_idle(&controller, DEFAULT_MAX_CONCURRENCY).await;

        assert_eq!(
            gate.seen(),
            vec!["first"],
            "no subject may start after a cancel"
        );
    }

    /// #1704: a running job stops before writing its next shard once cancelled.
    #[tokio::test]
    async fn a_running_job_stops_before_its_next_shard_once_cancelled() {
        let gate = Gate::new(0, 3, true);
        let sink = ScriptedSink::new();
        let controller =
            InMemoryController::with_shard_rows(gate.runner.clone(), sink.clone(), None, Some(1));

        // A DELETE lands right after the first shard is written.
        let jobs = Arc::clone(&controller.jobs);
        sink.on_write(move |jid| {
            if let Some(mut entry) = jobs.get_mut(jid) {
                *entry = JobStatus::Cancelled {
                    cancelled_at: Utc::now(),
                };
            }
        });

        let job_id = controller
            .submit(view_task(&["patients"]))
            .expect("job accepted");
        wait_for_writes(&sink, 1).await;
        wait_until_idle(&controller, DEFAULT_MAX_CONCURRENCY).await;

        assert_eq!(sink.writes(), 1, "no shard may be written after a cancel");
        assert!(matches!(
            controller.get_status("t1", &job_id),
            Some(JobStatus::Cancelled { .. })
        ));
        assert!(sink.read_shard(&job_id, "shard-0.ndjson").is_none());
    }

    /// #1704: a running SQL subject stops before writing its next shard once
    /// cancelled.
    #[tokio::test]
    async fn a_running_sql_query_stops_before_its_next_shard_once_cancelled() {
        let gate = Gate::new(0, 3, true);
        let sink = ScriptedSink::new();
        let controller =
            InMemoryController::with_shard_rows(gate.runner.clone(), sink.clone(), None, Some(1));

        // A DELETE lands right after the first shard is written.
        let jobs = Arc::clone(&controller.jobs);
        sink.on_write(move |jid| {
            if let Some(mut entry) = jobs.get_mut(jid) {
                *entry = JobStatus::Cancelled {
                    cancelled_at: Utc::now(),
                };
            }
        });

        let mut task = view_task(&[]);
        task.work = ExportWork {
            views: vec![],
            queries: vec![NamedSqlQuery {
                name: "families".to_string(),
                sql: "SELECT * FROM vd_0".to_string(),
                plan: crate::handlers::sof::graph::GraphPlan {
                    nodes: vec![crate::handlers::sof::graph::PlanNode::Leaf {
                        internal_name: "vd_0".to_string(),
                        view: named_view_json("leaf"),
                    }],
                    dependencies: Vec::new(),
                    subject_edges: Vec::new(),
                },
                bindings: Vec::new(),
            }],
            limits: SqlExportLimits {
                max_source_rows_per_vd: 100,
                max_rows: 100,
                timeout_secs: 5,
            },
        };

        let job_id = controller.submit(task).expect("job accepted");
        wait_for_writes(&sink, 1).await;
        wait_until_idle(&controller, DEFAULT_MAX_CONCURRENCY).await;

        assert_eq!(sink.writes(), 1, "no shard may be written after a cancel");
        assert!(matches!(
            controller.get_status("t1", &job_id),
            Some(JobStatus::Cancelled { .. })
        ));
        assert!(sink.read_shard(&job_id, "shard-0.ndjson").is_none());
    }

    /// #1704: a job the reaper removed while it was queued must not run
    /// either.
    #[tokio::test]
    async fn a_job_reaped_while_queued_never_starts() {
        let mut gate = Gate::new(0, 0, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            Some(1),
        );

        let _a = controller.submit(view_task(&["a"])).expect("job accepted");
        assert_eq!(gate.reached().await, "a");

        // B parks on the semaphore behind A.
        let b = controller.submit(view_task(&["b"])).expect("job accepted");
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The reaper drops both entries while B waits.
        controller.jobs.remove(&b);
        controller.job_tenants.remove(&b);

        gate.open();
        let c = controller.submit(view_task(&["c"])).expect("job accepted");
        terminal_status(&controller, &c).await;

        assert_eq!(gate.seen(), vec!["a", "c"], "the reaped job must not run");
        assert!(controller.get_status("t1", &b).is_none());
    }

    /// #1704: a view subject stops draining its row stream soon after a cancel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_view_stops_reading_rows_once_cancelled() {
        let total = 4 * CANCEL_CHECK_ROWS;
        let mut gate = Gate::new(10, total, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            None,
        );

        let job_id = controller
            .submit(view_task(&["patients"]))
            .expect("job accepted");
        gate.reached().await;
        assert!(controller.cancel("t1", &job_id));
        gate.open();
        wait_until_idle(&controller, DEFAULT_MAX_CONCURRENCY).await;

        let produced = gate.produced.load(Ordering::SeqCst);
        assert!(
            produced <= 10 + CANCEL_CHECK_ROWS && produced < total,
            "a cancelled job must stop reading rows, read {produced} of {total}"
        );
    }

    /// #1704: the same for a SQL subject, whose leaf rows are materialized
    /// into the in-memory engine by `execute_plan`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_sql_query_stops_reading_rows_once_cancelled() {
        let total = 4 * CANCEL_CHECK_ROWS;
        let mut gate = Gate::new(10, total, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            None,
        );

        let mut task = view_task(&[]);
        task.work = ExportWork {
            views: vec![],
            queries: vec![NamedSqlQuery {
                name: "families".to_string(),
                sql: "SELECT * FROM vd_0".to_string(),
                plan: crate::handlers::sof::graph::GraphPlan {
                    nodes: vec![crate::handlers::sof::graph::PlanNode::Leaf {
                        internal_name: "vd_0".to_string(),
                        view: named_view_json("leaf"),
                    }],
                    dependencies: Vec::new(),
                    subject_edges: Vec::new(),
                },
                bindings: Vec::new(),
            }],
            limits: SqlExportLimits {
                max_source_rows_per_vd: 10 * total,
                max_rows: 10 * total,
                timeout_secs: 5,
            },
        };

        let job_id = controller.submit(task).expect("job accepted");
        gate.reached().await;
        assert!(controller.cancel("t1", &job_id));
        gate.open();
        wait_until_idle(&controller, DEFAULT_MAX_CONCURRENCY).await;

        let produced = gate.produced.load(Ordering::SeqCst);
        assert!(
            produced <= 10 + CANCEL_CHECK_ROWS && produced < total,
            "a cancelled job must stop reading rows, read {produced} of {total}"
        );
    }

    /// #1704: when the reaper removed the job's entry while the task was still
    /// running, the task still deletes what it wrote.
    #[tokio::test]
    async fn the_worker_deletes_what_it_wrote_for_a_job_the_reaper_already_removed() {
        let gate = Gate::new(0, 1, true);
        let sink = ScriptedSink::new();
        let controller = InMemoryController::new(gate.runner.clone(), sink.clone(), None);

        // The reaper drops both entries right after the shard lands.
        let jobs = Arc::clone(&controller.jobs);
        let job_tenants = Arc::clone(&controller.job_tenants);
        sink.on_write(move |jid| {
            jobs.remove(jid);
            job_tenants.remove(jid);
        });

        let job_id = controller
            .submit(view_task(&["patients"]))
            .expect("job accepted");
        wait_for_writes(&sink, 1).await;
        wait_until_idle(&controller, DEFAULT_MAX_CONCURRENCY).await;

        assert!(
            sink.read_shard(&job_id, "shard-0.ndjson").is_none(),
            "output of a job nobody can reach any more must not be left behind"
        );
    }

    /// #1704: a delete that failed is retried by the next sweep, so the
    /// status entry stays as the retry handle. The tenant entry is dropped
    /// regardless, which keeps the expired job unreachable for clients.
    #[test]
    fn reap_expired_keeps_a_job_whose_delete_failed_and_retries_it() {
        let sink = ScriptedSink::new();
        sink.fail_deletes.store(true, Ordering::SeqCst);
        let jobs: DashMap<String, JobStatus> = DashMap::new();
        let job_tenants: DashMap<String, JobOwner> = DashMap::new();

        let id = "old-completed".to_string();
        let two_hours_ago = Utc::now() - chrono::Duration::hours(2);
        jobs.insert(
            id.clone(),
            JobStatus::Completed {
                files: Vec::new(),
                submitted_at: two_hours_ago,
                completed_at: two_hours_ago,
                format: "ndjson".to_string(),
                client_tracking_id: None,
            },
        );
        job_tenants.insert(id.clone(), "t1".to_string().into());
        sink.write_shard(&id, 0, b"old\n".to_vec(), "ndjson")
            .unwrap();

        reap_expired(&jobs, &job_tenants, &sink, Duration::from_secs(3600));

        assert_eq!(sink.deletes.load(Ordering::SeqCst), 1);
        assert!(
            jobs.contains_key(&id),
            "a job whose delete failed must stay for the next sweep"
        );
        assert!(
            !job_tenants.contains_key(&id),
            "an expired job stops being served even when its delete failed"
        );
        assert!(sink.read_shard(&id, "shard-0.ndjson").is_some());

        sink.fail_deletes.store(false, Ordering::SeqCst);
        reap_expired(&jobs, &job_tenants, &sink, Duration::from_secs(3600));

        assert_eq!(sink.deletes.load(Ordering::SeqCst), 2);
        assert!(!jobs.contains_key(&id), "the retry reclaims the job");
        assert!(sink.read_shard(&id, "shard-0.ndjson").is_none());
    }

    /// A tenant at its job limit is refused until one of its jobs' worker
    /// tasks ends. Queued, running and cancelled-while-queued jobs all count,
    /// and the limit is per tenant.
    #[tokio::test]
    async fn a_tenant_beyond_its_job_limit_is_refused_until_one_of_its_jobs_ends() {
        let mut gate = Gate::new(0, 0, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            Some(1),
        )
        .with_max_jobs_per_tenant(2);

        let _a = controller.submit(view_task(&["a"])).expect("job accepted");
        let b = controller.submit(view_task(&["b"])).expect("job accepted");
        // A holds the only permit; B is queued behind it.
        assert_eq!(gate.reached().await, "a");

        assert!(matches!(
            controller.submit(view_task(&["c"])),
            Err(SubmitError::TenantJobLimit { limit: 2 })
        ));

        // The limit is per tenant.
        let mut other = view_task(&["x"]);
        other.tenant = TenantContext::new(TenantId::new("t2"), TenantPermissions::full_access());
        controller
            .submit(other)
            .expect("another tenant is unaffected");

        // A cancelled job keeps its place until its task has ended.
        assert!(controller.cancel("t1", &b));
        assert!(matches!(
            controller.submit(view_task(&["d"])),
            Err(SubmitError::TenantJobLimit { limit: 2 })
        ));

        gate.open();
        tokio::time::timeout(Duration::from_secs(15), async {
            while controller.active_jobs.get("t1").is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both of the tenant's jobs must end");

        controller
            .submit(view_task(&["e"]))
            .expect("a place is free once the tenant's jobs have ended");
    }

    /// Jobs without an owning subject share one limit across tenants, so
    /// naming a new tenant per job does not get around it. A refused job
    /// gives its tenant place back, a job with an owning subject is not
    /// counted, and the places come back when the worker tasks end.
    #[tokio::test]
    async fn anonymous_jobs_share_one_limit_across_tenants() {
        let mut gate = Gate::new(0, 0, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            Some(1),
        )
        .with_max_jobs_per_tenant(2)
        .with_max_jobs_anonymous(3);

        let task_for = |tenant: &str, view: &str| {
            let mut task = view_task(&[view]);
            task.tenant =
                TenantContext::new(TenantId::new(tenant), TenantPermissions::full_access());
            task
        };

        controller
            .submit(task_for("invented-1", "a"))
            .expect("job accepted");
        controller
            .submit(task_for("invented-2", "b"))
            .expect("job accepted");
        controller
            .submit(task_for("invented-3", "c"))
            .expect("job accepted");
        assert_eq!(gate.reached().await, "a");

        assert!(matches!(
            controller.submit(task_for("invented-4", "d")),
            Err(SubmitError::AnonymousJobLimit { limit: 3 })
        ));
        assert!(
            controller.active_jobs.get("invented-4").is_none(),
            "a refused job must not keep its tenant place"
        );

        let mut owned = task_for("invented-4", "e");
        owned.owner_subject = Some("alice".to_string());
        controller
            .submit(owned)
            .expect("a job with an owning subject is not bound by the anonymous limit");

        gate.open();
        tokio::time::timeout(Duration::from_secs(15), async {
            while controller.anonymous_jobs.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the anonymous jobs must end");

        controller
            .submit(task_for("invented-5", "f"))
            .expect("a place is free once the anonymous jobs have ended");
    }

    /// #3128: a tenant runs at most its running-job limit at once, so its
    /// jobs cannot hold every concurrency permit and another tenant's job
    /// starts while they are still running.
    #[tokio::test]
    async fn a_tenant_at_its_running_limit_leaves_a_permit_for_another_tenant() {
        let mut gate = Gate::new(0, 1, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            Some(2),
        )
        .with_max_running_jobs_per_tenant(1);

        let a = controller.submit(view_task(&["a"])).expect("job accepted");
        let b = controller.submit(view_task(&["b"])).expect("job accepted");
        assert_eq!(gate.reached().await, "a");

        let mut other = view_task(&["x"]);
        other.tenant = TenantContext::new(TenantId::new("t2"), TenantPermissions::full_access());
        let x = controller.submit(other).expect("job accepted");
        assert_eq!(
            gate.reached().await,
            "x",
            "the other tenant's job starts while the first tenant's second job waits"
        );
        assert_eq!(gate.seen(), ["a", "x"]);
        assert_eq!(controller.semaphore.available_permits(), 0);

        gate.open();
        assert!(matches!(
            terminal_status(&controller, &a).await,
            JobStatus::Completed { .. }
        ));
        assert!(matches!(
            terminal_status(&controller, &b).await,
            JobStatus::Completed { .. }
        ));
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match controller.get_status("t2", &x) {
                    Some(JobStatus::Completed { .. }) => return,
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("the other tenant's job must complete");
        assert_eq!(gate.seen(), ["a", "x", "b"]);
    }

    /// Without a running-job limit of its own, a tenant may use the whole
    /// concurrency, as before.
    #[tokio::test]
    async fn a_controller_without_a_running_limit_lets_one_tenant_use_every_permit() {
        let mut gate = Gate::new(0, 1, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            Some(2),
        );

        let a = controller.submit(view_task(&["a"])).expect("job accepted");
        let b = controller.submit(view_task(&["b"])).expect("job accepted");
        let mut reached = vec![gate.reached().await, gate.reached().await];
        reached.sort();
        assert_eq!(reached, ["a", "b"]);

        gate.open();
        terminal_status(&controller, &a).await;
        terminal_status(&controller, &b).await;
    }

    /// #3128: a view subject that yields nothing is stopped at the view time
    /// limit: the job fails with a 504 `timeout` and gives its permit back.
    #[tokio::test]
    async fn a_view_that_outlasts_the_view_time_limit_fails_the_job_as_a_504_timeout() {
        let mut gate = Gate::new(0, 1, false);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            Some(1),
        )
        .with_view_timeout(Some(Duration::from_millis(200)));

        let job_id = controller
            .submit(view_task(&["slow"]))
            .expect("job accepted");
        assert_eq!(gate.reached().await, "slow");

        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed {
                message,
                status,
                code,
                ..
            } => {
                assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
                assert_eq!(code, "timeout");
                assert!(message.contains("view 'slow'"), "{message}");
                assert!(
                    message.contains("HFS_EXPORT_VIEW_TIMEOUT_SECS"),
                    "{message}"
                );
            }
            other => panic!("expected a failed job, got {other:?}"),
        }
        wait_until_idle(&controller, 1).await;
        assert_eq!(gate.produced.load(Ordering::SeqCst), 0);
    }

    /// The view time limit also stops a stream whose rows are always ready,
    /// and the shards written before it are deleted with the failed job.
    #[tokio::test]
    async fn a_view_that_keeps_yielding_rows_is_stopped_at_the_view_time_limit() {
        struct EndlessRunner;

        #[async_trait]
        impl SofRunner for EndlessRunner {
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: serde_json::Value,
                _filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                Ok(Box::pin(futures::stream::repeat_with(|| {
                    Ok::<_, SofError>(serde_json::json!({"id": "p"}))
                })))
            }

            fn runner_name(&self) -> &'static str {
                "endless-test-runner"
            }
        }

        let sink = ScriptedSink::new();
        let controller = InMemoryController::with_shard_rows(
            Arc::new(EndlessRunner),
            sink.clone(),
            Some(1),
            Some(100),
        )
        .with_view_timeout(Some(Duration::from_millis(200)));

        let job_id = controller
            .submit(view_task(&["endless"]))
            .expect("job accepted");

        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed { status, code, .. } => {
                assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
                assert_eq!(code, "timeout");
            }
            other => panic!("expected a failed job, got {other:?}"),
        }
        wait_until_idle(&controller, 1).await;
        assert!(sink.writes() > 0, "the view wrote shards before the limit");
        assert!(sink.read_shard(&job_id, "shard-0.ndjson").is_none());
    }

    /// A job that finishes inside the view time limit is unaffected by it.
    #[tokio::test]
    async fn a_view_inside_the_view_time_limit_completes() {
        let gate = Gate::new(0, 3, true);
        let controller = InMemoryController::new(
            gate.runner.clone(),
            InMemorySink::new("http://localhost"),
            None,
        )
        .with_view_timeout(Some(Duration::from_secs(60)));

        let job_id = controller
            .submit(view_task(&["quick"]))
            .expect("job accepted");
        assert!(matches!(
            terminal_status(&controller, &job_id).await,
            JobStatus::Completed { .. }
        ));
    }

    /// A limit of zero refuses every submit and must not record the tenant.
    #[tokio::test]
    async fn a_zero_job_limit_refuses_without_recording_the_tenant() {
        let controller = InMemoryController::new(
            Arc::new(FailingRunner),
            InMemorySink::new("http://localhost"),
            None,
        )
        .with_max_jobs_per_tenant(0);

        assert!(matches!(
            controller.submit(view_task(&["a"])),
            Err(SubmitError::TenantJobLimit { limit: 0 })
        ));
        assert!(controller.active_jobs.is_empty());
    }

    /// #1705: a view's rows are written as each shard fills, not after the
    /// whole result has been read, so a subject holds at most one shard.
    #[tokio::test]
    async fn a_view_shard_is_written_before_its_row_stream_ends() {
        let mut gate = Gate::new(2, 5, false);
        let sink = ScriptedSink::new();
        let controller =
            InMemoryController::with_shard_rows(gate.runner.clone(), sink.clone(), None, Some(2));

        let job_id = controller
            .submit(view_task(&["patients"]))
            .expect("job accepted");
        // The stream has yielded two rows and is parked.
        assert_eq!(gate.reached().await, "patients");

        // Before #1705 this timed out: nothing was written until the stream
        // ended.
        wait_for_writes(&sink, 1).await;
        assert_eq!(sink.writes(), 1);
        gate.open();

        match terminal_status(&controller, &job_id).await {
            JobStatus::Completed { files, .. } => {
                let got: Vec<(String, usize)> = files
                    .iter()
                    .map(|f| (f.filename.clone(), f.row_count))
                    .collect();
                assert_eq!(
                    got,
                    vec![
                        ("shard-0.ndjson".to_string(), 2),
                        ("shard-1.ndjson".to_string(), 2),
                        ("shard-2.ndjson".to_string(), 1),
                    ]
                );
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// A [`SofRunner`] that streams fixed rows, keyed by the view's `"name"`.
    struct FixedRowsRunner(std::collections::HashMap<String, Vec<serde_json::Value>>);

    #[async_trait]
    impl SofRunner for FixedRowsRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let rows = view_definition["name"]
                .as_str()
                .and_then(|n| self.0.get(n))
                .cloned()
                .unwrap_or_default();
            Ok(Box::pin(futures::stream::iter(rows.into_iter().map(Ok))))
        }

        fn runner_name(&self) -> &'static str {
            "fixed-rows-test-runner"
        }
    }

    /// #1705: streaming the rows into shards writes exactly the files, row
    /// counts and bytes that sharding the whole result with `planner::plan`
    /// did, for every format and shard size.
    #[tokio::test]
    async fn streamed_view_shards_match_the_planned_shards_byte_for_byte() {
        let make_rows = |n: usize| -> Vec<serde_json::Value> {
            (0..n)
                .map(|i| {
                    serde_json::json!({
                        "id": format!("p{i}"),
                        "n": i,
                        "flag": i % 2 == 0,
                        "note": format!("note {i}"),
                    })
                })
                .collect()
        };
        let fixture: Vec<(&str, Vec<serde_json::Value>)> = vec![
            ("a", make_rows(5)),
            ("b", make_rows(0)),
            ("c", make_rows(4)),
        ];
        let runner: Arc<dyn SofRunner> = Arc::new(FixedRowsRunner(
            fixture
                .iter()
                .map(|(n, r)| (n.to_string(), r.clone()))
                .collect(),
        ));

        for fmt in ["ndjson", "csv", "json", "parquet"] {
            for shard_rows in [0usize, 1, 2, 3, 5, 7] {
                let sink = InMemorySink::new("http://localhost");
                let controller = InMemoryController::with_shard_rows(
                    Arc::clone(&runner),
                    sink.clone(),
                    None,
                    Some(shard_rows),
                );
                let mut task = view_task(&["a", "b", "c"]);
                task.format = fmt.to_string();
                task.header = true;
                let job_id = controller.submit(task).expect("job accepted");
                let files = match terminal_status(&controller, &job_id).await {
                    JobStatus::Completed { files, .. } => files,
                    other => panic!("{fmt}/{shard_rows}: expected Completed, got {other:?}"),
                };

                // What the job wrote before #1705: plan the whole result.
                let mut expected: Vec<(String, String, usize, Vec<u8>)> = Vec::new();
                for (name, rows) in &fixture {
                    for range in planner::plan(rows.len(), shard_rows) {
                        let k = expected.len();
                        expected.push((
                            name.to_string(),
                            format!("shard-{k}.{}", ext_for(fmt)),
                            range.len(),
                            oracle_shard_bytes(name, rows, range, fmt),
                        ));
                    }
                }

                let got: Vec<(String, String, usize)> = files
                    .iter()
                    .map(|f| (f.view_name.clone(), f.filename.clone(), f.row_count))
                    .collect();
                let want: Vec<(String, String, usize)> = expected
                    .iter()
                    .map(|(v, f, n, _)| (v.clone(), f.clone(), *n))
                    .collect();
                assert_eq!(got, want, "{fmt}/{shard_rows}: files");
                for (_, filename, _, bytes) in &expected {
                    assert_eq!(
                        sink.read_shard(&job_id, filename).as_deref(),
                        Some(bytes.as_slice()),
                        "{fmt}/{shard_rows}: bytes of {filename}"
                    );
                }
            }
        }

        // One literal case. Key order depends on serde_json's `preserve_order`
        // feature (on in this build through unification), so compare with
        // `format_ndjson` of the first two rows rather than a literal string.
        let sink = InMemorySink::new("http://localhost");
        let controller =
            InMemoryController::with_shard_rows(Arc::clone(&runner), sink.clone(), None, Some(2));
        let job_id = controller.submit(view_task(&["a"])).expect("job accepted");
        terminal_status(&controller, &job_id).await;
        let first = sink.read_shard(&job_id, "shard-0.ndjson").unwrap();
        assert_eq!(first, format_ndjson(&fixture[0].1[..2]).unwrap());
        assert!(
            first.starts_with(b"{\"") && first.ends_with(b"}\n"),
            "unexpected shard-0: {}",
            String::from_utf8_lossy(&first)
        );
    }
    /// #1705: a view stream that fails after some shards were written fails the
    /// job and removes those shards.
    #[tokio::test]
    async fn a_view_stream_error_after_written_shards_fails_the_job_and_deletes_them() {
        let sink = ScriptedSink::new();
        let controller = InMemoryController::with_shard_rows(
            Arc::new(FailingRunner),
            sink.clone(),
            None,
            Some(2),
        );

        let job_id = controller
            .submit(view_task(&["patients"]))
            .expect("job accepted");

        match terminal_status(&controller, &job_id).await {
            // The view name and backend cause stay in the server log (#1703).
            JobStatus::Failed { message, .. } => {
                assert_eq!(message, server_fault_message(&job_id));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // The worker deletes after it sets the status.
        wait_until_idle(&controller, DEFAULT_MAX_CONCURRENCY).await;

        assert_eq!(sink.writes(), 100, "shards were written before the error");
        assert!(sink.deletes.load(Ordering::SeqCst) >= 1);
        assert!(sink.read_shard(&job_id, "shard-0.ndjson").is_none());
        assert!(sink.read_shard(&job_id, "shard-99.ndjson").is_none());
        assert!(matches!(
            controller.get_status("t1", &job_id),
            Some(JobStatus::Failed { .. })
        ));
    }

    /// A runner that streams `rows` rows for every view except the one named
    /// `failing`, whose stream yields `rows` rows and then a backend error.
    struct FailsOneViewRunner {
        failing: &'static str,
        rows: usize,
    }

    #[async_trait]
    impl SofRunner for FailsOneViewRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let fails = view_definition["name"].as_str() == Some(self.failing);
            let ok_rows = (0..self.rows).map(|i| Ok(serde_json::json!({"id": format!("p{i}")})));
            let tail = fails.then(|| {
                Err(SofError::Backend(
                    "canceling statement due to statement timeout".to_string(),
                ))
            });
            Ok(Box::pin(futures::stream::iter(ok_rows.chain(tail))))
        }

        fn runner_name(&self) -> &'static str {
            "fails-one-view-test-runner"
        }
    }

    /// #1752: an export fails as a whole when one of several subjects fails.
    /// Subject `a` finishes and writes its shards, subject `b` fails halfway
    /// through its stream, and the job ends `Failed` naming `b` with every
    /// shard of the job, `a`'s included, deleted. A per-subject partial
    /// success would need a new terminal state and a manifest error list, so
    /// this pins the fail-fast behaviour until that is built on purpose.
    #[tokio::test]
    async fn a_failing_subject_fails_the_whole_job_and_deletes_earlier_subjects_shards() {
        let sink = ScriptedSink::new();
        let controller = InMemoryController::with_shard_rows(
            Arc::new(FailsOneViewRunner {
                failing: "b",
                rows: 4,
            }),
            sink.clone(),
            None,
            Some(2),
        );

        let job_id = controller
            .submit(view_task(&["a", "b", "c"]))
            .expect("job accepted");

        match terminal_status(&controller, &job_id).await {
            JobStatus::Failed {
                message,
                status,
                subject,
                ..
            } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, server_fault_message(&job_id));
                assert_eq!(subject.as_deref(), Some("b"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // The worker deletes after it sets the status.
        wait_until_idle(&controller, DEFAULT_MAX_CONCURRENCY).await;

        // `a` wrote two shards of two rows, `b` wrote two more before its
        // stream failed, and `c` never started.
        assert_eq!(sink.writes(), 4, "a and b wrote shards, c never started");
        assert!(sink.deletes.load(Ordering::SeqCst) >= 1);
        for k in 0..4 {
            assert!(
                sink.read_shard(&job_id, &format!("shard-{k}.ndjson"))
                    .is_none(),
                "shard-{k} of the failed job must be deleted"
            );
        }
        assert!(matches!(
            controller.get_status("t1", &job_id),
            Some(JobStatus::Failed { .. })
        ));
    }

    /// A runner whose start never completes, like one listing every key of a
    /// large type before its first row.
    struct NeverStarts;

    #[async_trait]
    impl SofRunner for NeverStarts {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            std::future::pending().await
        }

        fn runner_name(&self) -> &'static str {
            "never-starts"
        }
    }

    /// A runner that starts but never yields a row, like a view that filters
    /// out every resource of a large type.
    struct QuietRows;

    #[async_trait]
    impl SofRunner for QuietRows {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: serde_json::Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            Ok(Box::pin(futures::stream::pending()))
        }

        fn runner_name(&self) -> &'static str {
            "quiet-rows"
        }
    }

    fn running(jid: &str) -> Arc<DashMap<String, JobStatus>> {
        let jobs = Arc::new(DashMap::new());
        jobs.insert(
            jid.to_string(),
            JobStatus::Running {
                subjects_done: 0,
                subjects_total: 1,
                current_subject: None,
                submitted_at: Utc::now(),
            },
        );
        jobs
    }

    /// #1823: a cancel while the runner is still starting stops it within a
    /// poll, instead of waiting for a first row that may be minutes away.
    #[tokio::test]
    async fn a_cancel_while_the_runner_is_starting_stops_it() {
        let jobs = running("j");
        let runner = StopWhenNotRunning {
            inner: Arc::new(NeverStarts),
            jobs: Arc::clone(&jobs),
            jid: "j".to_string(),
        };
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            jobs.remove("j");
        };
        let (started, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                runner.run_view(&tenant, serde_json::json!({}), ViewFilters::default()),
                cancel
            )
        })
        .await
        .expect("the start is dropped soon after the cancel");
        assert!(matches!(started, Err(SofError::Cancelled)));
    }

    /// #1823: a row stream that yields nothing still ends, with `Cancelled`,
    /// soon after the job is cancelled.
    #[tokio::test]
    async fn a_quiet_row_stream_ends_cancelled_after_a_cancel() {
        let jobs = running("j");
        let runner = StopWhenNotRunning {
            inner: Arc::new(QuietRows),
            jobs: Arc::clone(&jobs),
            jid: "j".to_string(),
        };
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let mut rows = runner
            .run_view(&tenant, serde_json::json!({}), ViewFilters::default())
            .await
            .expect("started");
        jobs.remove("j");
        let first = tokio::time::timeout(Duration::from_secs(5), rows.next())
            .await
            .expect("the stream ends soon after the cancel");
        assert!(matches!(first, Some(Err(SofError::Cancelled))));
        assert!(rows.next().await.is_none());
    }
}
