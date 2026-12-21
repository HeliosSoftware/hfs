//! The `patient/` scope compartment scenarios (#1618), shared by the
//! per-backend suites: `patient_scope_compartment.rs` (SQLite) and its
//! `_postgres`, `_mongodb` and `_elasticsearch` twins.
//!
//! Every request goes through the real `auth_middleware` and
//! `authz_middleware` with a stub `AuthProvider`, so the scenarios exercise
//! the whole chain: scope parsing, the `patient` launch claim, the policy's
//! grant, the middleware's path check and the handlers' compartment filtering
//! and membership checks. A backend suite builds its FHIR routes, hands them
//! to [`serve`], and expands [`patient_scope_suite!`] over its server factory.
//!
//! Every generated scenario captures the server's own `tracing` output (#2045)
//! and prints it next to the failing assertion, so a generic 500
//! OperationOutcome comes with the logged error behind it. See [`ServerLog`];
//! `HFS_TEST_SERVER_LOG_FILTER` changes what is captured and
//! `HFS_TEST_SERVER_LOG_ALWAYS=1` prints the log of passing scenarios too.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, LaunchContext, Principal, ScopeSet};
use helios_persistence::backends::local_fs::LocalFsOutputStore;
use helios_persistence::core::ExportOutputStore;
use helios_rest::AuthMiddlewareState;
use serde_json::{Value, json};
use tracing_subscriber::fmt::MakeWriter;

/// `system/*.cruds`: seeds the data and stands for an unrestricted caller.
const SYSTEM: &str = "system-token";
/// `patient/*.cruds` with `patient = p1`.
const P1_WRITE: &str = "p1-write-token";
/// `patient/*.rs` with `patient = p1`.
const P1_READ: &str = "p1-read-token";
/// `patient/*.rs` with `patient = Patient/p1` (the relative-reference form).
const P1_REF: &str = "p1-ref-token";
/// `patient/*.rs` and **no** launch context.
const NO_CONTEXT: &str = "no-context-token";
/// `patient/*.rs` with an unusable `patient` claim.
const BAD_CONTEXT: &str = "bad-context-token";
/// `user/Observation.rs patient/*.rs` with `patient = p1`: Observation is
/// unrestricted, everything else is confined.
const MIXED: &str = "mixed-token";
/// `user/Patient.rs` only: no scope for any other type.
const PATIENT_ONLY: &str = "patient-only-token";
/// `user/Observation.rs` only: no scope for the types its references name.
const OBSERVATION_ONLY: &str = "observation-only-token";
/// `user/Patient.rs patient/Observation.rs` with `patient = p1`: Patient is
/// unrestricted, Observation is confined to p1's compartment.
const PATIENT_USER_OBSERVATION_P1: &str = "patient-user-observation-p1-token";

/// `user/Observation.rs user/DiagnosticReport.r`: may read a DiagnosticReport
/// by id, but not search the type.
const OBSERVATION_REPORT_READ: &str = "observation-report-read-token";
/// `user/Observation.rs user/DiagnosticReport.rs`.
const OBSERVATION_REPORT: &str = "observation-report-token";
/// `patient/Observation.rs` with `patient = p1`: no scope for any other type.
const P1_OBSERVATION: &str = "p1-observation-token";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let (scopes, patient) = match token {
            SYSTEM => ("system/*.cruds", None),
            P1_WRITE => ("patient/*.cruds", Some("p1")),
            P1_READ => ("patient/*.rs", Some("p1")),
            P1_REF => ("patient/*.rs", Some("Patient/p1")),
            NO_CONTEXT => ("patient/*.rs", None),
            BAD_CONTEXT => ("patient/*.rs", Some("https://ehr.example/fhir/Patient/p1")),
            MIXED => ("user/Observation.rs patient/*.rs", Some("p1")),
            PATIENT_ONLY => ("user/Patient.rs", None),
            OBSERVATION_ONLY => ("user/Observation.rs", None),
            PATIENT_USER_OBSERVATION_P1 => ("user/Patient.rs patient/Observation.rs", Some("p1")),
            OBSERVATION_REPORT_READ => ("user/Observation.rs user/DiagnosticReport.r", None),
            OBSERVATION_REPORT => ("user/Observation.rs user/DiagnosticReport.rs", None),
            P1_OBSERVATION => ("patient/Observation.rs", Some("p1")),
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

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

/// Wraps a backend's FHIR routes in the same two layers `create_app_with_auth`
/// applies, in the same order, with the stub provider.
pub fn serve(routes: Router) -> TestServer {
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
    let app = routes
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            helios_rest::middleware::auth::authz_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            helios_rest::middleware::auth::auth_middleware,
        ));
    TestServer::new(app).expect("test server")
}

/// A local-filesystem export output store that lives as long as the test
/// binary, so `$export` kick-offs are judged by the handler rather than
/// answered 501.
pub fn export_output() -> Arc<dyn ExportOutputStore> {
    let output_dir = tempfile::tempdir().expect("tempdir");
    let output = Arc::new(LocalFsOutputStore::new(
        output_dir.path(),
        "https://export.example",
    ));
    // Keep the export directory alive for the server's lifetime.
    std::mem::forget(output_dir);
    output
}

/// The workspace `data/` directory: the spec search parameters are what
/// compartment membership is decided with.
pub fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")
}

// --- Server log capture (#2045) -----------------------------------------------

/// What [`ServerLog`] records unless `HFS_TEST_SERVER_LOG_FILTER` says
/// otherwise: every warning and error, plus the MongoDB backend's retry
/// decisions (`storage`) and the scenario's own index builds, so a failure can
/// be lined up with the builds that ran during its writes.
const SERVER_LOG_FILTER: &str = "warn,helios_persistence::backends::mongodb::storage=debug,helios_persistence::backends::mongodb::search_index_builder=info,helios_persistence::backends::mongodb::missing_index_builder=info";

/// An in-memory `tracing` writer: every event of a scenario ends up here.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> LogBuffer {
        self.clone()
    }
}

/// Captures the server's `tracing` output for the scenario that holds it and
/// prints it when that scenario panics.
///
/// A handler that fails with a generic 500 has already logged the real error:
/// `RestError::client_response` writes `error.detail` (the driver error with
/// its code, name and labels, and the step that failed) at ERROR before it
/// answers with the generic OperationOutcome. The CI log used to carry only
/// that OperationOutcome, because no test binary installed a subscriber.
///
/// The subscriber is thread-local (`set_default`). That is right here: the
/// generated tests are `current_thread` `#[tokio::test]`s and `axum_test`'s
/// default mock transport runs the router inside the test task. The handlers
/// therefore log on the test's own thread, including the ERROR line that
/// `RestError::client_response` writes behind every generic 500. So do the
/// backend futures they await, and tasks the backend spawns onto that runtime
/// (the MongoDB index builders).
///
/// Work a backend moves to other threads is not captured, for example SQLite's
/// `tokio::task::spawn_blocking` or a client library's own threads.
///
/// Dropping the capture while the thread is panicking, which is what a failed
/// assertion does, prints what was logged. `HFS_TEST_SERVER_LOG_ALWAYS=1`
/// prints it for passing scenarios as well (run with `--nocapture`).
pub struct ServerLog {
    scenario: &'static str,
    buffer: LogBuffer,
    armed: bool,
    _guard: tracing::subscriber::DefaultGuard,
}

