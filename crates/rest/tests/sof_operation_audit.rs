//! `$sql-run` and `$sql-export` record their scope decision as an AuditEvent
//! (#2661): outcome `0` naming the caller, the operation and every resource
//! type the subject reads, and outcome `8` for a refusal. Neither middleware
//! audits these `POST`s, so without it a caller could read a whole resource
//! type through a view and leave no trace.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use helios_audit::{AuditConfig, AuditMiddlewareState, AuditSink, ExclusionFilter};
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_fhir::r4::AuditEvent;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
const PREFER: HeaderName = HeaderName::from_static("prefer");
const LIB_TYPE_SYSTEM: &str = "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes";
const VIEW_URL: &str = "http://example.org/ViewDefinition/observations";
const LIBRARY_URL: &str = "http://example.org/Library/observation-ids";

#[derive(Clone, Default)]
struct CollectorSink {
    events: Arc<Mutex<Vec<AuditEvent>>>,
}

#[async_trait]
impl AuditSink for CollectorSink {
    async fn record(&self, event: AuditEvent) {
        self.events.lock().expect("collector poisoned").push(event);
    }
    async fn flush(&self) {}
    fn name(&self) -> &str {
        "collector"
    }
}

impl CollectorSink {
    /// The events naming `operation` in their `audit-operation` detail, as
    /// JSON, oldest first.
    fn for_operation(&self, operation: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| details(e, "audit-operation") == [operation])
            .collect()
    }

    fn clear(&self) {
        self.events.lock().unwrap().clear();
    }
}

/// Every `entity.detail` value of `event` named `name`.
fn details(event: &Value, name: &str) -> Vec<String> {
    event["entity"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entity| entity["detail"].as_array().into_iter().flatten())
        .filter(|d| d["type"] == name)
        .filter_map(|d| d["valueString"].as_str().map(str::to_string))
        .collect()
}

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    /// The bearer token is the scope string itself; the subject names it.
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let scopes = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        Ok(Principal {
            subject: format!("sub {scopes}"),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "stub"
    }
}

/// The server, its collecting sink, and the directory its `$sql-export` jobs
/// write to, removed when dropped.
fn server() -> (TestServer, CollectorSink, tempfile::TempDir) {
    let exports = tempfile::tempdir().expect("export dir");
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let sink = CollectorSink::default();
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(sink.clone()),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let audit = Arc::new(AuditMiddlewareState {
        sink: Arc::new(sink.clone()),
        config: AuditConfig::default(),
        exclusion_filter: ExclusionFilter::new(Vec::new()),
    });
    let app = helios_rest::create_app_with_auth(
        backend,
        ServerConfig {
            export_dir: exports.path().to_string_lossy().into_owned(),
            ..ServerConfig::for_testing()
        },
        AuthConfig::default(),
        Some(auth),
        Some(audit),
    );
    (TestServer::new(app).expect("test server"), sink, exports)
}

fn bearer(scopes: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {scopes}")).unwrap()
}

fn observation_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "url": VIEW_URL,
        "status": "active",
        "resource": "Observation",
        "select": [{"column": [{"name": "id", "path": "id"}]}]
    })
}

async fn sql_run(server: &TestServer, scopes: &str, subject: Value) -> StatusCode {
    server
        .post("/$sql-run")
        .add_header(AUTHORIZATION, bearer(scopes))
        .json(&json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": subject}
            ]
        }))
        .await
        .status_code()
}

async fn sql_export(server: &TestServer, scopes: &str) -> StatusCode {
    server
        .post("/$sql-export")
        .add_header(AUTHORIZATION, bearer(scopes))
        .add_header(PREFER, HeaderValue::from_static("respond-async"))
        .json(&observation_view())
        .await
        .status_code()
}

/// The one event `sink` holds for `operation`, checked to name `scopes`'s
/// caller and the subject.
fn only_event(sink: &CollectorSink, operation: &str, scopes: &str, subject: &str) -> Value {
    let events = sink.for_operation(operation);
    assert_eq!(events.len(), 1, "one {operation} event: {events:#?}");
    let event = events.into_iter().next().unwrap();
    assert_eq!(event["action"], "E", "{event}");
    assert_eq!(
        event["agent"][0]["who"]["identifier"]["value"],
        format!("sub {scopes}"),
        "{event}"
    );
    assert_eq!(details(&event, "subject"), [subject], "{event}");
    event
}

