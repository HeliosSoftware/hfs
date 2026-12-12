//! What a job was authorized for, checked against a second token of the same
//! subject, through the real authorization middleware.
//!
//! The job routes of `$export` and `$sql-export` admit the subject that
//! started the job. Two tokens of one subject can differ in scopes and in
//! launch patient, so the routes also check what the job read: a `$export`
//! job started under a `patient/` scope is reachable by a patient-only token
//! of the same launch patient only, and the output of a `$sql-export` job
//! needs the grant its kick-off needed.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, LaunchContext, Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::local_fs::LocalFsOutputStore;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::{
    BulkExportJobStore, DefaultExportWorker, ExportClaimStrategy, ExportOutputStore,
    ResourceStorage, WorkerId,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::bulk_export_auth::BearerScopeAuth;
use helios_rest::{AuthMiddlewareState, BulkExportBundle, ServerConfig};
use serde_json::{Value, json};

/// `user/Observation.rs`, no launch patient.
const USER_OBSERVATION: &str = "user-observation-token";
/// `user/Patient.rs`, no launch patient.
const USER_PATIENT: &str = "user-patient-token";
/// `patient/*.rs` with launch patient `pA`.
const PATIENT_A: &str = "patient-a-token";
/// `patient/*.rs` with launch patient `pB`.
const PATIENT_B: &str = "patient-b-token";
/// `patient/Observation.rs` with launch patient `pB`.
const PATIENT_B_OBSERVATION: &str = "patient-b-observation-token";
/// `user/Patient.rs patient/Observation.rs` with launch patient `pB`.
const MIXED_B: &str = "mixed-b-token";

/// Every token above authenticates as this one subject.
const SUBJECT: &str = "one-user";

const BASE_URL: &str = "http://localhost:8080";
const TENANT: &str = "test-tenant";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let (scopes, patient) = match token {
            USER_OBSERVATION => ("user/Observation.rs", None),
            USER_PATIENT => ("user/Patient.rs", None),
            PATIENT_A => ("patient/*.rs", Some("pA")),
            PATIENT_B => ("patient/*.rs", Some("pB")),
            PATIENT_B_OBSERVATION => ("patient/Observation.rs", Some("pB")),
            MIXED_B => ("user/Patient.rs patient/Observation.rs", Some("pB")),
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: SUBJECT.to_string(),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            launch_context: patient.map(|p| LaunchContext {
                patient: Some(p.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "stub"
    }
}

fn tenant() -> TenantContext {
    TenantContext::new(TenantId::new(TENANT), TenantPermissions::full_access())
}

struct Harness {
    server: TestServer,
    backend: Arc<SqliteBackend>,
    output: Arc<LocalFsOutputStore>,
}

fn harness() -> Harness {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"));
    let backend = Arc::new(
        SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                data_dir: Some(data_dir),
                ..Default::default()
            },
        )
        .expect("in-memory sqlite"),
    );
    backend.init_schema().expect("init schema");
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = Arc::new(LocalFsOutputStore::new(tmp.path().join("bulk"), BASE_URL));
    let config = ServerConfig {
        base_url: BASE_URL.to_string(),
        default_tenant: TENANT.to_string(),
        export_dir: tmp.path().join("sof").to_string_lossy().into_owned(),
        ..ServerConfig::for_testing()
    };
    // The directory lives as long as the process; the tests are short.
    std::mem::forget(tmp);
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: BASE_URL.to_string(),
        trusted_proxies: Default::default(),
    });
    let app = helios_rest::create_app_with_auth_and_bulk_export(
        Arc::clone(&backend),
        config,
        AuthConfig::default(),
        Some(auth),
        None,
        BulkExportBundle {
            jobs: backend.clone() as Arc<dyn BulkExportJobStore>,
            output: output.clone() as Arc<dyn ExportOutputStore>,
            file_auth: Arc::new(BearerScopeAuth),
        },
    );
    Harness {
        server: TestServer::new(app).expect("test server"),
        backend,
        output,
    }
}

