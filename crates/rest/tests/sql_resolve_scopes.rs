//! FHIRPath `resolve()` in `$sql-run` and `$sql-export` under SMART scopes
//! (#3211): a view reads through `resolve()` only the resource types its
//! token could read directly. A reference to any other type stays unresolved,
//! as one to a missing resource does, so its columns are null.
//!
//! The `patient` and `group` parameters read too (#3482): a request that
//! names a `patient` needs a grant on `Patient`, one that names a `group`
//! needs it on `Group` and on `Patient`, and without it the answer is the
//! same `403` whether or not the named resource exists.
//!
//! Runs the REST stack over the in-process runner with a storage-backed
//! reference resolver, the pairing the S3 backend serves these operations
//! with. The Patient the view dereferences lives in storage; the runner's
//! scan serves it and `Group/g1` by id only, for the compartment filter.

#![cfg(all(feature = "R4", feature = "sqlite"))]

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_auth::{Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::core::ResourceStorage;
use helios_persistence::core::sof_runner::{SofError, SofRunner};
use helios_persistence::sof::in_process::{InProcessSofRunner, ResourceScan, ResourceStream};
use helios_persistence::sof::reference_resolver::StorageBackedResolver;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use helios_rest::export::{InMemoryController, InMemorySink};
use serde_json::{Value, json};

const PREFER: HeaderName = HeaderName::from_static("prefer");
const BASE_URL: &str = "http://localhost";

/// A scan whose only resource is one Observation that references
/// `Patient/123`. By id it also reads `Patient/123` and `Group/g1`.
struct ObservationScan;

#[async_trait]
impl ResourceScan for ObservationScan {
    async fn scan_resources(
        &self,
        _tenant: &TenantContext,
        resource_type: &str,
    ) -> Result<ResourceStream, SofError> {
        let items = if resource_type == "Observation" {
            vec![observation()]
        } else {
            Vec::new()
        };
        Ok(Box::pin(futures::stream::iter(items.into_iter().map(Ok))))
    }

    async fn read_resources(
        &self,
        _tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<Value>, SofError> {
        let stored = match resource_type {
            "Patient" => vec![patient()],
            "Group" => vec![group()],
            _ => Vec::new(),
        };
        Ok(stored
            .into_iter()
            .filter(|resource| {
                resource["id"]
                    .as_str()
                    .is_some_and(|id| ids.iter().any(|wanted| wanted == id))
            })
            .collect())
    }
}

fn patient() -> Value {
    json!({
        "resourceType": "Patient",
        "id": "123",
        "name": [{"family": "Smith", "given": ["Ann"]}]
    })
}

/// A Group whose only member is `Patient/123`.
fn group() -> Value {
    json!({
        "resourceType": "Group",
        "id": "g1",
        "type": "person",
        "actual": true,
        "member": [{"entity": {"reference": "Patient/123"}}]
    })
}

fn observation() -> Value {
    json!({
        "resourceType": "Observation",
        "id": "o1",
        "status": "final",
        "code": {"text": "test"},
        "subject": {"reference": "Patient/123"}
    })
}

/// A view over Observation whose second column dereferences the subject.
fn resolve_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "name": "observation_subjects",
        "status": "active",
        "resource": "Observation",
        "select": [{"column": [
            {"name": "obs_id", "path": "id"},
            {"name": "patient_family",
             "path": "subject.resolve().ofType(Patient).name.family.first()"}
        ]}]
    })
}

fn principal(scopes: &str) -> Principal {
    Principal {
        subject: "demo-sub".to_string(),
        issuer: "https://idp.example.com".to_string(),
        scopes: ScopeSet::parse(scopes),
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        ..Default::default()
    }
}