#[tokio::test]
async fn sql_run_records_a_grant_and_a_refusal() {
    let (server, sink, _exports) = server();

    assert_eq!(
        sql_run(&server, "user/Observation.rs", observation_view()).await,
        StatusCode::OK
    );
    let granted = only_event(&sink, "sql-run", "user/Observation.rs", VIEW_URL);
    assert_eq!(granted["outcome"], "0", "{granted}");
    assert_eq!(
        granted["outcomeDesc"],
        "Granted: $sql-run reading Observation"
    );
    assert_eq!(details(&granted, "resource-type"), ["Observation"]);

    sink.clear();
    assert_eq!(
        sql_run(&server, "user/Appointment.rs", observation_view()).await,
        StatusCode::FORBIDDEN
    );
    let refused = only_event(&sink, "sql-run", "user/Appointment.rs", VIEW_URL);
    assert_eq!(refused["outcome"], "8", "{refused}");
    assert_eq!(
        refused["outcomeDesc"],
        "Forbidden: $sql-run reading Observation"
    );
}

#[tokio::test]
async fn sql_export_records_a_grant_and_a_refusal() {
    let (server, sink, _exports) = server();

    assert_ne!(
        sql_export(&server, "user/Observation.rs").await,
        StatusCode::FORBIDDEN
    );
    let granted = only_event(&sink, "sql-export", "user/Observation.rs", VIEW_URL);
    assert_eq!(granted["outcome"], "0", "{granted}");
    assert_eq!(details(&granted, "resource-type"), ["Observation"]);

    sink.clear();
    assert_eq!(sql_export(&server, "openid").await, StatusCode::FORBIDDEN);
    let refused = only_event(&sink, "sql-export", "openid", VIEW_URL);
    assert_eq!(refused["outcome"], "8", "{refused}");
}

/// A refused caller cannot write an event the size of its request: the
/// subject's name and the type it reads come from the body, and are capped.
#[tokio::test]
async fn caller_supplied_names_are_capped_in_the_event() {
    let (server, sink, _exports) = server();
    let long_url = format!("http://example.org/{}", "a".repeat(200_000));
    let long_type = format!("Zz{}", "b".repeat(200_000));
    let mut view = observation_view();
    view["url"] = json!(long_url);
    view["resource"] = json!(long_type);

    let status = server
        .post("/$sql-export")
        .add_header(AUTHORIZATION, bearer("openid"))
        .add_header(PREFER, HeaderValue::from_static("respond-async"))
        .json(&view)
        .await
        .status_code();
    assert_eq!(status, StatusCode::FORBIDDEN);

    let events = sink.for_operation("sql-export");
    assert_eq!(events.len(), 1, "{events:#?}");
    let event = &events[0];
    assert_eq!(event["outcome"], "8");
    let subject = details(event, "subject").remove(0);
    assert!(long_url.starts_with(subject.trim_end_matches('…')));
    assert_eq!(subject.chars().count(), 257);
    assert_eq!(details(event, "resource-type")[0].chars().count(), 257);
    let size = serde_json::to_string(event).unwrap().len();
    assert!(size < 4096, "event is {size} bytes");
}

/// A Library's event names every type its dependency graph reads, once.
#[tokio::test]
async fn a_library_run_names_the_types_its_views_read() {
    let (server, sink, _exports) = server();
    let stored = server
        .put("/ViewDefinition/observations")
        .add_header(AUTHORIZATION, bearer("system/*.cruds"))
        .json(&{
            let mut view = observation_view();
            view["id"] = json!("observations");
            view
        })
        .await;
    assert!(stored.status_code().is_success(), "{}", stored.text());
    let library = json!({
        "resourceType": "Library",
        "url": LIBRARY_URL,
        "status": "active",
        "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
        "content": [{
            "contentType": "application/sql",
            "data": B64.encode("SELECT a.id FROM a JOIN b ON a.id = b.id")
        }],
        "relatedArtifact": [
            {"type": "depends-on", "label": "a", "resource": VIEW_URL},
            {"type": "depends-on", "label": "b", "resource": VIEW_URL}
        ]
    });
    sink.clear();

    assert_eq!(
        sql_run(&server, "user/Observation.rs", library.clone()).await,
        StatusCode::OK
    );
    let granted = only_event(&sink, "sql-run", "user/Observation.rs", LIBRARY_URL);
    assert_eq!(details(&granted, "resource-type"), ["Observation"]);

    sink.clear();
    assert_eq!(
        sql_run(&server, "user/Patient.rs", library).await,
        StatusCode::FORBIDDEN
    );
    let refused = only_event(&sink, "sql-run", "user/Patient.rs", LIBRARY_URL);
    assert_eq!(refused["outcome"], "8", "{refused}");
}

