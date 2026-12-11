//! `ExportJobController` trait and associated types.

use std::sync::{Arc, RwLock, Weak};

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use helios_persistence::core::sof_runner::ViewFilters;
use helios_persistence::tenant::TenantContext;
use serde_json::Value;
use thiserror::Error;

/// Opaque identifier for an export job.
pub type JobId = String;

/// A single named ViewDefinition to be run as part of an export job.
///
/// `$sql-export` accepts `subject` 1..*, each with an optional `name` plus one
/// of `subjectCanonical`, `subjectReference` or `subjectResource`. The kick-off
/// handler resolves the subject and packages each view here.
#[derive(Debug, Clone)]
pub struct NamedView {
    /// `subject.name` from the spec — drives `output.name` in the manifest.
    pub name: String,
    /// The resolved ViewDefinition JSON.
    pub view: Value,
}

/// A single named SQL query to be run as part of a `$sql-export` job.
///
/// The kickoff handler resolves the Library's full dependency graph (Phase 1
/// of the two-phase resolver in `crate::handlers::sof::graph` — every
/// ViewDefinition and SQLView Library it reaches, at any depth), validates
/// the SQL, and binds `Library.parameter` values before submitting, so the
/// background job only materializes the plan (Phase 2) and executes.
#[derive(Debug, Clone)]
pub struct NamedSqlQuery {
    /// `subject.name` from the spec — drives `output.name` in the manifest.
    pub name: String,
    /// The validated (SELECT-only) SQL text from the Library.
    pub sql: String,
    /// The subject's fully-resolved dependency graph, ready for Phase 2
    /// materialization. Not part of the crate's public API — the plan
    /// structure is an internal contract between the kickoff handler and the
    /// background export worker.
    pub(crate) plan: crate::handlers::sof::graph::GraphPlan,
    /// Bound `Library.parameter` values for the SQL's `:name` placeholders.
    pub bindings: Vec<helios_sof::sqlquery::BoundParam>,
}

/// Execution caps for SQL query export work. Mirrors the `$sql-run`
/// server configuration so exports and synchronous runs enforce the same
/// resource limits.
#[derive(Debug, Clone, Copy, Default)]
pub struct SqlExportLimits {
    /// Maximum rows materialized per depends-on ViewDefinition.
    pub max_source_rows_per_vd: usize,
    /// Maximum rows returned by the user SQL.
    pub max_rows: usize,
    /// SQL execution timeout in seconds.
    pub timeout_secs: u64,
}

/// The work an export job performs.
///
/// `$sql-export` takes a repeating `subject` parameter carrying "any mixture of
/// ViewDefinitions, SQLQuery Libraries and SQLView Libraries", so one job holds
/// both kinds rather than one kind per job. That mixture is the point of the
/// operation: every subject is computed against a single snapshot of the data,
/// so a view output and a query output can be joined on a shared key without a
/// skew window — which two separate jobs, seeing the data at two different
/// moments, cannot offer.
#[derive(Debug, Clone, Default)]
pub struct ExportWork {
    /// ViewDefinition subjects. Each produces one output entry in the manifest.
    pub views: Vec<NamedView>,
    /// SQLQuery / SQLView Library subjects. Each produces one output entry.
    pub queries: Vec<NamedSqlQuery>,
    /// Execution caps shared by every query in the job. Ignored when
    /// [`queries`](Self::queries) is empty.
    pub limits: SqlExportLimits,
}

impl ExportWork {
    /// Total number of subjects, which is also the number of `output` entries
    /// the manifest will carry.
    pub fn subject_count(&self) -> usize {
        self.views.len() + self.queries.len()
    }

    /// Whether the job names no subjects at all. `subject` is `1..*`, so a
    /// request that produces this is rejected with `400 Bad Request`.
    pub fn is_empty(&self) -> bool {
        self.subject_count() == 0
    }
}

