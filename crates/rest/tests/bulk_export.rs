//! Integration tests for the FHIR Bulk Data Export (`$export`) endpoints.
//!
//! Exercises the kick-off → poll → manifest → download → delete lifecycle for
//! all three export levels, plus parameter validation, the `ExportStatus` →
//! HTTP mapping, and the unsupported-parameter behavior.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::middleware::Next;
use axum_test::TestServer;
use chrono::Utc;
use helios_auth::{Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::local_fs::LocalFsOutputStore;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::{
    BulkExportJobStore, BulkExportStorage, DefaultExportWorker, ExportClaimStrategy,
    ExportOutputStore, ExportWorkerStorage, ResourceStorage, WorkerId,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use helios_rest::bulk_export_auth::BearerScopeAuth;
use helios_rest::config::{MultitenancyConfig, TenantRoutingMode};
use serde_json::{Value, json};

/// Builds a test server with the bulk-export subsystem wired in, plus the
/// SQLite backend and the local-FS output store (for driving a worker).
async fn create_bulk_export_server() -> (
    TestServer,
    Arc<SqliteBackend>,
    Arc<LocalFsOutputStore>,
    tempfile::TempDir,
) {
    create_bulk_export_server_with(
        TenantRoutingMode::HeaderOnly,
        "http://localhost:8080",
        "test-tenant",
        None,
    )
    .await
}

async fn create_bulk_export_server_with(
    routing_mode: TenantRoutingMode,
    base_url: &str,
    default_tenant: &str,
    principal_tenant: Option<&str>,
) -> (
    TestServer,
    Arc<SqliteBackend>,
    Arc<LocalFsOutputStore>,
    tempfile::TempDir,
) {
    create_bulk_export_server_wrapping(
        routing_mode,
        base_url,
        default_tenant,
        principal_tenant,
        |output| output,
    )
    .await
}

/// Like [`create_bulk_export_server_with`], but the handlers see the local-FS
/// output store through `wrap`, so a test can make the store misbehave while
/// the returned `Arc<LocalFsOutputStore>` still drives a real worker.
async fn create_bulk_export_server_wrapping(
    routing_mode: TenantRoutingMode,
    base_url: &str,
    default_tenant: &str,
    principal_tenant: Option<&str>,
    wrap: impl FnOnce(Arc<dyn ExportOutputStore>) -> Arc<dyn ExportOutputStore>,
) -> (
    TestServer,
    Arc<SqliteBackend>,
    Arc<LocalFsOutputStore>,
    tempfile::TempDir,
) {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"));

    let backend_config = SqliteBackendConfig {
        data_dir: Some(data_dir),
        ..Default::default()
    };
    let backend = Arc::new(
        SqliteBackend::with_config(":memory:", backend_config).expect("create SQLite backend"),
    );
    backend.init_schema().expect("init schema");

    let tmp = tempfile::tempdir().expect("tempdir");
    let output = Arc::new(LocalFsOutputStore::new(
        tmp.path(),
        "https://wrong-internal.example",
    ));
    let file_auth = Arc::new(BearerScopeAuth);

    let config = ServerConfig {
        multitenancy: MultitenancyConfig {
            routing_mode,
            strict_validation: principal_tenant.is_some(),
            ..Default::default()
        },
        base_url: base_url.to_string(),
        default_tenant: default_tenant.to_string(),
        ..ServerConfig::for_testing()
    };

    let state = helios_rest::AppState::new(Arc::clone(&backend), config).with_bulk_export(
        backend.clone() as Arc<dyn BulkExportJobStore>,
        wrap(output.clone() as Arc<dyn ExportOutputStore>),
        file_auth,
    );
    let app = helios_rest::routing::fhir_routes::create_routes(state);
    let app = if let Some(tenant_id) = principal_tenant {
        let principal = Principal {
            subject: "bulk-export-client".to_string(),
            issuer: "https://issuer.example".to_string(),
            tenant_id: Some(tenant_id.to_string()),
            scopes: ScopeSet::parse("system/Patient.rs"),
            jti: None,
            expires_at: Utc::now() + chrono::Duration::hours(1),
            custom_claims: serde_json::Map::new(),
            ..Default::default()
        };
        app.layer(axum::middleware::from_fn(
            move |mut request: axum::extract::Request, next: Next| {
                let principal = principal.clone();
                async move {
                    request.extensions_mut().insert(principal);
                    next.run(request).await
                }
            },
        ))
    } else {
        app
    };
    let server = TestServer::new(app).expect("create test server");

    (server, backend, output, tmp)
}

fn test_tenant() -> TenantContext {
    TenantContext::new(
        TenantId::new("test-tenant"),
        TenantPermissions::full_access(),
    )
}

/// Claim cap for tests that are not exercising the cap itself.
const TEST_MAX_ATTEMPTS: u32 = 3;

/// Drains all currently-claimable export jobs by running a worker synchronously.
async fn drain_workers(backend: &Arc<SqliteBackend>, output: &Arc<LocalFsOutputStore>) {
    let worker_id = WorkerId::new("test-worker");
    let worker = DefaultExportWorker::new(
        backend.clone(),
        backend.clone(),
        output.clone(),
        worker_id.clone(),
    );
    while let Some(lease) = backend
        .claim_next(&worker_id, Duration::from_secs(60), TEST_MAX_ATTEMPTS)
        .await
        .expect("claim_next")
    {
        worker.run_job(lease).await.expect("run_job");
    }
}

/// Seeds N Patient resources.
async fn seed_patients(backend: &Arc<SqliteBackend>, n: usize) {
    seed_patients_for(backend, "test-tenant", n).await;
}

async fn seed_patients_for(backend: &Arc<SqliteBackend>, tenant_id: &str, n: usize) {
    let tenant = TenantContext::new(TenantId::new(tenant_id), TenantPermissions::full_access());
    for i in 0..n {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("p{i}")}),
                FhirVersion::default(),
            )
            .await
            .expect("seed patient");
    }
}

#[tokio::test]
async fn authenticated_path_tenant_and_public_prefix_flow_through_bulk_export_urls() {
    let (server, backend, output, _tmp) = create_bulk_export_server_with(
        TenantRoutingMode::UrlPath,
        "https://public.example/fhir/",
        "default",
        Some("acme"),
    )
    .await;
    seed_patients_for(&backend, "acme", 1).await;

    let kickoff = server
        .get("/acme/$export")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .await;
    assert_eq!(kickoff.status_code(), StatusCode::ACCEPTED);
    let status_url = kickoff
        .headers()
        .get("content-location")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(status_url.starts_with("https://public.example/fhir/acme/export-status/"));
    let status_path = status_url
        .strip_prefix("https://public.example/fhir")
        .unwrap();

    drain_workers(&backend, &output).await;
    let done = server.get(status_path).await;
    assert_eq!(done.status_code(), StatusCode::OK);
    let manifest: Value = done.json();
    assert_eq!(
        manifest["request"],
        "https://public.example/fhir/acme/$export?_type=Patient"
    );
    assert!(
        manifest["output"][0]["url"]
            .as_str()
            .unwrap()
            .starts_with("https://public.example/fhir/acme/export-file/")
    );
}