/// Without `Prefer: peek`, a Library run is authorized before the request's
/// own values are checked: a caller without the scopes gets `403` and an
/// AuditEvent whatever else is wrong with the request, and a caller with them
/// gets the `400`, audited as granted.
///
/// A peek checks those values before it resolves the dependency graph,
/// because that resolution is bounded by the wait and a bad request must not
/// have to sit through it. So under peek both callers get the `400`.
#[tokio::test]
async fn a_library_run_is_authorized_before_its_parameters_are_checked() {
    let (server, sink, _exports) = server();
    let stored = server
        .put("/ViewDefinition/observations")
        .add_header(AUTHORIZATION, bearer("system/*.cruds"))
        .json(&{
            let mut view = observation_view();
            view["id"] = json!("observations");
            view
        })
        .await;
    assert!(stored.status_code().is_success(), "{}", stored.text());
    let library = json!({
        "resourceType": "Library",
        "url": LIBRARY_URL,
        "status": "active",
        "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
        "content": [{
            "contentType": "application/sql",
            "data": B64.encode("SELECT a.id FROM a")
        }],
        "relatedArtifact": [{"type": "depends-on", "label": "a", "resource": VIEW_URL}]
    });
    let unsupported_format = json!([
        {"name": "_format", "valueCode": "no-such-format"},
        {"name": "subjectResource", "resource": library}
    ]);
    let undeclared_binding = json!([
        {"name": "_format", "valueCode": "json"},
        {"name": "subjectResource", "resource": library},
        {"name": "parameters", "resource": {
            "resourceType": "Parameters",
            "parameter": [{"name": "undeclared", "valueString": "x"}]
        }}
    ]);

    for (label, parameters) in [
        ("unsupported _format", &unsupported_format),
        ("undeclared binding", &undeclared_binding),
    ] {
        let run = |scopes: &'static str, peek: bool| {
            let mut request = server
                .post("/$sql-run")
                .add_header(AUTHORIZATION, bearer(scopes));
            if peek {
                request = request.add_header(PREFER, HeaderValue::from_static("peek, wait=5"));
            }
            request.json(&json!({"resourceType": "Parameters", "parameter": parameters}))
        };

        sink.clear();
        let refused = run("user/Patient.rs", false).await;
        assert_eq!(
            refused.status_code(),
            StatusCode::FORBIDDEN,
            "{label}: {}",
            refused.text()
        );
        let event = only_event(&sink, "sql-run", "user/Patient.rs", LIBRARY_URL);
        assert_eq!(event["outcome"], "8", "{label}: {event}");

        sink.clear();
        let invalid = run("user/Observation.rs", false).await;
        assert_eq!(
            invalid.status_code(),
            StatusCode::BAD_REQUEST,
            "{label}: {}",
            invalid.text()
        );
        let event = only_event(&sink, "sql-run", "user/Observation.rs", LIBRARY_URL);
        assert_eq!(event["outcome"], "0", "{label}: {event}");

        for scopes in ["user/Patient.rs", "user/Observation.rs"] {
            let peeked = run(scopes, true).await;
            assert_eq!(
                peeked.status_code(),
                StatusCode::BAD_REQUEST,
                "{label}, peek as {scopes}: {}",
                peeked.text()
            );
        }
    }
}

/// Stores `view` as `ViewDefinition/observations`.
async fn store_observation_view(server: &TestServer, mut view: Value) {
    view["id"] = json!("observations");
    let stored = server
        .put("/ViewDefinition/observations")
        .add_header(AUTHORIZATION, bearer("system/*.cruds"))
        .json(&view)
        .await;
    assert!(stored.status_code().is_success(), "{}", stored.text());
}