/// Input task for a new export job.
#[derive(Debug, Clone)]
pub struct ExportTask {
    /// The subjects to compute, in any mixture of views and queries.
    pub work: ExportWork,
    /// Tenant that owns this export.
    pub tenant: TenantContext,
    /// Row filters (limit, patient, etc.). For SQL query work these apply to
    /// the materialized table sources.
    pub filters: ViewFilters,
    /// Output format: `"ndjson"`, `"csv"`, `"json"`, `"parquet"`, or `"fhir"`.
    pub format: String,
    /// Whether to include a CSV header row (CSV format only).
    pub header: bool,
    /// Optional client-supplied tracking identifier echoed back in the manifest.
    pub client_tracking_id: Option<String>,
    /// Subject of the principal that started the job; `None` with auth off.
    /// The status, result, download and cancel routes admit this subject.
    pub owner_subject: Option<String>,
}

/// A single output file produced by an export job.
#[derive(Debug, Clone)]
pub struct CompletedFile {
    /// Logical view name this file belongs to (matches `view.name`).
    pub view_name: String,
    /// The shard's stable filename within the job (e.g. `shard-0.ndjson`).
    ///
    /// The public download URL is *not* stored here: it is resolved on demand
    /// via [`ExportSink::download_url`](super::sink::ExportSink::download_url)
    /// each time the manifest is rendered. This matters for S3-backed exports,
    /// whose pre-signed URLs would otherwise expire relative to a single
    /// write-time signing instead of each poll.
    pub filename: String,
    /// Number of data rows written.
    pub row_count: usize,
}

/// Current status of an export job.
#[derive(Debug, Clone)]
pub enum JobStatus {
    /// Job is still running.
    Running {
        /// Number of subjects that have finished completely (all their
        /// shards written). `0 ≤ subjects_done ≤ subjects_total`.
        subjects_done: u32,
        /// Total number of subjects in the job (`ExportWork::subject_count`).
        subjects_total: u32,
        /// Output name of the subject currently being written, or `None`
        /// when no subject is in flight (before the first one starts, or
        /// after the last one finishes). See [`JobStatus::percent`] for the
        /// single place the completion percentage is derived from these
        /// counts — this variant deliberately does not also store a
        /// percentage, so the two can never disagree (#853).
        current_subject: Option<String>,
        /// Time the job was submitted.
        submitted_at: DateTime<Utc>,
    },
    /// Job finished successfully.
    Completed {
        /// Output files produced by the job.
        files: Vec<CompletedFile>,
        /// Time the job was submitted.
        submitted_at: DateTime<Utc>,
        /// Time the job finished.
        completed_at: DateTime<Utc>,
        /// Output format echoed in the completion manifest (e.g. `"ndjson"`).
        format: String,
        /// Client-supplied tracking id, echoed back to the caller if present.
        client_tracking_id: Option<String>,
    },
    /// Job failed with an error.
    Failed {
        /// The message the result endpoint returns: the specific wording only
        /// when `status` is a 4xx (the request's own failure). For a `503` (the
        /// store was unavailable) it is fixed wording that names the subject
        /// and tells the client to submit the export again, and for a server
        /// fault a generic message that names the job. Neither carries the
        /// underlying error's text, which is logged instead (#1703, #2048).
        message: String,
        /// What the result endpoint answers: the 4xx `$sql-run` gives the
        /// same failure when it is the request's own (a documented limit, a
        /// subject the runner refuses), `503` when the store was unavailable
        /// (#2048), `500` for a fault of the server. A `503` here is terminal
        /// for this job, unlike a `503` on a status poll: the result URL keeps
        /// answering it (and sends no `Retry-After`), and the stored `message`
        /// tells the client to submit the export again.
        status: StatusCode,
        /// The `OperationOutcome.issue.code` that goes with `status`.
        code: &'static str,
        /// Output name of the subject the job was writing when it failed:
        /// the client's own `subject.name` (or the subject's own `name`, or
        /// the generated `output-N`). The result endpoint returns it as
        /// `OperationOutcome.issue[0].expression` even when `message` is the
        /// generic server-fault text (#1800). `None` when no subject was in
        /// flight.
        subject: Option<String>,
        /// Time the job was submitted.
        submitted_at: DateTime<Utc>,
        /// Time the worker recorded the failure. Captured once at the
        /// transition into `Failed` so successive polls of the result URL
        /// report a stable `exportEndTime` / `exportDuration`.
        failed_at: DateTime<Utc>,
    },
    /// Job was cancelled, or deleted via `DELETE` on the status URL. Carries
    /// the time of the transition so the cleanup reaper can age it out like the
    /// other terminal states.
    Cancelled {
        /// Time the job was cancelled / deleted.
        cancelled_at: DateTime<Utc>,
    },
}

