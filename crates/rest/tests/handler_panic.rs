//! #3145: a panic in a request handler is answered with `500` and an
//! OperationOutcome instead of a closed connection.
//!
//! The panic comes from the storage backend (a primary whose `read` panics for
//! one id), so it unwinds out of the real read handler inside the app
//! `create_app_with_auth` assembles. Pinned here: the status and body, that
//! the body carries nothing of the panic, that the audit middleware records
//! the request as a failed read tagged with its tenant, that the panic is
//! logged once with the method, path and tenant, and that the server keeps
//! answering afterwards.

#![cfg(feature = "sqlite")]

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::StatusCode;
use axum_test::TestServer;
use helios_audit::balp::code_systems::HFS_TENANT;
use helios_audit::{AuditConfig, AuditMiddlewareState, AuditSink, ExclusionFilter};
use helios_fhir::r4::AuditEvent;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::composite::{CompositeConfig, CompositeStorage, DynStorage};
use helios_persistence::core::{BackendKind, ResourceStorage};
use helios_persistence::error::StorageResult;
use helios_persistence::tenant::TenantContext;
use helios_persistence::types::StoredResource;
use helios_rest::ServerConfig;
use serde_json::{Value, json};

const PANIC_DETAIL: &str = "secret-backend-detail";

/// A primary whose `read` panics for the id `boom`.
struct PanickingRead {
    inner: SqliteBackend,
}

#[async_trait]
impl ResourceStorage for PanickingRead {
    fn backend_name(&self) -> &'static str {
        "panicking-read"
    }

    async fn create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        fhir_version: helios_fhir::FhirVersion,
    ) -> StorageResult<StoredResource> {
        self.inner
            .create(tenant, resource_type, resource, fhir_version)
            .await
    }

    async fn create_or_update(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
        fhir_version: helios_fhir::FhirVersion,
    ) -> StorageResult<(StoredResource, bool)> {
        self.inner
            .create_or_update(tenant, resource_type, id, resource, fhir_version)
            .await
    }

    async fn read(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        if id == "boom" {
            panic!("{PANIC_DETAIL}");
        }
        self.inner.read(tenant, resource_type, id).await
    }

    async fn update(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        self.inner.update(tenant, current, resource).await
    }

    async fn delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<()> {
        self.inner.delete(tenant, resource_type, id).await
    }

    async fn delete_versioned(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        self.inner
            .delete_versioned(tenant, resource_type, id, expected_version)
            .await
    }

    async fn count(
        &self,
        tenant: &TenantContext,
        resource_type: Option<&str>,
    ) -> StorageResult<u64> {
        self.inner.count(tenant, resource_type).await
    }
}

/// Retains every recorded [`AuditEvent`].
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

fn tenant_tags(event: &AuditEvent) -> Vec<String> {
    event
        .meta
        .as_ref()
        .and_then(|m| m.tag.as_ref())
        .into_iter()
        .flatten()
        .filter(|c| c.system.as_ref().and_then(|s| s.value.as_deref()) == Some(HFS_TENANT))
        .filter_map(|c| c.code.as_ref().and_then(|c| c.value.clone()))
        .collect()
}

/// The full app over a composite whose primary panics on `read` of `boom`,
/// audited by the real middleware when `audit` is given.
fn server(audit: Option<&CollectorSink>) -> TestServer {
    let primary = Arc::new(PanickingRead {
        inner: SqliteBackend::in_memory().expect("in-memory SQLite"),
    });
    primary.inner.init_schema().expect("init schema");
    let config = CompositeConfig::builder()
        .primary("sqlite", BackendKind::Sqlite)
        .build()
        .expect("composite config");
    let mut backends: HashMap<String, DynStorage> = HashMap::new();
    backends.insert("sqlite".to_string(), primary as DynStorage);
    let storage = CompositeStorage::new(config, backends).expect("composite");

    let audit_state = audit.map(|sink| {
        Arc::new(AuditMiddlewareState {
            sink: Arc::new(sink.clone()),
            config: AuditConfig::default(),
            exclusion_filter: ExclusionFilter::new(Vec::new()),
        })
    });
    let app = helios_rest::create_app_with_auth(
        storage,
        ServerConfig {
            sof_enabled: false,
            ..ServerConfig::for_testing()
        },
        helios_auth::AuthConfig::default(),
        None,
        audit_state,
    );
    TestServer::new(app).expect("test server")
}

