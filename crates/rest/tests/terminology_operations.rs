//! Terminology operations forwarded to `HFS_TERMINOLOGY_SERVER` (#4230).
//!
//! A stub stands in for the terminology server, so these tests see exactly what
//! HFS sends and choose exactly what it gets back.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::{HeaderValue, StatusCode, header::CONTENT_TYPE};
use axum::middleware::Next;
use axum_test::{TestRequest, TestResponse, TestServer};
use helios_auth::{AuthConfig, LaunchContext, Principal, ScopeSet};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const TENANT: &str = "test-tenant";

fn tenant(id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
}

fn stored_value_set() -> Value {
    json!({
        "resourceType": "ValueSet", "id": "vs1", "url": "http://example.org/vs1",
        "status": "active",
        "compose": { "include": [{ "system": "http://loinc.org", "concept": [{ "code": "1963-8" }] }] }
    })
}

struct Harness {
    server: TestServer,
    backend: Arc<SqliteBackend>,
}

impl Harness {
    /// `terminology` is the configured server; `caller` the principal's scopes
    /// and launch patient, `None` for no authentication.
    async fn new(terminology: Option<String>, caller: Option<(&str, Option<&str>)>) -> Self {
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
        backend
            .create(
                &tenant(TENANT),
                "ValueSet",
                stored_value_set(),
                FhirVersion::R4,
            )
            .await
            .expect("seed");
        let config = ServerConfig {
            base_url: "http://localhost:8080".to_string(),
            default_tenant: TENANT.to_string(),
            terminology_server: terminology,
            ..ServerConfig::for_testing()
        };
        let state =
            helios_rest::AppState::with_auth(backend.clone(), config, AuthConfig::default(), None);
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
            server: TestServer::new(app).expect("test server"),
            backend,
        }
    }

    async fn forwarding_to(stub: &MockServer) -> Self {
        Self::new(Some(stub.uri()), None).await
    }

    fn get(&self, url: &str) -> TestRequest {
        self.server
            .get(url)
            .add_header("x-tenant-id", HeaderValue::from_static(TENANT))
    }

    fn post(&self, url: &str, body: &Value) -> TestRequest {
        self.server
            .post(url)
            .add_header("x-tenant-id", HeaderValue::from_static(TENANT))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(body)
    }

    async fn bundle(&self, bundle_type: &str, entries: Vec<Value>) -> TestResponse {
        self.post(
            "/",
            &json!({ "resourceType": "Bundle", "type": bundle_type, "entry": entries }),
        )
        .await
    }

    async fn patients(&self) -> u64 {
        self.backend
            .count(&tenant(TENANT), Some("Patient"))
            .await
            .expect("count")
    }
}

/// A stub that answers every operation with the resource type it returns.
async fn stub() -> MockServer {
    let stub = MockServer::start().await;
    for (operation, answer) in [
        ("/CodeSystem/$lookup", lookup_answer()),
        ("/CodeSystem/$validate-code", validate_answer()),
        ("/CodeSystem/$subsumes", validate_answer()),
        ("/ValueSet/$expand", expand_answer()),
        ("/ValueSet/$validate-code", validate_answer()),
        ("/ConceptMap/$translate", validate_answer()),
    ] {
        Mock::given(path(operation))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&stub)
            .await;
    }
    stub
}

/// A stub that answers everything with `response`.
async fn stub_answering(response: ResponseTemplate) -> MockServer {
    let stub = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(response)
        .mount(&stub)
        .await;
    stub
}

fn lookup_answer() -> Value {
    json!({ "resourceType": "Parameters",
            "parameter": [{ "name": "display", "valueString": "Bicarbonate" }] })
}

fn validate_answer() -> Value {
    json!({ "resourceType": "Parameters",
            "parameter": [{ "name": "result", "valueBoolean": true }] })
}

fn expand_answer() -> Value {
    json!({ "resourceType": "ValueSet", "status": "active", "expansion": { "total": 0 } })
}