/// Two patients, each with one Observation in its compartment.
async fn seed(backend: &Arc<SqliteBackend>) {
    for resource in [
        json!({"resourceType": "Patient", "id": "pA"}),
        json!({"resourceType": "Patient", "id": "pB"}),
        json!({"resourceType": "Observation", "id": "obs-of-a", "status": "final",
               "code": {"text": "x"}, "subject": {"reference": "Patient/pA"}}),
        json!({"resourceType": "Observation", "id": "obs-of-b", "status": "final",
               "code": {"text": "x"}, "subject": {"reference": "Patient/pB"}}),
    ] {
        let resource_type = resource["resourceType"].as_str().unwrap().to_string();
        backend
            .create(&tenant(), &resource_type, resource, FhirVersion::default())
            .await
            .expect("seed");
    }
}

async fn drain_workers(harness: &Harness) {
    let worker_id = WorkerId::new("test-worker");
    let worker = DefaultExportWorker::new(
        harness.backend.clone(),
        harness.backend.clone(),
        harness.output.clone(),
        worker_id.clone(),
    );
    while let Some(lease) = harness
        .backend
        .claim_next(&worker_id, Duration::from_secs(60), 3)
        .await
        .expect("claim_next")
    {
        worker.run_job(lease).await.expect("run_job");
    }
}

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
const PREFER: HeaderName = HeaderName::from_static("prefer");

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

fn local_path(url: &str) -> String {
    url.strip_prefix(BASE_URL)
        .unwrap_or_else(|| panic!("{url} is not under {BASE_URL}"))
        .to_string()
}

async fn get(server: &TestServer, path: &str, token: &str) -> axum_test::TestResponse {
    server
        .get(path)
        .add_header(AUTHORIZATION, bearer(token))
        .await
}

async fn delete(server: &TestServer, path: &str, token: &str) -> axum_test::TestResponse {
    server
        .delete(path)
        .add_header(AUTHORIZATION, bearer(token))
        .await
}

fn assert_status(response: &axum_test::TestResponse, expected: StatusCode, what: &str) {
    assert_eq!(
        response.status_code(),
        expected,
        "{what}: {}",
        response.text()
    );
}

/// Starts the `$export` at `path` with `token`, runs it to completion and
/// returns its status path and the path of its Observation file.
async fn finished_export(harness: &Harness, path: &str, token: &str) -> (String, String) {
    let kickoff = harness
        .server
        .get(path)
        .add_header(AUTHORIZATION, bearer(token))
        .add_header(PREFER, HeaderValue::from_static("respond-async"))
        .await;
    assert_status(&kickoff, StatusCode::ACCEPTED, "kick-off");
    let status = local_path(
        kickoff
            .headers()
            .get("content-location")
            .expect("Content-Location")
            .to_str()
            .unwrap(),
    );
    drain_workers(harness).await;
    let done = get(&harness.server, &status, token).await;
    assert_status(&done, StatusCode::OK, "the owner's poll of a finished job");
    let manifest: Value = done.json();
    let url = manifest["output"]
        .as_array()
        .expect("output")
        .iter()
        .find(|f| f["type"] == "Observation")
        .and_then(|f| f["url"].as_str())
        .unwrap_or_else(|| panic!("an Observation file in {manifest}"))
        .to_string();
    let file = url
        .find("/export-file/")
        .map(|at| url[at..].to_string())
        .unwrap_or_else(|| panic!("{url} is not an export-file URL"));
    (status, file)
}

/// A system-level export started with `user/Observation.rs` holds every
/// patient's Observations. A patient-only token of the same subject is not its
/// owner: it can neither poll, download nor cancel it.
#[tokio::test]
async fn a_patient_only_token_does_not_own_an_unconfined_export_of_its_subject() {
    let harness = harness();
    seed(&harness.backend).await;
    let (status, file) =
        finished_export(&harness, "/$export?_type=Observation", USER_OBSERVATION).await;

    let owner = get(&harness.server, &file, USER_OBSERVATION).await;
    assert_status(&owner, StatusCode::OK, "the owner's download");
    assert!(owner.text().contains("obs-of-a"), "{}", owner.text());

    for token in [PATIENT_B, PATIENT_B_OBSERVATION] {
        let download = get(&harness.server, &file, token).await;
        assert_status(&download, StatusCode::FORBIDDEN, token);
        let poll = get(&harness.server, &status, token).await;
        assert_status(&poll, StatusCode::NOT_FOUND, token);
        let cancel = delete(&harness.server, &status, token).await;
        assert_status(&cancel, StatusCode::NOT_FOUND, token);
    }

    let still_there = get(&harness.server, &status, USER_OBSERVATION).await;
    assert_status(&still_there, StatusCode::OK, "the job survives");
}