impl ServerLog {
    /// Starts capturing on the current thread. Hold the value for the whole
    /// scenario, and create it before the backend so initialization is logged.
    pub fn capture(scenario: &'static str) -> ServerLog {
        pin_tracing_interest();
        let filter = std::env::var("HFS_TEST_SERVER_LOG_FILTER")
            .unwrap_or_else(|_| SERVER_LOG_FILTER.to_string());
        let filter = tracing_subscriber::EnvFilter::try_new(filter)
            .expect("HFS_TEST_SERVER_LOG_FILTER is not a valid tracing filter");
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(buffer.clone())
            .with_ansi(false)
            .with_target(true)
            .finish();
        ServerLog {
            scenario,
            buffer,
            armed: true,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    /// Everything captured so far.
    pub fn text(&self) -> String {
        let bytes = self
            .buffer
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Stops [`Drop`] from printing, for callers that report the log themselves.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

/// `tracing-core` caches a callsite's interest when it first runs. While at
/// most one dispatcher is registered it asks only the running thread's
/// default, so a thread without a capture (a `spawn_blocking` worker, say)
/// can cache `never` for an event a scenario's [`ServerLog`] is waiting for
/// (the race of #1942 and #2235). Two permanent dispatchers that answer
/// `sometimes` keep every registration on the full list and leave each event
/// to the dispatcher current when it fires.
fn pin_tracing_interest() {
    static PINS: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
    PINS.get_or_init(|| {
        [
            tracing::Dispatch::new(SometimesInterest),
            tracing::Dispatch::new(SometimesInterest),
        ]
    });
}

struct SometimesInterest;

impl tracing::Subscriber for SometimesInterest {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        false
    }
    // Leaves the global max level to the dispatchers that record events.
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::OFF)
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

impl Drop for ServerLog {
    fn drop(&mut self) {
        let always = std::env::var("HFS_TEST_SERVER_LOG_ALWAYS").as_deref() == Ok("1");
        if self.armed && (std::thread::panicking() || always) {
            let text = self.text();
            // The guard is a field, so it is still installed while this runs.
            eprintln!(
                "==== server log for {} (set HFS_TEST_SERVER_LOG_FILTER to change) ====\n{}\n==== end of server log for {} ====",
                self.scenario,
                if text.is_empty() {
                    "(nothing logged)"
                } else {
                    text.trim_end()
                },
                self.scenario,
            );
        }
    }
}

async fn put(server: &TestServer, token: &str, path: &str, body: Value) -> axum_test::TestResponse {
    server
        .put(path)
        .add_header(AUTHORIZATION, bearer(token))
        .json(&body)
        .await
}

async fn get(server: &TestServer, token: &str, path: &str) -> axum_test::TestResponse {
    server
        .get(path)
        .add_header(AUTHORIZATION, bearer(token))
        .await
}

fn observation(id: &str, subject: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "id": id,
        "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
        "subject": {"reference": subject},
    })
}

/// Two patients, an Observation each, an Observation of p1 performed by a
/// Practitioner, an Encounter of p2, and a Practitioner (not in any patient's
/// compartment).
pub async fn seed(server: &TestServer) {
    for (path, body) in [
        (
            "/Patient/p1",
            json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "One"}]}),
        ),
        (
            "/Patient/p2",
            json!({"resourceType": "Patient", "id": "p2", "name": [{"family": "Two"}]}),
        ),
        (
            "/Practitioner/pr1",
            json!({"resourceType": "Practitioner", "id": "pr1"}),
        ),
        ("/Observation/o1", observation("o1", "Patient/p1")),
        ("/Observation/o2", observation("o2", "Patient/p2")),
        (
            "/Observation/o3",
            json!({
                "resourceType": "Observation", "id": "o3", "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
                "subject": {"reference": "Patient/p1"},
                "performer": [{"reference": "Practitioner/pr1"}],
            }),
        ),
        (
            "/Encounter/e2",
            json!({"resourceType": "Encounter", "id": "e2", "status": "finished",
                "class": {"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "AMB"},
                "subject": {"reference": "Patient/p2"}}),
        ),
    ] {
        let response = put(server, SYSTEM, path, body).await;
        assert!(
            response.status_code().is_success(),
            "seed {path}: {} {}",
            response.status_code(),
            response.text()
        );
    }
}

