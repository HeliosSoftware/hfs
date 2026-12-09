//! A compartment search (`GET [compartment-type]/[id]/[type]`) is audited as
//! a search, not as a read of the resource that names the compartment (#3051).
//!
//! The audit middleware classifies the request from its path alone, so this
//! drives the real middleware + router chain and compares the compartment
//! search with the read and the instance history of the same path prefix.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::StatusCode;
use axum_test::TestServer;
use helios_audit::{AuditConfig, AuditMiddlewareState, AuditSink, ExclusionFilter};
use helios_fhir::r4::AuditEvent;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::ServerConfig;
use serde_json::json;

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

impl CollectorSink {
    /// Removes and returns the events recorded so far.
    fn take(&self) -> Vec<AuditEvent> {
        std::mem::take(&mut *self.events.lock().expect("collector poisoned"))
    }
}

fn action(event: &AuditEvent) -> Option<&str> {
    event.action.as_ref().and_then(|a| a.value.as_deref())
}

fn subtypes(event: &AuditEvent) -> Vec<&str> {
    event
        .subtype
        .iter()
        .flatten()
        .filter_map(|coding| coding.code.as_ref().and_then(|c| c.value.as_deref()))
        .collect()
}

/// The references of the entities of `event` with the given
/// `AuditEventEntityType` code (`"1"` is the patient, `"2"` the resource).
fn entity_references(event: &AuditEvent, entity_type: &str) -> Vec<String> {
    event
        .entity
        .iter()
        .flatten()
        .filter(|entity| {
            entity
                .r#type
                .as_ref()
                .and_then(|coding| coding.code.as_ref())
                .and_then(|code| code.value.as_deref())
                == Some(entity_type)
        })
        .filter_map(|entity| {
            entity
                .what
                .as_ref()
                .and_then(|what| what.reference.as_ref())
                .and_then(|reference| reference.value.clone())
        })
        .collect()
}

async fn server() -> (TestServer, CollectorSink) {
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        },
    )
    .expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let sink = CollectorSink::default();
    let state = helios_rest::AppState::new(Arc::new(backend), ServerConfig::for_testing());
    let audit = Arc::new(AuditMiddlewareState {
        sink: Arc::new(sink.clone()),
        config: AuditConfig::default(),
        exclusion_filter: ExclusionFilter::new(Vec::new()),
    });
    let app = helios_rest::routing::fhir_routes::create_routes(state).layer(
        axum::middleware::from_fn_with_state(audit, helios_audit::middleware::audit_middleware),
    );
    let server = TestServer::new(app).expect("create test server");

    for resource in [
        json!({"resourceType": "Patient", "id": "p1"}),
        json!({
            "resourceType": "Observation", "id": "o1", "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
            "subject": {"reference": "Patient/p1"}
        }),
    ] {
        let path = format!(
            "/{}/{}",
            resource["resourceType"].as_str().unwrap(),
            resource["id"].as_str().unwrap()
        );
        let response = server.put(&path).json(&resource).await;
        assert!(
            response.status_code().is_success(),
            "seeding {path}: {}",
            response.status_code()
        );
    }
    sink.take();
    (server, sink)
}

/// The single event recorded for `GET path`.
async fn audited_get(server: &TestServer, sink: &CollectorSink, path: &str) -> AuditEvent {
    let response = server.get(path).await;
    assert_eq!(response.status_code(), StatusCode::OK, "GET {path}");
    let mut events = sink.take();
    assert_eq!(events.len(), 1, "GET {path}: one audit event");
    events.remove(0)
}

#[tokio::test]
async fn compartment_search_is_audited_as_a_search() {
    let (server, sink) = server().await;

    for path in [
        "/Patient/p1/Observation",
        "/Patient/p1/Observation?code=8867-4",
    ] {
        let event = audited_get(&server, &sink, path).await;
        assert_eq!(action(&event), Some("E"), "{path}: action");
        assert_eq!(subtypes(&event), ["search"], "{path}: subtype");
        assert_eq!(
            entity_references(&event, "2"),
            Vec::<String>::new(),
            "{path}: resource entity"
        );
        assert_eq!(
            entity_references(&event, "1"),
            ["Patient/p1"],
            "{path}: patient entity"
        );
    }
}

#[tokio::test]
async fn read_and_instance_history_of_the_compartment_resource_keep_their_entity() {
    let (server, sink) = server().await;

    let read = audited_get(&server, &sink, "/Patient/p1").await;
    assert_eq!(action(&read), Some("R"));
    assert_eq!(subtypes(&read), ["read"]);
    assert_eq!(entity_references(&read, "2"), ["Patient/p1"]);
    assert_eq!(entity_references(&read, "1"), ["Patient/p1"]);

    let history = audited_get(&server, &sink, "/Patient/p1/_history").await;
    assert_eq!(action(&history), Some("E"));
    assert_eq!(entity_references(&history, "2"), ["Patient/p1"]);
    assert_eq!(entity_references(&history, "1"), ["Patient/p1"]);
}
