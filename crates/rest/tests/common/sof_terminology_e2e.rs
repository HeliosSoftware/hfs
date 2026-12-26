//! SQL query ValueSet/ConceptMap dependencies (#1824, #2185), end to end on
//! any backend: a SQLQuery/SQLView Library write has the terminology server
//! expand its terminology dependencies into the primary backend's terminology
//! store, `$sql-run` and `$sql-export` join them by label, and the last
//! Library referencing a relation drops it on delete or on an update that
//! removes the dependency.
//!
//! Each backend's test binary includes this by `#[path]` and instantiates the
//! scenarios with [`sof_terminology_e2e_suite!`], handing it a factory that
//! builds a [`Harness`] over its storage (see [`harness`]). Every harness
//! runs under its own tenant, so scenarios sharing one database or bucket
//! stay apart.

#![allow(dead_code)]

use std::sync::Arc;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestRequest, TestResponse, TestServer};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures::future::BoxFuture;
use helios_fhir::FhirVersion;
use helios_persistence::core::history::{
    InstanceHistoryProvider, SystemHistoryProvider, TypeHistoryProvider,
};
use helios_persistence::core::{
    BundleProvider, ConditionalStorage, ExportDataProvider, GroupExportProvider, IncludeProvider,
    PatientExportProvider, ResourceStorage, RevincludeProvider, SearchProvider,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");
const CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");
const LIB_TYPE_SYSTEM: &str = "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes";
pub const VD_URL: &str = "http://example.org/ViewDefinition/patients";
pub const VS_URL: &str = "http://example.org/ValueSet/cardio";
pub const CM_URL: &str = "http://example.org/ConceptMap/to-icd";

type ServerConfigurer = Box<dyn FnOnce(&mut ServerConfig)>;
type ServerFactory = Box<dyn Fn(ServerConfigurer) -> TestServer + Send + Sync>;

/// A server over one backend, the backend itself for seeding and inspecting
/// the terminology store, and the tenant every request runs under.
pub struct Harness {
    pub server: TestServer,
    pub storage: Arc<dyn ResourceStorage>,
    pub tenant: String,
    make_server: ServerFactory,
}

/// Builds a [`Harness`] whose server points at `terminology` (the stub's
/// base URL), or `None` when the backend's infrastructure is unavailable.
pub type Factory = fn(Option<String>) -> BoxFuture<'static, Option<Harness>>;

/// The workspace `data/` directory: the spec search parameters, so a stored
/// ValueSet is findable by `url` as in a real deployment.
pub fn data_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")
}

/// Wires `storage` the way `hfs` does for SQL on FHIR: its own runner, an
/// in-memory export controller, and `terminology` as the terminology server.
pub fn harness<S>(storage: Arc<S>, terminology: Option<String>) -> Harness
where
    S: ResourceStorage
        + ConditionalStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + InstanceHistoryProvider
        + TypeHistoryProvider
        + SystemHistoryProvider
        + BundleProvider
        + ExportDataProvider
        + PatientExportProvider
        + GroupExportProvider
        + Send
        + Sync
        + 'static,
{
    let runner = storage.sof_runner().expect("a SOF runner");
    assert!(
        storage.sof_terminology_store().is_some(),
        "every backend with a SOF runner persists terminology (#2185)"
    );
    let mut config = ServerConfig::for_testing();
    config.terminology_server = terminology;
    config.base_url = "http://localhost".to_string();
    let sink = helios_rest::export::InMemorySink::new("http://localhost");
    let controller = helios_rest::export::InMemoryController::new(Arc::clone(&runner), sink, None);
    let storage_for_factory = Arc::clone(&storage);
    let runner_for_factory = Arc::clone(&runner);
    let term_for_factory = config.terminology_server.clone();
    let make_server: ServerFactory = Box::new(move |configure: ServerConfigurer| {
        let mut cfg = ServerConfig::for_testing();
        cfg.terminology_server = term_for_factory.clone();
        cfg.base_url = "http://localhost".to_string();
        configure(&mut cfg);
        let sink = helios_rest::export::InMemorySink::new("http://localhost");
        let controller = helios_rest::export::InMemoryController::new(
            Arc::clone(&runner_for_factory),
            sink,
            None,
        );
        let state = helios_rest::AppState::new(Arc::clone(&storage_for_factory), cfg)
            .with_sof_runner(Arc::clone(&runner_for_factory))
            .with_export_controller(Arc::new(controller));
        TestServer::new(helios_rest::routing::fhir_routes::create_routes(state))
            .expect("failed to create test server")
    });
    let state = helios_rest::AppState::new(Arc::clone(&storage), config)
        .with_sof_runner(runner)
        .with_export_controller(Arc::new(controller));
    let server = TestServer::new(helios_rest::routing::fhir_routes::create_routes(state))
        .expect("failed to create test server");
    Harness {
        server,
        storage,
        tenant: format!("softerm-{}", uuid::Uuid::new_v4().simple()),
        make_server,
    }
}

