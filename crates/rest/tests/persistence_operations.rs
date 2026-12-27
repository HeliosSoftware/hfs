//! End-to-end tests for `$purge` and `$reindex`, and for the `AuditEvent`s the
//! persistence-layer operations emit (issue #168).
//!
//! These drive the real REST stack — routing, the auth middleware's scope
//! classification, the handlers, and a real SQLite backend — rather than calling
//! the handlers directly, because several of the bugs being guarded against here
//! live in the routing and middleware layers, not in the handler bodies.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum_test::TestServer;
use chrono::Utc;
use helios_audit::AuditSink;
use helios_auth::Principal;
use helios_auth::scope::ScopeSet;
use helios_fhir::FhirVersion;
use helios_fhir::r4::{AuditEvent, AuditEventEntityDetailValue};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::{
    HistoryParams, InstanceHistoryProvider, PurgableStorage, ResourceStorage,
};
use helios_persistence::error::{ResourceError, StorageError};
use helios_persistence::search::ReindexOperation;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Test-only audit sink
//
// Deliberately defined here, in test code, rather than shipped as a sink in the
// production `helios-audit` crate. A test double is not a product feature, and a
// cargo-feature-gated one would be compiled into the release binary by CI's
// `--all-features --release` build.
// ---------------------------------------------------------------------------

/// Retains every recorded [`AuditEvent`] so tests can assert on them.
#[derive(Clone, Default)]
struct CollectorSink {
    events: Arc<Mutex<Vec<AuditEvent>>>,
}

impl CollectorSink {
    fn new() -> Self {
        Self::default()
    }

    fn events(&self) -> Vec<AuditEvent> {
        self.events.lock().expect("collector poisoned").clone()
    }

    /// Every event carrying the given `audit-operation` detail.
    fn by_operation(&self, operation: &str) -> Vec<AuditEvent> {
        self.events()
            .into_iter()
            .filter(|e| detail_map(e).get("audit-operation").map(String::as_str) == Some(operation))
            .collect()
    }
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

/// Flattens an event's `entity[].detail[]` string values into a lookup map.
fn detail_map(event: &AuditEvent) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entity in event.entity.as_ref().into_iter().flatten() {
        for detail in entity.detail.as_ref().into_iter().flatten() {
            let Some(key) = detail.r#type.value.clone() else {
                continue;
            };
            if let Some(AuditEventEntityDetailValue::String(s)) = &detail.value {
                map.insert(key, s.value.clone().unwrap_or_default());
            }
        }
    }
    map
}

/// Pulls one named value out of a `Parameters` body.
fn param_string(body: &Value, name: &str, value_key: &str) -> Option<String> {
    body["parameter"]
        .as_array()?
        .iter()
        .find(|p| p["name"] == name)?
        .get(value_key)?
        .as_str()
        .map(str::to_string)
}