fn coding() -> Value {
    json!({ "resourceType": "Parameters", "parameter": [
        { "name": "coding", "valueCoding": { "system": "http://loinc.org", "code": "1963-8" } }
    ] })
}

async fn received(stub: &MockServer) -> Vec<Request> {
    stub.received_requests()
        .await
        .expect("requests are recorded")
        .into_iter()
        // Something on a developer machine may probe every new listener.
        .filter(|request| request.url.path() != "/")
        .collect()
}

async fn only_request(stub: &MockServer) -> Request {
    let mut requests = received(stub).await;
    assert_eq!(requests.len(), 1, "{requests:?}");
    requests.remove(0)
}

fn entry(http_method: &str, url: &str, resource: Option<Value>) -> Value {
    let mut entry = json!({ "request": { "method": http_method, "url": url } });
    if let Some(resource) = resource {
        entry["resource"] = resource;
    }
    entry
}

#[tokio::test]
async fn every_type_level_operation_is_forwarded_as_sent() {
    for (route, target) in [
        ("/CodeSystem/$lookup", "/CodeSystem/$lookup"),
        ("/CodeSystem/$validate-code", "/CodeSystem/$validate-code"),
        ("/CodeSystem/$subsumes", "/CodeSystem/$subsumes"),
        ("/ValueSet/$expand", "/ValueSet/$expand"),
        ("/ValueSet/$validate-code", "/ValueSet/$validate-code"),
        ("/ConceptMap/$translate", "/ConceptMap/$translate"),
        // FHIR's own example transaction spells it this way.
        ("/ValueSet/$lookup", "/CodeSystem/$lookup"),
    ] {
        let stub = stub().await;
        let harness = Harness::forwarding_to(&stub).await;

        harness
            .get(&format!(
                "{route}?system=http%3A%2F%2Floinc.org&code=a%26b&property=x&property=y&_format=json"
            ))
            .await
            .assert_status_ok();
        harness.post(route, &coding()).await.assert_status_ok();

        let requests = received(&stub).await;
        assert_eq!(requests.len(), 2, "{route}");
        assert_eq!(requests[0].method.as_str(), "GET");
        assert_eq!(requests[0].url.path(), target);
        let query: Vec<(String, String)> = requests[0].url.query_pairs().into_owned().collect();
        let expected = [
            ("system", "http://loinc.org"),
            ("code", "a&b"),
            ("property", "x"),
            ("property", "y"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        assert_eq!(query, expected, "{route}");
        assert_eq!(requests[1].method.as_str(), "POST");
        assert_eq!(requests[1].url.path(), target);
        assert_eq!(requests[1].body_json::<Value>().unwrap(), coding());
    }
}

#[tokio::test]
async fn the_answer_is_returned_in_the_requested_format() {
    let stub = stub().await;
    let harness = Harness::forwarding_to(&stub).await;
    let response = harness.get("/CodeSystem/$lookup?code=x").await;
    response.assert_status_ok();
    assert_eq!(response.json::<Value>(), lookup_answer());

    let response = harness
        .get("/ValueSet/$expand?url=x")
        .add_header("accept", HeaderValue::from_static("application/fhir+json"))
        .await;
    assert_eq!(response.json::<Value>(), expand_answer());
}

#[tokio::test]
async fn query_parameters_of_a_post_are_added_to_its_body() {
    let stub = stub().await;
    let harness = Harness::forwarding_to(&stub).await;
    harness
        .post(
            "/ValueSet/$expand?count=5&activeOnly=true&url=http%3A%2F%2Fx&_pretty=true",
            &json!({ "resourceType": "Parameters",
                     "parameter": [{ "name": "filter", "valueString": "f" }] }),
        )
        .await
        .assert_status_ok();
    assert_eq!(
        only_request(&stub).await.body_json::<Value>().unwrap()["parameter"],
        json!([
            { "name": "filter", "valueString": "f" },
            { "name": "count", "valueInteger": 5 },
            { "name": "activeOnly", "valueBoolean": true },
            { "name": "url", "valueUri": "http://x" },
        ])
    );
}

#[tokio::test]
async fn credentials_stay_here_and_the_language_is_sent() {
    let stub = stub().await;
    let harness = Harness::forwarding_to(&stub).await;
    harness
        .get("/CodeSystem/$lookup?code=x")
        .add_header("authorization", HeaderValue::from_static("Bearer SECRET"))
        .add_header("cookie", HeaderValue::from_static("session=SECRET"))
        .add_header("accept-language", HeaderValue::from_static("de"))
        .await
        .assert_status_ok();
    let request = only_request(&stub).await;
    assert_eq!(request.headers["accept-language"], "de");
    assert!(!format!("{:?}", request.headers).contains("SECRET"));
    assert!(!format!("{:?}", request.headers).contains(TENANT));
}

#[tokio::test]
async fn a_stored_value_set_is_sent_with_the_request() {
    for operation in ["$expand", "$validate-code"] {
        let stub = stub().await;
        let harness = Harness::forwarding_to(&stub).await;
        harness
            .get(&format!("/ValueSet/vs1/{operation}?count=2"))
            .await
            .assert_status_ok();
        let request = only_request(&stub).await;
        assert_eq!(request.method.as_str(), "POST");
        assert_eq!(request.url.path(), format!("/ValueSet/{operation}"));
        let body: Value = request.body_json().unwrap();
        assert_eq!(
            body["parameter"][0],
            json!({ "name": "count", "valueInteger": 2 })
        );
        assert_eq!(body["parameter"][1]["name"], "valueSet");
        let sent = &body["parameter"][1]["resource"];
        assert_eq!(sent["url"], "http://example.org/vs1");
        assert_eq!(sent["compose"], stored_value_set()["compose"]);
    }
}

#[tokio::test]
async fn an_instance_operation_takes_an_empty_body() {
    let stub = stub().await;
    let harness = Harness::forwarding_to(&stub).await;
    let response = harness
        .server
        .post("/ValueSet/vs1/$expand")
        .add_header("x-tenant-id", HeaderValue::from_static(TENANT))
        .await;
    response.assert_status_ok();
}

#[tokio::test]
async fn an_instance_operation_refuses_what_it_cannot_answer() {
    let stub = stub().await;
    let harness = Harness::forwarding_to(&stub).await;
    // Naming another ValueSet than the URL does.
    for query in ["url=http%3A%2F%2Fx", "valueSetVersion=2"] {
        harness
            .get(&format!("/ValueSet/vs1/$expand?{query}"))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }
    harness
        .get("/ValueSet/vs1/$expand?count=many")
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    harness
        .post("/ValueSet/vs1/$expand", &stored_value_set())
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    harness
        .get("/ValueSet/missing/$expand")
        .await
        .assert_status(StatusCode::NOT_FOUND);
    // Another tenant's ValueSet.
    harness
        .server
        .get("/ValueSet/vs1/$expand")
        .add_header("x-tenant-id", HeaderValue::from_static("other-tenant"))
        .await
        .assert_status(StatusCode::NOT_FOUND);
    // No parameter carries these to the terminology server.
    for url in ["/ConceptMap/c1/$translate", "/CodeSystem/c1/$subsumes"] {
        let status = harness.get(url).await.status_code();
        assert!(status.is_client_error() || status.is_server_error());
    }
    assert!(received(&stub).await.is_empty());
}

#[tokio::test]
async fn without_a_terminology_server_the_operations_are_not_implemented() {
    let harness = Harness::new(None, None).await;
    for url in ["/ValueSet/$expand?url=x", "/ValueSet/vs1/$expand"] {
        let response = harness.get(url).await;
        response.assert_status(StatusCode::NOT_IMPLEMENTED);
        let outcome: Value = response.json();
        assert_eq!(outcome["issue"][0]["code"], "not-supported");
        assert!(
            outcome.to_string().contains("HFS_TERMINOLOGY_SERVER"),
            "{outcome}"
        );
    }
    let response = harness
        .bundle(
            "transaction",
            vec![
                entry("POST", "Patient", Some(json!({"resourceType": "Patient"}))),
                entry("POST", "ValueSet/$lookup", Some(coding())),
            ],
        )
        .await;
    response.assert_status(StatusCode::NOT_IMPLEMENTED);
    assert_eq!(harness.patients().await, 0);
}

#[tokio::test]
async fn a_refusal_of_the_terminology_server_is_passed_on() {
    let upstream = json!({
        "resourceType": "OperationOutcome",
        "text": { "status": "generated", "div": "<div>INTERNAL</div>" },
        "extension": [{ "url": "http://x", "valueString": "INTERNAL" }],
        "issue": [{
            "severity": "error", "code": "not-found",
            "details": { "text": "unknown code", "extension": "INTERNAL" },
            "diagnostics": "code zzz", "expression": ["code"], "debug": "INTERNAL"
        }]
    });
    for status in [400u16, 404, 409, 410, 422, 501] {
        let stub =
            stub_answering(ResponseTemplate::new(status).set_body_json(upstream.clone())).await;
        let harness = Harness::forwarding_to(&stub).await;
        let response = harness.get("/CodeSystem/$lookup?code=zzz").await;
        assert_eq!(response.status_code().as_u16(), status);
        assert_eq!(
            response.json::<Value>(),
            json!({ "resourceType": "OperationOutcome", "issue": [{
                "severity": "error", "code": "not-found",
                "details": { "text": "unknown code" },
                "diagnostics": "code zzz", "expression": ["code"]
            }] })
        );
    }
}

#[tokio::test]
async fn an_unusable_answer_is_not_relayed() {
    for (template, expected) in [
        // A refusal in anything but an OperationOutcome.
        (
            ResponseTemplate::new(404).set_body_string("INTERNAL page"),
            404,
        ),
        // About this server's own access, not the client's request.
        (
            ResponseTemplate::new(401).set_body_string("INTERNAL"),
            502u16,
        ),
        (ResponseTemplate::new(403).set_body_string("INTERNAL"), 502),
        (
            ResponseTemplate::new(302).insert_header("location", "http://192.0.2.1/INTERNAL"),
            502,
        ),
        (
            ResponseTemplate::new(500).set_body_json(json!({
                "resourceType": "OperationOutcome",
                "issue": [{ "severity": "error", "code": "exception", "diagnostics": "INTERNAL" }]
            })),
            502,
        ),
        (ResponseTemplate::new(429).set_body_string("INTERNAL"), 503),
        (ResponseTemplate::new(503).set_body_string("INTERNAL"), 503),
        // A success that is not the operation's answer.
        (
            ResponseTemplate::new(200).set_body_string("<html>INTERNAL"),
            502,
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({ "token": "INTERNAL" })),
            502,
        ),
        (
            ResponseTemplate::new(200)
                .set_body_json(json!({ "resourceType": "Patient", "id": "INTERNAL" })),
            502,
        ),
    ] {
        let stub = stub_answering(template.clone()).await;
        let harness = Harness::forwarding_to(&stub).await;
        let response = harness.get("/CodeSystem/$lookup?code=x").await;
        assert_eq!(response.status_code().as_u16(), expected, "{template:?}");
        let outcome: Value = response.json();
        assert_eq!(outcome["resourceType"], "OperationOutcome");
        assert!(!outcome.to_string().contains("INTERNAL"), "{outcome}");
    }
}

#[tokio::test]
async fn an_unreachable_terminology_server_is_service_unavailable() {
    // A port nothing listens on: bound, then released.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let harness = Harness::new(Some(format!("http://user:SECRET@127.0.0.1:{port}")), None).await;
    let response = harness.get("/CodeSystem/$lookup?code=x").await;
    response.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.text().contains("SECRET"), "{}", response.text());
    assert!(!response.text().contains("127.0.0.1"));
}