/// A server whose every request is made by a principal holding `scopes`, or
/// by none (authentication disabled) for `None`. `Patient/123` and `Group/g1`
/// are stored in the default tenant; the Observation that references the
/// Patient comes from [`ObservationScan`].
async fn server(scopes: Option<&str>) -> TestServer {
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let backend = Arc::new(backend);

    let config = ServerConfig {
        base_url: BASE_URL.to_string(),
        ..ServerConfig::for_testing()
    };
    let tenant = TenantContext::new(
        TenantId::new(&config.default_tenant),
        TenantPermissions::full_access(),
    );
    backend
        .create(&tenant, "Patient", patient(), FhirVersion::R4)
        .await
        .expect("store the Patient");
    backend
        .create(&tenant, "Group", group(), FhirVersion::R4)
        .await
        .expect("store the Group");

    let resolver = Arc::new(StorageBackedResolver::new(
        backend.clone(),
        StorageBackedResolver::DEFAULT_MAX_FANOUT,
    ));
    let runner: Arc<dyn SofRunner> = Arc::new(
        InProcessSofRunner::new(
            Arc::new(ObservationScan),
            FhirVersion::R4,
            "test-in-process",
        )
        .with_reference_resolver(resolver),
    );
    let controller = InMemoryController::new(runner.clone(), InMemorySink::new(BASE_URL), None);
    let state = helios_rest::AppState::new(Arc::clone(&backend), config)
        .with_sof_runner(runner)
        .with_export_controller(Arc::new(controller));

    let mut app = helios_rest::routing::fhir_routes::create_routes(state);
    if let Some(scopes) = scopes {
        app = app.layer(axum::Extension(principal(scopes)));
    }
    TestServer::new(app).expect("test server")
}

/// The path of `url`, which may be absolute.
fn path_of(url: &str) -> String {
    match url.split_once("://") {
        Some((_, rest)) => rest
            .find('/')
            .map_or_else(|| "/".to_string(), |at| rest[at..].to_string()),
        None => url.to_string(),
    }
}

/// Asserts `rows` is the one Observation row, with `family` as the name its
/// subject resolved to, or with none when `family` is `None`.
fn assert_one_row(rows: &[Value], family: Option<&str>, label: &str) {
    assert_eq!(rows.len(), 1, "{label}: {rows:?}");
    let row = &rows[0];
    assert_eq!(row["obs_id"], "o1", "{label}: {row}");
    match family {
        Some(family) => assert_eq!(row["patient_family"], family, "{label}: {row}"),
        None => assert!(row["patient_family"].is_null(), "{label}: {row}"),
    }
}

/// Runs [`resolve_view`] through `$sql-run` and returns the status and body.
async fn sql_run(server: &TestServer) -> (StatusCode, String) {
    let response = server
        .post("/$sql-run")
        .json(&json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": resolve_view()}
            ]
        }))
        .await;
    (response.status_code(), response.text())
}

/// The rows `$sql-run` answers with, which must be a `200`.
async fn sql_run_rows(server: &TestServer, label: &str) -> Vec<Value> {
    let (status, body) = sql_run(server).await;
    assert_eq!(status, StatusCode::OK, "{label}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{label}: {e}: {body}"))
}