impl Harness {
    /// Builds an additional [`TestServer`] against the same backend and tenant
    /// with custom [`ServerConfig`] overrides (e.g. small peek resource caps).
    pub fn server_with_config(
        &self,
        configure: impl FnOnce(&mut ServerConfig) + 'static,
    ) -> TestServer {
        (self.make_server)(Box::new(configure))
    }
    fn tenant(&self) -> TenantContext {
        tenant_context(&self.tenant)
    }

    fn with_headers(&self, request: TestRequest) -> TestRequest {
        with_tenant(request, &self.tenant)
    }

    /// Three patients and the ViewDefinition the queries select from.
    pub async fn seed(&self) {
        self.seed_patients(&self.tenant).await;
        self.store(&self.tenant, view_definition("patients", VD_URL))
            .await;
    }

    pub async fn seed_patients(&self, tenant: &str) {
        for (id, family) in [("p1", "Smith"), ("p2", "Jones"), ("p3", "Brown")] {
            let patient =
                json!({"resourceType": "Patient", "id": id, "name": [{"family": family}]});
            self.store(tenant, patient).await;
        }
    }

    /// Stores `resource`, under its own id, past the REST layer.
    pub async fn store(&self, tenant: &str, resource: Value) {
        let kind = resource["resourceType"].as_str().unwrap().to_string();
        let id = resource["id"].as_str().unwrap().to_string();
        self.storage
            .create_or_update(
                &tenant_context(tenant),
                &kind,
                &id,
                resource,
                FhirVersion::R4,
            )
            .await
            .expect("store resource");
    }

    async fn put_library(&self, lib: &Value) -> TestResponse {
        self.put_library_in(&self.tenant, lib).await
    }

    pub async fn put_library_in(&self, tenant: &str, lib: &Value) -> TestResponse {
        let id = lib["id"].as_str().expect("library id");
        with_tenant(self.server.put(&format!("/Library/{id}")), tenant)
            .json(lib)
            .await
    }

    async fn run(&self, subject: Value) -> axum_test::TestResponse {
        self.with_headers(self.server.post("/$sql-run"))
            .json(&json!({
                "resourceType": "Parameters",
                "parameter": [
                    {"name": "_format", "valueCode": "json"},
                    {"name": "subjectResource", "resource": subject}
                ]
            }))
            .await
    }

    async fn run_canonical(&self, url: &str) -> axum_test::TestResponse {
        self.with_headers(self.server.post("/$sql-run"))
            .json(&json!({
                "resourceType": "Parameters",
                "parameter": [
                    {"name": "_format", "valueCode": "json"},
                    {"name": "subjectCanonical", "valueCanonical": url}
                ]
            }))
            .await
    }

    /// Rows the backend's terminology store holds for `url`.
    async fn stored_rows(&self, url: &str) -> Option<usize> {
        self.storage
            .sof_terminology_store()
            .expect("terminology store")
            .load(&self.tenant(), url)
            .await
            .expect("load")
            .map(|r| r.rows.len())
    }