impl JobStatus {
    /// Returns the time the job entered a terminal state (completed, failed, or
    /// cancelled), or `None` while it is still `Running`. The cleanup reaper
    /// uses this to decide when a finished job's output may be reclaimed.
    pub fn terminal_at(&self) -> Option<DateTime<Utc>> {
        match self {
            JobStatus::Running { .. } => None,
            JobStatus::Completed { completed_at, .. } => Some(*completed_at),
            JobStatus::Failed { failed_at, .. } => Some(*failed_at),
            JobStatus::Cancelled { cancelled_at } => Some(*cancelled_at),
        }
    }

    /// Returns the job's completion percentage while it is `Running`, or
    /// `None` for any other variant.
    ///
    /// This is the *only* place the percentage is computed
    /// (`subjects_done * 100 / subjects_total`, capped at 99): both the
    /// `X-Progress` header and the `subjectsDone`/`subjectsTotal` body
    /// parameters on a status poll read from this one method, so they can
    /// never disagree (#853). The 99 cap keeps a client from seeing "100%"
    /// before the completion manifest actually exists.
    pub fn percent(&self) -> Option<u8> {
        match self {
            JobStatus::Running {
                subjects_done,
                subjects_total,
                ..
            } => Some((((*subjects_done) * 100) / (*subjects_total).max(1)).min(99) as u8),
            _ => None,
        }
    }
}

/// Errors returned by export operations.
#[derive(Debug, Error)]
pub enum ExportError {
    /// The SofRunner returned an error.
    #[error("view runner error: {0}")]
    Runner(String),
    /// The ExportSink failed to write.
    #[error("sink write error: {0}")]
    Sink(String),
    /// Output serialization (NDJSON/CSV) failed.
    #[error("serialization error: {0}")]
    Serialization(String),
    /// The request's own fault — a documented limit (the query's time limit
    /// included: `504` / `timeout`) or a subject the runner refuses — with the
    /// status and issue code `$sql-run` answers it with.
    #[error("{message}")]
    Client {
        /// The HTTP status the result endpoint answers with.
        status: StatusCode,
        /// The `OperationOutcome.issue.code` that goes with `status`.
        code: &'static str,
        /// The wording `$sql-run` gives the same failure.
        message: String,
    },
    /// The store a subject reads from was unavailable (it could not be
    /// reached, was throttling, or could not read an object after retries).
    /// Transient rather than the request's fault: the result endpoint answers
    /// `503`, the status `$sql-run` gives the same failure (#2048). The text
    /// is the store's own, so it goes to the job log only: the stored wording
    /// is fixed, and since the job itself still fails for good it asks the
    /// client to submit the export again.
    #[error("{0}")]
    Unavailable(String),
}

/// The client text of a server-side export fault; the detail is logged.
pub const INTERNAL_EXPORT_TEXT: &str = "internal export error; the server log has the detail";

impl ExportError {
    /// The text an operator or client may see for this error outside the job
    /// result endpoint, such as the web UI's failed-purge banner (#3640). A
    /// [`ExportError::Client`] is about the request and keeps its message.
    /// Every other variant is a server-side fault whose text is the runner's,
    /// the sink's or the store's own, so it becomes [`INTERNAL_EXPORT_TEXT`].
    ///
    /// Nothing is logged here: the code that produced the error logs its
    /// detail.
    pub fn client_text(&self) -> String {
        match self {
            ExportError::Client { message, .. } => message.clone(),
            ExportError::Runner(_)
            | ExportError::Sink(_)
            | ExportError::Serialization(_)
            | ExportError::Unavailable(_) => INTERNAL_EXPORT_TEXT.to_string(),
        }
    }
}