/// Runs [`resolve_view`] through `$sql-export` to completion and returns the
/// rows of every output file.
async fn sql_export_rows(server: &TestServer, label: &str) -> Vec<Value> {
    let submit = server
        .post("/$sql-export")
        .add_header(PREFER, HeaderValue::from_static("respond-async"))
        .json(&resolve_view())
        .await;
    assert_eq!(
        submit.status_code(),
        StatusCode::ACCEPTED,
        "{label}: {}",
        submit.text()
    );
    let status_url = submit
        .headers()
        .get("content-location")
        .expect("kick-off names the status URL")
        .to_str()
        .unwrap()
        .to_string();

    let mut manifest = None;
    for _ in 0..80 {
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        let poll = server.get(&status_url).await;
        match poll.status_code() {
            StatusCode::SEE_OTHER => {
                let result_url = poll
                    .headers()
                    .get(axum::http::header::LOCATION)
                    .expect("a finished job redirects to its result")
                    .to_str()
                    .unwrap()
                    .to_string();
                let result = server.get(&result_url).await;
                assert_eq!(
                    result.status_code(),
                    StatusCode::OK,
                    "{label}: {}",
                    result.text()
                );
                manifest = Some(result.json::<Value>());
                break;
            }
            StatusCode::ACCEPTED => continue,
            other => panic!("{label}: unexpected poll status {other}: {}", poll.text()),
        }
    }
    let manifest = manifest.unwrap_or_else(|| panic!("{label}: export did not finish"));

    let locations: Vec<String> = manifest["parameter"]
        .as_array()
        .expect("manifest parameters")
        .iter()
        .filter(|p| p["name"].as_str() == Some("output"))
        .flat_map(|p| p["part"].as_array().into_iter().flatten())
        .filter(|p| p["name"].as_str() == Some("location"))
        .filter_map(|p| p["valueUri"].as_str())
        .map(path_of)
        .collect();
    assert!(!locations.is_empty(), "{label}: no output in {manifest}");

    let mut rows = Vec::new();
    for location in &locations {
        let download = server.get(location).await;
        assert_eq!(
            download.status_code(),
            StatusCode::OK,
            "{label}: {}",
            download.text()
        );
        for line in download.text().lines().filter(|l| !l.trim().is_empty()) {
            rows.push(
                serde_json::from_str(line).unwrap_or_else(|e| panic!("{label}: {e}: {line}")),
            );
        }
    }
    rows
}

/// Tokens that may read Observation but hold no unrestricted grant on
/// Patient.
const WITHOUT_PATIENT: [&str; 3] = [
    "user/Observation.rs",
    "user/Observation.rs user/Practitioner.rs",
    "user/Observation.rs patient/Patient.rs",
];

/// Tokens that may read both Observation and Patient directly.
const WITH_PATIENT: [&str; 3] = [
    "user/Observation.rs user/Patient.rs",
    "user/Observation.rs user/Patient.r",
    "system/*.rs",
];

#[tokio::test]
async fn sql_run_does_not_resolve_a_type_the_token_cannot_read() {
    for scopes in WITHOUT_PATIENT {
        let server = server(Some(scopes)).await;
        let (status, body) = sql_run(&server).await;
        assert_eq!(status, StatusCode::OK, "{scopes}: {body}");
        assert!(
            !body.contains("Smith"),
            "{scopes}: Patient data reached a token with no Patient grant: {body}"
        );
        let rows: Vec<Value> = serde_json::from_str(&body).expect("a JSON array of rows");
        assert_one_row(&rows, None, scopes);
    }
}

#[tokio::test]
async fn sql_run_resolves_a_type_the_token_can_read() {
    for scopes in WITH_PATIENT {
        let server = server(Some(scopes)).await;
        assert_one_row(&sql_run_rows(&server, scopes).await, Some("Smith"), scopes);
    }
}

#[tokio::test]
async fn sql_run_without_authentication_resolves_every_type() {
    let server = server(None).await;
    assert_one_row(
        &sql_run_rows(&server, "no principal").await,
        Some("Smith"),
        "no principal",
    );
}

#[tokio::test]
async fn sql_export_does_not_resolve_a_type_the_token_cannot_read() {
    for scopes in WITHOUT_PATIENT {
        let server = server(Some(scopes)).await;
        let rows = sql_export_rows(&server, scopes).await;
        assert_one_row(&rows, None, scopes);
    }
}

#[tokio::test]
async fn sql_export_resolves_a_type_the_token_can_read() {
    for scopes in WITH_PATIENT {
        let server = server(Some(scopes)).await;
        let rows = sql_export_rows(&server, scopes).await;
        assert_one_row(&rows, Some("Smith"), scopes);
    }
}