fn outcome_of(event: &AuditEvent) -> Option<String> {
    event
        .outcome
        .as_ref()
        .and_then(|o| o.value.as_ref())
        .cloned()
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn tenant() -> TenantContext {
    TenantContext::new(
        TenantId::new("test-tenant"),
        TenantPermissions::full_access(),
    )
}

/// An in-memory backend with the *full* search-parameter registry loaded.
///
/// `data_dir` must be set explicitly. It defaults to `./data`, resolved against
/// the *cwd* — `crates/rest/` under `cargo test -p helios-rest`, where no such
/// directory exists. The registry would then hold only the 5 embedded params
/// (`_id`, `_lastUpdated`, `_tag`, `_profile`, `_security`), so `?name=` would
/// match nothing and the reindex test below would pass without ever having
/// indexed, un-indexed, or re-indexed anything observable.
fn test_backend() -> Arc<SqliteBackend> {
    let config = SqliteBackendConfig {
        data_dir: Some(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../data")
                .canonicalize()
                .expect("repo data dir"),
        ),
        ..Default::default()
    };
    let backend = SqliteBackend::with_config(":memory:", config).expect("in-memory SQLite");
    backend.init_schema().expect("init schema");
    Arc::new(backend)
}

/// Builds a server with `$purge` and `$reindex` wired, plus a capturing sink.
///
/// Auth is not configured here, so there is no `Principal` and the scope checks
/// pass — the same behavior as any other endpoint with auth disabled. Scope
/// enforcement is covered separately by [`server_with_principal`].
fn server_with_ops() -> (TestServer, Arc<SqliteBackend>, CollectorSink) {
    let backend = test_backend();
    let sink = CollectorSink::new();
    let config = ServerConfig {
        base_url: "http://localhost:8080".to_string(),
        ..ServerConfig::for_testing()
    };

    // `.with_audit` mirrors what `hfs`'s `wire_reindex` does at start-up. The
    // reindex driver emits its own lifecycle events from the background job, so
    // it needs the sink directly — unlike purge, which the handler audits.
    let reindex = Arc::new(
        ReindexOperation::new(backend.clone(), backend.tenant_registries().clone())
            .with_audit(Arc::new(sink.clone()) as Arc<dyn AuditSink>, "Device/hfs"),
    );

    let state = helios_rest::AppState::with_auth_and_audit(
        backend.clone(),
        config,
        helios_auth::AuthConfig::default(),
        None,
        Some(Arc::new(sink.clone()) as Arc<dyn AuditSink>),
        "Device/hfs",
    )
    .with_purge(backend.clone() as Arc<dyn PurgableStorage>)
    .with_reindex(reindex);

    let app = helios_rest::routing::fhir_routes::create_routes(state);
    let server = TestServer::new(app).expect("create test server");
    (server, backend, sink)
}

/// Builds the same server, but with every request carrying an authenticated
/// `Principal` holding exactly `scopes`.
///
/// This is what proves the authorization chain end to end. The auth middleware
/// deliberately declines to classify `$purge` / `$reindex` (it would otherwise
/// read `POST /Patient/$purge` as a *Create* on Patient and grant it to anyone
/// with `Patient.c`), so the handler's own scope check is the *only* thing
/// standing between a token and irreversible deletion. A handler that forgot to
/// look the principal up in the request extensions would silently authorize
/// everyone, and every unit test of `check_purge_scope` would still pass.
fn server_with_principal(scopes: &str) -> (TestServer, Arc<SqliteBackend>) {
    let backend = test_backend();

    let reindex = Arc::new(ReindexOperation::new(
        backend.clone(),
        backend.tenant_registries().clone(),
    ));
    let state = helios_rest::AppState::new(
        backend.clone(),
        ServerConfig {
            base_url: "http://localhost:8080".to_string(),
            ..ServerConfig::for_testing()
        },
    )
    .with_purge(backend.clone() as Arc<dyn PurgableStorage>)
    .with_reindex(reindex);

    let principal = Principal {
        subject: "client-1".to_string(),
        issuer: "https://idp.example.com".to_string(),
        tenant_id: Some("test-tenant".to_string()),
        scopes: ScopeSet::parse(scopes),
        jti: None,
        expires_at: Utc::now() + chrono::Duration::hours(1),
        custom_claims: serde_json::Map::new(),
        ..Default::default()
    };

    let app = helios_rest::routing::fhir_routes::create_routes(state).layer(
        axum::middleware::from_fn(move |mut request: axum::extract::Request, next: Next| {
            let principal = principal.clone();
            async move {
                request.extensions_mut().insert(principal);
                next.run(request).await
            }
        }),
    );

    (
        TestServer::new(app).expect("create test server"),
        backend.clone(),
    )
}

/// Number of matches for a search on an *indexed* field, so it goes to zero
/// when the search index is dropped.
///
/// Counts `Bundle.entry` rather than reading `Bundle.total`: `total` is only
/// populated when the caller asks for it (`_total`), and absent otherwise —
/// which would read as "no matches" for every search and make this helper
/// useless as an assertion.
async fn search_matches(server: &TestServer) -> usize {
    let response = server.get("/Patient?name=Purgeable").await;
    response.assert_status_ok();
    response.json::<Value>()["entry"]
        .as_array()
        .map_or(0, Vec::len)
}

async fn seed(backend: &SqliteBackend, id: &str) {
    backend
        .create(
            &tenant(),
            "Patient",
            json!({"resourceType": "Patient", "id": id, "name": [{"family": "Purgeable"}]}),
            FhirVersion::default(),
        )
        .await
        .expect("seed patient");
}

// ---------------------------------------------------------------------------
// $purge
// ---------------------------------------------------------------------------

/// A soft `DELETE` tombstones the resource — it stays in storage and reads as
/// `Gone` (410). `$purge` removes the bytes, so the read becomes an ordinary
/// miss. That difference is the entire reason the operation exists.
#[tokio::test]
async fn test_purge_removes_the_resource_and_its_history() {
    let (server, backend, _sink) = server_with_ops();
    seed(&backend, "p1").await;

    server.delete("/Patient/p1").await;
    assert!(
        matches!(
            backend.read(&tenant(), "Patient", "p1").await,
            Err(StorageError::Resource(ResourceError::Gone { .. }))
        ),
        "a soft DELETE must keep the resource as a tombstone, reading as Gone"
    );

    // The tombstone is still in history, so a vread of v1 still resolves.
    let history_before = backend
        .history_instance(&tenant(), "Patient", "p1", &HistoryParams::default())
        .await
        .expect("history before purge");
    assert!(
        !history_before.items.is_empty(),
        "a soft-deleted resource keeps its history"
    );

    server
        .delete("/Patient/p1/$purge")
        .await
        .assert_status(StatusCode::OK);

    assert!(
        matches!(
            backend.read(&tenant(), "Patient", "p1").await,
            Ok(None) | Err(StorageError::Resource(ResourceError::NotFound { .. }))
        ),
        "$purge must remove the resource entirely, not tombstone it"
    );

    let history_after = backend
        .history_instance(&tenant(), "Patient", "p1", &HistoryParams::default())
        .await
        .map(|h| h.items.len())
        .unwrap_or(0);
    assert_eq!(
        history_after, 0,
        "$purge must remove the history too — a purged resource that is still \
         readable via _history has not been erased"
    );
}

/// The purge route must not be shadowed by `/{resource_type}/{id}`, which would
/// route `DELETE /Patient/p1/$purge` as a delete of a resource whose id is
/// literally "$purge".
#[tokio::test]
async fn test_purge_of_missing_resource_is_404_not_a_stray_route() {
    let (server, _backend, _sink) = server_with_ops();
    let response = server.delete("/Patient/does-not-exist/$purge").await;
    response.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_purge_type_removes_every_resource_of_that_type() {
    let (server, backend, _sink) = server_with_ops();
    seed(&backend, "p1").await;
    seed(&backend, "p2").await;
    seed(&backend, "p3").await;

    let response = server.post("/Patient/$purge").await;
    response.assert_status(StatusCode::OK);

    let remaining = backend
        .count(&tenant(), Some("Patient"))
        .await
        .expect("count after purge_all");
    assert_eq!(remaining, 0, "$purge on a type must purge every resource");
}

/// No scope grants the erasure of the audit trail. A caller who can purge
/// `AuditEvent` can erase the record of everything else they did.
#[tokio::test]
async fn test_purge_of_audit_event_is_refused() {
    let (server, _backend, _sink) = server_with_ops();

    server
        .delete("/AuditEvent/any/$purge")
        .await
        .assert_status(StatusCode::FORBIDDEN);
    server
        .post("/AuditEvent/$purge")
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

/// The purge must be auditable, with the `D` action code and a count.
#[tokio::test]
async fn test_purge_emits_an_audit_event() {
    let (server, backend, sink) = server_with_ops();
    seed(&backend, "p1").await;

    server
        .delete("/Patient/p1/$purge")
        .await
        .assert_status(StatusCode::OK);

    let purges = sink.by_operation("purge");
    assert_eq!(purges.len(), 1, "exactly one purge event");

    let event = &purges[0];
    assert_eq!(
        event.action.as_ref().and_then(|a| a.value.as_deref()),
        Some("D"),
        "a purge is a Delete, and BALP consumers filter on that code"
    );
    assert_eq!(outcome_of(event).as_deref(), Some("0"));
    assert_eq!(
        detail_map(event).get("count").map(String::as_str),
        Some("1")
    );
}

// ---------------------------------------------------------------------------
// $reindex
// ---------------------------------------------------------------------------

/// The whole point of `$reindex`: after the search index is dropped, search
/// stops working, and reindexing brings it back.
#[tokio::test]
async fn test_reindex_rebuilds_the_search_index() {
    use helios_persistence::search::ReindexTarget;

    let (server, backend, sink) = server_with_ops();
    seed(&backend, "p1").await;

    // Guard against a vacuous pass: if `name` were not a registered search
    // parameter, every search below would return 0 and the test would "prove"
    // the rebuild worked by never observing anything at all.
    assert_eq!(
        search_matches(&server).await,
        1,
        "search must work before the index is dropped"
    );

    // Drop the index out from under the resource.
    backend
        .clear_search_index(&tenant())
        .await
        .expect("clear index");
    assert_eq!(
        search_matches(&server).await,
        0,
        "search must be broken once the index is gone"
    );

    let kickoff = server.post("/$reindex").await;
    kickoff.assert_status(StatusCode::ACCEPTED);
    let job_id = param_string(&kickoff.json::<Value>(), "jobId", "valueString").expect("job id");

    // The rebuild runs in the background, so poll rather than assuming.
    let mut final_status = String::new();
    let mut final_body = Value::Null;
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let status = server.get(&format!("/$reindex-status/{job_id}")).await;
        if status.status_code() != StatusCode::OK {
            continue;
        }
        let body = status.json::<Value>();
        let state = param_string(&body, "status", "valueCode").unwrap_or_default();
        if state == "completed" || state == "failed" || state == "cancelled" {
            final_status = state;
            final_body = body;
            break;
        }
    }
    assert_eq!(final_status, "completed", "reindex job did not complete");

    // A finished job reports when it started and completed, so its duration
    // can be read from the status alone.
    let instant = |name: &str| {
        let value = param_string(&final_body, name, "valueDateTime")
            .unwrap_or_else(|| panic!("{name} missing from a completed job's status"));
        chrono::DateTime::parse_from_rfc3339(&value)
            .unwrap_or_else(|e| panic!("{name} is not an RFC 3339 instant ({value}): {e}"))
    };
    assert!(instant("completedAt") >= instant("startedAt"));

    assert_eq!(
        search_matches(&server).await,
        1,
        "search must work again once the index is rebuilt"
    );

    // A start event and a terminal event, so an operator can see both that a
    // rebuild was requested and how it ended.
    let events = sink.by_operation("reindex");
    let phases: Vec<String> = events
        .iter()
        .filter_map(|e| detail_map(e).get("phase").cloned())
        .collect();
    assert!(
        phases.contains(&"start".to_string()),
        "expected a start event, got {phases:?}"
    );
    assert!(
        phases.contains(&"complete".to_string()),
        "expected a terminal complete event, got {phases:?}"
    );
}

// ---------------------------------------------------------------------------
// Authorization, end to end
// ---------------------------------------------------------------------------

/// Full CRUD on Patient — including delete — must not authorize a purge. A
/// token that may soft-delete a Patient must not thereby be able to destroy it
/// and its entire history irrecoverably.
#[tokio::test]
async fn test_purge_is_refused_without_the_purge_scope() {
    let (server, backend) = server_with_principal("system/Patient.cruds");
    seed(&backend, "p1").await;

    server
        .delete("/Patient/p1/$purge")
        .await
        .assert_status(StatusCode::FORBIDDEN);
    server
        .post("/Patient/$purge")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // And the refusal actually protected the data.
    assert!(
        backend
            .read(&tenant(), "Patient", "p1")
            .await
            .expect("read after refused purge")
            .is_some(),
        "a refused purge must leave the resource intact"
    );
}

#[tokio::test]
async fn test_purge_is_allowed_with_the_purge_scope() {
    let (server, backend) = server_with_principal("system/purge");
    seed(&backend, "p1").await;

    server
        .delete("/Patient/p1/$purge")
        .await
        .assert_status(StatusCode::OK);
}

/// Ordinary write scope must not authorize a full search-index rebuild.
#[tokio::test]
async fn test_reindex_is_refused_without_the_reindex_scope() {
    let (server, _backend) = server_with_principal("system/Patient.cruds");

    server
        .post("/$reindex")
        .await
        .assert_status(StatusCode::FORBIDDEN);
    server
        .post("/Patient/$reindex")
        .await
        .assert_status(StatusCode::FORBIDDEN);
    server
        .get("/$reindex-status/any")
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_reindex_is_allowed_with_the_reindex_scope() {
    let (server, _backend) = server_with_principal("system/reindex");

    server
        .post("/$reindex")
        .await
        .assert_status(StatusCode::ACCEPTED);
}

#[tokio::test]
async fn test_reindex_status_of_unknown_job_is_404() {
    let (server, _backend, _sink) = server_with_ops();
    server
        .get("/$reindex-status/no-such-job")
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

/// Builds a server with auth-style principals whose tenant comes from the
/// test-only `x-test-principal-tenant` header, all holding `system/reindex`.
fn server_with_per_request_principal_tenant() -> TestServer {
    let backend = test_backend();
    let reindex = Arc::new(ReindexOperation::new(
        backend.clone(),
        backend.tenant_registries().clone(),
    ));
    let state = helios_rest::AppState::new(
        backend.clone(),
        ServerConfig {
            base_url: "http://localhost:8080".to_string(),
            ..ServerConfig::for_testing()
        },
    )
    .with_reindex(reindex);

    let app =
        helios_rest::routing::fhir_routes::create_routes(state).layer(axum::middleware::from_fn(
            |mut request: axum::extract::Request, next: Next| async move {
                let tenant = request
                    .headers()
                    .get("x-test-principal-tenant")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                request.extensions_mut().insert(Principal {
                    subject: "client-1".to_string(),
                    issuer: "https://idp.example.com".to_string(),
                    tenant_id: tenant,
                    scopes: ScopeSet::parse("system/reindex"),
                    jti: None,
                    expires_at: Utc::now() + chrono::Duration::hours(1),
                    custom_claims: serde_json::Map::new(),
                    ..Default::default()
                });
                next.run(request).await
            },
        ));
    TestServer::new(app).expect("create test server")
}

/// A job is visible and cancellable only by its own tenant (#2281).
#[tokio::test]
async fn test_reindex_status_and_cancel_are_tenant_isolated() {
    let server = server_with_per_request_principal_tenant();
    const HEADER: &str = "x-test-principal-tenant";

    let kickoff = server
        .post("/$reindex")
        .add_header(HEADER, "tenant-a")
        .await;
    kickoff.assert_status(StatusCode::ACCEPTED);
    let job_id = param_string(&kickoff.json::<Value>(), "jobId", "valueString").expect("job id");
    let path = format!("/$reindex-status/{job_id}");

    let unknown = server
        .get("/$reindex-status/no-such-job")
        .add_header(HEADER, "tenant-b")
        .await;
    unknown.assert_status(StatusCode::NOT_FOUND);

    let other_get = server.get(&path).add_header(HEADER, "tenant-b").await;
    other_get.assert_status(StatusCode::NOT_FOUND);
    server
        .delete(&path)
        .add_header(HEADER, "tenant-b")
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // The other tenant's attempt neither revealed nor cancelled the job.
    let owner_get = server.get(&path).add_header(HEADER, "tenant-a").await;
    owner_get.assert_status(StatusCode::OK);
    let state = param_string(&owner_get.json::<Value>(), "status", "valueCode").unwrap_or_default();
    assert_ne!(state, "cancelled", "another tenant must not cancel the job");

    server
        .delete(&path)
        .add_header(HEADER, "tenant-a")
        .await
        .assert_status(StatusCode::ACCEPTED);
}

/// The type-scoped route must not be shadowed by `/{resource_type}/{id}`.
#[tokio::test]
async fn test_reindex_type_route_is_reachable() {
    let (server, backend, _sink) = server_with_ops();
    seed(&backend, "p1").await;

    server
        .post("/Patient/$reindex")
        .await
        .assert_status(StatusCode::ACCEPTED);
}

/// Reindex `start` audit events. The start event is recorded before the
/// kick-off returns, so its absence after a rejected request means no job was
/// started.
fn reindex_starts(sink: &CollectorSink) -> usize {
    sink.by_operation("reindex")
        .iter()
        .filter(|e| detail_map(e).get("phase").map(String::as_str) == Some("start"))
        .count()
}

/// A body that is not JSON, is not a `Parameters` resource (#1918), or is too
/// large to read, must not start a reindex with the defaults.
#[tokio::test]
async fn test_reindex_rejects_a_malformed_or_oversized_body() {
    let (server, backend, sink) = server_with_ops();
    seed(&backend, "p1").await;

    let truncated =
        r#"{"resourceType":"Parameters","parameter":[{"name":"clearExisting","valueBoolean":true}"#;
    let oversized = " ".repeat(64 * 1024 + 1);
    let cases = [
        (truncated, "invalid JSON in reindex request body"),
        (oversized.as_str(), "failed to read reindex request body"),
        (r#"{"count":5}"#, "must be a Parameters resource"),
        (
            r#"{"resourceType":"Parameters","parameters":[]}"#,
            "unknown field",
        ),
    ];
    for path in ["/$reindex", "/Patient/$reindex"] {
        for (body, message) in cases {
            let response = server.post(path).text(body).await;
            response.assert_status(StatusCode::BAD_REQUEST);
            assert!(
                response.text().contains(message),
                "{path}: {}",
                response.text()
            );
        }
    }
    assert_eq!(
        reindex_starts(&sink),
        0,
        "a rejected body must not start a job"
    );

    // The collector does see a job that really starts.
    server
        .post("/Patient/$reindex")
        .await
        .assert_status(StatusCode::ACCEPTED);
    assert_eq!(reindex_starts(&sink), 1);
}

/// Polls `$reindex-status` until the job is terminal and returns its body.
async fn wait_for_reindex(server: &TestServer, job_id: &str) -> Value {
    for _ in 0..100 {
        let status = server.get(&format!("/$reindex-status/{job_id}")).await;
        if status.status_code() == StatusCode::OK {
            let body = status.json::<Value>();
            let state = param_string(&body, "status", "valueCode").unwrap_or_default();
            if ["completed", "failed", "cancelled"].contains(&state.as_str()) {
                return body;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("reindex job {job_id} did not finish");
}

fn reindex_parameters(parameter: Value) -> String {
    json!({ "resourceType": "Parameters", "parameter": parameter }).to_string()
}

/// Each invalid `idStart` / `idEnd` / `clearOnly` combination is 400 before a
/// job starts (#1739), and so is an unknown or mistyped parameter (#1918).
#[tokio::test]
async fn test_reindex_rejects_invalid_id_range_and_clear_only_parameters() {
    let (server, backend, sink) = server_with_ops();
    seed(&backend, "p1").await;

    let cases = [
        (
            "/$reindex",
            json!([{ "name": "idStart", "valueString": "4" }]),
            "exactly one resource type",
        ),
        (
            "/$reindex",
            json!([{ "name": "idEnd", "valueString": "8" }]),
            "exactly one resource type",
        ),
        (
            "/Patient/$reindex",
            json!([
                { "name": "idStart", "valueString": "8" },
                { "name": "idEnd", "valueString": "4" }
            ]),
            "idStart must be less than idEnd",
        ),
        (
            "/Patient/$reindex",
            json!([{ "name": "idStart", "valueString": "" }]),
            "cannot be empty",
        ),
        (
            "/Patient/$reindex",
            json!([{ "name": "idEnd", "valueInteger": 8 }]),
            "idEnd requires valueString",
        ),
        (
            "/Patient/$reindex",
            json!([
                { "name": "idStart", "valueString": "4" },
                { "name": "clearExisting", "valueBoolean": true }
            ]),
            "cannot be combined with clearExisting",
        ),
        (
            "/Patient/$reindex",
            json!([
                { "name": "idStart", "valueString": "4" },
                { "name": "clearOnly", "valueBoolean": true }
            ]),
            "cannot be combined with clearOnly",
        ),
        (
            "/Patient/$reindex",
            json!([{ "name": "clearOnly", "valueString": "true" }]),
            "clearOnly requires valueBoolean",
        ),
        (
            "/$reindex",
            json!([{ "name": "updateSince", "valueInstant": "2026-10-10T12:00:00Z" }]),
            "unknown $reindex parameter",
        ),
        (
            "/Patient/$reindex",
            json!([{ "name": "idstart", "valueString": "4" }]),
            "unknown $reindex parameter",
        ),
        (
            "/Patient/$reindex",
            json!([{ "name": "clearExisting", "valueString": "true" }]),
            "clearExisting requires valueBoolean",
        ),
    ];
    for (path, parameter, message) in cases {
        let response = server.post(path).text(reindex_parameters(parameter)).await;
        response.assert_status(StatusCode::BAD_REQUEST);
        assert!(
            response.text().contains(message),
            "{path}: {}",
            response.text()
        );
    }
    assert_eq!(
        reindex_starts(&sink),
        0,
        "a rejected request must not start a job"
    );
}

/// SQLite reindexes an id range (#1767): only the type's resources with an id
/// in `[idStart, idEnd)` are counted and rebuilt.
#[tokio::test]
async fn test_reindex_id_range_rebuilds_only_ids_in_range() {
    let (server, backend, sink) = server_with_ops();
    for id in ["p1", "q1", "r1"] {
        seed(&backend, id).await;
    }

    for (range, expected) in [
        (
            json!([
                { "name": "idStart", "valueString": "p2" },
                { "name": "idEnd", "valueString": "r" }
            ]),
            1,
        ),
        (json!([{ "name": "idStart", "valueString": "q" }]), 2),
        (json!([{ "name": "idEnd", "valueString": "p1" }]), 0),
    ] {
        let kickoff = server
            .post("/Patient/$reindex")
            .text(reindex_parameters(range.clone()))
            .await;
        kickoff.assert_status(StatusCode::ACCEPTED);
        let job_id =
            param_string(&kickoff.json::<Value>(), "jobId", "valueString").expect("job id");
        let status = wait_for_reindex(&server, &job_id).await;
        assert_eq!(
            param_string(&status, "status", "valueCode").as_deref(),
            Some("completed"),
            "{range}: {status}"
        );
        let integer = |name: &str| {
            status["parameter"]
                .as_array()
                .and_then(|parameters| parameters.iter().find(|p| p["name"] == name))
                .and_then(|p| p["valueInteger"].as_u64())
        };
        assert_eq!(integer("total"), Some(expected), "{range}: {status}");
        assert_eq!(integer("processed"), Some(expected), "{range}: {status}");
    }
    assert_eq!(reindex_starts(&sink), 3);
}

/// `clearOnly` on one type clears that type's index, rebuilds nothing, and
/// leaves other types searchable (#1739).
#[tokio::test]
async fn test_reindex_clear_only_clears_one_type_without_rebuilding() {
    let (server, backend, _sink) = server_with_ops();
    seed(&backend, "p1").await;
    backend
        .create(
            &tenant(),
            "Organization",
            json!({"resourceType": "Organization", "id": "o1", "name": "Purgeable"}),
            FhirVersion::default(),
        )
        .await
        .expect("seed organization");
    let organizations = || async {
        let response = server.get("/Organization?name=Purgeable").await;
        response.assert_status_ok();
        response.json::<Value>()["entry"]
            .as_array()
            .map_or(0, Vec::len)
    };
    assert_eq!(search_matches(&server).await, 1);
    assert_eq!(organizations().await, 1);

    let kickoff = server
        .post("/Patient/$reindex")
        .text(reindex_parameters(
            json!([{ "name": "clearOnly", "valueBoolean": true }]),
        ))
        .await;
    kickoff.assert_status(StatusCode::ACCEPTED);
    let job_id = param_string(&kickoff.json::<Value>(), "jobId", "valueString").expect("job id");
    let status = wait_for_reindex(&server, &job_id).await;

    assert_eq!(
        param_string(&status, "status", "valueCode").as_deref(),
        Some("completed"),
        "{status}"
    );
    let integer = |name: &str| {
        status["parameter"]
            .as_array()
            .and_then(|parameters| parameters.iter().find(|p| p["name"] == name))
            .and_then(|p| p["valueInteger"].as_u64())
    };
    assert_eq!(integer("total"), Some(0));
    assert_eq!(integer("processed"), Some(0));
    assert_eq!(
        search_matches(&server).await,
        0,
        "the Patient index stays cleared"
    );
    assert_eq!(organizations().await, 1, "other types stay searchable");
}

/// The scope check comes before the body is read: a caller without the scope
/// is refused with 403 whatever it sends.
#[tokio::test]
async fn test_reindex_scope_is_checked_before_the_body() {
    let (server, _backend) = server_with_principal("system/Patient.cruds");

    server
        .post("/Patient/$reindex")
        .text("{not-json")
        .await
        .assert_status(StatusCode::FORBIDDEN);
}