#[tokio::test]
async fn scopes_are_checked_before_anything_is_sent() {
    for (scopes, patient, url, allowed) in [
        ("user/ValueSet.s", None, "/ValueSet/$expand?url=x", true),
        ("user/ValueSet.r", None, "/ValueSet/$expand?url=x", false),
        ("user/ValueSet.r", None, "/ValueSet/vs1/$expand", true),
        ("user/ValueSet.s", None, "/ValueSet/vs1/$expand", false),
        (
            "user/CodeSystem.s",
            None,
            "/CodeSystem/$lookup?code=x",
            true,
        ),
        (
            "user/CodeSystem.s",
            None,
            "/ConceptMap/$translate?code=x",
            false,
        ),
        // The alias is the CodeSystem operation.
        ("user/CodeSystem.s", None, "/ValueSet/$lookup?code=x", true),
        ("user/ValueSet.rs", None, "/ValueSet/$lookup?code=x", false),
        ("patient/*.rs", Some("p1"), "/ValueSet/$expand?url=x", false),
        ("patient/*.rs", Some("p1"), "/ValueSet/vs1/$expand", false),
    ] {
        let stub = stub().await;
        let harness = Harness::new(Some(stub.uri()), Some((scopes, patient))).await;
        // The Bundle arm, which authorizes the entry itself.
        let response = harness
            .bundle("batch", vec![entry("GET", &url[1..], None)])
            .await;
        response.assert_status_ok();
        let answered = response.json::<Value>()["entry"][0]["response"]["status"].clone();
        let expected = if allowed { "200" } else { "403" };
        assert!(
            answered.as_str().unwrap().starts_with(expected),
            "{scopes} {url}: {answered}"
        );
        assert_eq!(received(&stub).await.len(), usize::from(allowed), "{url}");
    }
}