/// Why a controller refused to accept an export job.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SubmitError {
    /// The task's tenant already has the controller's maximum number of jobs
    /// queued or running (`HFS_EXPORT_MAX_JOBS_PER_TENANT`).
    #[error(
        "this tenant already has {limit} export jobs queued or running, the most HFS_EXPORT_MAX_JOBS_PER_TENANT allows; a job cancelled while it is still queued keeps counting until its turn comes; retry once one of them has finished"
    )]
    TenantJobLimit {
        /// The per-tenant limit that was reached.
        limit: usize,
    },
    /// The task has no owning subject, and tasks without one already hold the
    /// controller's maximum number of jobs queued or running across all
    /// tenants (`HFS_EXPORT_MAX_JOBS_ANONYMOUS`).
    #[error(
        "requests without authentication already have {limit} export jobs queued or running across all tenants, the most HFS_EXPORT_MAX_JOBS_ANONYMOUS allows; retry once one of them has finished"
    )]
    AnonymousJobLimit {
        /// The server-wide limit that was reached.
        limit: usize,
    },
}

/// Trait for managing async export jobs.
///
/// All methods are synchronous (no `async`) because the controller uses internal
/// locking (DashMap) for shared state.  The actual work is spawned via
/// `tokio::spawn` inside `submit()`.
///
/// Status/cancel/download methods all require the caller's `tenant_id`.
/// Implementations MUST return `None` / `false` when the supplied `tenant_id`
/// does not match the tenant that submitted the job, so that one tenant
/// cannot poll, cancel, or read another tenant's exports by guessing a
/// job ID. The handler maps `None`/`false` to `404 Not Found` rather than
/// `403 Forbidden` to avoid leaking the existence of cross-tenant jobs.
pub trait ExportJobController: Send + Sync + 'static {
    /// Submits a new export job and returns its [`JobId`].
    ///
    /// The job begins running immediately in the background. The tenant
    /// is taken from `task.tenant` and recorded so subsequent accessor
    /// calls can be tenant-checked.
    ///
    /// Refuses the job with [`SubmitError::TenantJobLimit`] when the task's
    /// tenant already has the controller's maximum number of jobs queued or
    /// running, and with [`SubmitError::AnonymousJobLimit`] when the task has
    /// no owning subject and such tasks already hold the controller's maximum
    /// across all tenants.
    fn submit(&self, task: ExportTask) -> Result<JobId, SubmitError>;

    /// Returns the current [`JobStatus`] for the given job, or `None` if
    /// the job ID is unknown OR if `tenant_id` does not match the tenant
    /// that submitted the job.
    fn get_status(&self, tenant_id: &str, job_id: &str) -> Option<JobStatus>;

    /// The subject that started `job_id` in `tenant_id`, if the job recorded
    /// one. `None` for an unknown job, another tenant's job, or a job started
    /// with auth off; only a wildcard reader may reach such a job when auth is
    /// on.
    fn owner_subject(&self, tenant_id: &str, job_id: &str) -> Option<String> {
        let _ = (tenant_id, job_id);
        None
    }

    /// The resource types the subjects of `job_id` in `tenant_id` read, if
    /// the job recorded them. `None` for an unknown job, another tenant's
    /// job, or a job completed before the types were recorded; with auth on,
    /// only a wildcard reader may read the output of such a job.
    fn read_types(&self, tenant_id: &str, job_id: &str) -> Option<Vec<String>> {
        let _ = (tenant_id, job_id);
        None
    }

    /// Requests cancellation of the given job.
    ///
    /// Returns `true` if the job was found (and cancelled / already done),
    /// `false` if the job ID was not found OR if `tenant_id` does not match
    /// the tenant that submitted the job.
    fn cancel(&self, tenant_id: &str, job_id: &str) -> bool;

    /// Removes every job of `tenant_id` (tenant purge): a job still queued or
    /// running is cancelled, each job's output is deleted from the sink, and
    /// its bookkeeping is dropped, so status, result and download answer
    /// `404` for it afterwards.
    ///
    /// Every job is attempted and the first sink failure is returned. A job
    /// whose output could not be deleted stays known to the controller, but
    /// unreachable to clients, so a repeated call retries it. A tenant with no
    /// jobs is `Ok`.
    ///
    /// The default does nothing, for controllers that keep no per-tenant
    /// output.
    fn purge_tenant(&self, tenant_id: &str) -> Result<(), ExportError> {
        let _ = tenant_id;
        Ok(())
    }

    /// Reads raw bytes for a shard file produced by a completed job.
    ///
    /// Used by the download handler to serve the file contents.
    /// Returns `None` if the job or shard does not exist OR if `tenant_id`
    /// does not match the tenant that submitted the job.
    fn read_shard(&self, tenant_id: &str, job_id: &str, filename: &str) -> Option<Vec<u8>>;

    /// Resolves a completed shard's [`CompletedFile::filename`] to a public
    /// download URL, freshly each call.
    ///
    /// Called while rendering the completion manifest so every status poll
    /// hands out a URL with a full validity window — for S3-backed exports this
    /// re-signs the GET URL on each poll rather than reusing one signed at write
    /// time. For server-routed sinks (filesystem / in-memory) the URL is stable.
    ///
    /// Returns `None` if `tenant_id` does not match the submitting tenant, or if
    /// the sink fails to produce a URL (e.g. an S3 pre-signing error).
    fn download_url(
        &self,
        tenant_id: &str,
        public_base_url: &str,
        job_id: &str,
        filename: &str,
    ) -> Option<String>;
}