/// A `MakeWriter` collecting everything the subscriber writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).expect("utf-8 log output")
    }
}

/// Makes `tracing` weigh every dispatcher, not only the calling thread's, when
/// it decides whether a callsite is enabled.
///
/// While at most one dispatcher exists, `tracing` registers a new callsite
/// against the default dispatcher of whichever thread hits it first. A test
/// with no subscriber that reaches the panic log first caches it as disabled,
/// and a capturing test running alongside then sees no panic line at all (the
/// Extended CI beta run of 2026-12-12). Two dispatchers, created and kept once
/// per process, keep that shortcut off; each dispatcher created after them
/// rebuilds every callsite's interest.
fn keep_two_dispatchers_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for _ in 0..2 {
            std::mem::forget(tracing::Dispatch::new(
                tracing::subscriber::NoSubscriber::default(),
            ));
        }
    });
}

/// Routes this thread's `ERROR` events into the returned buffer for as long as
/// the guard lives. The tests run on a current-thread runtime, so the handler
/// logs on this thread.
fn capture_errors() -> (Captured, tracing::subscriber::DefaultGuard) {
    keep_two_dispatchers_registered();
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (captured, tracing::subscriber::set_default(subscriber))
}

fn panic_lines(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("request handler panicked"))
        .collect()
}

#[tokio::test]
async fn a_panicking_handler_is_answered_with_500_and_an_operation_outcome() {
    let server = server(None);

    let response = server.get("/Patient/boom").await;

    assert_eq!(
        response.status_code(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        response.text()
    );
    assert_eq!(
        response.header("content-type").to_str().unwrap(),
        "application/fhir+json"
    );
    assert!(
        !response.text().contains(PANIC_DETAIL),
        "the body must not carry the panic message: {}",
        response.text()
    );
    let outcome: Value = response.json();
    assert_eq!(outcome["resourceType"], "OperationOutcome");
    assert_eq!(outcome["issue"][0]["severity"], "error");
    assert_eq!(outcome["issue"][0]["code"], "exception");
}

#[tokio::test]
async fn the_server_keeps_answering_after_a_panic() {
    let server = server(None);

    server
        .get("/Patient/boom")
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);

    server
        .put("/Patient/fine")
        .json(&json!({"resourceType": "Patient", "id": "fine"}))
        .await
        .assert_status(StatusCode::CREATED);
    server.get("/Patient/fine").await.assert_status_ok();
    server
        .get("/Patient/boom")
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn a_panicking_request_is_audited_as_a_failure_for_its_tenant() {
    let sink = CollectorSink::default();
    let server = server(Some(&sink));

    server
        .get("/Patient/boom")
        .add_header("X-Tenant-ID", "acme")
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);

    let events = sink.events.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    let event = serde_json::to_value(&events[0]).unwrap();
    assert_eq!(event["outcome"], "8");
    assert_eq!(tenant_tags(&events[0]), vec!["acme".to_string()]);
}

#[tokio::test]
async fn the_panic_is_logged_once_with_method_path_and_tenant() {
    let server = server(None);
    let (captured, _guard) = capture_errors();

    server
        .get("/Patient/boom?_format=json")
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);

    let log = captured.text();
    let lines = panic_lines(&log);
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].contains("method=GET"), "{log}");
    assert!(lines[0].contains("path=/Patient/boom "), "{log}");
    assert!(lines[0].contains("tenant=test-tenant"), "{log}");
}

#[tokio::test]
async fn the_log_names_the_tenant_the_audited_request_resolved_to() {
    let sink = CollectorSink::default();
    let server = server(Some(&sink));
    let (captured, _guard) = capture_errors();

    server
        .get("/Patient/boom")
        .add_header("X-Tenant-ID", "acme")
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);

    let log = captured.text();
    let lines = panic_lines(&log);
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].contains("tenant=acme"), "{log}");
}