/// `$sql-run` with its subject named by `subject`, one `Parameters` entry.
async fn sql_run_stored(server: &TestServer, scopes: &str, subject: Value) -> StatusCode {
    server
        .post("/$sql-run")
        .add_header(AUTHORIZATION, bearer(scopes))
        .json(&json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "_format", "valueCode": "json"}, subject]
        }))
        .await
        .status_code()
}

/// The one value of `event`'s detail `name`.
fn only_detail(event: &Value, name: &str) -> String {
    let mut values = details(event, name);
    assert_eq!(values.len(), 1, "one {name} detail: {event}");
    values.remove(0)
}

/// An inline subject may carry the canonical of a stored view while reading
/// something else. Its event says it was inline and identifies what ran by
/// digest, so it cannot pass for the stored view (#3091).
#[tokio::test]
async fn an_inline_subject_that_borrows_a_stored_canonical_is_marked_inline() {
    let (server, sink, _exports) = server();
    store_observation_view(&server, observation_view()).await;
    sink.clear();

    let mut borrowed = observation_view();
    borrowed["resource"] = json!("Patient");
    assert_eq!(
        sql_run(&server, "user/Patient.rs", borrowed).await,
        StatusCode::OK
    );
    let inline = only_event(&sink, "sql-run", "user/Patient.rs", VIEW_URL);
    assert_eq!(details(&inline, "resource-type"), ["Patient"]);
    assert_eq!(only_detail(&inline, "subject-source"), "inline");
    assert!(details(&inline, "subject-version").is_empty(), "{inline}");
    let borrowed_digest = only_detail(&inline, "subject-digest");
    assert!(borrowed_digest.starts_with("sha256:"), "{borrowed_digest}");
    assert_eq!(borrowed_digest.len(), "sha256:".len() + 64);

    sink.clear();
    assert_eq!(
        sql_run(&server, "user/Observation.rs", observation_view()).await,
        StatusCode::OK
    );
    let other = only_event(&sink, "sql-run", "user/Observation.rs", VIEW_URL);
    assert_eq!(only_detail(&other, "subject-source"), "inline");
    assert_ne!(only_detail(&other, "subject-digest"), borrowed_digest);

    sink.clear();
    assert_eq!(
        sql_run_stored(
            &server,
            "user/Observation.rs",
            json!({"name": "subjectCanonical", "valueCanonical": VIEW_URL})
        )
        .await,
        StatusCode::OK
    );
    let stored = only_event(&sink, "sql-run", "user/Observation.rs", VIEW_URL);
    assert_eq!(details(&stored, "resource-type"), ["Observation"]);
    assert_eq!(only_detail(&stored, "subject-source"), "canonical");
    assert!(details(&stored, "subject-digest").is_empty(), "{stored}");
}

/// A stored subject's event names the version that was read, whichever way
/// the caller named it, and a refusal carries the same detail.
#[tokio::test]
async fn a_stored_subject_is_recorded_with_the_version_read() {
    const HISTORY: &str = "ViewDefinition/observations/_history/";
    let (server, sink, _exports) = server();
    store_observation_view(&server, observation_view()).await;
    sink.clear();

    assert_eq!(
        sql_run_stored(
            &server,
            "user/Observation.rs",
            json!({"name": "subjectCanonical", "valueCanonical": VIEW_URL})
        )
        .await,
        StatusCode::OK
    );
    let by_canonical = only_event(&sink, "sql-run", "user/Observation.rs", VIEW_URL);
    assert_eq!(only_detail(&by_canonical, "subject-source"), "canonical");
    let first = only_detail(&by_canonical, "subject-version");
    assert!(first.len() > HISTORY.len(), "{first}");
    assert!(first.starts_with(HISTORY), "{first}");

    let mut revised = observation_view();
    revised["name"] = json!("observations");
    store_observation_view(&server, revised).await;
    sink.clear();

    let by_reference = json!({
        "name": "subjectReference",
        "valueReference": {"reference": "ViewDefinition/observations"}
    });
    assert_eq!(
        sql_run_stored(&server, "user/Observation.rs", by_reference.clone()).await,
        StatusCode::OK
    );
    let granted = only_event(&sink, "sql-run", "user/Observation.rs", VIEW_URL);
    assert_eq!(only_detail(&granted, "subject-source"), "reference");
    let second = only_detail(&granted, "subject-version");
    assert!(second.starts_with(HISTORY), "{second}");
    assert_ne!(second, first, "the revised view is another version");

    sink.clear();
    assert_eq!(
        sql_run_stored(&server, "user/Appointment.rs", by_reference).await,
        StatusCode::FORBIDDEN
    );
    let refused = only_event(&sink, "sql-run", "user/Appointment.rs", VIEW_URL);
    assert_eq!(refused["outcome"], "8", "{refused}");
    assert_eq!(only_detail(&refused, "subject-source"), "reference");
    assert_eq!(only_detail(&refused, "subject-version"), second);
}

