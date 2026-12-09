//! `$status`, `$events` and `$get-ws-binding-token` are registered on a static
//! `/Subscription/{id}/$op` path (#3236). These tests run without auth and
//! without a subscription engine, so the answer names the route a request
//! matched: the Subscription handlers answer `501` (no engine), and any other
//! type segment falls through to the compartment search route, which refuses
//! the operation name as a target type with `400`.
#![cfg(feature = "subscriptions")]

use std::sync::Arc;

use axum::http::StatusCode;
use axum_test::TestServer;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_rest::ServerConfig;
use helios_rest::config::{MultitenancyConfig, TenantRoutingMode};
use serde_json::Value;

const OPERATIONS: [&str; 3] = ["$status", "$events", "$get-ws-binding-token"];

fn server(routing_mode: TenantRoutingMode) -> TestServer {
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let config = ServerConfig {
        multitenancy: MultitenancyConfig {
            routing_mode,
            ..Default::default()
        },
        ..ServerConfig::for_testing()
    };
    let state = helios_rest::AppState::new(Arc::new(backend), config);
    let app = helios_rest::routing::fhir_routes::create_routes(state);
    TestServer::new(app).expect("test server")
}

fn issue_text(outcome: &Value) -> String {
    outcome["issue"].to_string()
}

#[tokio::test]
async fn the_subscription_segment_reaches_the_operation_handlers() {
    let server = server(TenantRoutingMode::HeaderOnly);
    for op in OPERATIONS {
        let response = server.get(&format!("/Subscription/sub-1/{op}")).await;
        assert_eq!(
            response.status_code(),
            StatusCode::NOT_IMPLEMENTED,
            "{op}: {}",
            response.text()
        );
    }
}

#[tokio::test]
async fn another_type_segment_is_refused_by_compartment_search() {
    let server = server(TenantRoutingMode::HeaderOnly);
    for resource_type in ["Observation", "Patient", "SubscriptionTopic"] {
        for op in OPERATIONS {
            let response = server.get(&format!("/{resource_type}/sub-1/{op}")).await;
            let status = response.status_code();
            assert!(
                status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
                "/{resource_type}/sub-1/{op}: {status} {}",
                response.text()
            );
            let outcome: Value = response.json();
            assert_eq!(
                outcome["resourceType"], "OperationOutcome",
                "/{resource_type}/sub-1/{op}: {outcome}"
            );
            assert!(
                !issue_text(&outcome).contains("Subscriptions"),
                "/{resource_type}/sub-1/{op} reached a Subscription handler: {outcome}"
            );
        }
    }
}

#[tokio::test]
async fn an_unknown_type_segment_is_an_unknown_resource_type() {
    let server = server(TenantRoutingMode::HeaderOnly);
    for op in OPERATIONS {
        let response = server.get(&format!("/subscription/sub-1/{op}")).await;
        assert_eq!(
            response.status_code(),
            StatusCode::NOT_FOUND,
            "{op}: {}",
            response.text()
        );
    }
}

#[tokio::test]
async fn a_url_path_tenant_prefix_reaches_the_operation_handlers() {
    for routing_mode in [TenantRoutingMode::UrlPath, TenantRoutingMode::Both] {
        let server = server(routing_mode);
        for op in OPERATIONS {
            let subscription = server.get(&format!("/acme/Subscription/sub-1/{op}")).await;
            assert_eq!(
                subscription.status_code(),
                StatusCode::NOT_IMPLEMENTED,
                "/acme/Subscription/sub-1/{op}: {}",
                subscription.text()
            );

            let other = server.get(&format!("/acme/Observation/sub-1/{op}")).await;
            assert_eq!(
                other.status_code(),
                StatusCode::BAD_REQUEST,
                "/acme/Observation/sub-1/{op}: {}",
                other.text()
            );
        }
    }
}
