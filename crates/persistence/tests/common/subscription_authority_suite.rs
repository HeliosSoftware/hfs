//! Backend-agnostic suite for the Subscription writer-authority store (#3021).
//!
//! Every backend that can be a primary store offers a
//! `subscription_authority_store()` with the same contract: one record per
//! (tenant, Subscription id), replaced by the next write, removed only when it
//! was recorded by the bound given, isolated per tenant, and removed by a
//! tenant purge.
//!
//! Included by `#[path]` into each backend's test binary, like
//! `sof_terminology_suite.rs`. PostgreSQL and MongoDB share one database
//! across the binary, so `base` must be unique per run; every tenant id here
//! is derived from it.

#![allow(dead_code)]

use std::sync::Arc;

use chrono::{Duration, Utc};
use helios_persistence::core::ResourceStorage;
use helios_persistence::core::subscription_authority::{
    SubscriptionAuthority, SubscriptionAuthorityStore,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};

fn ctx(id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
}

fn store<S: ResourceStorage>(backend: &S) -> Arc<dyn SubscriptionAuthorityStore> {
    backend
        .subscription_authority_store()
        .expect("a primary backend keeps Subscription writer authority")
}

fn authority(subject: &str, recorded_ago: Duration) -> SubscriptionAuthority {
    SubscriptionAuthority {
        subject: subject.to_string(),
        issuer: "https://idp.example.com".to_string(),
        client_id: Some("app".to_string()),
        scopes: vec!["user/Encounter.rs".to_string()],
        expires_at: Some(Utc::now() + Duration::minutes(5)),
        recorded_at: Utc::now() - recorded_ago,
    }
}

/// A record reads back as written, and the next write replaces it.
pub async fn a_record_round_trips_and_is_replaced<S: ResourceStorage>(backend: &S, base: &str) {
    let store = store(backend);
    let t = ctx(&format!("{base}-roundtrip"));
    assert!(store.load(&t, "sub-1").await.unwrap().is_none());

    let first = authority("alice", Duration::hours(2));
    store.record(&t, "sub-1", &first).await.unwrap();
    assert_eq!(store.load(&t, "sub-1").await.unwrap(), Some(first));

    let second = SubscriptionAuthority {
        client_id: None,
        expires_at: None,
        scopes: Vec::new(),
        ..authority("bob", Duration::zero())
    };
    store.record(&t, "sub-1", &second).await.unwrap();
    assert_eq!(store.load(&t, "sub-1").await.unwrap(), Some(second));
    assert!(store.load(&t, "sub-2").await.unwrap().is_none());
}

/// A removal bounded before the record's time leaves it; one bounded after
/// removes it, once.
pub async fn removal_is_bounded_by_the_recording_time<S: ResourceStorage>(backend: &S, base: &str) {
    let store = store(backend);
    let t = ctx(&format!("{base}-remove"));
    let recorded = authority("alice", Duration::minutes(10));
    store.record(&t, "sub-1", &recorded).await.unwrap();

    let before = recorded.recorded_at - Duration::minutes(1);
    assert!(!store.remove(&t, "sub-1", before).await.unwrap());
    assert!(store.load(&t, "sub-1").await.unwrap().is_some());

    assert!(store.remove(&t, "sub-1", Utc::now()).await.unwrap());
    assert!(store.load(&t, "sub-1").await.unwrap().is_none());
    assert!(!store.remove(&t, "sub-1", Utc::now()).await.unwrap());
}

/// The same Subscription id in two tenants holds two records.
pub async fn tenants_are_isolated<S: ResourceStorage>(backend: &S, base: &str) {
    let store = store(backend);
    let a = ctx(&format!("{base}-iso-a"));
    let b = ctx(&format!("{base}-iso-b"));
    store
        .record(&a, "shared", &authority("alice", Duration::zero()))
        .await
        .unwrap();
    assert!(store.load(&b, "shared").await.unwrap().is_none());
    store
        .record(&b, "shared", &authority("bob", Duration::zero()))
        .await
        .unwrap();
    assert!(store.remove(&b, "shared", Utc::now()).await.unwrap());
    assert_eq!(
        store.load(&a, "shared").await.unwrap().unwrap().subject,
        "alice"
    );
}

/// A tenant purge removes the tenant's records and no other tenant's.
pub async fn purge_removes_the_tenants_records<S: ResourceStorage>(backend: &S, base: &str) {
    let store = store(backend);
    let purged = format!("{base}-auth-purged");
    let kept = format!("{base}-auth-kept");
    for tenant in [&purged, &kept] {
        store
            .record(&ctx(tenant), "sub-1", &authority("alice", Duration::zero()))
            .await
            .unwrap();
    }
    backend.purge_tenant_data(&purged).await.unwrap();
    assert!(store.load(&ctx(&purged), "sub-1").await.unwrap().is_none());
    assert!(store.load(&ctx(&kept), "sub-1").await.unwrap().is_some());
}

pub async fn run_all<S: ResourceStorage>(backend: &S, base: &str) {
    a_record_round_trips_and_is_replaced(backend, base).await;
    removal_is_bounded_by_the_recording_time(backend, base).await;
    tenants_are_isolated(backend, base).await;
    purge_removes_the_tenants_records(backend, base).await;
}