    async fn store_value_set(&self, url: &str) {
        self.storage
            .create(
                &self.tenant(),
                "ValueSet",
                json!({"resourceType": "ValueSet", "url": url, "status": "active"}),
                FhirVersion::R4,
            )
            .await
            .expect("seed value set");
    }
}

fn tenant_context(tenant: &str) -> TenantContext {
    TenantContext::new(TenantId::new(tenant), TenantPermissions::full_access())
}

pub fn with_tenant(request: TestRequest, tenant: &str) -> TestRequest {
    request
        .add_header(X_TENANT_ID, HeaderValue::from_str(tenant).unwrap())
        .add_header(
            CONTENT_TYPE,
            HeaderValue::from_static("application/fhir+json"),
        )
}

/// The patients as (`patient_id`, `family`).
pub fn view_definition(id: &str, url: &str) -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "id": id,
        "url": url,
        "status": "active",
        "resource": "Patient",
        "select": [{"column": [
            {"path": "id", "name": "patient_id", "type": "string"},
            {"path": "name.family", "name": "family", "type": "string"}
        ]}]
    })
}

/// Polls an export to its end and returns the fetch of its result.
pub async fn finish_export(
    server: &TestServer,
    tenant: &str,
    kick_off: &TestResponse,
) -> TestResponse {
    let header = |response: &TestResponse, name: HeaderName| {
        response.header(name).to_str().expect("a URL").to_string()
    };
    let status_url = header(kick_off, axum::http::header::CONTENT_LOCATION);
    for _ in 0..600 {
        let poll = with_tenant(server.get(&status_url), tenant).await;
        match poll.status_code() {
            StatusCode::ACCEPTED => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            StatusCode::SEE_OTHER => {
                let result_url = header(&poll, axum::http::header::LOCATION);
                return with_tenant(server.get(&result_url), tenant).await;
            }
            other => panic!("unexpected poll status {other}: {}", poll.text()),
        }
    }
    panic!("the export did not finish: {status_url}");
}

/// The rows of every NDJSON file an export's `manifest` lists.
pub async fn export_rows(server: &TestServer, tenant: &str, manifest: &Value) -> Vec<Value> {
    let mut rows = Vec::new();
    let locations = manifest["parameter"]
        .as_array()
        .expect("manifest parameters")
        .iter()
        .filter(|p| p["name"] == "output")
        .flat_map(|p| p["part"].as_array().expect("output parts"))
        .filter(|p| p["name"] == "location")
        .map(|p| p["valueUri"].as_str().expect("location"));
    for location in locations {
        let path = location.strip_prefix("http://localhost").unwrap();
        let download = with_tenant(server.get(path), tenant).await;
        download.assert_status(StatusCode::OK);
        rows.extend(
            download
                .text()
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str::<Value>(line).unwrap()),
        );
    }
    rows
}