/// How a request carries its `patient` or `group` filter.
#[derive(Clone, Copy, Debug)]
enum Via {
    /// A `valueReference` entry of the `Parameters` body.
    Body,
    /// The query string.
    Query,
}

const BOTH: [Via; 2] = [Via::Body, Via::Query];

/// Runs [`resolve_view`] through `$sql-run` with the filter `name` (`patient`
/// or `group`) set to `reference`, and returns the status and body.
async fn sql_run_filtered(
    server: &TestServer,
    name: &str,
    reference: &str,
    via: Via,
) -> (StatusCode, String) {
    let mut parameters = vec![
        json!({"name": "_format", "valueCode": "json"}),
        json!({"name": "subjectResource", "resource": resolve_view()}),
    ];
    let mut request = server.post("/$sql-run");
    match via {
        Via::Body => {
            parameters.push(json!({"name": name, "valueReference": {"reference": reference}}));
        }
        Via::Query => request = request.add_query_param(name, reference),
    }
    let response = request
        .json(&json!({"resourceType": "Parameters", "parameter": parameters}))
        .await;
    (response.status_code(), response.text())
}

/// Kicks off a `$sql-export` of [`resolve_view`] with the filter `name` set
/// to `reference`, and returns the status and body. In the body the view is a
/// `subject` of a `Parameters` resource; on the query string the body is the
/// bare ViewDefinition.
async fn sql_export_kick_off(
    server: &TestServer,
    name: &str,
    reference: &str,
    via: Via,
) -> (StatusCode, String) {
    let request = server
        .post("/$sql-export")
        .add_header(PREFER, HeaderValue::from_static("respond-async"));
    let response = match via {
        Via::Body => {
            request
                .json(&json!({
                    "resourceType": "Parameters",
                    "parameter": [
                        {"name": "subject", "part": [
                            {"name": "subjectResource", "resource": resolve_view()}
                        ]},
                        {"name": name, "valueReference": {"reference": reference}}
                    ]
                }))
                .await
        }
        Via::Query => {
            request
                .add_query_param(name, reference)
                .json(&resolve_view())
                .await
        }
    };
    (response.status_code(), response.text())
}

/// The filters a test names: one that exists and one that does not, of each
/// kind.
const FILTERS: [(&str, &str, &str); 4] = [
    ("patient", "Patient/123", "Patient/missing"),
    ("group", "Group/g1", "Group/missing"),
    ("patient", "123", "missing"),
    ("group", "g1", "missing"),
];

/// Tokens that may read Observation but not what a `patient` filter reads.
const CANNOT_FILTER_BY_PATIENT: [&str; 3] = [
    "user/Observation.rs",
    "user/Observation.rs user/Group.rs",
    "user/Observation.rs patient/Patient.rs",
];

/// Tokens that may read Observation but not everything a `group` filter
/// reads.
const CANNOT_FILTER_BY_GROUP: [&str; 4] = [
    "user/Observation.rs",
    "user/Observation.rs user/Group.rs",
    "user/Observation.rs user/Patient.rs",
    "user/Observation.rs user/Group.rs patient/Patient.rs",
];

/// The tokens that may not use the filter `name`.
fn refused_scopes(name: &str) -> &'static [&'static str] {
    if name == "group" {
        &CANNOT_FILTER_BY_GROUP
    } else {
        &CANNOT_FILTER_BY_PATIENT
    }
}

/// The least a token needs to use the filter `name` on an Observation view.
fn granted_scopes(name: &str) -> &'static str {
    if name == "group" {
        "user/Observation.rs user/Group.rs user/Patient.rs"
    } else {
        "user/Observation.rs user/Patient.rs"
    }
}