#[tokio::test]
async fn both_mode_header_tenant_can_follow_unprefixed_bulk_export_urls() {
    let public_base = "https://public.example/fhir";
    let (server, backend, output, _tmp) =
        create_bulk_export_server_with(TenantRoutingMode::Both, public_base, "default", None).await;
    seed_patients_for(&backend, "acme", 1).await;

    let kickoff = server
        .get("/$export")
        .add_header("x-tenant-id", "acme")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .await;
    assert_eq!(kickoff.status_code(), StatusCode::ACCEPTED);
    let status_url = kickoff
        .headers()
        .get("content-location")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(status_url.starts_with("https://public.example/fhir/export-status/"));
    assert!(!status_url.contains("/acme/"));
    let status_path = status_url.strip_prefix(public_base).unwrap();

    assert_eq!(
        server
            .get(status_path)
            .add_header("x-tenant-id", "acme")
            .await
            .status_code(),
        StatusCode::ACCEPTED
    );
    drain_workers(&backend, &output).await;

    let done = server
        .get(status_path)
        .add_header("x-tenant-id", "acme")
        .await;
    assert_eq!(done.status_code(), StatusCode::OK);
    let manifest: Value = done.json();
    assert_eq!(
        manifest["request"],
        "https://public.example/fhir/$export?_type=Patient"
    );
    let file_url = manifest["output"][0]["url"].as_str().unwrap();
    assert!(file_url.starts_with("https://public.example/fhir/export-file/"));
    let file_path = file_url.strip_prefix(public_base).unwrap();
    assert_eq!(
        server
            .get(file_path)
            .add_header("x-tenant-id", "acme")
            .await
            .status_code(),
        StatusCode::OK
    );

    // `both` still accepts the canonical URL-path form for the same job.
    assert_eq!(
        server
            .get(&format!("/acme{status_path}"))
            .await
            .status_code(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn test_system_export_full_lifecycle() {
    let (server, backend, output, tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 3).await;

    // Kick-off — requires Prefer: respond-async.
    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
    let status_url = resp
        .headers()
        .get("content-location")
        .expect("Content-Location header")
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();

    // Poll before the worker runs — still 202.
    let polling = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(polling.status_code(), StatusCode::ACCEPTED);
    assert!(polling.headers().get("retry-after").is_some());

    // Run the worker.
    drain_workers(&backend, &output).await;

    // Poll again — now 200 + manifest.
    let done = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(done.status_code(), StatusCode::OK);
    let manifest: Value = done.json();
    assert!(manifest["transactionTime"].is_string());
    assert_eq!(
        manifest["request"],
        "http://localhost:8080/$export?_type=Patient"
    );
    assert_eq!(manifest["requiresAccessToken"], true);
    let output_files = manifest["output"].as_array().expect("output array");
    let total: u64 = output_files
        .iter()
        .map(|f| f["count"].as_u64().unwrap_or(0))
        .sum();
    assert_eq!(total, 3);

    // Download the first output file.
    let file_url = output_files[0]["url"].as_str().unwrap();
    let file_path = file_url.strip_prefix("http://localhost:8080").unwrap();
    let download = server
        .get(file_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(download.status_code(), StatusCode::OK);
    assert_eq!(
        download.headers().get("content-type").unwrap(),
        "application/fhir+ndjson"
    );
    assert_eq!(download.text().lines().count(), 3);

    // Delete the job.
    let deleted = server
        .delete(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(deleted.status_code(), StatusCode::ACCEPTED);

    // Status URL is now gone.
    let gone = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(gone.status_code(), StatusCode::NOT_FOUND);

    // And so is the job's output directory: DELETE tears down the files, not
    // just the job row (#1272).
    let job_id = status_path.rsplit('/').next().unwrap();
    let job_dir = tmp.path().join("test-tenant").join(job_id);
    assert!(
        !job_dir.exists(),
        "job output directory {} survived DELETE",
        job_dir.display()
    );
}

/// Puts a kicked-off job in flight the way a worker would: claimed, marked
/// in progress, and with one finalized part recorded under the job. Returns
/// the job's output directory.
async fn put_job_in_flight_with_a_part(
    backend: &Arc<SqliteBackend>,
    output: &Arc<LocalFsOutputStore>,
    tmp: &tempfile::TempDir,
    status_path: &str,
) -> PathBuf {
    use helios_persistence::core::ExportPartKey;

    let tenant = test_tenant();
    let worker_id = WorkerId::new("t");
    let lease = backend
        .claim_next(&worker_id, Duration::from_secs(60), TEST_MAX_ATTEMPTS)
        .await
        .expect("claim_next")
        .expect("a job is claimable right after kick-off");
    backend
        .mark_export_in_progress(&tenant, &lease.job_id, &worker_id, lease.fencing_token)
        .await
        .expect("mark_export_in_progress");
    let key = ExportPartKey::output(
        "test-tenant",
        lease.job_id.clone(),
        "Patient",
        0,
        lease.fencing_token,
    );
    let mut writer = output.open_writer(&key).await.expect("open_writer");
    writer
        .write_line(r#"{"resourceType":"Patient","id":"p0"}"#)
        .await
        .expect("write_line");
    let part = output
        .finalize_part(&key, writer)
        .await
        .expect("finalize_part");
    backend
        .record_export_file(
            &tenant,
            &lease.job_id,
            &worker_id,
            lease.fencing_token,
            &part,
            "output",
        )
        .await
        .expect("record_export_file");

    let job_id = status_path.rsplit('/').next().unwrap();
    let job_dir = tmp.path().join("test-tenant").join(job_id);
    assert_eq!(
        job_dir.read_dir().expect("job directory").count(),
        1,
        "the in-flight job has one part on disk"
    );
    job_dir
}

async fn kick_off_system_export(server: &TestServer) -> String {
    let kickoff = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .await;
    assert_eq!(kickoff.status_code(), StatusCode::ACCEPTED);
    kickoff
        .headers()
        .get("content-location")
        .expect("Content-Location header")
        .to_str()
        .unwrap()
        .strip_prefix("http://localhost:8080")
        .unwrap()
        .to_string()
}

/// Cancelling an export that is in flight, with a part already on disk, is
/// the same teardown as deleting a finished one: `202`, the status URL is
/// gone, and so is the job's output directory (#1549).
#[tokio::test]
async fn test_cancel_of_a_running_export_answers_202_and_removes_its_outputs() {
    let (server, backend, output, tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 3).await;
    let status_path = kick_off_system_export(&server).await;
    let job_dir = put_job_in_flight_with_a_part(&backend, &output, &tmp, &status_path).await;

    let cancelled = server
        .delete(&status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(cancelled.status_code(), StatusCode::ACCEPTED);

    let gone = server
        .get(&status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(gone.status_code(), StatusCode::NOT_FOUND);
    assert!(
        !job_dir.exists(),
        "job output directory {} survived the cancel",
        job_dir.display()
    );
}

/// An output store whose first `delete_job_outputs` fails the way the local
/// filesystem does when a worker finalizes a part into the directory being
/// removed; every later call goes through to the real store.
struct FirstSweepFails {
    inner: Arc<dyn ExportOutputStore>,
    sweeps: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl ExportOutputStore for FirstSweepFails {
    async fn open_writer(
        &self,
        key: &helios_persistence::core::ExportPartKey,
    ) -> helios_persistence::error::StorageResult<helios_persistence::core::ExportPartWriter> {
        self.inner.open_writer(key).await
    }

    async fn finalize_part(
        &self,
        key: &helios_persistence::core::ExportPartKey,
        writer: helios_persistence::core::ExportPartWriter,
    ) -> helios_persistence::error::StorageResult<helios_persistence::core::FinalizedPart> {
        self.inner.finalize_part(key, writer).await
    }

    async fn download_url(
        &self,
        key: &helios_persistence::core::ExportPartKey,
        ttl: Duration,
    ) -> helios_persistence::error::StorageResult<helios_persistence::core::DownloadUrl> {
        self.inner.download_url(key, ttl).await
    }

    async fn open_reader(
        &self,
        key: &helios_persistence::core::ExportPartKey,
    ) -> helios_persistence::error::StorageResult<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>
    {
        self.inner.open_reader(key).await
    }

    async fn delete_job_outputs(
        &self,
        tenant: &TenantContext,
        job_id: &helios_persistence::core::ExportJobId,
    ) -> helios_persistence::error::StorageResult<()> {
        if self
            .sweeps
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            return Err(helios_persistence::error::StorageError::Backend(
                helios_persistence::error::BackendError::Internal {
                    backend_name: "local-fs".to_string(),
                    message: "remove_dir_all: Directory not empty (os error 39)".to_string(),
                    source: None,
                },
            ));
        }
        self.inner.delete_job_outputs(tenant, job_id).await
    }
}

/// The cancel race of #1549: the first output sweep fails because the worker
/// is still writing into the directory. The client still gets `202`, the job
/// row is deleted and the second sweep reclaims the outputs.
#[tokio::test]
async fn test_cancel_survives_a_first_sweep_lost_to_a_writing_worker() {
    let (server, backend, output, tmp) = create_bulk_export_server_wrapping(
        TenantRoutingMode::HeaderOnly,
        "http://localhost:8080",
        "test-tenant",
        None,
        |inner| {
            Arc::new(FirstSweepFails {
                inner,
                sweeps: std::sync::atomic::AtomicUsize::new(0),
            })
        },
    )
    .await;
    seed_patients(&backend, 3).await;
    let status_path = kick_off_system_export(&server).await;
    let job_dir = put_job_in_flight_with_a_part(&backend, &output, &tmp, &status_path).await;

    let cancelled = server
        .delete(&status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(
        cancelled.status_code(),
        StatusCode::ACCEPTED,
        "a sweep lost to a writing worker is not the client's problem: {}",
        cancelled.text()
    );

    let gone = server
        .get(&status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(gone.status_code(), StatusCode::NOT_FOUND);
    assert!(
        !job_dir.exists(),
        "the second sweep should have removed {}",
        job_dir.display()
    );
}

#[tokio::test]
async fn test_status_poll_reports_types_progress_while_in_flight() {
    let (server, backend, _output, _tmp) = create_bulk_export_server().await;
    let tenant = test_tenant();
    seed_patients(&backend, 1).await;
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "o1",
                "status": "final",
                "code": {"text": "test"},
            }),
            FhirVersion::default(),
        )
        .await
        .expect("seed observation");
    backend
        .create(
            &tenant,
            "Condition",
            json!({"resourceType": "Condition", "id": "c1"}),
            FhirVersion::default(),
        )
        .await
        .expect("seed condition");

    let kickoff = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient,Observation,Condition")
        .await;
    assert_eq!(kickoff.status_code(), StatusCode::ACCEPTED);
    let status_url = kickoff
        .headers()
        .get("content-location")
        .expect("Content-Location header")
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();
    let job_id = status_path.rsplit('/').next().unwrap().to_string();

    // Put the job in flight without running the real worker: claim it, mark
    // it in-progress, and record that one of the three types is done.
    let worker_id = WorkerId::new("t");
    let lease = backend
        .claim_next(&worker_id, Duration::from_secs(60), TEST_MAX_ATTEMPTS)
        .await
        .expect("claim_next")
        .expect("a job is claimable right after kick-off");
    backend
        .mark_export_in_progress(&tenant, &lease.job_id, &worker_id, lease.fencing_token)
        .await
        .expect("mark_export_in_progress");
    backend
        .set_export_current_type(
            &tenant,
            &lease.job_id,
            &worker_id,
            lease.fencing_token,
            Some("Observation"),
            1,
            3,
        )
        .await
        .expect("set_export_current_type");

    let polling = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(polling.status_code(), StatusCode::ACCEPTED);
    assert_eq!(
        polling
            .headers()
            .get("x-progress")
            .unwrap()
            .to_str()
            .unwrap(),
        "33%"
    );
    assert!(
        polling
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/fhir+json")
    );
    let body: Value = polling.json();
    assert_eq!(body["resourceType"], "Parameters");
    let params = body["parameter"].as_array().expect("parameter array");
    let find = |name: &str| params.iter().find(|p| p["name"] == name);
    assert_eq!(find("exportId").unwrap()["valueString"], job_id);
    assert_eq!(find("status").unwrap()["valueCode"], "in-progress");
    assert_eq!(find("typesTotal").unwrap()["valueInteger"], 3);
    assert_eq!(find("typesDone").unwrap()["valueInteger"], 1);
    assert_eq!(find("currentType").unwrap()["valueString"], "Observation");
}

#[tokio::test]
async fn test_status_poll_before_worker_starts_reports_zero_without_current_type() {
    let (server, backend, _output, _tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 1).await;

    let kickoff = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .await;
    assert_eq!(kickoff.status_code(), StatusCode::ACCEPTED);
    let status_url = kickoff
        .headers()
        .get("content-location")
        .expect("Content-Location header")
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();

    let polling = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(polling.status_code(), StatusCode::ACCEPTED);
    assert_eq!(
        polling
            .headers()
            .get("x-progress")
            .unwrap()
            .to_str()
            .unwrap(),
        "0%"
    );
    let body: Value = polling.json();
    let params = body["parameter"].as_array().expect("parameter array");
    let find = |name: &str| params.iter().find(|p| p["name"] == name);
    assert_eq!(find("typesTotal").unwrap()["valueInteger"], 0);
    assert_eq!(find("typesDone").unwrap()["valueInteger"], 0);
    assert!(find("currentType").is_none());
}

#[tokio::test]
async fn test_status_poll_percent_is_capped_at_99_while_running() {
    let (server, backend, _output, _tmp) = create_bulk_export_server().await;
    let tenant = test_tenant();
    seed_patients(&backend, 1).await;

    let kickoff = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .await;
    assert_eq!(kickoff.status_code(), StatusCode::ACCEPTED);
    let status_url = kickoff
        .headers()
        .get("content-location")
        .expect("Content-Location header")
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();

    let worker_id = WorkerId::new("t");
    let lease = backend
        .claim_next(&worker_id, Duration::from_secs(60), TEST_MAX_ATTEMPTS)
        .await
        .expect("claim_next")
        .expect("a job is claimable right after kick-off");
    backend
        .mark_export_in_progress(&tenant, &lease.job_id, &worker_id, lease.fencing_token)
        .await
        .expect("mark_export_in_progress");
    // Every type reported done, but the job has not yet transitioned to
    // `complete` — a real, if transitory, state while the worker finalizes
    // output files and the manifest.
    backend
        .set_export_current_type(
            &tenant,
            &lease.job_id,
            &worker_id,
            lease.fencing_token,
            Some("Patient"),
            3,
            3,
        )
        .await
        .expect("set_export_current_type");

    let polling = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(polling.status_code(), StatusCode::ACCEPTED);
    assert_eq!(
        polling
            .headers()
            .get("x-progress")
            .unwrap()
            .to_str()
            .unwrap(),
        "99%"
    );
}

#[tokio::test]
async fn test_patient_and_group_export_levels() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 2).await;

    // Patient-level kick-off.
    let resp = server
        .get("/Patient/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);

    // Group-level kick-off.
    let tenant = test_tenant();
    backend
        .create(
            &tenant,
            "Group",
            json!({"resourceType": "Group", "id": "g1", "member": []}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let resp = server
        .get("/Group/g1/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);

    drain_workers(&backend, &output).await;
}

#[tokio::test]
async fn test_group_export_missing_group_is_404_and_creates_no_job() {
    let (server, backend, _output, _tmp) = create_bulk_export_server().await;

    let resp = server
        .get("/Group/no-such-group/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .await;
    assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);

    let body: Value = resp.json();
    assert_eq!(body["issue"][0]["code"], "not-found");
    let diagnostics = body["issue"][0]["details"]["text"].as_str().unwrap();
    assert!(
        diagnostics.contains("no-such-group"),
        "diagnostics should mention the missing group id, got: {diagnostics}"
    );

    let tenant = test_tenant();
    assert_eq!(
        backend.count_active_exports(&tenant).await.unwrap(),
        0,
        "no job should have been created"
    );
    assert!(
        backend
            .list_exports(&tenant, true)
            .await
            .unwrap()
            .is_empty(),
        "no job should be listed for the tenant"
    );
}

#[tokio::test]
async fn test_group_export_deleted_group_is_404() {
    let (server, backend, _output, _tmp) = create_bulk_export_server().await;

    let tenant = test_tenant();
    backend
        .create(
            &tenant,
            "Group",
            json!({"resourceType": "Group", "id": "g-del", "member": []}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend.delete(&tenant, "Group", "g-del").await.unwrap();

    let resp = server
        .get("/Group/g-del/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .await;
    assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_failed_job_status_poll_returns_operation_outcome_with_diagnostics() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 2).await;

    let tenant = test_tenant();
    backend
        .create(
            &tenant,
            "Group",
            json!({
                "resourceType": "Group",
                "id": "g-gone",
                "member": [{"entity": {"reference": "Patient/p1"}}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Kick-off succeeds — the Group exists at this point.
    let resp = server
        .get("/Group/g-gone/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
    let status_url = resp
        .headers()
        .get("content-location")
        .expect("Content-Location header")
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url
        .strip_prefix("http://localhost:8080")
        .unwrap()
        .to_string();

    // The Group is removed after kick-off, so the worker fails the job when
    // it tries to resolve its members.
    backend.delete(&tenant, "Group", "g-gone").await.unwrap();

    // A local drain loop rather than the shared `drain_workers` helper, which
    // asserts every run succeeds — this job is expected to fail.
    let worker_id = WorkerId::new("test-worker-failing");
    let worker = DefaultExportWorker::new(
        backend.clone(),
        backend.clone(),
        output.clone(),
        worker_id.clone(),
    );
    while let Some(lease) = backend
        .claim_next(&worker_id, Duration::from_secs(60), TEST_MAX_ATTEMPTS)
        .await
        .expect("claim_next")
    {
        let _ = worker.run_job(lease).await;
    }

    let polled = server
        .get(&status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(polled.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        polled.headers().get("content-type").unwrap(),
        "application/fhir+json"
    );
    let body: Value = polled.json();
    assert_eq!(body["resourceType"], "OperationOutcome");
    assert_eq!(body["issue"][0]["severity"], "error");
    assert_eq!(body["issue"][0]["code"], "processing");
    let diagnostics = body["issue"][0]["diagnostics"].as_str().unwrap();
    assert!(
        diagnostics.contains("g-gone"),
        "diagnostics should mention the missing group id, got: {diagnostics}"
    );
    let lower = diagnostics.to_lowercase();
    assert!(!lower.contains("sqlite"), "got: {diagnostics}");
    assert!(!lower.contains("select"), "got: {diagnostics}");
    assert!(!lower.contains("table"), "got: {diagnostics}");
}

#[tokio::test]
async fn test_kickoff_requires_respond_async() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;
    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_unsupported_output_format_rejected() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;
    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_outputFormat", "text/csv")
        .await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_unsupported_param_strict_vs_lenient() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;

    // strict → 400
    let strict = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async, handling=strict")
        .add_query_param("includeAssociatedData", "LatestProvenanceResources")
        .await;
    assert_eq!(strict.status_code(), StatusCode::BAD_REQUEST);

    // no handling directive (lenient default) → accepted
    let lenient = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("includeAssociatedData", "LatestProvenanceResources")
        .await;
    assert_eq!(lenient.status_code(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn test_type_filter_validation() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;

    // _typeFilter whose resource type is not in _type → 400
    let mismatch = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .add_query_param("_typeFilter", "Observation?status=final")
        .await;
    assert_eq!(mismatch.status_code(), StatusCode::BAD_REQUEST);

    // _typeFilter carrying a result-control param → 400
    let bad_param = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Observation")
        .add_query_param("_typeFilter", "Observation?_sort=date")
        .await;
    assert_eq!(bad_param.status_code(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_type_filter_unknown_param_rejected() {
    let (server, backend, _output, _tmp) = create_bulk_export_server().await;

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .add_query_param("_typeFilter", "Patient?foo=bar")
        .await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
    let body: Value = resp.json();
    let text = body["issue"][0]["details"]["text"].as_str().unwrap();
    assert!(text.contains("foo"), "got: {text}");
    assert!(text.contains("_typeFilter"), "got: {text}");

    let tenant = test_tenant();
    assert_eq!(
        backend.count_active_exports(&tenant).await.unwrap(),
        0,
        "no job should be created when the type filter is rejected"
    );
}

#[tokio::test]
async fn test_type_filter_invalid_value_rejected() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;

    // `active` is a Patient token search parameter; `:exact` is only valid
    // for string parameters, so the builder rejects this combination.
    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .add_query_param("_typeFilter", "Patient?active:exact=true")
        .await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
    let body: Value = resp.json();
    let text = body["issue"][0]["details"]["text"].as_str().unwrap();
    assert!(text.contains("_typeFilter"), "got: {text}");
}

/// #1366: a `_typeFilter` is compiled by the version-aware query builder, so a
/// `:[type]` qualifier must name a resource type of the FHIR version searches
/// run in. (R4-only test build: a type that is none is what can be observed.)
#[tokio::test]
async fn test_type_filter_type_qualifier_is_validated() {
    let (server, backend, _output, _tmp) = create_bulk_export_server().await;
    let kickoff = |filter: &'static str| {
        server
            .get("/$export")
            .add_header("x-tenant-id", "test-tenant")
            .add_header("prefer", "respond-async")
            .add_query_param("_type", "Observation")
            .add_query_param("_typeFilter", filter)
    };

    let resp = kickoff("Observation?subject:Bogus=p1").await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
    let body: Value = resp.json();
    let text = body["issue"][0]["details"]["text"].as_str().unwrap();
    assert!(text.contains("_typeFilter"), "got: {text}");
    assert!(
        text.contains("neither a search modifier nor a resource type of FHIR R4"),
        "got: {text}"
    );
    assert_eq!(
        backend.count_active_exports(&test_tenant()).await.unwrap(),
        0,
        "no job should be created when the type filter is rejected"
    );

    // Only a multi-version build has a type of another version to offer
    // (`--features R4,R4B,R5,R6`): R5's ActorDefinition on an R4 server.
    #[cfg(all(feature = "R4", feature = "R5"))]
    {
        let resp = kickoff("Observation?subject:ActorDefinition=a1").await;
        assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
        assert!(resp.text().contains("nor a resource type of FHIR R4"));
    }

    // A real resource type is accepted.
    let resp = kickoff("Observation?subject:Patient=p1").await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn test_type_filter_unknown_param_rejected_even_when_lenient() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async, handling=lenient")
        .add_query_param("_type", "Patient")
        .add_query_param("_typeFilter", "Patient?foo=bar")
        .await;
    assert_eq!(
        resp.status_code(),
        StatusCode::BAD_REQUEST,
        "_typeFilter validation is always strict, regardless of Prefer: handling"
    );
}

#[tokio::test]
async fn test_status_and_download_unknown_job() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;

    let status = server
        .get("/export-status/nonexistent")
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(status.status_code(), StatusCode::NOT_FOUND);

    let download = server
        .get("/export-file/nonexistent/Patient-0")
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(download.status_code(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_post_kickoff_with_parameters_body() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 2).await;

    // POST kickoff using a FHIR Parameters resource body.
    let body = json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "_type", "valueString": "Patient"}
        ]
    });
    let resp = server
        .post("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .json(&body)
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
    assert!(resp.headers().get("content-location").is_some());

    drain_workers(&backend, &output).await;
}

#[tokio::test]
async fn test_since_parameter_accepted() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 1).await;

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_since", "2020-01-01T00:00:00Z")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);

    drain_workers(&backend, &output).await;
}

#[tokio::test]
async fn test_invalid_since_rejected() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_since", "not-a-date")
        .await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_until_before_since_rejected() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_since", "2021-01-01T00:00:00Z")
        .add_query_param("_until", "2020-01-01T00:00:00Z")
        .await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
    let text = resp.text();
    assert!(
        text.contains(
            "_until '2020-01-01T00:00:00Z' is earlier than _since '2021-01-01T00:00:00Z'"
        ),
        "got: {text}"
    );
}

#[tokio::test]
async fn test_until_before_since_rejected_in_post_parameters() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;

    let body = json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "_since", "valueInstant": "2021-01-01T00:00:00Z"},
            {"name": "_until", "valueInstant": "2020-12-31T23:59:59Z"}
        ]
    });
    let resp = server
        .post("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .json(&body)
        .await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);
    let text = resp.text();
    assert!(
        text.contains(
            "_until '2020-12-31T23:59:59Z' is earlier than _since '2021-01-01T00:00:00Z'"
        ),
        "got: {text}"
    );
}

#[tokio::test]
async fn test_until_equal_to_since_accepted() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 1).await;

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_since", "2020-01-01T00:00:00Z")
        .add_query_param("_until", "2020-01-01T00:00:00Z")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);

    drain_workers(&backend, &output).await;
}

#[tokio::test]
async fn test_elements_parameter_accepted() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 1).await;

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .add_query_param("_elements", "id,name")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
    let status_url = resp
        .headers()
        .get("content-location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();

    drain_workers(&backend, &output).await;

    let done = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(done.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn test_valid_type_filter_accepted() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    seed_patients(&backend, 1).await;

    // _typeFilter with valid resource type (in _type) and allowed search param.
    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .add_query_param("_typeFilter", "Patient?active=true")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);

    // The kick-off must have compiled the filter against the search
    // parameter registry and persisted it on the job, rather than leaving
    // the worker to reinterpret the raw query string.
    let worker_id = WorkerId::new("t");
    let lease = backend
        .claim_next(&worker_id, Duration::from_secs(60), TEST_MAX_ATTEMPTS)
        .await
        .expect("claim_next")
        .expect("a job should be claimable");
    let view = backend
        .get_export_job_for_worker(
            &lease.tenant,
            &lease.job_id,
            &lease.worker_id,
            lease.fencing_token,
        )
        .await
        .expect("get_export_job_for_worker");
    let compiled = view.request.type_filters[0]
        .compiled
        .as_ref()
        .expect("the compiled filter should be persisted on the job");
    assert_eq!(compiled.resource_type, "Patient");
    assert!(
        compiled.parameters.iter().any(|p| p.name == "active"),
        "compiled filter should carry the 'active' parameter, got: {:?}",
        compiled.parameters
    );

    // Run the job to completion so the leased worker doesn't leak into other
    // assertions and the output store is exercised end to end.
    let worker = DefaultExportWorker::new(
        backend.clone(),
        backend.clone(),
        output.clone(),
        worker_id.clone(),
    );
    worker.run_job(lease).await.expect("run_job");
}

#[tokio::test]
async fn test_capability_statement_advertises_export() {
    let (server, _backend, _output, _tmp) = create_bulk_export_server().await;
    let resp = server
        .get("/metadata")
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    let cs: Value = resp.json();
    let ops = cs["rest"][0]["operation"]
        .as_array()
        .expect("operation array");
    let names: Vec<&str> = ops.iter().filter_map(|o| o["name"].as_str()).collect();
    assert!(names.contains(&"export"));
    assert!(names.contains(&"patient-export"));
    assert!(names.contains(&"group-export"));
    assert_eq!(
        cs["instantiates"][0],
        "http://hl7.org/fhir/uv/bulkdata/CapabilityStatement/bulk-data"
    );
    assert_eq!(
        export_entries(&cs),
        [
            "export",
            "patient-export",
            "group-export",
            "Group:export",
            "Patient:export"
        ]
    );
}

/// Every Bulk Data export entry `/metadata` can carry: the system-level
/// `rest.operation` ones, then `Type:export` for each `rest.resource` that
/// lists `$export`.
fn export_entries(cs: &Value) -> Vec<String> {
    let mut entries: Vec<String> = cs["rest"][0]["operation"]
        .as_array()
        .expect("operation array")
        .iter()
        .filter_map(|o| o["name"].as_str())
        .filter(|n| matches!(*n, "export" | "patient-export" | "group-export"))
        .map(str::to_string)
        .collect();
    for resource in cs["rest"][0]["resource"].as_array().expect("resources") {
        let lists_export = resource["operation"]
            .as_array()
            .is_some_and(|ops| ops.iter().any(|o| o["name"] == "export"));
        if lists_export {
            entries.push(format!("{}:export", resource["type"].as_str().unwrap()));
        }
    }
    entries
}

/// What each export kick-off answers on `server`, system, Patient and Group,
/// after storing the Group `g1` the Group kick-off names.
async fn kickoff_statuses(server: &TestServer) -> Vec<StatusCode> {
    let group = json!({
        "resourceType": "Group",
        "id": "g1",
        "type": "person",
        "actual": true
    });
    let put = server
        .put("/Group/g1")
        .add_header("x-tenant-id", "test-tenant")
        .json(&group)
        .await;
    assert!(put.status_code().is_success(), "{}", put.text());
    let mut statuses = Vec::new();
    for path in ["/$export", "/Patient/$export", "/Group/g1/$export"] {
        let resp = server
            .get(&format!("{path}?_type=Patient"))
            .add_header("x-tenant-id", "test-tenant")
            .add_header("prefer", "respond-async")
            .await;
        statuses.push(resp.status_code());
    }
    statuses
}

/// A SQLite server whose `AppState` has no bulk-export job store, as `hfs`
/// builds it on standalone S3 and on a build without the `sqlite` feature,
/// with `bulk_export.enabled` as given.
fn server_without_bulk_export(enabled: bool) -> TestServer {
    let backend = SqliteBackend::with_config(":memory:", Default::default()).expect("SQLite");
    backend.init_schema().expect("init schema");
    let mut config = ServerConfig::for_testing();
    config.bulk_export.enabled = enabled;
    let state = helios_rest::AppState::new(Arc::new(backend), config);
    TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).expect("server")
}

/// The statement and the kick-offs read the same thing (#3015). With no job
/// store wired, every kick-off answers `501`, so no export entry is listed at
/// any level, and `instantiates` (the bulk-data CapabilityStatement) goes
/// with them. The wired server is the control: it lists all five entries and
/// accepts all three kick-offs.
#[tokio::test]
async fn test_capability_statement_omits_export_without_a_job_store() {
    let (wired, _backend, _output, _tmp) = create_bulk_export_server().await;
    let cs: Value = wired
        .get("/metadata")
        .add_header("x-tenant-id", "test-tenant")
        .await
        .json();
    assert_eq!(export_entries(&cs).len(), 5, "{:?}", export_entries(&cs));
    assert_eq!(kickoff_statuses(&wired).await, [StatusCode::ACCEPTED; 3]);

    let server = server_without_bulk_export(true);
    let cs: Value = server
        .get("/metadata")
        .add_header("x-tenant-id", "test-tenant")
        .await
        .json();
    assert_eq!(export_entries(&cs), Vec::<String>::new());
    assert!(cs.get("instantiates").is_none(), "{}", cs["instantiates"]);
    assert_eq!(
        kickoff_statuses(&server).await,
        [StatusCode::NOT_IMPLEMENTED; 3]
    );
}

/// `HFS_BULK_EXPORT_ENABLED=false` with the job store wired: every kick-off
/// answers `501`, and no export entry is listed, the per-resource ones
/// included (they used to ignore the flag) (#3015).
#[tokio::test]
async fn test_capability_statement_omits_export_when_disabled() {
    let backend = Arc::new(SqliteBackend::with_config(":memory:", Default::default()).unwrap());
    backend.init_schema().unwrap();
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = Arc::new(LocalFsOutputStore::new(tmp.path(), "http://localhost:8080"));
    let mut config = ServerConfig::for_testing();
    config.bulk_export.enabled = false;
    let state = helios_rest::AppState::new(Arc::clone(&backend), config).with_bulk_export(
        backend.clone() as Arc<dyn BulkExportJobStore>,
        output as Arc<dyn ExportOutputStore>,
        Arc::new(BearerScopeAuth),
    );
    let server =
        TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).expect("server");

    let cs: Value = server
        .get("/metadata")
        .add_header("x-tenant-id", "test-tenant")
        .await
        .json();
    assert_eq!(export_entries(&cs), Vec::<String>::new());
    assert!(cs.get("instantiates").is_none(), "{}", cs["instantiates"]);
    assert_eq!(
        kickoff_statuses(&server).await,
        [StatusCode::NOT_IMPLEMENTED; 3]
    );

    // A server with no job store, flag off too, says the same.
    let cs: Value = server_without_bulk_export(false)
        .get("/metadata")
        .add_header("x-tenant-id", "test-tenant")
        .await
        .json();
    assert_eq!(export_entries(&cs), Vec::<String>::new());
}

/// Downloads an export output file and parses each NDJSON line as JSON.
async fn fetch_ndjson_lines(server: &TestServer, file_url: &str, base_url: &str) -> Vec<Value> {
    let file_path = file_url
        .strip_prefix(base_url)
        .expect("file URL should be under the server's base URL");
    let download = server
        .get(file_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(download.status_code(), StatusCode::OK);
    download
        .text()
        .lines()
        .map(|line| serde_json::from_str(line).expect("ndjson line parses as JSON"))
        .collect()
}

#[tokio::test]
async fn test_type_filter_is_applied_to_system_export() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    let tenant = test_tenant();
    for (id, active) in [
        ("p-active-1", true),
        ("p-active-2", true),
        ("p-inactive", false),
    ] {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": id, "active": active}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .add_query_param("_typeFilter", "Patient?active=true")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
    let status_url = resp
        .headers()
        .get("content-location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();

    drain_workers(&backend, &output).await;

    let done = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(done.status_code(), StatusCode::OK);
    let manifest: Value = done.json();
    let output_files = manifest["output"].as_array().expect("output array");
    assert_eq!(output_files.len(), 1, "one Patient output file");

    let lines = fetch_ndjson_lines(
        &server,
        output_files[0]["url"].as_str().unwrap(),
        "http://localhost:8080",
    )
    .await;
    assert_eq!(
        lines.len(),
        2,
        "only the two active patients should be exported, got: {lines:?}"
    );
    let ids: Vec<&str> = lines.iter().map(|v| v["id"].as_str().unwrap()).collect();
    assert!(
        !ids.contains(&"p-inactive"),
        "the inactive patient must not be in the filtered output"
    );
}

/// A `_typeFilter` carrying `_has` or a dotted chain is resolved by the worker
/// before it filters (#1389). `search()` does not read chains, and the worker
/// used to call it without resolving them: `_has` was dropped (every Patient
/// exported) and a dotted chain was misread as a plain reference (none).
#[tokio::test]
async fn test_type_filter_with_a_chain_is_applied() {
    for (filter, expected) in [
        ("Patient?_has:Observation:subject:code=1234-5", "p-obs"),
        ("Patient?organization.name=Acme", "p-acme"),
    ] {
        let (server, backend, output, _tmp) = create_bulk_export_server().await;
        let tenant = test_tenant();
        for (ty, body) in [
            (
                "Patient",
                json!({"resourceType": "Patient", "id": "p-plain"}),
            ),
            ("Patient", json!({"resourceType": "Patient", "id": "p-obs"})),
            (
                "Organization",
                json!({"resourceType": "Organization", "id": "org-acme", "name": "Acme"}),
            ),
            (
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "p-acme",
                    "managingOrganization": {"reference": "Organization/org-acme"}
                }),
            ),
            (
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o1",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "1234-5"}]},
                    "subject": {"reference": "Patient/p-obs"}
                }),
            ),
        ] {
            backend
                .create(&tenant, ty, body, FhirVersion::default())
                .await
                .unwrap();
        }

        let resp = server
            .get("/$export")
            .add_header("x-tenant-id", "test-tenant")
            .add_header("prefer", "respond-async")
            .add_query_param("_type", "Patient")
            .add_query_param("_typeFilter", filter)
            .await;
        assert_eq!(resp.status_code(), StatusCode::ACCEPTED, "{filter}");
        let status_url = resp
            .headers()
            .get("content-location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();

        drain_workers(&backend, &output).await;

        let done = server
            .get(status_path)
            .add_header("x-tenant-id", "test-tenant")
            .await;
        assert_eq!(done.status_code(), StatusCode::OK, "{filter}");
        let manifest: Value = done.json();
        let output_files = manifest["output"].as_array().expect("output array");
        assert_eq!(output_files.len(), 1, "{filter}: one Patient file");
        let lines = fetch_ndjson_lines(
            &server,
            output_files[0]["url"].as_str().unwrap(),
            "http://localhost:8080",
        )
        .await;
        let ids: Vec<&str> = lines.iter().map(|v| v["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![expected], "{filter}");
    }
}

#[tokio::test]
async fn test_unfiltered_type_is_exported_whole_next_to_a_filtered_one() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    let tenant = test_tenant();
    backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "p1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "p2"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant,
            "Condition",
            json!({
                "resourceType": "Condition",
                "id": "c-active",
                "subject": {"reference": "Patient/p1"},
                "clinicalStatus": {
                    "coding": [{
                        "system": "http://terminology.hl7.org/CodeSystem/condition-clinical",
                        "code": "active"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant,
            "Condition",
            json!({
                "resourceType": "Condition",
                "id": "c-resolved",
                "subject": {"reference": "Patient/p1"},
                "clinicalStatus": {
                    "coding": [{
                        "system": "http://terminology.hl7.org/CodeSystem/condition-clinical",
                        "code": "resolved"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let resp = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient,Condition")
        .add_query_param("_typeFilter", "Condition?clinical-status=active")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
    let status_url = resp
        .headers()
        .get("content-location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();

    drain_workers(&backend, &output).await;

    let done = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(done.status_code(), StatusCode::OK);
    let manifest: Value = done.json();
    let output_files = manifest["output"].as_array().expect("output array");

    let patient_file = output_files
        .iter()
        .find(|f| f["type"] == "Patient")
        .expect("Patient output file");
    let patient_lines = fetch_ndjson_lines(
        &server,
        patient_file["url"].as_str().unwrap(),
        "http://localhost:8080",
    )
    .await;
    assert_eq!(
        patient_lines.len(),
        2,
        "the unfiltered type exports every resource"
    );

    let condition_file = output_files
        .iter()
        .find(|f| f["type"] == "Condition")
        .expect("Condition output file");
    let condition_lines = fetch_ndjson_lines(
        &server,
        condition_file["url"].as_str().unwrap(),
        "http://localhost:8080",
    )
    .await;
    assert_eq!(condition_lines.len(), 1);
    assert_eq!(condition_lines[0]["id"], "c-active");
}

#[tokio::test]
async fn test_type_filter_is_applied_to_group_export() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;
    let tenant = test_tenant();
    backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "p1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant,
            "Group",
            json!({
                "resourceType": "Group",
                "id": "g1",
                "member": [{"entity": {"reference": "Patient/p1"}}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let condition_clinical = "http://terminology.hl7.org/CodeSystem/condition-clinical";
    backend
        .create(
            &tenant,
            "Condition",
            json!({
                "resourceType": "Condition",
                "id": "c-active",
                "subject": {"reference": "Patient/p1"},
                "clinicalStatus": {
                    "coding": [{"system": condition_clinical, "code": "active"}]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    for id in ["c-resolved-1", "c-resolved-2"] {
        backend
            .create(
                &tenant,
                "Condition",
                json!({
                    "resourceType": "Condition",
                    "id": id,
                    "subject": {"reference": "Patient/p1"},
                    "clinicalStatus": {
                        "coding": [{"system": condition_clinical, "code": "resolved"}]
                    }
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    backend
        .create(
            &tenant,
            "Condition",
            json!({
                "resourceType": "Condition",
                "id": "c-none",
                "subject": {"reference": "Patient/p1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let resp = server
        .get("/Group/g1/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient,Condition")
        .add_query_param("_typeFilter", "Condition?clinical-status=active")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
    let status_url = resp
        .headers()
        .get("content-location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url.strip_prefix("http://localhost:8080").unwrap();

    drain_workers(&backend, &output).await;

    let done = server
        .get(status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(done.status_code(), StatusCode::OK);
    let manifest: Value = done.json();
    let output_files = manifest["output"].as_array().expect("output array");

    let condition_file = output_files
        .iter()
        .find(|f| f["type"] == "Condition")
        .expect("Condition output file");
    let condition_lines = fetch_ndjson_lines(
        &server,
        condition_file["url"].as_str().unwrap(),
        "http://localhost:8080",
    )
    .await;
    assert_eq!(
        condition_lines.len(),
        1,
        "only the active Condition should be exported, got: {condition_lines:?}"
    );
    assert_eq!(condition_lines[0]["id"], "c-active");

    let patient_file = output_files
        .iter()
        .find(|f| f["type"] == "Patient")
        .expect("Patient output file");
    let patient_lines = fetch_ndjson_lines(
        &server,
        patient_file["url"].as_str().unwrap(),
        "http://localhost:8080",
    )
    .await;
    assert_eq!(patient_lines.len(), 1, "the sole group member is exported");
}

/// Runs a `Patient` system export (optionally bounded by `_since`) to
/// completion and returns every NDJSON line across all output parts.
async fn run_patient_export(
    server: &TestServer,
    backend: &Arc<SqliteBackend>,
    output: &Arc<LocalFsOutputStore>,
    since: Option<&str>,
) -> Vec<Value> {
    let mut kickoff = server
        .get("/$export")
        .add_header("x-tenant-id", "test-tenant")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient");
    if let Some(since) = since {
        // `add_query_param` percent-encodes the value, so `:` (and a `+`
        // offset, were there one) survive the round trip intact.
        kickoff = kickoff.add_query_param("_since", since);
    }
    let resp = kickoff.await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED);
    let status_url = resp
        .headers()
        .get("content-location")
        .expect("Content-Location header")
        .to_str()
        .unwrap()
        .to_string();
    let status_path = status_url
        .strip_prefix("http://localhost:8080")
        .unwrap()
        .to_string();

    drain_workers(backend, output).await;

    let done = server
        .get(&status_path)
        .add_header("x-tenant-id", "test-tenant")
        .await;
    assert_eq!(done.status_code(), StatusCode::OK);
    let manifest: Value = done.json();
    let mut lines = Vec::new();
    for file in manifest["output"].as_array().expect("output array") {
        let url = file["url"].as_str().expect("output url");
        lines.extend(fetch_ndjson_lines(server, url, "http://localhost:8080").await);
    }
    lines
}

fn parse_instant(s: &str) -> chrono::DateTime<Utc> {
    chrono::DateTime::parse_from_rfc3339(s)
        .unwrap_or_else(|e| panic!("meta.lastUpdated {s:?} is not RFC3339: {e}"))
        .with_timezone(&Utc)
}

/// The incremental round trip #1273 exists for: a consumer derives its next
/// `_since` from the `meta.lastUpdated` of the lines it downloaded, and the
/// follow-up export returns what changed after that instead of everything.
///
/// `_since` is inclusive (see `push_export_window`) and `meta.lastUpdated` is
/// millisecond precision, so a resource sitting exactly on the cursor may come
/// back once more: delivery is at-least-once at the boundary, never lossy.
/// Anything strictly older than the cursor must not be re-downloaded.
#[tokio::test]
async fn test_incremental_export_since_derived_from_downloaded_meta() {
    let (server, backend, output, _tmp) = create_bulk_export_server().await;

    // 1. Create three Patients through the REST API; `pat-old` lands well
    //    before the others so it is strictly older than any derived cursor.
    for id in ["pat-old", "pat-a", "pat-b"] {
        let resp = server
            .put(&format!("/Patient/{id}"))
            .add_header("x-tenant-id", "test-tenant")
            .json(&json!({"resourceType": "Patient", "id": id, "active": true}))
            .await;
        assert!(
            resp.status_code().is_success(),
            "create {id}: {} {}",
            resp.status_code(),
            resp.text()
        );
        if id == "pat-old" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    // 2. Full export: every line carries server meta equal to a plain read.
    let lines = run_patient_export(&server, &backend, &output, None).await;
    assert_eq!(lines.len(), 3, "every patient is exported: {lines:?}");
    let mut cursor: Option<chrono::DateTime<Utc>> = None;
    for line in &lines {
        let id = line["id"].as_str().expect("line has an id");
        let meta = &line["meta"];
        assert!(meta["versionId"].is_string(), "{id}: no meta.versionId");
        let last_updated = meta["lastUpdated"]
            .as_str()
            .unwrap_or_else(|| panic!("{id}: no meta.lastUpdated"));

        let read = server
            .get(&format!("/Patient/{id}"))
            .add_header("x-tenant-id", "test-tenant")
            .await;
        assert_eq!(read.status_code(), StatusCode::OK);
        let read: Value = read.json();
        assert_eq!(
            meta, &read["meta"],
            "{id}: exported meta differs from GET /Patient/{id}"
        );

        // 3. Cursor = max(meta.lastUpdated) over the downloaded lines.
        let ts = parse_instant(last_updated);
        cursor = Some(cursor.map_or(ts, |c| c.max(ts)));
    }
    let cursor = cursor.unwrap();
    let cursor_str = cursor.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    // 4. Update Patient A strictly after the cursor (meta is millisecond
    //    resolution, so step past the cursor's millisecond first).
    tokio::time::sleep(Duration::from_millis(5)).await;
    let updated = server
        .put("/Patient/pat-a")
        .add_header("x-tenant-id", "test-tenant")
        .json(&json!({"resourceType": "Patient", "id": "pat-a", "active": false}))
        .await;
    assert_eq!(updated.status_code(), StatusCode::OK, "{}", updated.text());
    let read_a: Value = server
        .get("/Patient/pat-a")
        .add_header("x-tenant-id", "test-tenant")
        .await
        .json();
    assert_eq!(read_a["meta"]["versionId"], "2");
    let a_updated = parse_instant(read_a["meta"]["lastUpdated"].as_str().unwrap());
    assert!(
        a_updated > cursor,
        "update {a_updated} must land after the cursor {cursor}"
    );

    // 5. Incremental export from the cursor: the changed Patient A, and not
    //    the strictly older `pat-old`. Only a resource on the cursor itself
    //    may repeat (inclusive `_since`).
    let delta = run_patient_export(&server, &backend, &output, Some(&cursor_str)).await;
    let ids: Vec<&str> = delta.iter().filter_map(|l| l["id"].as_str()).collect();
    assert!(
        !ids.contains(&"pat-old"),
        "_since={cursor_str} re-downloaded a resource older than the cursor: {ids:?}"
    );
    let a = delta
        .iter()
        .find(|l| l["id"] == "pat-a")
        .unwrap_or_else(|| panic!("_since={cursor_str} is missing the updated pat-a: {ids:?}"));
    assert_eq!(a["meta"]["versionId"], "2");
    assert_eq!(a["meta"], read_a["meta"]);
    for line in delta.iter().filter(|l| l["id"] != "pat-a") {
        let ts = parse_instant(line["meta"]["lastUpdated"].as_str().unwrap());
        assert_eq!(
            ts, cursor,
            "only a resource on the cursor may repeat, got {line}"
        );
    }
}

/// #2711: without authentication the tenant is whatever the caller names, so
/// a kick-off without a principal is also held to a server-wide cap that
/// counts export jobs across all tenants. Naming a new tenant per kick-off
/// does not get around it.
#[tokio::test]
async fn test_anonymous_kickoffs_share_one_cap_across_invented_tenants() {
    let (server, backend, _output, _tmp) = create_bulk_export_server().await;
    let cap = helios_rest::config::BulkExportConfig::default().max_concurrent_anonymous;
    let kickoff = |tenant: String| {
        server
            .get("/$export")
            .add_header("x-tenant-id", tenant)
            .add_header("prefer", "respond-async")
            .add_query_param("_type", "Patient")
    };

    for n in 0..cap {
        let resp = kickoff(format!("invented-{n}")).await;
        assert_eq!(
            resp.status_code(),
            StatusCode::ACCEPTED,
            "kick-off {n}: {}",
            resp.text()
        );
    }
    assert_eq!(
        backend.count_active_exports_all_tenants().await.unwrap(),
        u64::from(cap)
    );

    let refused = kickoff("invented-one-more".to_string()).await;
    assert_eq!(
        refused.status_code(),
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text()
    );
    let body: Value = refused.json();
    assert_eq!(body["issue"][0]["code"], "throttled");
    assert_eq!(
        backend.count_active_exports_all_tenants().await.unwrap(),
        u64::from(cap),
        "a refused kick-off must not create a job"
    );
}

/// #2711: the server-wide cap binds only a kick-off without a principal. An
/// authenticated caller, whose tenant is the validated claim, is held to the
/// per-tenant cap alone even when jobs across all tenants are at the
/// server-wide figure.
#[tokio::test]
async fn test_authenticated_kickoff_is_not_bound_by_the_anonymous_cap() {
    let (server, backend, _output, _tmp) = create_bulk_export_server_with(
        TenantRoutingMode::UrlPath,
        "https://public.example/fhir/",
        "default",
        Some("acme"),
    )
    .await;
    let cap = helios_rest::config::BulkExportConfig::default().max_concurrent_anonymous;
    for n in 0..cap {
        let other = TenantContext::new(
            TenantId::new(format!("other-{n}")),
            TenantPermissions::full_access(),
        );
        backend
            .start_export(
                &other,
                helios_persistence::core::StartExportInput {
                    request: helios_persistence::core::ExportRequest::system(),
                    transaction_time: Utc::now(),
                    request_url: "https://public.example/fhir/$export".to_string(),
                    owner_subject: None,
                    fhir_version: FhirVersion::default(),
                },
            )
            .await
            .expect("seed a job for another tenant");
    }
    assert_eq!(
        backend.count_active_exports_all_tenants().await.unwrap(),
        u64::from(cap)
    );

    let resp = server
        .get("/acme/$export")
        .add_header("prefer", "respond-async")
        .add_query_param("_type", "Patient")
        .await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED, "{}", resp.text());
}