/// A terminology server stub: `VS_URL` expands (nested, with an abstract
/// parent) to the patient ids `p1` and `p3`; `CM_URL` maps `p1` and marks
/// `p2` as having no map.
pub async fn terminology_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .and(wiremock::matchers::body_partial_json(
            json!({"parameter": [{"name": "url", "valueUri": VS_URL}]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resourceType": "ValueSet",
            "url": VS_URL,
            "expansion": {"total": 3, "contains": [
                {"system": "http://ids", "code": "group", "abstract": true, "contains": [
                    {"system": "http://ids", "code": "p1", "display": "One"},
                    {"system": "http://ids", "code": "p3", "inactive": true}
                ]}
            ]}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ConceptMap"))
        .and(query_param("url", CM_URL))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resourceType": "Bundle",
            "entry": [{"resource": {
                "resourceType": "ConceptMap",
                "url": CM_URL,
                "group": [{
                    "source": "http://ids",
                    "target": "http://icd|2024",
                    "element": [
                        {"code": "p1", "target": [
                            {"code": "I10", "relationship": "equivalent"}
                        ]},
                        {"code": "p2", "noMap": true}
                    ]
                }]
            }}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ConceptMap"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"resourceType": "Bundle", "entry": []})),
        )
        .mount(&server)
        .await;
    server
}

fn sql_lib(id: &str, url: Option<&str>, sql: &str, depends_on: &[(&str, &str)]) -> Value {
    library(id, url, "sql-query", sql, depends_on)
}

/// A SQLQuery (`sql-query`) or SQLView (`sql-view`) Library.
pub fn library(
    id: &str,
    url: Option<&str>,
    kind: &str,
    sql: &str,
    depends_on: &[(&str, impl AsRef<str>)],
) -> Value {
    let mut lib = json!({
        "resourceType": "Library",
        "id": id,
        "status": "active",
        "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": kind}]},
        "content": [{"contentType": "application/sql", "data": B64.encode(sql)}],
        "relatedArtifact": depends_on.iter().map(|(label, target)| json!({
            "type": "depends-on", "label": label, "resource": target.as_ref()
        })).collect::<Vec<_>>(),
    });
    if let Some(url) = url {
        lib["url"] = json!(url);
    }
    lib
}

const SEMI_JOIN: &str = "SELECT p.patient_id FROM pts p WHERE EXISTS \
     (SELECT 1 FROM cardio c WHERE c.code = p.patient_id) ORDER BY p.patient_id";

/// `harness`, or `None` to skip because the backend is unavailable. A skipped
/// scenario passes, so in CI, where every backend must run, `None` is a
/// failure instead.
pub fn harness_or_skip(harness: Option<Harness>) -> Option<Harness> {
    if harness.is_none() {
        assert!(
            std::env::var_os("CI").is_none() && std::env::var_os("GITHUB_RUN_ID").is_none(),
            "the backend is unavailable; the scenario would pass without running"
        );
        eprintln!("Skipping: the backend is unavailable");
    }
    harness
}

/// Builds and seeds a harness, or `None` to skip.
pub async fn start(factory: Factory, terminology: Option<&MockServer>) -> Option<Harness> {
    let h = harness_or_skip(factory(terminology.map(MockServer::uri)).await)?;
    h.seed().await;
    Some(h)
}

pub async fn value_set_dependency_is_materialized_on_write_and_dropped_on_delete(factory: Factory) {
    let ts = terminology_server().await;
    let Some(h) = start(factory, Some(&ts)).await else {
        return;
    };
    let lib = sql_lib(
        "cardio-patients",
        Some("http://example.org/Library/cardio-patients"),
        SEMI_JOIN,
        &[("pts", VD_URL), ("cardio", VS_URL)],
    );

    let created = h.with_headers(h.server.post("/Library")).json(&lib).await;
    created.assert_status(StatusCode::CREATED);
    let id = created.json::<Value>()["id"]
        .as_str()
        .expect("assigned id")
        .to_string();
    assert_eq!(h.stored_rows(VS_URL).await, Some(2), "abstract row skipped");

    // The query reads the persisted relation: the terminology server is off
    // the query path from here on.
    ts.reset().await;
    let response = h
        .run_canonical("http://example.org/Library/cardio-patients")
        .await;
    response.assert_status(StatusCode::OK);
    assert_eq!(
        response.json::<Value>(),
        json!([{"patient_id": "p1"}, {"patient_id": "p3"}])
    );

    h.with_headers(h.server.delete(&format!("/Library/{id}")))
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(h.stored_rows(VS_URL).await, None);
}

pub async fn shared_table_survives_until_its_last_reference_goes(factory: Factory) {
    let ts = terminology_server().await;
    let Some(h) = start(factory, Some(&ts)).await else {
        return;
    };
    let deps = [("pts", VD_URL), ("cardio", VS_URL)];
    h.put_library(&sql_lib("a", None, SEMI_JOIN, &deps))
        .await
        .assert_status(StatusCode::CREATED);
    h.put_library(&sql_lib("b", None, SEMI_JOIN, &deps))
        .await
        .assert_status(StatusCode::CREATED);

    h.with_headers(h.server.delete("/Library/a"))
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(h.stored_rows(VS_URL).await, Some(2), "b still refers");

    // Updating b to drop the dependency releases the last reference.
    h.put_library(&sql_lib(
        "b",
        None,
        "SELECT patient_id FROM pts",
        &[("pts", VD_URL)],
    ))
    .await
    .assert_status(StatusCode::OK);
    assert_eq!(h.stored_rows(VS_URL).await, None);
}

