//! A tenant purge from `/ui/tenants` runs the registered purge hooks before it
//! deletes the tenant's data, and a failing hook stops it (#3177).
//!
//! The server registers the SQL-on-FHIR export controller's tenant removal as
//! such a hook. Hooks are registered process-wide
//! ([`helios_ui::register_tenant_purge_hook`]), which is why this test has its
//! own binary: no other test shares the registry.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use tower::ServiceExt;

#[tokio::test]
async fn purge_runs_the_hooks_first_and_stops_when_one_fails() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(AtomicBool::new(true));
    {
        let seen = Arc::clone(&seen);
        let fail = Arc::clone(&fail);
        helios_ui::register_tenant_purge_hook(Arc::new(move |tenant: &str| {
            seen.lock().unwrap().push(tenant.to_string());
            if fail.load(Ordering::SeqCst) {
                Err("the export sink is unavailable".to_string())
            } else {
                Ok(())
            }
        }));
    }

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

    let purge = || {
        Request::delete("/ui/tenants/acme?purge=true")
            .body(Body::empty())
            .unwrap()
    };

    router.clone().oneshot(purge()).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), vec!["acme".to_string()]);
    assert!(
        store.tenant_has_resources(&acme).await.unwrap(),
        "the data was purged although a purge hook failed"
    );

    fail.store(false, Ordering::SeqCst);
    let res = router.oneshot(purge()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(!store.tenant_has_resources(&acme).await.unwrap());
}
