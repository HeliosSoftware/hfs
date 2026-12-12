//! `HFS_REFERENCE_POLICY` (#3609): with `enforced`, a write whose literal
//! reference does not resolve in the request's own tenant is refused, on the
//! resource endpoints and in batch and transaction entries alike; with
//! `local`, a reference to another server is. Off, a reference is stored as
//! it was sent.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum_test::{TestResponse, TestServer};
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, LaunchContext, Principal, ScopeSet};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::config::ReferencePolicyConfig;
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");
const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");

const ENFORCED: ReferencePolicyConfig = ReferencePolicyConfig {
    enforced: true,
    local: false,
};
const LOCAL: ReferencePolicyConfig = ReferencePolicyConfig {
    enforced: false,
    local: true,
};
const OFF: ReferencePolicyConfig = ReferencePolicyConfig {
    enforced: false,
    local: false,
};

fn backend() -> SqliteBackend {
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        },
    )
    .expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    backend
}

fn config(policy: ReferencePolicyConfig) -> ServerConfig {
    ServerConfig {
        reference_policy: policy,
        ..ServerConfig::for_testing()
    }
}

fn server(policy: ReferencePolicyConfig) -> TestServer {
    TestServer::new(helios_rest::create_app_with_config(
        backend(),
        config(policy),
    ))
    .expect("test server")
}

fn observation(subject: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "status": "final",
        "code": {"text": "demo"},
        "subject": {"reference": subject}
    })
}

async fn put(server: &TestServer, resource_type: &str, id: &str) {
    server
        .put(&format!("/{resource_type}/{id}"))
        .json(&json!({"resourceType": resource_type, "id": id}))
        .await
        .assert_status(StatusCode::CREATED);
}