pub async fn concept_map_dependency_left_joins_with_no_map_rows(factory: Factory) {
    let ts = terminology_server().await;
    let Some(h) = start(factory, Some(&ts)).await else {
        return;
    };
    let lib = sql_lib(
        "to-icd",
        Some("http://example.org/Library/to-icd"),
        "SELECT p.patient_id, m.target_system, m.target_version, m.target_code, \
                m.relationship \
           FROM pts p LEFT JOIN icd m ON m.source_code = p.patient_id \
          ORDER BY p.patient_id",
        &[("pts", VD_URL), ("icd", CM_URL)],
    );
    h.put_library(&lib).await.assert_status(StatusCode::CREATED);
    assert_eq!(h.stored_rows(CM_URL).await, Some(2));

    let response = h.run_canonical("http://example.org/Library/to-icd").await;
    response.assert_status(StatusCode::OK);
    assert_eq!(
        response.json::<Value>(),
        json!([
            {"patient_id": "p1", "target_system": "http://icd", "target_version": "2024",
             "target_code": "I10", "relationship": "equivalent"},
            {"patient_id": "p2", "target_system": "http://icd", "target_version": "2024",
             "target_code": null, "relationship": null},
            {"patient_id": "p3", "target_system": null, "target_version": null,
             "target_code": null, "relationship": null}
        ])
    );
}

pub async fn inline_library_is_expanded_for_the_request_only(factory: Factory) {
    let ts = terminology_server().await;
    let Some(h) = start(factory, Some(&ts)).await else {
        return;
    };
    let response = h
        .run(sql_lib(
            "inline",
            None,
            SEMI_JOIN,
            &[("pts", VD_URL), ("cardio", VS_URL)],
        ))
        .await;
    response.assert_status(StatusCode::OK);
    assert_eq!(
        response.json::<Value>(),
        json!([{"patient_id": "p1"}, {"patient_id": "p3"}])
    );
    assert_eq!(h.stored_rows(VS_URL).await, None, "nothing persisted");
}

pub async fn value_set_the_terminology_server_cannot_expand_rejects_the_write(factory: Factory) {
    let ts = terminology_server().await;
    let Some(h) = start(factory, Some(&ts)).await else {
        return;
    };
    let unknown = "http://example.org/ValueSet/unknown-to-ts";
    h.store_value_set(unknown).await;

    let response = h
        .put_library(&sql_lib(
            "bad",
            None,
            SEMI_JOIN,
            &[("pts", VD_URL), ("cardio", unknown)],
        ))
        .await;
    response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        response
            .text()
            .contains("terminology server has no ValueSet")
    );
    h.with_headers(h.server.get("/Library/bad"))
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

pub async fn terminology_server_error_body_is_not_relayed(factory: Factory) {
    let ts = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .respond_with(ResponseTemplate::new(502).set_body_raw(
            "<html><body>internal-host.corp: stack trace at db.rs:12</body></html>",
            "text/html",
        ))
        .mount(&ts)
        .await;
    let Some(h) = start(factory, Some(&ts)).await else {
        return;
    };
    let response = h
        .run(sql_lib(
            "inline",
            None,
            SEMI_JOIN,
            &[("pts", VD_URL), ("cardio", VS_URL)],
        ))
        .await;
    response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    let text = response.text();
    assert!(text.contains("could not resolve depends-on"), "{text}");
    assert!(
        text.contains("Terminology server returned HTTP 502"),
        "{text}"
    );
    assert!(!text.contains("internal-host"), "{text}");
    assert!(!text.contains("stack trace"), "{text}");
}