/// The export controllers a tenant purge started outside the REST handlers
/// must empty. Held weakly: a controller lives as long as the app that built
/// it.
static TENANT_PURGE_CONTROLLERS: RwLock<Vec<Weak<dyn ExportJobController>>> =
    RwLock::new(Vec::new());

/// Registers `controller` so [`purge_tenant_export_jobs`] reaches it.
///
/// Process-wide. The app builder calls this for the controller it wires into
/// the REST state, which lets a purge path that holds no REST state (the web
/// UI's Tenants page) remove the tenant's export jobs as well.
pub fn register_tenant_purge_controller(controller: &Arc<dyn ExportJobController>) {
    let mut controllers = match TENANT_PURGE_CONTROLLERS.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    controllers.retain(|known| known.strong_count() > 0);
    controllers.push(Arc::downgrade(controller));
}

/// Runs [`ExportJobController::purge_tenant`] on every registered controller
/// that is still alive. Every controller is attempted; the first error is
/// returned.
pub fn purge_tenant_export_jobs(tenant_id: &str) -> Result<(), ExportError> {
    let controllers: Vec<Arc<dyn ExportJobController>> = {
        let guard = match TENANT_PURGE_CONTROLLERS.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.iter().filter_map(Weak::upgrade).collect()
    };
    let mut first_error = None;
    for controller in controllers {
        if let Err(e) = controller.purge_tenant(tenant_id) {
            first_error.get_or_insert(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_text_withholds_every_server_side_fault() {
        let detail = "failed to delete job dir: /var/lib/hfs/exports/job-1: Permission denied";
        for error in [
            ExportError::Runner(detail.to_string()),
            ExportError::Sink(detail.to_string()),
            ExportError::Serialization(detail.to_string()),
            ExportError::Unavailable(detail.to_string()),
        ] {
            assert!(
                error.to_string().contains(detail),
                "the test must start from an error that carries the detail: {error}"
            );
            assert_eq!(error.client_text(), INTERNAL_EXPORT_TEXT, "{error:?}");
        }
    }

    #[test]
    fn client_text_keeps_the_message_of_a_client_error() {
        let error = ExportError::Client {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: "processing",
            message: "row limit exceeded".to_string(),
        };
        assert_eq!(error.client_text(), "row limit exceeded");
    }
}
