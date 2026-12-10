//! Under a `patient/` scope a deleted resource is refused with `403` on read,
//! HEAD, conditional read, batch `GET` and vread of the tombstone, whatever
//! `HFS_RETURN_GONE` says (#2976) — SQLite in-memory.
//!
//! The scenario is `deleted_resources_are_refused_on_every_read_path` in
//! `common/patient_scope.rs`; the per-backend suites run it with the default
//! `HFS_RETURN_GONE=true`, this file runs it with both values.

#![cfg(feature = "sqlite")]

#[path = "common/patient_scope.rs"]
mod patient_scope;

use std::sync::Arc;

use axum_test::TestServer;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::ServerConfig;

fn server(return_gone: bool) -> TestServer {
    let backend = Arc::new(
        SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                data_dir: Some(patient_scope::data_dir()),
                ..Default::default()
            },
        )
        .expect("in-memory sqlite"),
    );
    backend.init_schema().expect("init schema");
    let config = ServerConfig {
        return_gone,
        ..ServerConfig::for_testing()
    };
    let state = helios_rest::AppState::new(backend, config);
    patient_scope::serve(helios_rest::routing::fhir_routes::create_routes(state))
}

async fn run(return_gone: bool) {
    let _server_log = patient_scope::ServerLog::capture(if return_gone {
        "deleted reads, HFS_RETURN_GONE=true"
    } else {
        "deleted reads, HFS_RETURN_GONE=false"
    });
    let server = server(return_gone);
    patient_scope::seed(&server).await;
    patient_scope::deleted_resources_are_refused_on_every_read_path(&server).await;
}

#[tokio::test]
async fn deleted_resources_are_refused_with_return_gone_on() {
    run(true).await;
}

#[tokio::test]
async fn deleted_resources_are_refused_with_return_gone_off() {
    run(false).await;
}
