//! A tenant purge removes the tenant's `$sql-export` /
//! `$viewdefinition-export` jobs and their output (#3177).
//!
//! Covers the controller's own `purge_tenant`, the process-wide registry a
//! purge path without REST state goes through, and
//! `DELETE /admin/tenants/{id}?purge=true`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use axum_test::TestServer;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::core::ResourceStorage;
use helios_persistence::core::sof_runner::{RowStream, SofError, SofRunner, ViewFilters};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use helios_rest::config::{MultitenancyConfig, TenantRoutingMode};
use helios_rest::export::controller::NamedView;
use helios_rest::export::{
    CompletedFile, ExportError, ExportJobController, ExportSink, ExportTask, ExportWork,
    FilesystemSink, INTERNAL_EXPORT_TEXT, InMemoryController, InMemorySink, JobStatus, SubmitError,
    purge_tenant_export_jobs, register_tenant_purge_controller,
};
use serde_json::{Value, json};

/// A runner whose every view yields one row.
struct OneRowRunner;

#[async_trait::async_trait]
impl SofRunner for OneRowRunner {
    async fn run_view(
        &self,
        _tenant: &TenantContext,
        _view_definition: Value,
        _filters: ViewFilters,
    ) -> Result<RowStream, SofError> {
        let rows: Vec<Result<Value, SofError>> = vec![Ok(json!({ "id": "p1" }))];
        Ok(Box::pin(futures::stream::iter(rows)))
    }

    fn runner_name(&self) -> &'static str {
        "one-row-test-runner"
    }
}

/// A runner whose views never produce a row, so a job stays running for as
/// long as the test needs.
struct PendingRunner;

#[async_trait::async_trait]
impl SofRunner for PendingRunner {
    async fn run_view(
        &self,
        _tenant: &TenantContext,
        _view_definition: Value,
        _filters: ViewFilters,
    ) -> Result<RowStream, SofError> {
        std::future::pending().await
    }

    fn runner_name(&self) -> &'static str {
        "pending-test-runner"
    }
}

/// An in-memory sink whose `delete_job` fails while `fail_deletes` is set.
#[derive(Clone)]
struct FlakyDeleteSink {
    inner: InMemorySink,
    fail_deletes: Arc<AtomicBool>,
}

