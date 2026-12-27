//! `$validate` and `Patient/$everything` invoked from a Bundle entry (#868).
//!
//! The entry answers what the direct request answers, under the same scopes. In
//! a transaction, missing scope or unusable inputs fail the bundle before
//! anything is written, and the operation runs after the commit.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderValue, StatusCode, header::CONTENT_TYPE};
use axum::middleware::Next;
use axum_test::{TestResponse, TestServer};
use helios_audit::AuditSink;
use helios_auth::{AuthConfig, LaunchContext, Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use serde_json::{Value, json};

const TENANT: &str = "test-tenant";

fn tenant() -> TenantContext {
    TenantContext::new(TenantId::new(TENANT), TenantPermissions::full_access())
}

/// Retains every event the Bundle handler records.
#[derive(Clone, Default)]
struct CollectorSink(Arc<Mutex<Vec<Value>>>);

#[async_trait::async_trait]
impl AuditSink for CollectorSink {
    async fn record(&self, event: helios_fhir::r4::AuditEvent) {
        self.0
            .lock()
            .unwrap()
            .push(serde_json::to_value(event).unwrap());
    }
    async fn flush(&self) {}
    fn name(&self) -> &str {
        "collector"
    }
}

struct Harness {
    audit: CollectorSink,
    server: TestServer,
    backend: Arc<SqliteBackend>,
}

impl Harness {
    /// Two patients with an Observation each. `caller` is the principal's
    /// scopes and launch patient; `None` runs without authentication.
    async fn new(caller: Option<(&str, Option<&str>)>) -> Self {
        let backend = Arc::new(
            SqliteBackend::with_config(
                ":memory:",
                SqliteBackendConfig {
                    data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
                    ..Default::default()
                },
            )
            .expect("create SQLite backend"),
        );
        backend.init_schema().expect("init schema");
        for n in ["1", "2"] {
            for resource in [
                json!({"resourceType": "Patient", "id": format!("p{n}")}),
                json!({"resourceType": "Observation", "id": format!("o{n}"), "status": "final",
                       "code": {"text": "x"},
                       "subject": {"reference": format!("Patient/p{n}")}}),
            ] {
                let resource_type = resource["resourceType"].as_str().unwrap().to_string();
                backend
                    .create(&tenant(), &resource_type, resource, FhirVersion::R4)
                    .await
                    .expect("seed");
            }
        }
        let config = ServerConfig {
            base_url: "http://localhost:8080".to_string(),
            default_tenant: TENANT.to_string(),
            ..ServerConfig::for_testing()
        };
        let audit = CollectorSink::default();
        let state = helios_rest::AppState::with_auth_and_audit(
            Arc::clone(&backend),
            config,
            AuthConfig::default(),
            None,
            Some(Arc::new(audit.clone())),
            "Device/hfs",
        );
        let principal = caller.map(|(scopes, patient)| Principal {
            subject: "client".to_string(),
            issuer: "https://issuer.example".to_string(),
            tenant_id: Some(TENANT.to_string()),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            launch_context: patient.map(|id| LaunchContext {
                patient: Some(id.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let app = helios_rest::routing::fhir_routes::create_routes(state).layer(
            axum::middleware::from_fn(move |mut request: axum::extract::Request, next: Next| {
                let principal = principal.clone();
                async move {
                    if let Some(principal) = principal {
                        request.extensions_mut().insert(principal);
                    }
                    next.run(request).await
                }
            }),
        );
        Self {
            audit,
            server: TestServer::new(app).expect("test server"),
            backend,
        }
    }

    async fn bundle(&self, bundle_type: &str, entries: Vec<Value>) -> TestResponse {
        self.server
            .post("/")
            .add_header("x-tenant-id", HeaderValue::from_static(TENANT))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&json!({ "resourceType": "Bundle", "type": bundle_type, "entry": entries }))
            .await
    }

    /// The response entries of a Bundle that is answered `200`.
    async fn entries(&self, bundle_type: &str, entries: Vec<Value>) -> Vec<Value> {
        let response = self.bundle(bundle_type, entries).await;
        response.assert_status_ok();
        response.json::<Value>()["entry"]
            .as_array()
            .expect("entry array")
            .clone()
    }

    async fn direct_get(&self, path: &str) -> Value {
        let response = self
            .server
            .get(path)
            .add_header("x-tenant-id", HeaderValue::from_static(TENANT))
            .await;
        response.assert_status_ok();
        response.json()
    }

    async fn patients(&self) -> u64 {
        self.backend
            .count(&tenant(), Some("Patient"))
            .await
            .expect("count")
    }
}

fn get(url: &str) -> Value {
    json!({ "request": { "method": "GET", "url": url } })
}

fn post(url: &str, resource: Value) -> Value {
    json!({ "request": { "method": "POST", "url": url }, "resource": resource })
}

fn status(entry: &Value) -> &str {
    entry["response"]["status"].as_str().unwrap_or_default()
}

/// `Type/id` of every resource in a searchset, sorted.
fn members(bundle: &Value) -> Vec<String> {
    assert_eq!(bundle["type"], "searchset", "{bundle}");
    let mut found: Vec<String> = bundle["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["search"]["mode"] != "outcome")
        .map(|entry| {
            format!(
                "{}/{}",
                entry["resource"]["resourceType"].as_str().unwrap(),
                entry["resource"]["id"].as_str().unwrap()
            )
        })
        .collect();
    found.sort();
    found
}

fn has_error(outcome: &Value) -> bool {
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
    outcome["issue"]
        .as_array()
        .expect("issues")
        .iter()
        .any(|issue| issue["severity"] == "error")
}

/// An Observation without its mandatory `status` and `code`.
fn invalid_observation() -> Value {
    json!({ "resourceType": "Observation", "id": "bad" })
}

#[tokio::test]
async fn everything_answers_what_the_direct_request_answers_in_both_arms() {
    let harness = Harness::new(None).await;
    let direct = harness.direct_get("/Patient/p1/$everything").await;
    assert_eq!(members(&direct), ["Observation/o1", "Patient/p1"]);

    for bundle_type in ["batch", "transaction"] {
        let entries = harness
            .entries(
                bundle_type,
                vec![
                    get("Patient/p1/$everything"),
                    get("http://localhost:8080/Patient/p1/%24everything"),
                    post(
                        "Patient/p1/$everything",
                        json!({ "resourceType": "Parameters",
                                "parameter": [{ "name": "_type", "valueCode": "Observation" }] }),
                    ),
                    get("Patient/$everything"),
                ],
            )
            .await;
        for entry in &entries {
            assert_eq!(status(entry), "200 OK", "{bundle_type}: {entry}");
        }
        assert_eq!(entries[0]["resource"]["entry"], direct["entry"]);
        assert_eq!(entries[0]["resource"]["link"], direct["link"]);
        assert_eq!(members(&entries[1]["resource"]), members(&direct));
        assert_eq!(
            members(&entries[2]["resource"]),
            members(
                &harness
                    .direct_get("/Patient/p1/$everything?_type=Observation")
                    .await
            )
        );
        assert_eq!(members(&entries[3]["resource"]).len(), 4);
    }
}

#[tokio::test]
async fn validate_reports_the_submitted_and_the_stored_resource() {
    let harness = Harness::new(None).await;
    for bundle_type in ["batch", "transaction"] {
        let entries = harness
            .entries(
                bundle_type,
                vec![
                    post("Observation/$validate", invalid_observation()),
                    post(
                        "Observation/$validate",
                        json!({ "resourceType": "Parameters", "parameter": [
                            { "name": "resource", "resource": invalid_observation() }] }),
                    ),
                    post("Observation/o1/$validate", invalid_observation()),
                    get("Observation/o1/$validate"),
                    post(
                        "Patient/$validate?mode=delete",
                        json!({ "resourceType": "Parameters" }),
                    ),
                ],
            )
            .await;
        for (entry, invalid) in entries.iter().zip([true, true, true, false, false]) {
            assert_eq!(status(entry), "200 OK", "{bundle_type}: {entry}");
            assert_eq!(has_error(&entry["resource"]), invalid, "{entry}");
        }
    }
    let stored = harness
        .backend
        .read(&tenant(), "Observation", "bad")
        .await
        .expect("read");
    assert!(stored.is_none(), "$validate stores nothing");
}

#[tokio::test]
async fn a_batch_reports_each_failure_and_runs_the_siblings() {
    let harness = Harness::new(None).await;
    let entries = harness
        .entries(
            "batch",
            vec![
                get("Patient/none/$everything"),
                get("Patient/p1/$everything?bogus=1"),
                post("Patient/$validate", invalid_observation()),
                json!({ "request": { "method": "POST", "url": "Patient/$validate" } }),
                post("Patinet/$validate", json!({ "resourceType": "Patient" })),
                get("Observation/none/$validate"),
                post("Patient", json!({ "resourceType": "Patient" })),
            ],
        )
        .await;
    let found: Vec<&str> = entries.iter().map(status).collect();
    assert_eq!(
        found,
        [
            "404 Not Found",
            "400 Bad Request",
            "400 Bad Request",
            "400 Bad Request",
            "404 Not Found",
            "404 Not Found",
            "201 Created",
        ]
    );
}

#[tokio::test]
async fn a_transaction_refuses_bad_inputs_before_it_writes() {
    let harness = Harness::new(None).await;
    for bad in [
        get("Patient/p1/$everything?_count=0"),
        get("Patient/p1/$everything?_cursor=garbage"),
        post("Patient/$validate", invalid_observation()),
        post(
            "Patient/$validate?mode=profile",
            json!({"resourceType": "Patient"}),
        ),
    ] {
        let response = harness
            .bundle(
                "transaction",
                vec![post("Patient", json!({ "resourceType": "Patient" })), bad],
            )
            .await;
        response.assert_status(StatusCode::BAD_REQUEST);
        let outcome: Value = response.json();
        assert!(outcome.to_string().contains("Entry 1"), "{outcome}");
        assert_eq!(harness.patients().await, 2, "nothing was written");
    }
}

/// The operation runs after the commit: it sees the bundle's writes, and its
/// own failure cannot undo them.
#[tokio::test]
async fn a_transaction_runs_the_operation_on_the_committed_state() {
    let harness = Harness::new(None).await;
    let entries = harness
        .entries(
            "transaction",
            vec![
                get("Patient/p3/$everything"),
                get("Patient/none/$everything"),
                json!({ "request": { "method": "PUT", "url": "Patient/p3" },
                        "resource": { "resourceType": "Patient", "id": "p3" } }),
            ],
        )
        .await;
    assert_eq!(status(&entries[0]), "200 OK");
    assert_eq!(members(&entries[0]["resource"]), ["Patient/p3"]);
    assert_eq!(status(&entries[1]), "404 Not Found");
    assert_eq!(status(&entries[2]), "201 Created");
    assert_eq!(harness.patients().await, 3);
}

#[tokio::test]
async fn an_entry_needs_the_scope_of_the_direct_request() {
    // `$validate` is a create when it submits a resource, a read otherwise, and
    // `$everything` a Patient read.
    let harness = Harness::new(Some(("user/Observation.rs", None))).await;
    let entries = harness
        .entries(
            "batch",
            vec![
                get("Observation/o1/$validate"),
                post("Observation/$validate", invalid_observation()),
                get("Patient/p1/$everything"),
            ],
        )
        .await;
    assert_eq!(status(&entries[0]), "200 OK");
    for entry in &entries[1..] {
        assert_eq!(status(entry), "403 Forbidden", "{entry}");
        assert!(entry.get("resource").is_none(), "{entry}");
    }

    let harness = Harness::new(Some(("user/Patient.c", None))).await;
    let response = harness
        .bundle(
            "transaction",
            vec![
                post("Patient", json!({ "resourceType": "Patient" })),
                get("Patient/p1/$everything"),
            ],
        )
        .await;
    response.assert_status(StatusCode::FORBIDDEN);
    assert_eq!(harness.patients().await, 2, "nothing was written");
}

/// The walk returns only types the token covers, as the direct request does.
#[tokio::test]
async fn everything_keeps_to_the_granted_types() {
    let harness = Harness::new(Some(("user/Patient.rs", None))).await;
    for bundle_type in ["batch", "transaction"] {
        let entries = harness
            .entries(bundle_type, vec![get("Patient/p1/$everything")])
            .await;
        assert_eq!(members(&entries[0]["resource"]), ["Patient/p1"]);
    }
}

#[tokio::test]
async fn a_patient_scope_reaches_the_launch_patient_only() {
    let harness = Harness::new(Some(("patient/*.cruds", Some("p1")))).await;
    let entries = harness
        .entries(
            "batch",
            vec![
                get("Patient/p1/$everything"),
                get("Patient/$everything"),
                get("Patient/p2/$everything"),
                get("http://localhost:8080/fhir/Patient/p2/$everything"),
                get("Observation/o1/$validate"),
            ],
        )
        .await;
    for entry in &entries[..2] {
        assert_eq!(status(entry), "200 OK", "{entry}");
        assert_eq!(
            members(&entry["resource"]),
            ["Observation/o1", "Patient/p1"]
        );
    }
    for entry in &entries[2..] {
        assert_eq!(status(entry), "403 Forbidden", "{entry}");
    }

    harness
        .bundle("transaction", vec![get("Patient/p1/$everything")])
        .await
        .assert_status_ok();
    harness
        .bundle("transaction", vec![get("Patient/p2/$everything")])
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

/// An operation entry is audited as an execution on what its URL names, never
/// as a read or a create, nor on the Bundle or OperationOutcome it answers with.
#[tokio::test]
async fn an_operation_entry_is_audited_as_an_execution() {
    for bundle_type in ["batch", "transaction"] {
        let harness = Harness::new(None).await;
        harness
            .entries(
                bundle_type,
                vec![
                    get("Patient/p1/$everything"),
                    get("Observation/o1/$validate"),
                ],
            )
            .await;
        // Recorded from spawned tasks, after the response.
        for _ in 0..200 {
            if harness.audit.0.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let events = harness.audit.0.lock().unwrap().clone();
        assert_eq!(events.len(), 2, "{events:?}");
        for target in ["Patient/p1", "Observation/o1"] {
            let event = events
                .iter()
                .find(|event| {
                    event["entity"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|entity| entity["what"]["reference"] == target)
                })
                .unwrap_or_else(|| panic!("no event names {target}: {events:?}"));
            assert_eq!(event["action"], "E", "{event}");
            assert_eq!(event["outcome"], "0", "{event}");
        }
    }
}