pub async fn no_terminology_server_rejects_a_value_set_dependency(factory: Factory) {
    let Some(h) = start(factory, None).await else {
        return;
    };
    h.store_value_set(VS_URL).await;
    let response = h
        .put_library(&sql_lib(
            "bad",
            None,
            SEMI_JOIN,
            &[("pts", VD_URL), ("cardio", VS_URL)],
        ))
        .await;
    response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    assert!(response.text().contains("HFS_TERMINOLOGY_SERVER"));
}

pub async fn unsupported_concept_map_rejects_the_write(factory: Factory) {
    let ts = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&ts)
        .await;
    Mock::given(method("GET"))
        .and(path("/ConceptMap"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resourceType": "Bundle",
            "entry": [{"resource": {"resourceType": "ConceptMap", "group": [{
                "source": "http://a",
                "element": [{"code": "1", "target": [
                    {"code": "x", "relationship": "equivalent", "dependsOn": [{}]}
                ]}]
            }]}}]
        })))
        .mount(&ts)
        .await;
    let Some(h) = start(factory, Some(&ts)).await else {
        return;
    };
    let response = h
        .put_library(&sql_lib(
            "bad",
            None,
            "SELECT * FROM icd",
            &[("icd", CM_URL)],
        ))
        .await;
    response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    assert!(response.text().contains("dependsOn"));
}

/// `$sql-export` reads the persisted relation too: the terminology server is
/// gone by the time the job runs.
pub async fn sql_export_reads_the_persisted_value_set_table(factory: Factory) {
    let ts = terminology_server().await;
    let Some(h) = start(factory, Some(&ts)).await else {
        return;
    };
    let deps = [("pts", VD_URL), ("cardio", VS_URL)];
    h.put_library(&sql_lib("stored", None, SEMI_JOIN, &deps))
        .await
        .assert_status(StatusCode::CREATED);
    ts.reset().await;

    let body = json!({
        "resourceType": "Parameters",
        "parameter": [{"name": "subject", "part": [
            {"name": "name", "valueString": "cardio"},
            {"name": "subjectResource", "resource": sql_lib("inline", None, SEMI_JOIN, &deps)}
        ]}]
    });
    let submit = h
        .with_headers(h.server.post("/$sql-export"))
        .add_header(
            HeaderName::from_static("prefer"),
            HeaderValue::from_static("respond-async"),
        )
        .json(&body)
        .await;
    submit.assert_status(StatusCode::ACCEPTED);
    let result = finish_export(&h.server, &h.tenant, &submit).await;
    result.assert_status(StatusCode::OK);
    let rows = export_rows(&h.server, &h.tenant, &result.json()).await;
    let ids: Vec<Value> = rows.iter().map(|row| row["patient_id"].clone()).collect();
    assert_eq!(ids, vec![json!("p1"), json!("p3")]);
}

/// Instantiates every scenario as a `#[tokio::test]` over `$factory`, an
/// `async fn(Option<String>) -> Option<Harness>`.
#[macro_export]
macro_rules! sof_terminology_e2e_suite {
    ($factory:path) => {
        $crate::sof_terminology_e2e_suite!(@each $factory;
            value_set_dependency_is_materialized_on_write_and_dropped_on_delete,
            shared_table_survives_until_its_last_reference_goes,
            concept_map_dependency_left_joins_with_no_map_rows,
            inline_library_is_expanded_for_the_request_only,
            value_set_the_terminology_server_cannot_expand_rejects_the_write,
            terminology_server_error_body_is_not_relayed,
            no_terminology_server_rejects_a_value_set_dependency,
            unsupported_concept_map_rejects_the_write,
            sql_export_reads_the_persisted_value_set_table,
        );
    };
    (@each $factory:path; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $name() {
                $crate::sof_terminology_e2e::$name(|terminology| {
                    Box::pin($factory(terminology))
                })
                .await;
            }
        )*
    };
}