impl FlakyDeleteSink {
    fn new() -> Self {
        Self {
            inner: InMemorySink::new("http://localhost"),
            fail_deletes: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ExportSink for FlakyDeleteSink {
    fn write_shard(
        &self,
        job_id: &str,
        shard_index: usize,
        data: Vec<u8>,
        ext: &str,
    ) -> Result<String, ExportError> {
        self.inner.write_shard(job_id, shard_index, data, ext)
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
        if self.fail_deletes.load(Ordering::SeqCst) {
            return Err(ExportError::Sink("the sink is unavailable".to_string()));
        }
        self.inner.delete_job(job_id)
    }
}

/// An ndjson export of one Patient view for `tenant`.
fn view_task(tenant: &str) -> ExportTask {
    ExportTask {
        work: ExportWork {
            views: vec![NamedView {
                name: "patients".to_string(),
                view: json!({
                    "resourceType": "ViewDefinition",
                    "name": "patients",
                    "resource": "Patient",
                    "status": "active",
                    "select": [{"column": [{"name": "id", "path": "id"}]}]
                }),
            }],
            ..Default::default()
        },
        tenant: TenantContext::new(TenantId::new(tenant), TenantPermissions::full_access()),
        filters: ViewFilters::default(),
        format: "ndjson".to_string(),
        header: true,
        client_tracking_id: None,
        owner_subject: None,
    }
}

/// Submits an export for `tenant` and waits for it to complete.
async fn completed_job(
    controller: &dyn ExportJobController,
    tenant: &str,
) -> (String, Vec<CompletedFile>) {
    let job_id = controller.submit(view_task(tenant)).expect("submit");
    for _ in 0..200 {
        match controller.get_status(tenant, &job_id) {
            Some(JobStatus::Completed { files, .. }) => return (job_id, files),
            Some(JobStatus::Running { .. }) => {}
            other => panic!("export job did not complete: {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("export job {job_id} did not complete in time");
}

fn test_config() -> ServerConfig {
    ServerConfig {
        multitenancy: MultitenancyConfig {
            routing_mode: TenantRoutingMode::HeaderOnly,
            ..Default::default()
        },
        base_url: "http://localhost:8080".to_string(),
        default_tenant: "default-tenant".to_string(),
        seed_conformance: false,
        ..ServerConfig::for_testing()
    }
}

#[tokio::test]
async fn purge_tenant_deletes_completed_output_and_bookkeeping() {
    let root = tempfile::tempdir().expect("tempdir");
    let sink = FilesystemSink::new(root.path(), "http://localhost");
    let controller = InMemoryController::new(Arc::new(OneRowRunner), sink, None);

    let (acme_job, acme_files) = completed_job(&controller, "acme").await;
    let (other_job, other_files) = completed_job(&controller, "other").await;
    assert!(root.path().join(&acme_job).exists());
    assert!(
        controller
            .read_shard("acme", &acme_job, &acme_files[0].filename)
            .is_some()
    );

    controller.purge_tenant("acme").expect("purge");

    assert!(
        !root.path().join(&acme_job).exists(),
        "the purged tenant's export files are still on disk"
    );
    assert!(controller.get_status("acme", &acme_job).is_none());
    assert!(
        controller
            .read_shard("acme", &acme_job, &acme_files[0].filename)
            .is_none()
    );
    assert!(
        controller
            .download_url(
                "acme",
                "http://localhost",
                &acme_job,
                &acme_files[0].filename
            )
            .is_none()
    );

    assert!(root.path().join(&other_job).exists());
    assert!(matches!(
        controller.get_status("other", &other_job),
        Some(JobStatus::Completed { .. })
    ));
    assert!(
        controller
            .read_shard("other", &other_job, &other_files[0].filename)
            .is_some()
    );

    // A restart must not bring the purged tenant's job back from its manifest.
    let restarted = InMemoryController::new(
        Arc::new(OneRowRunner),
        FilesystemSink::new(root.path(), "http://localhost"),
        None,
    );
    assert!(restarted.get_status("acme", &acme_job).is_none());
    assert!(restarted.get_status("other", &other_job).is_some());
}

#[tokio::test]
async fn purge_tenant_cancels_a_running_job_and_frees_its_place() {
    let controller = InMemoryController::new(
        Arc::new(PendingRunner),
        InMemorySink::new("http://localhost"),
        None,
    )
    .with_max_jobs_per_tenant(1);

    let job_id = controller.submit(view_task("acme")).expect("submit");
    assert!(matches!(
        controller.get_status("acme", &job_id),
        Some(JobStatus::Running { .. })
    ));
    assert!(matches!(
        controller.submit(view_task("acme")),
        Err(SubmitError::TenantJobLimit { .. })
    ));

    controller.purge_tenant("acme").expect("purge");
    assert!(controller.get_status("acme", &job_id).is_none());
    assert!(!controller.cancel("acme", &job_id));

    // The worker gives its place back once it has noticed it was stopped.
    let mut stopped = false;
    for _ in 0..200 {
        if controller.submit(view_task("acme")).is_ok() {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(stopped, "the purged tenant's running job never stopped");
}

#[tokio::test]
async fn purge_tenant_reports_a_failed_delete_and_a_retry_finishes_it() {
    let sink = FlakyDeleteSink::new();
    let controller = InMemoryController::new(Arc::new(OneRowRunner), sink.clone(), None);
    let (job_id, files) = completed_job(&controller, "acme").await;

    sink.fail_deletes.store(true, Ordering::SeqCst);
    assert!(controller.purge_tenant("acme").is_err());
    assert!(
        matches!(
            controller.get_status("acme", &job_id),
            Some(JobStatus::Cancelled { .. })
        ),
        "a job whose output could not be deleted must stop being served"
    );
    assert!(
        controller
            .read_shard("acme", &job_id, &files[0].filename)
            .is_none()
    );
    assert!(sink.inner.read_shard(&job_id, &files[0].filename).is_some());

    sink.fail_deletes.store(false, Ordering::SeqCst);
    controller.purge_tenant("acme").expect("retried purge");
    assert!(controller.get_status("acme", &job_id).is_none());
    assert!(sink.inner.read_shard(&job_id, &files[0].filename).is_none());
}

#[tokio::test]
async fn purge_tenant_with_no_jobs_is_ok() {
    let controller = InMemoryController::new(
        Arc::new(OneRowRunner),
        InMemorySink::new("http://localhost"),
        None,
    );
    controller.purge_tenant("nobody").expect("purge");
}

#[tokio::test]
async fn the_registry_reaches_a_registered_controller() {
    let tenant = "registry-purge-3177";
    let controller: Arc<dyn ExportJobController> = Arc::new(InMemoryController::new(
        Arc::new(OneRowRunner),
        InMemorySink::new("http://localhost"),
        None,
    ));
    register_tenant_purge_controller(&controller);
    let (job_id, _) = completed_job(controller.as_ref(), tenant).await;

    purge_tenant_export_jobs(tenant).expect("purge");
    assert!(controller.get_status(tenant, &job_id).is_none());
}

/// The web UI's purge hook shows `client_text()` of this error in the
/// failed-purge banner (#3640).
#[tokio::test]
async fn a_failed_registry_purge_has_a_fixed_client_text() {
    let tenant = "registry-purge-3640";
    let sink = FlakyDeleteSink::new();
    let controller: Arc<dyn ExportJobController> = Arc::new(InMemoryController::new(
        Arc::new(OneRowRunner),
        sink.clone(),
        None,
    ));
    register_tenant_purge_controller(&controller);
    completed_job(controller.as_ref(), tenant).await;

    sink.fail_deletes.store(true, Ordering::SeqCst);
    let error = purge_tenant_export_jobs(tenant).expect_err("the delete fails");
    assert!(error.to_string().contains("the sink is unavailable"));
    assert_eq!(error.client_text(), INTERNAL_EXPORT_TEXT);
}

#[tokio::test]
async fn admin_delete_with_purge_removes_the_tenants_export_jobs() {
    let backend = SqliteBackend::in_memory().expect("backend");
    backend.init_schema().expect("schema");
    let backend = Arc::new(backend);
    let sink = InMemorySink::new("http://localhost");
    let controller = Arc::new(InMemoryController::new(
        Arc::new(OneRowRunner),
        sink.clone(),
        None,
    ));
    let state = helios_rest::AppState::new(Arc::clone(&backend), test_config())
        .with_export_controller(controller.clone() as Arc<dyn ExportJobController>);
    let server =
        TestServer::new(helios_rest::routing::admin_tenants::routes(state)).expect("test server");
    server
        .post("/admin/tenants")
        .json(&json!({ "id": "acme" }))
        .await
        .assert_status(StatusCode::CREATED);

    let (acme_job, acme_files) = completed_job(controller.as_ref(), "acme").await;
    let (other_job, _) = completed_job(controller.as_ref(), "other").await;

    // Deregistering alone keeps the export jobs.
    server
        .delete("/admin/tenants/acme")
        .await
        .assert_status(StatusCode::OK);
    assert!(controller.get_status("acme", &acme_job).is_some());

    server
        .delete("/admin/tenants/acme?purge=true")
        .await
        .assert_status(StatusCode::OK);
    assert!(controller.get_status("acme", &acme_job).is_none());
    assert!(
        sink.read_shard(&acme_job, &acme_files[0].filename)
            .is_none(),
        "the purged tenant's export output is still in the sink"
    );
    assert!(controller.get_status("other", &other_job).is_some());
}

#[tokio::test]
async fn admin_purge_fails_before_the_data_when_export_output_cannot_be_deleted() {
    let backend = SqliteBackend::in_memory().expect("backend");
    backend.init_schema().expect("schema");
    let backend = Arc::new(backend);
    let sink = FlakyDeleteSink::new();
    let controller = Arc::new(InMemoryController::new(
        Arc::new(OneRowRunner),
        sink.clone(),
        None,
    ));
    let state = helios_rest::AppState::new(Arc::clone(&backend), test_config())
        .with_export_controller(controller.clone() as Arc<dyn ExportJobController>);
    let server =
        TestServer::new(helios_rest::routing::admin_tenants::routes(state)).expect("test server");
    server
        .post("/admin/tenants")
        .json(&json!({ "id": "acme" }))
        .await
        .assert_status(StatusCode::CREATED);

    let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
    backend
        .create(
            &acme,
            "Patient",
            json!({ "resourceType": "Patient" }),
            helios_fhir::FhirVersion::default(),
        )
        .await
        .expect("seed");
    let (job_id, _) = completed_job(controller.as_ref(), "acme").await;

    sink.fail_deletes.store(true, Ordering::SeqCst);
    server
        .delete("/admin/tenants/acme?purge=true")
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        backend.tenant_has_resources(&acme).await.expect("probe"),
        "the data was purged although the export output was not deleted"
    );

    sink.fail_deletes.store(false, Ordering::SeqCst);
    server
        .delete("/admin/tenants/acme?purge=true")
        .await
        .assert_status(StatusCode::OK);
    assert!(!backend.tenant_has_resources(&acme).await.expect("probe"));
    assert!(controller.get_status("acme", &job_id).is_none());
}