/// `$sql-export` records the same provenance: a bare ViewDefinition body is
/// an inline subject, and a Library named by canonical is a stored one.
#[tokio::test]
async fn sql_export_records_where_its_subject_came_from() {
    let (server, sink, _exports) = server();
    store_observation_view(&server, observation_view()).await;
    let library = server
        .put("/Library/observation-ids")
        .add_header(AUTHORIZATION, bearer("system/*.cruds"))
        .json(&json!({
            "resourceType": "Library",
            "id": "observation-ids",
            "url": LIBRARY_URL,
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "content": [{
                "contentType": "application/sql",
                "data": B64.encode("SELECT a.id FROM a")
            }],
            "relatedArtifact": [{"type": "depends-on", "label": "a", "resource": VIEW_URL}]
        }))
        .await;
    assert!(library.status_code().is_success(), "{}", library.text());
    sink.clear();

    assert_ne!(
        sql_export(&server, "user/Observation.rs").await,
        StatusCode::FORBIDDEN
    );
    let inline = only_event(&sink, "sql-export", "user/Observation.rs", VIEW_URL);
    assert_eq!(only_detail(&inline, "subject-source"), "inline");
    assert!(only_detail(&inline, "subject-digest").starts_with("sha256:"));

    sink.clear();
    let status = server
        .post("/$sql-export")
        .add_header(AUTHORIZATION, bearer("user/Observation.rs"))
        .add_header(PREFER, HeaderValue::from_static("respond-async"))
        .json(&json!({
            "resourceType": "Parameters",
            "parameter": [{
                "name": "subject",
                "part": [{"name": "subjectCanonical", "valueCanonical": LIBRARY_URL}]
            }]
        }))
        .await
        .status_code();
    assert_ne!(status, StatusCode::FORBIDDEN);
    let stored = only_event(&sink, "sql-export", "user/Observation.rs", LIBRARY_URL);
    assert_eq!(details(&stored, "resource-type"), ["Observation"]);
    assert_eq!(only_detail(&stored, "subject-source"), "canonical");
    assert!(
        only_detail(&stored, "subject-version").starts_with("Library/observation-ids/_history/"),
        "{stored}"
    );
    assert!(details(&stored, "subject-digest").is_empty(), "{stored}");
}