#[tokio::test]
async fn sql_run_refuses_a_filter_the_token_cannot_read() {
    for (name, existing, missing) in FILTERS {
        for &scopes in refused_scopes(name) {
            let server = server(Some(scopes)).await;
            for via in BOTH {
                let label = format!("{scopes}, {name} {via:?}");
                let (status, body) = sql_run_filtered(&server, name, existing, via).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
                assert!(body.contains("OperationOutcome"), "{label}: {body}");
                assert!(
                    !body.contains("o1"),
                    "{label}: rows reached the token: {body}"
                );
                let (missing_status, missing_body) =
                    sql_run_filtered(&server, name, missing, via).await;
                assert_eq!(
                    missing_status,
                    StatusCode::FORBIDDEN,
                    "{label}: {missing_body}"
                );
                assert_eq!(
                    body, missing_body,
                    "{label}: the refusal tells an existing id from a missing one"
                );
            }
        }
    }
}

#[tokio::test]
async fn sql_run_filters_with_a_grant_on_what_the_filter_reads() {
    for (name, existing, missing) in FILTERS {
        for scopes in [granted_scopes(name), "system/*.rs"] {
            let server = server(Some(scopes)).await;
            for via in BOTH {
                let label = format!("{scopes}, {name} {via:?}");
                let (status, body) = sql_run_filtered(&server, name, existing, via).await;
                assert_eq!(status, StatusCode::OK, "{label}: {body}");
                let rows: Vec<Value> =
                    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{label}: {e}: {body}"));
                assert_one_row(&rows, Some("Smith"), &label);

                let (status, body) = sql_run_filtered(&server, name, missing, via).await;
                assert!(
                    status.is_client_error() && status != StatusCode::FORBIDDEN,
                    "{label}: {status}: {body}"
                );
            }
        }
    }
}

#[tokio::test]
async fn sql_run_without_authentication_filters_without_a_grant() {
    let server = server(None).await;
    for (name, existing, _) in FILTERS {
        for via in BOTH {
            let label = format!("no principal, {name} {via:?}");
            let (status, body) = sql_run_filtered(&server, name, existing, via).await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            let rows: Vec<Value> =
                serde_json::from_str(&body).unwrap_or_else(|e| panic!("{label}: {e}: {body}"));
            assert_one_row(&rows, Some("Smith"), &label);
        }
    }
}

#[tokio::test]
async fn sql_export_refuses_a_filter_the_token_cannot_read() {
    for (name, existing, missing) in FILTERS {
        for &scopes in refused_scopes(name) {
            let server = server(Some(scopes)).await;
            for via in BOTH {
                let label = format!("{scopes}, {name} {via:?}");
                let (status, body) = sql_export_kick_off(&server, name, existing, via).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
                assert!(body.contains("OperationOutcome"), "{label}: {body}");
                let (missing_status, missing_body) =
                    sql_export_kick_off(&server, name, missing, via).await;
                assert_eq!(
                    missing_status,
                    StatusCode::FORBIDDEN,
                    "{label}: {missing_body}"
                );
                assert_eq!(
                    body, missing_body,
                    "{label}: the refusal tells an existing id from a missing one"
                );
            }
        }
    }
}

#[tokio::test]
async fn sql_export_filters_with_a_grant_on_what_the_filter_reads() {
    for (name, existing, missing) in FILTERS {
        for scopes in [granted_scopes(name), "system/*.rs"] {
            let server = server(Some(scopes)).await;
            for via in BOTH {
                let label = format!("{scopes}, {name} {via:?}");
                let (status, body) = sql_export_kick_off(&server, name, existing, via).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{label}: {body}");
                let (status, body) = sql_export_kick_off(&server, name, missing, via).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
            }
        }
    }
}

#[tokio::test]
async fn sql_export_without_authentication_filters_without_a_grant() {
    for (name, existing, _) in FILTERS {
        let server = server(None).await;
        for via in BOTH {
            let (status, body) = sql_export_kick_off(&server, name, existing, via).await;
            assert_eq!(
                status,
                StatusCode::ACCEPTED,
                "no principal, {name} {via:?}: {body}"
            );
        }
    }
}