/// `422`, with an issue that names the element holding the broken reference.
fn assert_refused(response: TestResponse, code: &str, expression: &str) {
    assert_eq!(
        response.status_code(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.text()
    );
    let outcome: Value = response.json();
    assert_eq!(outcome["resourceType"], "OperationOutcome");
    let issue = &outcome["issue"][0];
    assert_eq!(issue["code"], code, "{outcome}");
    assert_eq!(issue["expression"][0], expression, "{outcome}");
}

fn bundle(kind: &str, entries: Vec<Value>) -> Value {
    json!({"resourceType": "Bundle", "type": kind, "entry": entries})
}

fn post_entry(full_url: &str, resource: Value) -> Value {
    json!({
        "fullUrl": full_url,
        "request": {"method": "POST", "url": resource["resourceType"]},
        "resource": resource,
    })
}

async fn count(server: &TestServer, resource_type: &str) -> u64 {
    let bundle: Value = server
        .get(&format!("/{resource_type}?_summary=count"))
        .await
        .json();
    bundle["total"].as_u64().expect("a count")
}

#[tokio::test]
async fn off_stores_a_reference_as_it_was_sent() {
    let server = server(OFF);
    server
        .post("/Observation")
        .json(&observation("Patient/does-not-exist"))
        .await
        .assert_status(StatusCode::CREATED);
    let metadata: Value = server.get("/metadata").await.json();
    for resource in metadata["rest"][0]["resource"].as_array().unwrap() {
        assert!(resource.get("referencePolicy").is_none(), "{resource}");
    }
}

#[tokio::test]
async fn enforced_refuses_a_create_whose_reference_does_not_resolve() {
    let server = server(ENFORCED);
    assert_refused(
        server
            .post("/Observation")
            .json(&observation("Patient/does-not-exist"))
            .await,
        "not-found",
        "Observation.subject",
    );
    assert_eq!(count(&server, "Observation").await, 0);

    put(&server, "Patient", "p1").await;
    for subject in [
        "Patient/p1",
        "Patient/p1/_history/1",
        // This server's own base.
        "http://localhost:0/Patient/p1",
        // Another server is `local`'s business.
        "https://other.example/fhir/Patient/1",
    ] {
        server
            .post("/Observation")
            .json(&observation(subject))
            .await
            .assert_status(StatusCode::CREATED);
    }

    // A deleted resource does not resolve.
    server
        .delete("/Patient/p1")
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_refused(
        server
            .post("/Observation")
            .json(&observation("Patient/p1"))
            .await,
        "not-found",
        "Observation.subject",
    );
}

#[tokio::test]
async fn enforced_names_every_broken_reference() {
    let server = server(ENFORCED);
    let response = server
        .post("/Encounter")
        .json(&json!({
            "resourceType": "Encounter",
            "status": "finished",
            "class": {"code": "AMB"},
            "subject": {"reference": "Patient/nobody"},
            "serviceProvider": {"reference": "Organization/nowhere"},
            "participant": [{"individual": {"reference": "urn:uuid:5f0e0c1c-0000-4000-8000-000000000001"}}],
            "partOf": {"reference": "Encounter?identifier=x"},
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
    let outcome: Value = response.json();
    let mut expressions: Vec<&str> = outcome["issue"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["expression"][0].as_str().unwrap())
        .collect();
    expressions.sort_unstable();
    assert_eq!(
        expressions,
        [
            "Encounter.partOf",
            "Encounter.participant[0].individual",
            "Encounter.serviceProvider",
            "Encounter.subject",
        ]
    );
}

/// The check looks in the caller's tenant only: an id another tenant holds is
/// a missing resource, so a write cannot be used to probe for it.
#[tokio::test]
async fn enforced_resolves_within_the_requests_tenant() {
    let server = server(ENFORCED);
    server
        .put("/Patient/shared-id")
        .add_header(X_TENANT_ID, HeaderValue::from_static("clinic-a"))
        .json(&json!({"resourceType": "Patient", "id": "shared-id"}))
        .await
        .assert_status(StatusCode::CREATED);

    let in_b = server
        .post("/Observation")
        .add_header(X_TENANT_ID, HeaderValue::from_static("clinic-b"))
        .json(&observation("Patient/shared-id"))
        .await;
    let never_existed = server
        .post("/Observation")
        .add_header(X_TENANT_ID, HeaderValue::from_static("clinic-b"))
        .json(&observation("Patient/never-existed"))
        .await;
    // The two refusals differ only in the id the client itself sent.
    assert_eq!(
        in_b.text().replace("shared-id", "ID"),
        never_existed.text().replace("never-existed", "ID")
    );
    assert_refused(in_b, "not-found", "Observation.subject");

    server
        .post("/Observation")
        .add_header(X_TENANT_ID, HeaderValue::from_static("clinic-a"))
        .json(&observation("Patient/shared-id"))
        .await
        .assert_status(StatusCode::CREATED);
}

#[tokio::test]
async fn enforced_checks_updates_and_lets_a_resource_refer_to_itself() {
    let server = server(ENFORCED);
    let mut body = observation("Patient/missing");
    body["id"] = json!("o1");
    assert_refused(
        server.put("/Observation/o1").json(&body).await,
        "not-found",
        "Observation.subject",
    );

    // The PUT that creates a resource may refer to that resource.
    server
        .put("/Observation/o1")
        .json(&json!({
            "resourceType": "Observation",
            "id": "o1",
            "status": "final",
            "code": {"text": "demo"},
            "derivedFrom": [{"reference": "Observation/o1"}],
        }))
        .await
        .assert_status(StatusCode::CREATED);

    // A conditional update is checked like any other.
    assert_refused(
        server
            .put("/Observation?identifier=urn:x|1")
            .json(&observation("Patient/missing"))
            .await,
        "not-found",
        "Observation.subject",
    );
}

/// A patch answers for the references it introduces. One the stored resource
/// already held, and that has since gone, does not stop an unrelated patch.
#[tokio::test]
async fn enforced_checks_the_references_a_patch_introduces() {
    let server = server(ENFORCED);
    put(&server, "Patient", "p1").await;
    let mut body = observation("Patient/p1");
    body["id"] = json!("o1");
    server
        .put("/Observation/o1")
        .json(&body)
        .await
        .assert_status(StatusCode::CREATED);
    server
        .delete("/Patient/p1")
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let patch = |document: Value| {
        server
            .patch("/Observation/o1")
            .add_header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json-patch+json"),
            )
            .bytes(document.to_string().into())
    };
    patch(json!([{"op": "replace", "path": "/status", "value": "amended"}]))
        .await
        .assert_status_ok();
    assert_refused(
        patch(json!([{"op": "replace", "path": "/subject/reference", "value": "Patient/p2"}]))
            .await,
        "not-found",
        "Observation.subject",
    );
    assert_refused(
        patch(json!([{"op": "add", "path": "/encounter", "value": {"reference": "Encounter/e"}}]))
            .await,
        "not-found",
        "Observation.encounter",
    );
    put(&server, "Patient", "p2").await;
    patch(json!([{"op": "replace", "path": "/subject/reference", "value": "Patient/p2"}]))
        .await
        .assert_status_ok();
}

#[tokio::test]
async fn a_transaction_resolves_its_own_entries_and_stores_nothing_when_one_reference_breaks() {
    let server = server(ENFORCED);
    put(&server, "Organization", "to-delete").await;

    let patient = "urn:uuid:5f0e0c1c-0000-4000-8000-000000000001";
    let good = bundle(
        "transaction",
        vec![
            post_entry(
                "urn:uuid:5f0e0c1c-0000-4000-8000-000000000002",
                observation(patient),
            ),
            post_entry(patient, json!({"resourceType": "Patient"})),
            json!({
                "request": {"method": "PUT", "url": "Organization/org1"},
                "resource": {"resourceType": "Organization", "id": "org1"},
            }),
            post_entry(
                "urn:uuid:5f0e0c1c-0000-4000-8000-000000000003",
                json!({
                    "resourceType": "Encounter",
                    "status": "finished",
                    "class": {"code": "AMB"},
                    "serviceProvider": {"reference": "Organization/org1"},
                }),
            ),
        ],
    );
    let response = server.post("/").json(&good).await;
    response.assert_status_ok();
    assert_eq!(count(&server, "Observation").await, 1);

    // One entry points at nothing: nothing of the bundle is stored.
    let mut entries = good["entry"].as_array().unwrap().clone();
    entries[3]["resource"]["serviceProvider"]["reference"] = json!("Organization/nowhere");
    let response = server.post("/").json(&bundle("transaction", entries)).await;
    assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
    let outcome: Value = response.json();
    assert_eq!(
        outcome["issue"][0]["expression"][0],
        "Encounter.serviceProvider"
    );
    assert!(
        outcome["issue"][0]["details"]["text"]
            .as_str()
            .unwrap()
            .starts_with("Entry 3: "),
        "{outcome}"
    );
    assert_eq!(count(&server, "Observation").await, 1);
    assert_eq!(count(&server, "Patient").await, 1);

    // A `urn:uuid:` no entry carries, and a resource the bundle deletes.
    for (reference, entries) in [
        ("urn:uuid:5f0e0c1c-0000-4000-8000-00000000ffff", vec![]),
        (
            "Organization/to-delete",
            vec![json!({"request": {"method": "DELETE", "url": "Organization/to-delete"}})],
        ),
    ] {
        let mut entries = entries;
        entries.push(post_entry(
            "urn:uuid:5f0e0c1c-0000-4000-8000-000000000004",
            json!({
                "resourceType": "Encounter",
                "status": "finished",
                "class": {"code": "AMB"},
                "serviceProvider": {"reference": reference},
            }),
        ));
        assert_refused(
            server.post("/").json(&bundle("transaction", entries)).await,
            "not-found",
            "Encounter.serviceProvider",
        );
    }
    server
        .get("/Organization/to-delete")
        .await
        .assert_status_ok();
}

#[tokio::test]
async fn a_transaction_patch_entry_is_held_to_the_references_it_introduces() {
    let server = server(ENFORCED);
    put(&server, "Patient", "p1").await;
    let mut body = observation("Patient/p1");
    body["id"] = json!("o1");
    server
        .put("/Observation/o1")
        .json(&body)
        .await
        .assert_status(StatusCode::CREATED);

    let patch = |subject: &str| {
        bundle(
            "transaction",
            vec![
                post_entry(
                    "urn:uuid:5f0e0c1c-0000-4000-8000-000000000009",
                    json!({"resourceType": "Patient"}),
                ),
                json!({
                    "request": {"method": "PATCH", "url": "Observation/o1"},
                    "resource": {"resourceType": "Parameters", "parameter": [{
                        "name": "operation",
                        "part": [
                            {"name": "type", "valueCode": "replace"},
                            {"name": "path", "valueString": "Observation.subject"},
                            {"name": "value", "valueReference": {"reference": subject}},
                        ],
                    }]},
                }),
            ],
        )
    };
    let response = server.post("/").json(&patch("Patient/nobody")).await;
    assert!(
        response.status_code().is_client_error(),
        "{}",
        response.text()
    );
    assert!(
        response.text().contains("Observation.subject"),
        "{}",
        response.text()
    );
    // Rolled back with its sibling.
    assert_eq!(count(&server, "Patient").await, 1);
    let stored: Value = server.get("/Observation/o1").await.json();
    assert_eq!(stored["subject"]["reference"], "Patient/p1");

    put(&server, "Patient", "p2").await;
    server
        .post("/")
        .json(&patch("Patient/p2"))
        .await
        .assert_status_ok();
    let stored: Value = server.get("/Observation/o1").await.json();
    assert_eq!(stored["subject"]["reference"], "Patient/p2");
}

#[tokio::test]
async fn a_batch_judges_each_entry_on_its_own() {
    let server = server(ENFORCED);
    put(&server, "Patient", "p1").await;
    let response = server
        .post("/")
        .json(&bundle(
            "batch",
            vec![
                post_entry("urn:uuid:5f0e0c1c-0000-4000-8000-000000000001", observation("Patient/p1")),
                post_entry("urn:uuid:5f0e0c1c-0000-4000-8000-000000000002", observation("Patient/nobody")),
                json!({
                    "request": {"method": "PUT", "url": "Observation/o9"},
                    "resource": {
                        "resourceType": "Observation", "id": "o9", "status": "final",
                        "code": {"text": "demo"}, "subject": {"reference": "Patient/nobody"},
                    },
                }),
                json!({
                    "request": {"method": "PATCH", "url": "Patient/p1"},
                    "resource": {"resourceType": "Parameters", "parameter": [{
                        "name": "operation",
                        "part": [
                            {"name": "type", "valueCode": "add"},
                            {"name": "path", "valueString": "Patient"},
                            {"name": "name", "valueString": "managingOrganization"},
                            {"name": "value", "valueReference": {"reference": "Organization/nowhere"}},
                        ],
                    }]},
                }),
            ],
        ))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    let statuses: Vec<&str> = body["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["response"]["status"].as_str().unwrap())
        .collect();
    assert!(statuses[0].starts_with("201"), "{body}");
    for (index, expression) in [
        (1, "Observation.subject"),
        (2, "Observation.subject"),
        (3, "Patient.managingOrganization"),
    ] {
        assert!(statuses[index].starts_with("422"), "{body}");
        assert_eq!(
            body["entry"][index]["response"]["outcome"]["issue"][0]["expression"][0], expression,
            "{body}"
        );
    }
    assert_eq!(count(&server, "Observation").await, 1);
}

#[tokio::test]
async fn local_refuses_a_reference_to_another_server_and_checks_nothing_else() {
    let server = server(LOCAL);
    assert_refused(
        server
            .post("/Observation")
            .json(&observation("https://other.example/fhir/Patient/1"))
            .await,
        "business-rule",
        "Observation.subject",
    );
    for subject in ["Patient/does-not-exist", "http://localhost:0/Patient/x"] {
        server
            .post("/Observation")
            .json(&observation(subject))
            .await
            .assert_status(StatusCode::CREATED);
    }
}

/// An element named `reference` that is a URI, not a `Reference`, is not a
/// link to a resource.
#[tokio::test]
async fn an_element_that_is_not_a_reference_is_not_checked() {
    let server = server(ReferencePolicyConfig {
        enforced: true,
        local: true,
    });
    server
        .post("/DetectedIssue")
        .json(&json!({
            "resourceType": "DetectedIssue",
            "status": "final",
            "reference": "https://other.example/interaction",
        }))
        .await
        .assert_status(StatusCode::CREATED);
    // A contained resource is referred to by fragment, and so is the
    // container from inside it.
    server
        .post("/Observation")
        .json(&json!({
            "resourceType": "Observation",
            "status": "final",
            "code": {"text": "demo"},
            "contained": [{"resourceType": "Patient", "id": "p"}],
            "subject": {"reference": "#p"},
            "performer": [{"identifier": {"system": "urn:x", "value": "1"}}],
        }))
        .await
        .assert_status(StatusCode::CREATED);
}

#[tokio::test]
async fn metadata_declares_the_policy() {
    let server = server(ReferencePolicyConfig {
        enforced: true,
        local: true,
    });
    let metadata: Value = server.get("/metadata").await.json();
    let resources = metadata["rest"][0]["resource"].as_array().unwrap();
    let patient = resources
        .iter()
        .find(|resource| resource["type"] == "Patient")
        .unwrap();
    assert_eq!(patient["referencePolicy"], json!(["enforced", "local"]));
}

// --- Scopes ---------------------------------------------------------------

/// `system/*.cruds`.
const SYSTEM: &str = "system-token";
/// `system/Observation.cud`: writes Observations, reads nothing.
const WRITE_ONLY: &str = "write-only-token";
/// `system/Observation.cud system/Patient.r`.
const WRITE_AND_READ: &str = "write-and-read-token";
/// `patient/*.cruds` with `patient = p1`.
const P1: &str = "p1-token";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let (scopes, patient) = match token {
            SYSTEM => ("system/*.cruds", None),
            WRITE_ONLY => ("system/Observation.cud", None),
            WRITE_AND_READ => ("system/Observation.cud system/Patient.r", None),
            P1 => ("patient/*.cruds", Some("p1")),
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: format!("sub-{token}"),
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

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

async fn authenticated_server() -> TestServer {
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let server = TestServer::new(helios_rest::create_app_with_auth(
        backend(),
        config(ENFORCED),
        AuthConfig::default(),
        Some(auth),
        None,
    ))
    .expect("test server");
    for id in ["p1", "p2"] {
        server
            .put(&format!("/Patient/{id}"))
            .add_header(AUTHORIZATION, bearer(SYSTEM))
            .json(&json!({"resourceType": "Patient", "id": id}))
            .await
            .assert_status(StatusCode::CREATED);
    }
    server
}

/// Whether a resource exists is what a read of it answers, so the check is
/// judged as the token's read: without a grant on the referenced type the
/// write is refused the same way whether or not the resource is there.
#[tokio::test]
async fn a_token_that_may_not_read_the_referenced_type_learns_nothing() {
    let server = authenticated_server().await;
    let create = |token: &'static str, subject: &'static str| {
        server
            .post("/Observation")
            .add_header(AUTHORIZATION, bearer(token))
            .json(&observation(subject))
    };
    let there = create(WRITE_ONLY, "Patient/p1").await;
    let not_there = create(WRITE_ONLY, "Patient/zz").await;
    assert_eq!(
        there.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        there.text()
    );
    assert_eq!(not_there.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(
        there.text().replace("Patient/p1", "ID"),
        not_there.text().replace("Patient/zz", "ID")
    );

    create(WRITE_AND_READ, "Patient/p1")
        .await
        .assert_status(StatusCode::CREATED);
    assert_refused(
        create(WRITE_AND_READ, "Patient/zz").await,
        "not-found",
        "Observation.subject",
    );
}

/// Under a `patient/` grant a resource outside the launch patient's
/// compartment is answered exactly as a missing one.
#[tokio::test]
async fn a_patient_scope_resolves_inside_its_compartment_only() {
    let server = authenticated_server().await;
    let create = |performer: &'static str| {
        let mut body = observation("Patient/p1");
        body["performer"] = json!([{"reference": performer}]);
        server
            .post("/Observation")
            .add_header(AUTHORIZATION, bearer(P1))
            .json(&body)
    };
    create("Patient/p1")
        .await
        .assert_status(StatusCode::CREATED);
    let other_patient = create("Patient/p2").await;
    let nobody = create("Patient/zz").await;
    assert_eq!(
        other_patient.text().replace("Patient/p2", "ID"),
        nobody.text().replace("Patient/zz", "ID")
    );
    assert_refused(other_patient, "not-found", "Observation.performer[0]");
}