/// A stored Library's event identifies the definitions it ran besides the
/// subject: the version of a stored dependency, and the digest of one only
/// the request's `context` supplied. Without `context`, no digest (#3497).
#[tokio::test]
async fn a_library_run_identifies_its_dependencies_and_marks_one_from_context() {
    const PATIENT_VIEW_URL: &str = "http://example.org/ViewDefinition/patients";
    let (server, sink, _exports) = server();
    store_observation_view(&server, observation_view()).await;
    let library = |id: &str, url: &str, sql: &str, artifacts: Value| {
        json!({
            "resourceType": "Library",
            "id": id,
            "url": url,
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "content": [{"contentType": "application/sql", "data": B64.encode(sql)}],
            "relatedArtifact": artifacts
        })
    };
    const BOTH_URL: &str = "http://example.org/Library/both";
    for body in [
        library(
            "observation-ids",
            LIBRARY_URL,
            "SELECT a.id FROM a",
            json!([{"type": "depends-on", "label": "a", "resource": VIEW_URL}]),
        ),
        library(
            "both",
            BOTH_URL,
            "SELECT a.id FROM a JOIN p ON a.id = p.id",
            json!([
                {"type": "depends-on", "label": "a", "resource": VIEW_URL},
                {"type": "depends-on", "label": "p", "resource": PATIENT_VIEW_URL}
            ]),
        ),
    ] {
        let stored = server
            .put(&format!("/Library/{}", body["id"].as_str().unwrap()))
            .add_header(AUTHORIZATION, bearer("system/*.cruds"))
            .json(&body)
            .await;
        assert!(stored.status_code().is_success(), "{}", stored.text());
    }
    let run = |scopes: &'static str, url: &'static str, context: Option<Value>| {
        let mut parameters = vec![
            json!({"name": "_format", "valueCode": "json"}),
            json!({"name": "subjectCanonical", "valueCanonical": url}),
        ];
        parameters.extend(context.map(|view| json!({"name": "context", "resource": view})));
        let request = server
            .post("/$sql-run")
            .add_header(AUTHORIZATION, bearer(scopes))
            .json(&json!({"resourceType": "Parameters", "parameter": parameters}));
        async move { request.await.status_code() }
    };
    let mut patient_view = observation_view();
    patient_view["url"] = json!(PATIENT_VIEW_URL);
    patient_view["resource"] = json!("Patient");

    sink.clear();
    assert_eq!(
        run("user/Observation.rs", LIBRARY_URL, None).await,
        StatusCode::OK
    );
    let stored = only_event(&sink, "sql-run", "user/Observation.rs", LIBRARY_URL);
    let view_version = only_detail(&stored, "dependency-version");
    assert!(
        view_version.starts_with("ViewDefinition/observations/_history/"),
        "{view_version}"
    );
    assert!(details(&stored, "dependency-digest").is_empty(), "{stored}");

    // A `context` entry for a canonical the server has is not used, so it is
    // not recorded either.
    sink.clear();
    let mut shadow = patient_view.clone();
    shadow["url"] = json!(VIEW_URL);
    assert_eq!(
        run("user/Observation.rs", LIBRARY_URL, Some(shadow)).await,
        StatusCode::OK
    );
    let shadowed = only_event(&sink, "sql-run", "user/Observation.rs", LIBRARY_URL);
    assert_eq!(details(&shadowed, "resource-type"), ["Observation"]);
    assert_eq!(only_detail(&shadowed, "dependency-version"), view_version);
    assert!(
        details(&shadowed, "dependency-digest").is_empty(),
        "{shadowed}"
    );

    sink.clear();
    assert_eq!(
        run("user/*.rs", BOTH_URL, Some(patient_view.clone())).await,
        StatusCode::OK
    );
    let mixed = only_event(&sink, "sql-run", "user/*.rs", BOTH_URL);
    assert_eq!(only_detail(&mixed, "subject-source"), "canonical");
    assert_eq!(details(&mixed, "resource-type"), ["Observation", "Patient"]);
    assert_eq!(only_detail(&mixed, "dependency-version"), view_version);
    let digest = only_detail(&mixed, "dependency-digest");
    assert!(digest.starts_with("sha256:"), "{digest}");
    assert_eq!(digest.len(), "sha256:".len() + 64);

    // A refusal carries the same details, and another `context` entry
    // another digest.
    sink.clear();
    assert_eq!(
        run("user/Observation.rs", BOTH_URL, Some(patient_view.clone())).await,
        StatusCode::FORBIDDEN
    );
    let refused = only_event(&sink, "sql-run", "user/Observation.rs", BOTH_URL);
    assert_eq!(refused["outcome"], "8", "{refused}");
    assert_eq!(only_detail(&refused, "dependency-version"), view_version);
    assert_eq!(only_detail(&refused, "dependency-digest"), digest);

    sink.clear();
    patient_view["name"] = json!("patients");
    assert_eq!(
        run("user/*.rs", BOTH_URL, Some(patient_view)).await,
        StatusCode::OK
    );
    let revised = only_event(&sink, "sql-run", "user/*.rs", BOTH_URL);
    assert_ne!(only_detail(&revised, "dependency-digest"), digest);
}
