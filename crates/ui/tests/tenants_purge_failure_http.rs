//! The failed-purge banner on `/ui/tenants` withholds the storage error's
//! internal text (#3149).
//!
//! The purge is failed from an output store, which runs before any row is
//! touched. The output stores are registered process-wide
//! ([`helios_ui::register_tenant_purge_output`]), which is why this test has
//! its own binary: no other test shares the registry.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::core::{
    DownloadUrl, ExportJobId, ExportOutputStore, ExportPartKey, ExportPartWriter, FinalizedPart,
    ResourceStorage,
};
use helios_persistence::error::{BackendError, INTERNAL_STORAGE_TEXT, StorageError, StorageResult};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use http_body_util::BodyExt;
use tokio::io::AsyncRead;
use tower::ServiceExt;

const INTERNAL_DETAIL: &str = "DeleteObjects exports/acme/part-0.ndjson: DispatchFailure";

fn internal_fault() -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "s3".to_string(),
        message: INTERNAL_DETAIL.to_string(),
        source: None,
    })
}

/// An output store whose every call fails with a server-side fault.
struct FailingOutputStore;

#[async_trait]
impl ExportOutputStore for FailingOutputStore {
    async fn open_writer(&self, _key: &ExportPartKey) -> StorageResult<ExportPartWriter> {
        Err(internal_fault())
    }

    async fn finalize_part(
        &self,
        _key: &ExportPartKey,
        _writer: ExportPartWriter,
    ) -> StorageResult<FinalizedPart> {
        Err(internal_fault())
    }

    async fn download_url(
        &self,
        _key: &ExportPartKey,
        _ttl: Duration,
    ) -> StorageResult<DownloadUrl> {
        Err(internal_fault())
    }

    async fn open_reader(
        &self,
        _key: &ExportPartKey,
    ) -> StorageResult<Pin<Box<dyn AsyncRead + Send>>> {
        Err(internal_fault())
    }

    async fn delete_job_outputs(
        &self,
        _tenant: &TenantContext,
        _job_id: &ExportJobId,
    ) -> StorageResult<()> {
        Err(internal_fault())
    }

    async fn delete_tenant_outputs(&self, _tenant_id: &str) -> StorageResult<()> {
        Err(internal_fault())
    }
}

#[tokio::test]
async fn failed_purge_banner_withholds_the_internal_error_text() {
    helios_ui::register_tenant_purge_output(Arc::new(FailingOutputStore));

    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let store: Arc<dyn ResourceStorage> = Arc::new(backend);
    let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
    store
        .create(
            &acme,
            "Patient",
            serde_json::json!({"resourceType": "Patient"}),
            FhirVersion::R4,
        )
        .await
        .unwrap();

    let router = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        None,
        helios_ui::NlSearch::default(),
        Some(Arc::clone(&store)),
        None,
        "default".to_string(),
        Arc::new(helios_ui::StaticConformanceSource::empty()),
        FhirVersion::R4,
        None,
        "http://localhost:8080".to_string(),
        None,
    );
    let res = router
        .oneshot(
            Request::delete("/ui/tenants/acme?purge=true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(bytes.to_vec()).unwrap();

    assert!(
        html.contains("was deregistered but its data was NOT purged"),
        "the banner no longer says the data was not purged: {html}"
    );
    assert!(
        html.contains(INTERNAL_STORAGE_TEXT),
        "the banner does not carry the fixed sentence: {html}"
    );
    for leaked in [INTERNAL_DETAIL, "DispatchFailure", "exports/acme"] {
        assert!(
            !html.contains(leaked),
            "the page carries internal error text ({leaked}): {html}"
        );
    }
    assert!(
        store.tenant_has_resources(&acme).await.unwrap(),
        "the failed purge removed data"
    );
}