#[tokio::test]
async fn a_batch_answers_each_entry_on_its_own() {
    let stub = MockServer::start().await;
    Mock::given(path("/CodeSystem/$lookup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(lookup_answer()))
        .mount(&stub)
        .await;
    Mock::given(path("/ValueSet/$expand"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(expand_answer()))
        .mount(&stub)
        .await;
    let harness = Harness::forwarding_to(&stub).await;
    let response = harness
        .bundle(
            "batch",
            vec![
                entry("POST", "ValueSet/$lookup", Some(coding())),
                entry("GET", "ValueSet/vs1/$expand?count=1", None),
                entry("GET", "ConceptMap/$translate?code=x", None),
                entry("GET", "ValueSet/vs1", None),
            ],
        )
        .await;
    response.assert_status_ok();
    let bundle: Value = response.json();
    assert_eq!(bundle["entry"][0]["resource"], lookup_answer());
    assert_eq!(bundle["entry"][1]["resource"], expand_answer());
    assert_eq!(bundle["entry"][2]["response"]["status"], "404 Not Found");
    assert_eq!(bundle["entry"][3]["resource"]["id"], "vs1");
}

/// The answer to a type-level operation cannot depend on the bundle's writes, so
/// it is fetched first and a failure leaves nothing written.
#[tokio::test]
async fn a_failed_operation_fails_the_transaction_before_it_writes() {
    let stub = stub_answering(ResponseTemplate::new(404).set_body_json(json!({
        "resourceType": "OperationOutcome",
        "issue": [{ "severity": "error", "code": "not-found", "diagnostics": "unknown",
                    "expression": ["Parameters.parameter[0]"] }]
    })))
    .await;
    let harness = Harness::forwarding_to(&stub).await;
    let response = harness
        .bundle(
            "transaction",
            vec![
                entry("POST", "Patient", Some(json!({"resourceType": "Patient"}))),
                entry("POST", "CodeSystem/$lookup", Some(coding())),
            ],
        )
        .await;
    response.assert_status(StatusCode::NOT_FOUND);
    let outcome: Value = response.json();
    assert_eq!(outcome["issue"][0]["diagnostics"], "unknown");
    assert_eq!(
        outcome["issue"][0]["expression"],
        json!(["Bundle.entry[1]"])
    );
    assert_eq!(harness.patients().await, 0);
}

/// An operation on a stored ValueSet sees what the same transaction wrote.
#[tokio::test]
async fn an_instance_operation_in_a_transaction_sees_its_writes() {
    let stub = stub().await;
    let harness = Harness::forwarding_to(&stub).await;
    let response = harness
        .bundle(
            "transaction",
            vec![
                entry("GET", "ValueSet/vs2/$expand", None),
                entry(
                    "PUT",
                    "ValueSet/vs2",
                    Some(
                        json!({ "resourceType": "ValueSet", "id": "vs2", "status": "active",
                                 "url": "http://example.org/vs2" }),
                    ),
                ),
                entry("POST", "CodeSystem/$lookup", Some(coding())),
            ],
        )
        .await;
    response.assert_status_ok();
    let bundle: Value = response.json();
    assert_eq!(bundle["entry"][0]["resource"], expand_answer());
    assert_eq!(bundle["entry"][1]["response"]["status"], "201 Created");
    assert_eq!(bundle["entry"][2]["resource"], lookup_answer());
    let sent: Vec<Value> = received(&stub)
        .await
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect();
    assert_eq!(sent[0], coding(), "the type-level one goes first");
    assert_eq!(
        sent[1]["parameter"][0]["resource"]["url"],
        "http://example.org/vs2"
    );
}

/// The specification's own transaction example, `ValueSet/$lookup` included
/// (#868). Only what it presupposes on the server is seeded.
#[tokio::test]
async fn the_specification_example_transaction_is_accepted() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../fhir/tests/data/json/R4/bundle-transaction.json");
    let example: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture).expect("fixture")).unwrap();
    let position = example["entry"]
        .as_array()
        .unwrap()
        .iter()
        .position(|entry| entry["request"]["url"] == "ValueSet/$lookup")
        .expect("the example has a $lookup entry");

    let stub = stub().await;
    let harness = Harness::forwarding_to(&stub).await;
    let response = harness
        .bundle("transaction", vec![example["entry"][position].clone()])
        .await;
    response.assert_status_ok();
    let bundle: Value = response.json();
    assert_eq!(bundle["entry"][0]["response"]["status"], "200 OK");
    assert_eq!(bundle["entry"][0]["resource"], lookup_answer());
    let request = only_request(&stub).await;
    assert_eq!(request.url.path(), "/CodeSystem/$lookup");
    assert_eq!(
        request.body_json::<Value>().unwrap(),
        example["entry"][position]["resource"]
    );
}