/// A `Patient/$export` started under launch patient pA is reachable by a
/// patient-only token of the same subject only when its launch patient is pA.
#[tokio::test]
async fn a_patient_export_is_reachable_only_under_the_launch_patient_it_was_started_for() {
    let harness = harness();
    seed(&harness.backend).await;
    let (status, file) =
        finished_export(&harness, "/Patient/$export?_type=Observation", PATIENT_A).await;

    let owner = get(&harness.server, &file, PATIENT_A).await;
    assert_status(&owner, StatusCode::OK, "the starting token's download");
    let body = owner.text();
    assert!(body.contains("obs-of-a"), "{body}");
    assert!(!body.contains("obs-of-b"), "{body}");

    for token in [PATIENT_B, PATIENT_B_OBSERVATION] {
        let download = get(&harness.server, &file, token).await;
        assert_status(&download, StatusCode::FORBIDDEN, token);
        let poll = get(&harness.server, &status, token).await;
        assert_status(&poll, StatusCode::NOT_FOUND, token);
        let cancel = delete(&harness.server, &status, token).await;
        assert_status(&cancel, StatusCode::NOT_FOUND, token);
    }

    // Observation is granted to this token by its `patient/` scope alone, and
    // that scope is confined to pB.
    let mixed = get(&harness.server, &file, MIXED_B).await;
    assert_status(&mixed, StatusCode::FORBIDDEN, MIXED_B);

    // An unrestricted read grant on the type is not confined to a patient.
    let unrestricted = get(&harness.server, &file, USER_OBSERVATION).await;
    assert_status(&unrestricted, StatusCode::OK, USER_OBSERVATION);

    let cancel = delete(&harness.server, &status, PATIENT_A).await;
    assert_status(&cancel, StatusCode::ACCEPTED, "the starting token's cancel");
}

/// The result and the files of a `$sql-export` over Observation need a grant
/// on Observation, whoever started the job.
#[tokio::test]
async fn sql_export_output_needs_the_grant_on_the_types_the_job_read() {
    let harness = harness();
    seed(&harness.backend).await;
    let server = &harness.server;

    let kickoff = server
        .post("/$sql-export")
        .add_header(AUTHORIZATION, bearer(USER_OBSERVATION))
        .add_header(PREFER, HeaderValue::from_static("respond-async"))
        .json(&json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Observation",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        }))
        .await;
    assert_status(&kickoff, StatusCode::ACCEPTED, "kick-off");
    let status = local_path(
        kickoff
            .headers()
            .get("content-location")
            .expect("Content-Location")
            .to_str()
            .unwrap(),
    );

    let mut done = None;
    for _ in 0..100 {
        let poll = get(server, &status, USER_OBSERVATION).await;
        match poll.status_code() {
            StatusCode::ACCEPTED => tokio::time::sleep(Duration::from_millis(50)).await,
            StatusCode::SEE_OTHER => {
                done = Some(local_path(
                    poll.headers()
                        .get("location")
                        .expect("Location")
                        .to_str()
                        .unwrap(),
                ));
                break;
            }
            other => panic!("unexpected poll status {other}: {}", poll.text()),
        }
    }
    let result = done.expect("the export finishes");

    let manifest = get(server, &result, USER_OBSERVATION).await;
    assert_status(&manifest, StatusCode::OK, "the owner's result");
    let manifest: Value = manifest.json();
    let file = manifest["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "output")
        .flat_map(|p| p["part"].as_array().unwrap())
        .find(|part| part["name"] == "location")
        .and_then(|part| part["valueUri"].as_str())
        .map(local_path)
        .unwrap_or_else(|| panic!("an output file in {manifest}"));

    let download = get(server, &file, USER_OBSERVATION).await;
    assert_status(&download, StatusCode::OK, "the owner's download");

    let narrower_result = get(server, &result, USER_PATIENT).await;
    assert_status(&narrower_result, StatusCode::FORBIDDEN, "result");
    let narrower_download = get(server, &file, USER_PATIENT).await;
    assert_status(&narrower_download, StatusCode::FORBIDDEN, "download");
    assert!(
        !narrower_download.text().contains("obs-of-a"),
        "{}",
        narrower_download.text()
    );
}