fn ids(bundle: &Value) -> Vec<String> {
    let mut ids: Vec<String> = bundle["entry"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|e| e["search"]["mode"].as_str() != Some("include"))
                .filter_map(|e| e["resource"]["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

fn included_ids(bundle: &Value) -> Vec<String> {
    let mut ids: Vec<String> = bundle["entry"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|e| e["search"]["mode"].as_str() == Some("include"))
                .filter_map(|e| e["resource"]["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

fn assert_forbidden(response: &axum_test::TestResponse, context: &str) {
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{context}: {}",
        response.text()
    );
    let outcome: Value = response.json();
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{context}");
    assert_eq!(outcome["issue"][0]["code"], "forbidden", "{context}");
}

// --- The issue's repro -------------------------------------------------------

pub async fn the_issue_repro_is_closed(server: &TestServer) {
    // patient/*.rs patient=p1 GET /Patient → p1 only (was [p2, p1]).
    let r = get(server, P1_READ, "/Patient").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_eq!(ids(&r.json()), ["p1"]);

    // GET /Patient/p2 → 403 (was 200 with the body).
    assert_forbidden(
        &get(server, P1_READ, "/Patient/p2").await,
        "read other patient",
    );

    // GET /Observation → o1, o3 only (was [o2, o1]).
    let r = get(server, P1_READ, "/Observation").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_eq!(ids(&r.json()), ["o1", "o3"]);

    // GET /Observation/o2 → 403.
    assert_forbidden(
        &get(server, P1_READ, "/Observation/o2").await,
        "read other patient's observation",
    );

    // patient/*.rs with no claim → 403, never widened to user/.
    assert_forbidden(
        &get(server, NO_CONTEXT, "/Patient").await,
        "no launch patient",
    );
    assert_forbidden(
        &get(server, NO_CONTEXT, "/Observation").await,
        "no launch patient, Observation",
    );
    let text = get(server, NO_CONTEXT, "/Patient").await.text();
    assert!(text.contains("patient launch context"), "{text}");

    // GET /$export → 403 (was 202 for a system-level export).
    assert_forbidden(&get(server, P1_READ, "/$export").await, "system export");
}

// --- Reads and searches ------------------------------------------------------

pub async fn the_launch_patient_and_its_resources_are_readable(server: &TestServer) {
    for token in [P1_READ, P1_REF, P1_WRITE] {
        let r = get(server, token, "/Patient/p1").await;
        assert_eq!(r.status_code(), StatusCode::OK, "{token}: {}", r.text());
        let r = get(server, token, "/Observation/o1").await;
        assert_eq!(r.status_code(), StatusCode::OK, "{token}: {}", r.text());
        let r = get(server, token, "/Observation/o1/_history/1").await;
        assert_eq!(r.status_code(), StatusCode::OK, "{token}: {}", r.text());
        let r = server
            .method(axum::http::Method::HEAD, "/Observation/o1")
            .add_header(AUTHORIZATION, bearer(token))
            .await;
        assert_eq!(r.status_code(), StatusCode::OK, "{token} HEAD");
    }
}

pub async fn other_patients_resources_are_refused_on_every_read_path(server: &TestServer) {
    assert_forbidden(&get(server, P1_READ, "/Observation/o2").await, "read");
    assert_forbidden(
        &get(server, P1_READ, "/Observation/o2/_history/1").await,
        "vread",
    );
    assert_forbidden(
        &get(server, P1_READ, "/Observation/o2/_history").await,
        "instance history",
    );
    assert_forbidden(&get(server, P1_READ, "/Encounter/e2").await, "encounter");
    let head = server
        .method(axum::http::Method::HEAD, "/Observation/o2")
        .add_header(AUTHORIZATION, bearer(P1_READ))
        .await;
    assert_eq!(head.status_code(), StatusCode::FORBIDDEN, "HEAD");
}

/// A deleted resource has no payload to judge, so every read path refuses it
/// under a `patient/` scope with the answer a live resource outside the
/// compartment gets (#2976): the delete of another patient's resource is not
/// observable. Holds for both `HFS_RETURN_GONE` values; an unknown id stays
/// `404` and an unrestricted caller keeps the configured `410` / `404`.
pub async fn deleted_resources_are_refused_on_every_read_path(server: &TestServer) {
    let before = get(server, P1_READ, "/Observation/o2").await;
    assert_forbidden(&before, "read before the delete");
    let before: Value = before.json();

    for path in ["/Observation/o2", "/Observation/o1"] {
        let deleted = server
            .delete(path)
            .add_header(AUTHORIZATION, bearer(SYSTEM))
            .await;
        assert!(
            deleted.status_code().is_success(),
            "delete {path}: {} {}",
            deleted.status_code(),
            deleted.text()
        );
    }

    // What an unrestricted caller is told, which the confined one must not be.
    for path in ["/Observation/o2", "/Observation/o2/_history/2"] {
        let status = get(server, SYSTEM, path).await.status_code();
        assert!(
            status == StatusCode::GONE || status == StatusCode::NOT_FOUND,
            "unrestricted {path}: {status}"
        );
    }

    let read = get(server, P1_READ, "/Observation/o2").await;
    assert_forbidden(&read, "read of a deleted resource");
    assert_eq!(
        read.json::<Value>()["issue"],
        before["issue"],
        "the refusal must not change with the delete"
    );

    for token in [P1_READ, P1_REF, P1_WRITE] {
        for id in ["o2", "o1"] {
            assert_forbidden(
                &get(server, token, &format!("/Observation/{id}")).await,
                &format!("read of deleted {id} with {token}"),
            );
            assert_forbidden(
                &get(server, token, &format!("/Observation/{id}/_history/2")).await,
                &format!("vread of the tombstone of {id} with {token}"),
            );
            let head = server
                .method(axum::http::Method::HEAD, &format!("/Observation/{id}"))
                .add_header(AUTHORIZATION, bearer(token))
                .await;
            assert_eq!(
                head.status_code(),
                StatusCode::FORBIDDEN,
                "HEAD of deleted {id} with {token}"
            );
        }
    }

    let conditional = server
        .get("/Observation/o2")
        .add_header(AUTHORIZATION, bearer(P1_READ))
        .add_header(
            HeaderName::from_static("if-none-match"),
            HeaderValue::from_static("W/\"1\""),
        )
        .await;
    assert_forbidden(&conditional, "conditional read of a deleted resource");

    let urls = [
        "Observation/o2",
        "Observation/o2/_history/2",
        "Observation/o1",
        "Observation/o1/_history/2",
    ];
    let r = post_bundle(server, P1_READ, &get_entries("batch", &urls)).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    let entries = bundle["entry"].as_array().unwrap();
    assert_eq!(entries.len(), urls.len(), "{bundle}");
    for (entry, url) in entries.iter().zip(urls) {
        assert_eq!(entry_status(entry), 403, "batch GET {url}: {bundle}");
        assert_eq!(
            entry["response"]["outcome"]["issue"][0]["code"], "forbidden",
            "batch GET {url}: {bundle}"
        );
    }

    assert_eq!(
        get(server, P1_READ, "/Observation/nope")
            .await
            .status_code(),
        StatusCode::NOT_FOUND,
        "an unknown id"
    );
    assert_forbidden(
        &get(server, P1_READ, "/Observation/o2/_history/1").await,
        "vread of a live version outside the compartment",
    );
    assert_eq!(
        get(server, P1_READ, "/Observation/o3").await.status_code(),
        StatusCode::OK,
        "a live resource of the launch patient"
    );
}

async fn patch_status(server: &TestServer, token: &str, path: &str) -> axum_test::TestResponse {
    let ops = json!([{"op": "replace", "path": "/status", "value": "amended"}]);
    server
        .patch(path)
        .add_header(AUTHORIZATION, bearer(token))
        .content_type("application/json-patch+json")
        .bytes(serde_json::to_vec(&ops).unwrap().into())
        .await
}

/// What a p1 token is told by PATCH, PUT and instance history of
/// `Observation/{id}`: a label, the status and the OperationOutcome issues
/// (code and text) of each answer. The history is asked directly and as a
/// batch `GET` entry.
async fn write_and_history_answers(server: &TestServer, id: &str) -> Vec<(String, u16, Value)> {
    let path = format!("/Observation/{id}");
    let history = format!("Observation/{id}/_history");
    let mut answers = Vec::new();

    let r = patch_status(server, P1_WRITE, &path).await;
    answers.push((
        format!("PATCH {id}"),
        r.status_code().as_u16(),
        r.json::<Value>()["issue"].clone(),
    ));
    let r = put(server, P1_WRITE, &path, observation(id, "Patient/p1")).await;
    answers.push((
        format!("PUT {id}"),
        r.status_code().as_u16(),
        r.json::<Value>()["issue"].clone(),
    ));
    for token in [P1_READ, P1_WRITE] {
        let r = get(server, token, &format!("/{history}")).await;
        answers.push((
            format!("history of {id} with {token}"),
            r.status_code().as_u16(),
            r.json::<Value>()["issue"].clone(),
        ));
    }
    let r = post_bundle(server, P1_READ, &get_entries("batch", &[history.as_str()])).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    let entry = &bundle["entry"][0];
    answers.push((
        format!("batch GET history of {id}"),
        entry_status(entry),
        entry["response"]["outcome"]["issue"].clone(),
    ));

    answers
}

/// PATCH, PUT and instance history answer a `patient/` scope the same for a
/// deleted resource as for a live one outside the compartment: same status,
/// issue code and text (#3643), so the delete of another patient's resource
/// is not observable there either. An unknown id stays `404` for PATCH.
pub async fn deleted_resources_are_refused_on_patch_update_and_history(server: &TestServer) {
    let before = write_and_history_answers(server, "o2").await;
    for (label, status, issue) in &before {
        assert_eq!(*status, 403, "{label} before the delete: {issue}");
        assert_eq!(issue[0]["code"], "forbidden", "{label} before the delete");
    }

    for path in ["/Observation/o2", "/Observation/o1"] {
        let deleted = server
            .delete(path)
            .add_header(AUTHORIZATION, bearer(SYSTEM))
            .await;
        assert!(
            deleted.status_code().is_success(),
            "delete {path}: {} {}",
            deleted.status_code(),
            deleted.text()
        );
    }

    let after = write_and_history_answers(server, "o2").await;
    assert_eq!(after, before, "the answers must not change with the delete");

    // The refused PUT did not restore the resource.
    let status = get(server, SYSTEM, "/Observation/o2").await.status_code();
    assert!(
        status == StatusCode::GONE || status == StatusCode::NOT_FOUND,
        "Observation/o2 after the refused PUT: {status}"
    );

    // A tombstone has no payload to judge, so the launch patient's own
    // deleted resource is refused too, as its read is (#2976).
    for (label, status, issue) in write_and_history_answers(server, "o1").await {
        assert_eq!(status, 403, "{label} after the delete: {issue}");
        assert_eq!(issue[0]["code"], "forbidden", "{label} after the delete");
    }

    assert_eq!(
        patch_status(server, P1_WRITE, "/Observation/nope")
            .await
            .status_code(),
        StatusCode::NOT_FOUND,
        "PATCH of an unknown id"
    );
    assert_eq!(
        patch_status(server, P1_WRITE, "/Observation/o3")
            .await
            .status_code(),
        StatusCode::OK,
        "PATCH of a live resource of the launch patient"
    );
    assert_eq!(
        get(server, P1_READ, "/Observation/o3/_history")
            .await
            .status_code(),
        StatusCode::OK,
        "history of a live resource of the launch patient"
    );
}

pub async fn searches_are_filtered_to_the_compartment_whatever_the_client_asks(
    server: &TestServer,
) {
    // Explicitly asking for the other patient yields nothing, not a leak.
    let r = get(server, P1_READ, "/Patient?_id=p2").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert!(ids(&r.json()).is_empty(), "{}", r.text());
    let r = get(server, P1_READ, "/Observation?subject=Patient/p2").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert!(ids(&r.json()).is_empty(), "{}", r.text());
    let r = get(server, P1_READ, "/Encounter").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert!(ids(&r.json()).is_empty(), "{}", r.text());

    // POST _search is the same search.
    let r = server
        .post("/Observation/_search")
        .add_header(AUTHORIZATION, bearer(P1_READ))
        .form(&[("status", "final")])
        .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_eq!(ids(&r.json()), ["o1", "o3"]);

    // The client's own filters still apply inside the compartment.
    let r = get(server, P1_READ, "/Observation?_id=o3").await;
    assert_eq!(ids(&r.json()), ["o3"]);

    // The matching patient's own search is pinned to the launch patient.
    let r = get(server, P1_READ, "/Patient?family=Two").await;
    assert!(ids(&r.json()).is_empty(), "{}", r.text());
    let r = get(server, P1_REF, "/Patient").await;
    assert_eq!(ids(&r.json()), ["p1"]);
}

pub async fn includes_outside_the_compartment_are_dropped(server: &TestServer) {
    // o3's performer is a Practitioner: not in any patient's compartment.
    let r = get(
        server,
        P1_READ,
        "/Observation?_id=o3&_include=Observation:performer&_include=Observation:subject",
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(ids(&bundle), ["o3"]);
    assert_eq!(included_ids(&bundle), ["p1"], "{bundle}");

    // The same search unconfined includes the Practitioner.
    let r = get(
        server,
        SYSTEM,
        "/Observation?_id=o3&_include=Observation:performer&_include=Observation:subject",
    )
    .await;
    assert_eq!(included_ids(&r.json()), ["p1", "pr1"]);
}

/// An include follows references into any type, but the token is granted per
/// type: included resources of a type it may not read are left out and the
/// bundle says which types were omitted (#2676), as `$everything` does.
pub async fn included_types_outside_the_scopes_are_dropped(server: &TestServer) {
    // `_include` reaches Patient and Practitioner from an Observation grant.
    let r = get(
        server,
        OBSERVATION_ONLY,
        "/Observation?_id=o3&_include=Observation:performer&_include=Observation:subject",
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(ids(&bundle), ["o3"]);
    assert!(included_ids(&bundle).is_empty(), "{bundle}");
    // Every target type of the two parameters the token may not read is
    // named, whichever of them the Observation happens to reference.
    let named = omitted_type_names(&bundle);
    assert!(named.contains(&"Patient".to_string()), "{bundle}");
    assert!(named.contains(&"Practitioner".to_string()), "{bundle}");
    assert!(named.contains(&"Organization".to_string()), "{bundle}");
    assert!(!named.contains(&"Observation".to_string()), "{bundle}");

    // `_revinclude` reaches Observations from a Patient grant.
    let r = get(
        server,
        PATIENT_ONLY,
        "/Patient?_id=p1&_revinclude=Observation:subject",
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(ids(&bundle), ["p1"]);
    assert!(included_ids(&bundle).is_empty(), "{bundle}");
    assert_eq!(omitted_types(&bundle), ["Observation"], "{bundle}");

    // The compartment search applies the same rule.
    let r = get(
        server,
        OBSERVATION_ONLY,
        "/Patient/p1/Observation?_include=Observation:performer",
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert!(included_ids(&bundle).is_empty(), "{bundle}");
    assert!(
        omitted_type_names(&bundle).contains(&"Practitioner".to_string()),
        "{bundle}"
    );

    // A grant on the included type returns it, with nothing to report.
    let r = get(
        server,
        SYSTEM,
        "/Observation?_id=o3&_include=Observation:performer&_include=Observation:subject",
    )
    .await;
    let bundle: Value = r.json();
    assert_eq!(included_ids(&bundle), ["p1", "pr1"]);
    assert!(omitted_types(&bundle).is_empty(), "{bundle}");

    // A type granted only by a `patient/` scope stays confined to the launch
    // patient's compartment when the path type is granted by a `user/` scope,
    // which leaves the search itself unconfined: p2's Observation is not
    // returned through p2's `_revinclude`, p1's is.
    let r = get(
        server,
        PATIENT_USER_OBSERVATION_P1,
        "/Patient?_id=p2&_revinclude=Observation:subject",
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(ids(&bundle), ["p2"]);
    assert!(included_ids(&bundle).is_empty(), "{bundle}");
    let r = get(
        server,
        PATIENT_USER_OBSERVATION_P1,
        "/Patient?_id=p1&_revinclude=Observation:subject",
    )
    .await;
    assert_eq!(included_ids(&r.json()), ["o1", "o3"]);

    // The same the other way round: Observation unrestricted, Patient only
    // through `patient/*` — o2's subject p2 is another patient.
    let r = get(
        server,
        MIXED,
        "/Observation?_id=o2&_include=Observation:subject",
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(ids(&bundle), ["o2"]);
    assert!(included_ids(&bundle).is_empty(), "{bundle}");
}

/// The omitted-types outcome names the types the request asks for and the
/// token may not read, whether or not a resource of them exists (#2992): the
/// same request shape answers the same for a patient with an Encounter and
/// for one without.
pub async fn the_omitted_types_outcome_does_not_depend_on_the_data(server: &TestServer) {
    // p1 has no Encounter; p2 has e2.
    for patient in ["p1", "p2"] {
        let r = get(
            server,
            PATIENT_ONLY,
            &format!("/Patient?_id={patient}&_revinclude=Encounter:subject"),
        )
        .await;
        assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
        let bundle: Value = r.json();
        assert_eq!(ids(&bundle), [patient], "{bundle}");
        assert!(included_ids(&bundle).is_empty(), "{bundle}");
        assert_eq!(omitted_types(&bundle), ["Encounter"], "{patient}: {bundle}");
    }

    // o1 has no performer; o3's performer is Practitioner/pr1.
    let mut outcomes = Vec::new();
    for observation in ["o1", "o3"] {
        let r = get(
            server,
            OBSERVATION_ONLY,
            &format!("/Observation?_id={observation}&_include=Observation:performer:Practitioner"),
        )
        .await;
        assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
        let bundle: Value = r.json();
        assert!(included_ids(&bundle).is_empty(), "{bundle}");
        assert_eq!(
            omitted_types(&bundle),
            ["Practitioner"],
            "{observation}: {bundle}"
        );

        let r = get(
            server,
            OBSERVATION_ONLY,
            &format!("/Observation?_id={observation}&_include=Observation:performer"),
        )
        .await;
        assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
        let bundle: Value = r.json();
        assert!(included_ids(&bundle).is_empty(), "{bundle}");
        outcomes.push(omitted_types(&bundle));
    }
    assert_eq!(outcomes[0].len(), 1, "{outcomes:?}");
    assert_eq!(outcomes[0], outcomes[1]);

    // The compartment search answers the same way.
    let mut outcomes = Vec::new();
    for observation in ["o1", "o3"] {
        let r = get(
            server,
            OBSERVATION_ONLY,
            &format!("/Patient/p1/Observation?_id={observation}&_include=Observation:performer"),
        )
        .await;
        assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
        outcomes.push(omitted_types(&r.json()));
    }
    assert_eq!(outcomes[0].len(), 1, "{outcomes:?}");
    assert_eq!(outcomes[0], outcomes[1]);

    // An untyped include keeps resolving the targets the token may read:
    // the Patient comes back, the other targets are named.
    let r = get(
        server,
        PATIENT_USER_OBSERVATION_P1,
        "/Observation?_id=o1&_include=Observation:subject",
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(included_ids(&bundle), ["p1"], "{bundle}");
    let named = omitted_type_names(&bundle);
    assert!(named.contains(&"Group".to_string()), "{bundle}");
    assert!(!named.contains(&"Patient".to_string()), "{bundle}");

    // A token that may read every type gets no outcome.
    let r = get(
        server,
        SYSTEM,
        "/Patient?_id=p2&_revinclude=Encounter:subject",
    )
    .await;
    let bundle: Value = r.json();
    assert_eq!(included_ids(&bundle), ["e2"], "{bundle}");
    assert!(omitted_types(&bundle).is_empty(), "{bundle}");
}

/// The individual type names of the omitted-types outcome entries.
fn omitted_type_names(bundle: &Value) -> Vec<String> {
    omitted_types(bundle)
        .iter()
        .flat_map(|entry| entry.split(", "))
        .map(str::to_string)
        .collect()
}

/// The types named by the omitted-types outcome entries, one string per entry.
fn omitted_types(bundle: &Value) -> Vec<String> {
    bundle["entry"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|e| e["search"]["mode"].as_str() == Some("outcome"))
                .filter_map(|e| e["resource"]["issue"][0]["details"]["text"].as_str())
                .filter_map(|d| {
                    d.strip_prefix(
                        "Omitted included resource types the token's scopes do not cover: ",
                    )
                })
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub async fn compartment_search_includes_outside_the_compartment_are_dropped(server: &TestServer) {
    // The matches of a compartment search are confined by the path, but an
    // include follows references wherever they lead: o3's performer is a
    // Practitioner, which is in no patient's compartment (#2618).
    let path = "/Patient/p1/Observation?_id=o3&_include=Observation:performer&_include=Observation:subject";
    let r = get(server, P1_READ, path).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(ids(&bundle), ["o3"]);
    assert_eq!(included_ids(&bundle), ["p1"], "{bundle}");

    // Unconfined, the same search includes the Practitioner, on every backend:
    // the compartment search resolves includes as a type-level search does.
    let r = get(server, SYSTEM, path).await;
    assert_eq!(included_ids(&r.json()), ["p1", "pr1"], "{}", r.text());

    // A cohort the launch patient belongs to holds other patients.
    let r = put(
        server,
        SYSTEM,
        "/Group/g1",
        json!({"resourceType": "Group", "id": "g1", "type": "person", "actual": true,
            "member": [{"entity": {"reference": "Patient/p1"}},
                       {"entity": {"reference": "Patient/p2"}}]}),
    )
    .await;
    assert!(r.status_code().is_success(), "seed g1: {}", r.text());
    let path = "/Patient/p1/Group?_include=Group:member";
    let r = get(server, P1_READ, path).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(ids(&bundle), ["g1"]);
    assert_eq!(included_ids(&bundle), ["p1"], "{bundle}");
    let r = get(server, SYSTEM, path).await;
    assert_eq!(included_ids(&r.json()), ["p1", "p2"], "{}", r.text());
}

pub async fn compartment_search_does_not_return_linked_patients(server: &TestServer) {
    // The Patient compartment lists Patient through `link`: p3 is another
    // patient whose `link` names p1, so the path's compartment filter alone
    // would match p3.
    let r = put(
        server,
        SYSTEM,
        "/Patient/p3",
        json!({"resourceType": "Patient", "id": "p3", "name": [{"family": "Three"}],
            "link": [{"other": {"reference": "Patient/p1"}, "type": "seealso"}]}),
    )
    .await;
    assert!(r.status_code().is_success(), "seed p3: {}", r.text());

    let r = get(server, P1_READ, "/Patient/p1/Patient").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert!(ids(&r.json()).is_empty(), "{}", r.text());
    let r = get(server, P1_READ, "/Patient/p1/Patient?_id=p3").await;
    assert!(ids(&r.json()).is_empty(), "{}", r.text());

    let r = get(server, P1_READ, "/Patient/p1/*").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_eq!(ids(&r.json()), ["o1", "o3"], "{}", r.text());

    // Unconfined callers keep the compartment definition's answer.
    let r = get(server, SYSTEM, "/Patient/p1/Patient").await;
    assert_eq!(ids(&r.json()), ["p3"], "{}", r.text());
    let r = get(server, SYSTEM, "/Patient/p1/*").await;
    assert_eq!(ids(&r.json()), ["o1", "o3", "p3"], "{}", r.text());
}

/// For a backend whose include resolution is capped at one resource per
/// directive (MongoDB's `max_included_resources`, #1061): the truncation
/// warning reaches a `patient/` client, from a type-level and from a
/// compartment search, rather than being dropped with the includes outside the
/// compartment. g1's `member` include reaches two patients, so it truncates.
pub async fn truncated_includes_are_reported_under_a_patient_scope(server: &TestServer) {
    let r = put(
        server,
        SYSTEM,
        "/Group/g1",
        json!({"resourceType": "Group", "id": "g1", "type": "person", "actual": true,
            "member": [{"entity": {"reference": "Patient/p1"}},
                       {"entity": {"reference": "Patient/p2"}}]}),
    )
    .await;
    assert!(r.status_code().is_success(), "seed g1: {}", r.text());
    for path in [
        "/Group?_include=Group:member",
        "/Patient/p1/Group?_include=Group:member",
    ] {
        for token in [P1_READ, SYSTEM] {
            let r = get(server, token, path).await;
            assert_eq!(r.status_code(), StatusCode::OK, "{path}: {}", r.text());
            let bundle: Value = r.json();
            let outcomes: Vec<&Value> = bundle["entry"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|e| e["search"]["mode"] == "outcome")
                .collect();
            assert!(
                outcomes
                    .iter()
                    .any(|e| e["resource"]["issue"][0]["code"] == "incomplete"),
                "{token} {path}: no truncation warning\n{bundle}"
            );
            // The marker is reported as an outcome, never as an include.
            assert!(
                included_ids(&bundle).len() <= 1,
                "{token} {path}: more includes than the cap\n{bundle}"
            );
            assert!(
                bundle["entry"].as_array().into_iter().flatten().all(|e| {
                    e["search"]["mode"] != "include"
                        || e["resource"]["resourceType"] != "OperationOutcome"
                }),
                "{token} {path}: truncation marker returned as an include\n{bundle}"
            );
        }
    }
}

pub async fn chained_and_has_hops_are_judged_like_direct_searches(server: &TestServer) {
    // #2501: p2's Observation names p1 only as its focus. R4's Patient
    // compartment lists Observation through subject and performer, so it is
    // not p1's, and a direct confined search does not find it.
    let r = put(
        server,
        SYSTEM,
        "/Observation/o-leak",
        json!({"resourceType": "Observation", "id": "o-leak", "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "LEAK-1"}]},
            "subject": {"reference": "Patient/p2"},
            "focus": [{"reference": "Patient/p1"}]}),
    )
    .await;
    assert!(r.status_code().is_success(), "seed o-leak: {}", r.text());
    let r = get(server, P1_READ, "/Observation?code=LEAK-1").await;
    assert!(ids(&r.json()).is_empty(), "{}", r.text());

    // The `_has` hop is confined like that direct search: the app no longer
    // learns, one code per request, what another patient's Observations say.
    let has = "/Patient?_has:Observation:focus:code=LEAK-1";
    let r = get(server, P1_READ, has).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert!(ids(&r.json()).is_empty(), "{}", r.text());
    // Unconfined callers keep the answer.
    let r = get(server, SYSTEM, has).await;
    assert_eq!(ids(&r.json()), ["p1"], "{}", r.text());
    // A token whose Observation grant is `user/` searches Observations
    // unconfined, so its hop is too; the Patient base stays pinned to p1.
    let r = get(server, MIXED, has).await;
    assert_eq!(ids(&r.json()), ["p1"], "{}", r.text());

    // A hop through a type outside the compartment is refused, as a direct
    // search on it is.
    for path in [
        "/Observation?performer:Practitioner._id=pr1",
        "/Patient/p1/Observation?performer:Practitioner._id=pr1",
    ] {
        assert_forbidden(&get(server, P1_READ, path).await, path);
        let r = get(server, SYSTEM, path).await;
        assert_eq!(ids(&r.json()), ["o3"], "{path}: {}", r.text());
    }

    // A hop through a member type still works, confined: `subject` is a
    // polymorphic reference, and its Patient candidate is pinned to p1.
    let r = get(server, P1_READ, "/Observation?subject.name=One").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_eq!(ids(&r.json()), ["o1", "o3"], "{}", r.text());

    // A token with no Observation scope cannot ask about Observations
    // through a `_has` either.
    let r = get(
        server,
        PATIENT_ONLY,
        "/Patient?_has:Observation:subject:code=8867-4",
    )
    .await;
    assert_forbidden(&r, "user/Patient.rs _has:Observation");
    let r = get(server, PATIENT_ONLY, "/Patient?_id=p1").await;
    assert_eq!(ids(&r.json()), ["p1"], "{}", r.text());

    // A search entry of a batch is judged the same way.
    let r = post_bundle(server, P1_READ, &get_entries("batch", &[&has[1..]])).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    let searchset = &bundle["entry"][0]["resource"];
    assert!(ids(searchset).is_empty(), "{bundle}");
}

pub async fn types_outside_the_patient_compartment_are_not_reachable(server: &TestServer) {
    assert_forbidden(&get(server, P1_READ, "/Practitioner/pr1").await, "read");
    assert_forbidden(&get(server, P1_READ, "/Practitioner").await, "search");
    assert_forbidden(&get(server, P1_READ, "/Binary").await, "Binary search");
    // Unconfined, the same reads work.
    let r = get(server, SYSTEM, "/Practitioner/pr1").await;
    assert_eq!(r.status_code(), StatusCode::OK);
}

pub async fn compartment_paths_are_the_launch_patients_only(server: &TestServer) {
    let r = get(server, P1_READ, "/Patient/p1/Observation").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_eq!(ids(&r.json()), ["o1", "o3"]);
    let r = get(server, P1_READ, "/Patient/p1/*").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_eq!(ids(&r.json()), ["o1", "o3"]);
    assert_forbidden(
        &get(server, P1_READ, "/Patient/p2/Observation").await,
        "other patient's compartment",
    );
    assert_forbidden(
        &get(server, P1_READ, "/Encounter/e2/Observation").await,
        "another compartment",
    );

    let r = get(server, P1_READ, "/Patient/p1/$everything").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_forbidden(
        &get(server, P1_READ, "/Patient/p2/$everything").await,
        "other patient's $everything",
    );
    // Type-level $everything narrows to the launch patient (#1121) and the
    // other patient never appears.
    let r = get(server, P1_READ, "/Patient/$everything").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    let everything: Vec<&str> = bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["resource"]["id"].as_str())
        .collect();
    assert!(everything.contains(&"p1"), "{bundle}");
    assert!(!everything.contains(&"p2"), "{bundle}");
    assert!(!everything.contains(&"o2"), "{bundle}");
}

pub async fn endpoints_that_cannot_be_confined_are_refused(server: &TestServer) {
    for path in [
        "/_history",
        "/Observation/_history",
        "/Patient/_history",
        "/$export",
        "/Group/g1/$export",
        "/Observation/$validate",
        "/ValueSet/$expand",
        "/_user/settings",
    ] {
        assert_forbidden(&get(server, P1_READ, path).await, path);
    }
    let r = server
        .post("/Observation/$validate")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .json(&observation("v", "Patient/p1"))
        .await;
    assert_forbidden(&r, "POST $validate");
    // Still open to everyone: the exempt paths.
    let r = server.get("/metadata").await;
    assert_eq!(r.status_code(), StatusCode::OK);
}

// --- Writes ------------------------------------------------------------------

pub async fn writes_stay_inside_the_compartment(server: &TestServer) {
    // Create: the payload must name the launch patient.
    let r = server
        .post("/Observation")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .json(&observation("", "Patient/p1"))
        .await;
    assert_eq!(r.status_code(), StatusCode::CREATED, "{}", r.text());
    let r = server
        .post("/Observation")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .json(&observation("", "Patient/p2"))
        .await;
    assert_forbidden(&r, "create for other patient");
    let r = server
        .post("/Observation")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .json(&json!({"resourceType": "Observation", "status": "final", "code": {"text": "x"}}))
        .await;
    assert_forbidden(&r, "create with no patient");
    let r = server
        .post("/Practitioner")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .json(&json!({"resourceType": "Practitioner"}))
        .await;
    assert_forbidden(&r, "create outside the compartment");
    // A conditional create could match (and disclose) another patient's data.
    let r = server
        .post("/Observation")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .add_header(
            HeaderName::from_static("if-none-exist"),
            HeaderValue::from_static("subject=Patient/p1"),
        )
        .json(&observation("", "Patient/p1"))
        .await;
    assert_forbidden(&r, "conditional create");

    // Update: the other patient's resource cannot be taken over, and the
    // launch patient's resource cannot be moved out.
    let r = put(
        server,
        P1_WRITE,
        "/Observation/o2",
        observation("o2", "Patient/p1"),
    )
    .await;
    assert_forbidden(&r, "update other patient's resource");
    let r = put(
        server,
        P1_WRITE,
        "/Observation/o1",
        observation("o1", "Patient/p2"),
    )
    .await;
    assert_forbidden(&r, "move resource out");
    let r = put(
        server,
        P1_WRITE,
        "/Observation/o1",
        observation("o1", "Patient/p1"),
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    // Update-as-create of a new id inside the compartment is fine.
    let r = put(
        server,
        P1_WRITE,
        "/Observation/o9",
        observation("o9", "Patient/p1"),
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::CREATED, "{}", r.text());
    // The Patient itself: own record yes, the other no.
    let r = put(
        server,
        P1_WRITE,
        "/Patient/p1",
        json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Uno"}]}),
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let r = put(
        server,
        P1_WRITE,
        "/Patient/p2",
        json!({"resourceType": "Patient", "id": "p2", "name": [{"family": "Dos"}]}),
    )
    .await;
    assert_forbidden(&r, "update other patient");

    // Patch: not the other patient's, and not out of the compartment.
    let patch = |path: &str, ops: Value| {
        server
            .patch(path)
            .add_header(AUTHORIZATION, bearer(P1_WRITE))
            .content_type("application/json-patch+json")
            .bytes(serde_json::to_vec(&ops).unwrap().into())
    };
    let r = patch(
        "/Observation/o2",
        json!([{"op": "replace", "path": "/status", "value": "amended"}]),
    )
    .await;
    assert_forbidden(&r, "patch other patient's resource");
    let r = patch(
        "/Observation/o1",
        json!([{"op": "replace", "path": "/subject/reference", "value": "Patient/p2"}]),
    )
    .await;
    assert_forbidden(&r, "patch resource out");
    let r = patch(
        "/Observation/o1",
        json!([{"op": "replace", "path": "/status", "value": "amended"}]),
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());

    // Delete.
    let r = server
        .delete("/Observation/o2")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .await;
    assert_forbidden(&r, "delete other patient's resource");
    let r = server
        .delete("/Observation/o3")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .await;
    assert_eq!(r.status_code(), StatusCode::NO_CONTENT, "{}", r.text());

    // Conditional writes are refused outright.
    let r = put(
        server,
        P1_WRITE,
        "/Observation?subject=Patient/p1",
        observation("", "Patient/p1"),
    )
    .await;
    assert_forbidden(&r, "conditional update");
    let r = server
        .delete("/Observation?subject=Patient/p1")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .await;
    assert_forbidden(&r, "conditional delete");

    // Read-only patient scope: still 403 for a write, as before (plain scope
    // denial, not the compartment).
    let r = put(
        server,
        P1_READ,
        "/Observation/o1",
        observation("o1", "Patient/p1"),
    )
    .await;
    assert_forbidden(&r, "read-only scope");

    // Nothing above changed the other patient's data.
    let r = get(server, SYSTEM, "/Observation/o2").await;
    assert_eq!(r.status_code(), StatusCode::OK);
    assert_eq!(r.json::<Value>()["subject"]["reference"], "Patient/p2");
    assert_eq!(r.json::<Value>()["status"], "final");
}

// --- Bundles -----------------------------------------------------------------

pub async fn bundles_confine_reads_and_refuse_writes(server: &TestServer) {
    let batch = json!({
        "resourceType": "Bundle", "type": "batch",
        "entry": [
            {"request": {"method": "GET", "url": "Observation?status=final"}},
            {"request": {"method": "GET", "url": "Observation/o1"}},
            {"request": {"method": "GET", "url": "Observation/o2"}},
            {"request": {"method": "POST", "url": "Observation"}, "resource": observation("", "Patient/p1")},
            {"request": {"method": "DELETE", "url": "Observation/o1"}},
        ]
    });
    let r = server
        .post("/")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .json(&batch)
        .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    let entries = bundle["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 5, "{bundle}");
    assert!(
        entries[0]["response"]["status"]
            .as_str()
            .unwrap()
            .starts_with("200"),
        "{bundle}"
    );
    assert_eq!(ids(&entries[0]["resource"]), ["o1", "o3"], "{bundle}");
    assert!(
        entries[1]["response"]["status"]
            .as_str()
            .unwrap()
            .starts_with("200"),
        "{bundle}"
    );
    assert!(
        entries[2]["response"]["status"]
            .as_str()
            .unwrap()
            .starts_with("403"),
        "{bundle}"
    );
    assert!(
        entries[3]["response"]["status"]
            .as_str()
            .unwrap()
            .starts_with("403"),
        "{bundle}"
    );
    assert!(
        entries[4]["response"]["status"]
            .as_str()
            .unwrap()
            .starts_with("403"),
        "{bundle}"
    );

    // A transaction with a write under the confined grant is refused whole.
    let transaction = json!({
        "resourceType": "Bundle", "type": "transaction",
        "entry": [
            {"request": {"method": "GET", "url": "Observation?status=final"}},
            {"request": {"method": "POST", "url": "Observation"}, "resource": observation("", "Patient/p1")},
        ]
    });
    let r = server
        .post("/")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .json(&transaction)
        .await;
    assert_forbidden(&r, "transaction with a write");
    let r = get(server, SYSTEM, "/Observation").await;
    assert_eq!(ids(&r.json()), ["o1", "o2", "o3"], "nothing was written");

    // A transaction of searches only is confined.
    let searches = json!({
        "resourceType": "Bundle", "type": "transaction",
        "entry": [{"request": {"method": "GET", "url": "Observation?status=final"}}]
    });
    let r = server
        .post("/")
        .add_header(AUTHORIZATION, bearer(P1_WRITE))
        .json(&searches)
        .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    assert_eq!(
        ids(&bundle["entry"][0]["resource"]),
        ["o1", "o3"],
        "{bundle}"
    );
}

/// POSTs `bundle` to the base as `token`.
async fn post_bundle(server: &TestServer, token: &str, bundle: &Value) -> axum_test::TestResponse {
    server
        .post("/")
        .add_header(AUTHORIZATION, bearer(token))
        .json(bundle)
        .await
}

/// A bundle of `GET` entries, one per URL.
fn get_entries(kind: &str, urls: &[&str]) -> Value {
    json!({
        "resourceType": "Bundle", "type": kind,
        "entry": urls
            .iter()
            .map(|url| json!({"request": {"method": "GET", "url": url}}))
            .collect::<Vec<_>>()
    })
}

/// The numeric status of a response entry (`"403 Forbidden"` is `403`).
fn entry_status(entry: &Value) -> u16 {
    entry["response"]["status"]
        .as_str()
        .and_then(|status| status.split(' ').next())
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("entry without a status: {entry}"))
}

/// A vread or history `GET` entry is judged like its direct request (#2380):
/// the launch patient's versions and history are readable, another patient's
/// are refused, and type and system history, which cannot be confined, are
/// refused. A transaction confines vread and instance history entries like
/// searches, and refuses the rest whole.
pub async fn bundle_history_entries_are_confined_like_the_direct_requests(server: &TestServer) {
    let paths = [
        "Observation/o1/_history/1",
        "Observation/o2/_history/1",
        "Observation/o1/_history",
        "Observation/o2/_history",
        "Observation/_history",
        "_history",
    ];
    let expected = [200, 403, 200, 403, 403, 403];

    let r = post_bundle(server, P1_READ, &get_entries("batch", &paths)).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    let entries = bundle["entry"].as_array().unwrap();
    assert_eq!(entries.len(), paths.len(), "{bundle}");

    for ((path, entry), expected) in paths.iter().zip(entries).zip(expected) {
        assert_eq!(entry_status(entry), expected, "{path}: {entry}");
        // The entry says what the direct request says.
        let direct = get(server, P1_READ, &format!("/{path}")).await;
        assert_eq!(
            direct.status_code().as_u16(),
            expected,
            "direct {path}: {}",
            direct.text()
        );
        if expected == 403 {
            assert_eq!(
                entry["response"]["outcome"]["issue"][0]["code"], "forbidden",
                "{path}: {entry}"
            );
        }
    }

    // The launch patient's version is the version asked for.
    assert_eq!(entries[0]["resource"]["id"], "o1", "{bundle}");
    // The instance history is a history Bundle, and only o1's.
    let history = &entries[2]["resource"];
    assert_eq!(history["type"], "history", "{bundle}");
    let versions = history["entry"].as_array().unwrap();
    assert!(!versions.is_empty(), "{bundle}");
    assert!(
        versions.iter().all(|e| e["resource"]["id"] == "o1"),
        "{bundle}"
    );

    // A transaction confines vread and instance history entries like searches.
    let r = post_bundle(
        server,
        P1_READ,
        &get_entries(
            "transaction",
            &["Observation/o1/_history/1", "Observation/o1/_history"],
        ),
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let bundle: Value = r.json();
    for entry in bundle["entry"].as_array().unwrap() {
        assert_eq!(entry_status(entry), 200, "{bundle}");
    }
    assert_eq!(
        bundle["entry"][1]["resource"]["type"], "history",
        "{bundle}"
    );

    // ...and refuses what cannot be confined, whole.
    let r = post_bundle(
        server,
        P1_READ,
        &get_entries("transaction", &["Observation/_history"]),
    )
    .await;
    assert_forbidden(&r, "transaction with a type history entry");
}

/// Under a token that confines some types and not others (`MIXED`), every GET
/// entry of a transaction is judged by its own scope, as the same entry in a
/// batch and the direct request are (#2380). One entry's confinement used to
/// leak into every GET that runs after the commit: the unconfined history and
/// vread entries answered 403 and the unconfined search was filtered.
pub async fn transaction_get_entries_are_confined_by_their_own_scope(server: &TestServer) {
    let urls = [
        // `patient/*.rs`: confined to p1's compartment.
        "Patient/p1/_history",
        "Patient?",
        // `user/Observation.rs`: unconfined, p2's Observation included.
        "Observation/_history",
        "Observation/o2/_history/1",
        "Observation?",
    ];
    let direct = [
        "/Patient/p1/_history",
        "/Patient",
        "/Observation/_history",
        "/Observation/o2/_history/1",
        "/Observation",
    ];

    let batch: Value = post_bundle(server, MIXED, &get_entries("batch", &urls))
        .await
        .json();
    let r = post_bundle(server, MIXED, &get_entries("transaction", &urls)).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let transaction: Value = r.json();

    let batch_entries = batch["entry"].as_array().unwrap();
    let transaction_entries = transaction["entry"].as_array().unwrap();
    assert_eq!(batch_entries.len(), urls.len(), "{batch}");
    assert_eq!(transaction_entries.len(), urls.len(), "{transaction}");

    for (index, url) in urls.iter().enumerate() {
        let in_batch = &batch_entries[index];
        let in_transaction = &transaction_entries[index];
        let on_its_own = get(server, MIXED, direct[index]).await;
        assert_eq!(on_its_own.status_code(), StatusCode::OK, "direct {url}");
        assert_eq!(entry_status(in_batch), 200, "batch {url}: {in_batch}");
        assert_eq!(
            entry_status(in_transaction),
            200,
            "transaction {url}: {in_transaction}"
        );
        // The same entry answers the same in both Bundles and on its own.
        let on_its_own = on_its_own.json::<Value>();
        let from_batch = ids(&in_batch["resource"]);
        assert_eq!(
            ids(&in_transaction["resource"]),
            from_batch,
            "transaction {url}"
        );
        if url.contains("_history/") {
            // A vread answers the version itself, not a Bundle.
            assert_eq!(in_transaction["resource"]["id"], on_its_own["id"], "{url}");
        } else {
            assert_eq!(ids(&on_its_own), from_batch, "direct {url}");
        }
    }

    let answered = |index: usize| ids(&transaction_entries[index]["resource"]);
    // The confined entries stay confined to p1.
    assert_eq!(answered(0), ["p1"], "{transaction}");
    assert_eq!(answered(1), ["p1"], "{transaction}");
    // The unconfined ones see p2's Observation.
    assert!(
        answered(2).contains(&"o2".to_string()),
        "type history: {transaction}"
    );
    assert_eq!(
        transaction_entries[3]["resource"]["id"], "o2",
        "{transaction}"
    );
    assert_eq!(answered(4), ["o1", "o2", "o3"], "{transaction}");
}

// --- Grants ------------------------------------------------------------------

pub async fn a_patient_scope_without_a_usable_launch_patient_is_refused_everywhere(
    server: &TestServer,
) {
    for token in [NO_CONTEXT, BAD_CONTEXT] {
        for path in [
            "/Patient",
            "/Patient/p1",
            "/Observation",
            "/Observation/o1",
            "/Patient/p1/$everything",
        ] {
            assert_forbidden(&get(server, token, path).await, &format!("{token} {path}"));
        }
    }
}

pub async fn a_wider_context_scope_is_not_confined_but_the_patient_scope_still_is(
    server: &TestServer,
) {
    // user/Observation.rs: both patients' observations.
    let r = get(server, MIXED, "/Observation").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_eq!(ids(&r.json()), ["o1", "o2", "o3"]);
    let r = get(server, MIXED, "/Observation/o2").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    // patient/*.rs for everything else: confined to p1.
    let r = get(server, MIXED, "/Patient").await;
    assert_eq!(ids(&r.json()), ["p1"]);
    assert_forbidden(&get(server, MIXED, "/Patient/p2").await, "other patient");
    assert_forbidden(
        &get(server, MIXED, "/Encounter/e2").await,
        "other patient's encounter",
    );
}

pub async fn unrestricted_callers_are_unchanged(server: &TestServer) {
    let r = get(server, SYSTEM, "/Patient").await;
    assert_eq!(ids(&r.json()), ["p1", "p2"]);
    let r = get(server, SYSTEM, "/Observation/o2").await;
    assert_eq!(r.status_code(), StatusCode::OK);
    let r = get(server, SYSTEM, "/Observation/_history").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let r = get(server, SYSTEM, "/Patient/p2/Observation").await;
    assert_eq!(ids(&r.json()), ["o2"]);
}

// --- Bulk export -------------------------------------------------------------

pub async fn patient_export_is_pinned_to_the_launch_patient(server: &TestServer) {
    // System and Group level cannot be confined.
    assert_forbidden(&get(server, P1_READ, "/$export").await, "system export");
    assert_forbidden(
        &get(server, P1_READ, "/Group/g1/$export").await,
        "group export",
    );
    // Patient level with a `patient` parameter naming someone else.
    let r = server
        .post("/Patient/$export")
        .add_header(AUTHORIZATION, bearer(P1_READ))
        .add_header(
            HeaderName::from_static("prefer"),
            HeaderValue::from_static("respond-async"),
        )
        .json(&json!({"resourceType": "Parameters", "parameter": [
            {"name": "patient", "valueReference": {"reference": "Patient/p2"}}
        ]}))
        .await;
    assert_forbidden(&r, "export of another patient");
    // Patient level for the launch patient is accepted.
    let r = server
        .get("/Patient/$export?_type=Observation")
        .add_header(AUTHORIZATION, bearer(P1_READ))
        .add_header(
            HeaderName::from_static("prefer"),
            HeaderValue::from_static("respond-async"),
        )
        .await;
    assert_eq!(r.status_code(), StatusCode::ACCEPTED, "{}", r.text());
    // A type outside the compartment cannot be exported under the grant.
    let r = server
        .get("/Patient/$export?_type=Practitioner")
        .add_header(AUTHORIZATION, bearer(P1_READ))
        .add_header(
            HeaderName::from_static("prefer"),
            HeaderValue::from_static("respond-async"),
        )
        .await;
    assert_forbidden(&r, "export of a non-compartment type");
}

// --- Suite -------------------------------------------------------------------

// --- `_contained` searches (GHSA-hjqv-wmqg-j54h) ------------------------------
//
// With `_containedType=container` (the default) a `_contained` search returns
// the resources that *contain* a match, and those can be of any type and
// belong to any patient. Each one is judged against the token, as an included
// resource is: its type must be one the token may search, and under a
// `patient/` scope it must be in the launch patient's compartment.

/// A contained Observation about `patient`, matched by `code=inner`.
fn inner_observation(patient: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "id": "c1",
        "status": "final",
        "code": {"coding": [{"system": "http://example.org/codes", "code": "inner"}]},
        "subject": {"reference": format!("Patient/{patient}")}
    })
}

/// Four containers, each holding one contained Observation about `p1`:
/// `Observation/own-observation` and `DiagnosticReport/own-report` are
/// `p1`'s, `Observation/other-observation` and
/// `DiagnosticReport/other-report` are `p2`'s.
async fn seed_containers(server: &TestServer) {
    for (id, patient) in [("own-observation", "p1"), ("other-observation", "p2")] {
        let body = json!({
            "resourceType": "Observation",
            "id": id,
            "status": "final",
            "code": {"coding": [{"system": "http://example.org/codes", "code": "outer"}]},
            "subject": {"reference": format!("Patient/{patient}")},
            "contained": [inner_observation("p1")],
            "hasMember": [{"reference": "#c1"}]
        });
        let response = put(server, SYSTEM, &format!("/Observation/{id}"), body).await;
        assert!(
            response.status_code().is_success(),
            "seed {id}: {}",
            response.text()
        );
    }
    for (id, patient) in [("own-report", "p1"), ("other-report", "p2")] {
        let body = json!({
            "resourceType": "DiagnosticReport",
            "id": id,
            "status": "final",
            "code": {"text": "panel"},
            "subject": {"reference": format!("Patient/{patient}")},
            "contained": [inner_observation("p1")],
            "result": [{"reference": "#c1"}]
        });
        let response = put(server, SYSTEM, &format!("/DiagnosticReport/{id}"), body).await;
        assert!(
            response.status_code().is_success(),
            "seed {id}: {}",
            response.text()
        );
    }
}

const ALL_CONTAINERS: [&str; 4] = [
    "DiagnosticReport/other-report",
    "DiagnosticReport/own-report",
    "Observation/other-observation",
    "Observation/own-observation",
];

/// The `Type/id` of every entry of a `200` search, sorted.
async fn found(server: &TestServer, token: &str, path: &str) -> Vec<String> {
    let body = searched(server, token, path).await;
    let mut found: Vec<String> = body["entry"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|e| {
                    format!(
                        "{}/{}",
                        e["resource"]["resourceType"].as_str().unwrap_or("?"),
                        e["resource"]["id"].as_str().unwrap_or("?")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

async fn searched(server: &TestServer, token: &str, path: &str) -> Value {
    let response = get(server, token, path).await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{token} {path}: {}",
        response.text()
    );
    response.json()
}

pub async fn contained_search_returns_every_container_to_an_unrestricted_caller(
    server: &TestServer,
) {
    seed_containers(server).await;
    for path in [
        "/Observation?_contained=true&code=inner",
        "/Observation?_contained=true&_containedType=container&code=inner",
    ] {
        assert_eq!(found(server, SYSTEM, path).await, ALL_CONTAINERS, "{path}");
    }
    let body = searched(
        server,
        SYSTEM,
        "/Observation?_contained=true&code=inner&_total=accurate",
    )
    .await;
    assert_eq!(body["total"], 4, "{body}");
}

pub async fn contained_search_withholds_containers_of_types_the_token_may_not_search(
    server: &TestServer,
) {
    seed_containers(server).await;
    for token in [OBSERVATION_ONLY, OBSERVATION_REPORT_READ] {
        for path in [
            "/Observation?_contained=true&code=inner",
            "/Observation?_contained=true&_containedType=container&code=inner",
            "/Observation?_contained=both&code=inner",
            // A compartment search is judged the same way.
            "/Patient/p1/Observation?_contained=true&code=inner",
        ] {
            assert_eq!(
                found(server, token, path).await,
                [
                    "Observation/other-observation",
                    "Observation/own-observation"
                ],
                "{token} {path}"
            );
        }
    }
    assert_eq!(
        found(
            server,
            OBSERVATION_REPORT,
            "/Observation?_contained=true&code=inner"
        )
        .await,
        ALL_CONTAINERS
    );
}

/// The backend's total counts every container, the withheld ones too.
pub async fn contained_search_gives_no_total_when_containers_can_be_withheld(server: &TestServer) {
    seed_containers(server).await;
    for token in [OBSERVATION_ONLY, P1_READ] {
        for path in [
            "/Observation?_contained=true&code=inner&_total=accurate",
            "/Observation?_contained=true&code=inner&_summary=count",
        ] {
            let body = searched(server, token, path).await;
            assert!(body.get("total").is_none(), "{token} {path}: {body}");
        }
    }
    // The contained resources themselves are of the searched type.
    let body = searched(
        server,
        OBSERVATION_ONLY,
        "/Observation?_contained=true&_containedType=contained&code=inner&_total=accurate",
    )
    .await;
    assert_eq!(body["total"], 4, "{body}");
}

pub async fn contained_search_confines_containers_to_the_launch_patient(server: &TestServer) {
    seed_containers(server).await;
    for path in [
        "/Observation?_contained=true&code=inner",
        "/Patient/p1/Observation?_contained=true&code=inner",
    ] {
        assert_eq!(
            found(server, P1_OBSERVATION, path).await,
            ["Observation/own-observation"],
            "{path}"
        );
        assert_eq!(
            found(server, P1_READ, path).await,
            ["DiagnosticReport/own-report", "Observation/own-observation"],
            "{path}"
        );
    }
    // The searched type is granted by a `user/` scope, the container type
    // only by a `patient/` scope: each container is judged by its own type's
    // grant.
    assert_eq!(
        found(server, MIXED, "/Observation?_contained=true&code=inner").await,
        [
            "DiagnosticReport/own-report",
            "Observation/other-observation",
            "Observation/own-observation"
        ]
    );
    // Every member type is searched; each returns its containers.
    let mut all_types = found(server, P1_READ, "/Patient/p1/*?_contained=true&code=inner").await;
    all_types.dedup();
    assert_eq!(
        all_types,
        ["DiagnosticReport/own-report", "Observation/own-observation"]
    );
}

/// Under `_contained`, `_id` names a contained resource by its local id, so
/// pinning a Patient search to the launch patient's id would select whichever
/// contained Patient happens to carry it.
pub async fn contained_patients_are_not_searchable_under_a_patient_scope(server: &TestServer) {
    let response = put(
        server,
        SYSTEM,
        "/Observation/holds-a-patient",
        json!({
            "resourceType": "Observation",
            "id": "holds-a-patient",
            "status": "final",
            "code": {"text": "x"},
            "subject": {"reference": "#p1"},
            "contained": [{"resourceType": "Patient", "id": "p1", "name": [{"family": "Other"}]}]
        }),
    )
    .await;
    assert!(response.status_code().is_success(), "{}", response.text());
    for path in [
        "/Patient?_contained=true",
        "/Patient?_contained=true&_containedType=contained",
        "/Patient?_contained=both&_containedType=contained",
        "/Patient/p1/Patient?_contained=true&_containedType=contained",
    ] {
        assert_forbidden(&get(server, P1_READ, path).await, path);
    }
    assert_eq!(found(server, P1_READ, "/Patient").await, ["Patient/p1"]);
}

/// Expands one `#[tokio::test]` per scenario. `$factory` is an
/// `async fn(&str) -> Option<TestServer>` taking the scenario name (for a
/// per-test tenant or database); `None` skips the scenario (no Docker).
#[macro_export]
macro_rules! patient_scope_suite {
    ($factory:path) => {
        $crate::patient_scope_suite!(@each $factory; the_issue_repro_is_closed, the_launch_patient_and_its_resources_are_readable, other_patients_resources_are_refused_on_every_read_path, deleted_resources_are_refused_on_every_read_path, deleted_resources_are_refused_on_patch_update_and_history, searches_are_filtered_to_the_compartment_whatever_the_client_asks, includes_outside_the_compartment_are_dropped, included_types_outside_the_scopes_are_dropped, the_omitted_types_outcome_does_not_depend_on_the_data, compartment_search_includes_outside_the_compartment_are_dropped, compartment_search_does_not_return_linked_patients, chained_and_has_hops_are_judged_like_direct_searches, types_outside_the_patient_compartment_are_not_reachable, compartment_paths_are_the_launch_patients_only, endpoints_that_cannot_be_confined_are_refused, writes_stay_inside_the_compartment, bundles_confine_reads_and_refuse_writes, bundle_history_entries_are_confined_like_the_direct_requests, transaction_get_entries_are_confined_by_their_own_scope, a_patient_scope_without_a_usable_launch_patient_is_refused_everywhere, a_wider_context_scope_is_not_confined_but_the_patient_scope_still_is, unrestricted_callers_are_unchanged, patient_export_is_pinned_to_the_launch_patient, contained_search_returns_every_container_to_an_unrestricted_caller, contained_search_withholds_containers_of_types_the_token_may_not_search, contained_search_gives_no_total_when_containers_can_be_withheld, contained_search_confines_containers_to_the_launch_patient, contained_patients_are_not_searchable_under_a_patient_scope);
    };
    (@each $factory:path; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                // First, so backend initialization is captured as well, and
                // dropped last, so a failed assertion prints the server log.
                let _server_log = $crate::patient_scope::ServerLog::capture(stringify!($name));
                let Some(server) = $factory(stringify!($name)).await else {
                    eprintln!(concat!("Skipping ", stringify!($name), " (requires Docker)"));
                    return;
                };
                $crate::patient_scope::seed(&server).await;
                $crate::patient_scope::$name(&server).await;
            }
        )*
    };
}