#[tokio::test]
async fn the_capability_statement_lists_them_only_when_they_are_served() {
    let operations = |statement: &Value, resource_type: &str| -> Vec<String> {
        statement["rest"][0]["resource"]
            .as_array()
            .unwrap()
            .iter()
            .find(|resource| resource["type"] == resource_type)
            .unwrap()["operation"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|operation| operation["definition"].as_str().unwrap().to_string())
            .collect()
    };
    let stub = stub().await;
    let served = Harness::forwarding_to(&stub).await;
    let statement: Value = served.get("/metadata").await.json();
    let definition = |name: &str| format!("http://hl7.org/fhir/OperationDefinition/{name}");
    assert_eq!(
        operations(&statement, "CodeSystem"),
        [
            "CodeSystem-lookup",
            "CodeSystem-validate-code",
            "CodeSystem-subsumes"
        ]
        .map(definition)
    );
    assert_eq!(
        operations(&statement, "ValueSet"),
        ["ValueSet-expand", "ValueSet-validate-code"].map(definition)
    );
    assert_eq!(
        operations(&statement, "ConceptMap"),
        ["ConceptMap-translate"].map(definition)
    );

    let unserved = Harness::new(None, None).await;
    let statement: Value = unserved.get("/metadata").await.json();
    for resource_type in ["CodeSystem", "ValueSet", "ConceptMap"] {
        assert!(operations(&statement, resource_type).is_empty());
    }
}
