//! One tenant's write volume holds at most its share of the ingress queue, so
//! another tenant's resource events are still admitted and evaluated (#3113).

use std::sync::Arc;

use chrono::Utc;
use helios_fhir::FhirVersion;
use helios_persistence::core::{ResourceWrite, WriteEvent, WriteKind, WriteNotice, WriteObserver};
use helios_persistence::tenant::TenantId;
use helios_subscriptions::manager::SubscriptionStatusCode;
use helios_subscriptions::topics::{ResourceTrigger, TopicDefinition};
use helios_subscriptions::{
    ResourceEventType, SubscriptionConfig, SubscriptionEngine, SubscriptionWriteObserver,
};
use serde_json::{Value, json};

const TOPIC: &str = "https://example.org/topic/ingress-tenant-share";
const BUSY: &str = "ingress-share-busy";
const QUIET: &str = "ingress-share-quiet";

fn version() -> FhirVersion {
    match std::env::var("HFS_TEST_FHIR_VERSION").ok().as_deref() {
        #[cfg(feature = "R4B")]
        Some("R4B") => FhirVersion::R4B,
        #[cfg(feature = "R5")]
        Some("R5") => FhirVersion::R5,
        #[cfg(feature = "R6")]
        Some("R6") => FhirVersion::R6,
        _ => FhirVersion::default(),
    }
}

fn subscription_resource(id: &str) -> Value {
    let endpoint = "http://127.0.0.1:9/hook";
    if version() == FhirVersion::R4 {
        json!({"resourceType":"Subscription","id":id,"status":"requested","criteria":TOPIC,
            "channel":{"type":"rest-hook","endpoint":endpoint,"payload":"application/fhir+json"}})
    } else {
        json!({"resourceType":"Subscription","id":id,"status":"requested","topic":TOPIC,
            "channelType":{"code":"rest-hook"},"endpoint":endpoint,"content":"id-only",
            "contentType":"application/fhir+json"})
    }
}

fn engine(capacity: usize, share: Option<usize>) -> Arc<SubscriptionEngine> {
    Arc::new(SubscriptionEngine::new(
        SubscriptionConfig {
            event_queue_capacity: capacity,
            event_queue_capacity_per_tenant: share,
            max_retries: 1,
            ..SubscriptionConfig::default()
        },
        "https://example.org/fhir".into(),
    ))
}

fn subscribe(engine: &SubscriptionEngine, tenant: &str, id: &str) {
    engine.topic_registry().add_topic(
        tenant,
        TopicDefinition {
            canonical_url: TOPIC.into(),
            title: None,
            resource_triggers: vec![ResourceTrigger {
                resource_type: "Encounter".into(),
                interactions: vec![ResourceEventType::Create],
                fhirpath_criteria: None,
            }],
            can_filter_by: vec![],
            notification_shape: vec![],
        },
    );
    engine
        .manager()
        .register(tenant, id, &subscription_resource(id), version())
        .unwrap();
    engine
        .manager()
        .update_status(tenant, id, SubscriptionStatusCode::Active)
        .unwrap();
}

fn write_encounter(engine: &Arc<SubscriptionEngine>, tenant: &str, id: &str) {
    SubscriptionWriteObserver::new(Arc::clone(engine)).on_write(&WriteEvent::Resource(
        ResourceWrite {
            tenant: TenantId::new(tenant),
            fhir_version: version(),
            resource_type: "Encounter".into(),
            live_delta: 1,
            notice: Some(WriteNotice {
                kind: WriteKind::Create,
                resource_id: id.into(),
                version_id: "1".into(),
                resource: Some(json!({"resourceType":"Encounter","id":id,"status":"in-progress"})),
                previous: None,
            }),
            at: Utc::now(),
        },
    ));
}

async fn drained(engine: &SubscriptionEngine) {
    for _ in 0..10_000 {
        let snapshot = engine.dispatch_snapshot();
        if snapshot.ingress_queued == 0 && snapshot.evaluating_events == 0 {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("ingress did not drain: {:?}", engine.dispatch_snapshot());
}

fn events_seen(engine: &SubscriptionEngine, tenant: &str, id: &str) -> u64 {
    engine
        .manager()
        .get_subscription(tenant, id)
        .unwrap()
        .events_since_start
}

#[tokio::test]
async fn a_tenant_at_its_share_does_not_shed_another_tenants_events() {
    let engine = engine(4, Some(2));
    subscribe(&engine, QUIET, "sub");

    // The consumer task cannot run before this test yields, so every
    // admitted event is still queued when the counters are read.
    for index in 0..10 {
        write_encounter(&engine, BUSY, &format!("busy-{index}"));
    }
    let snapshot = engine.dispatch_snapshot();
    assert_eq!(snapshot.event_queue_capacity_per_tenant, 2);
    assert_eq!(snapshot.ingress_queued, 2, "{snapshot:?}");
    assert_eq!(snapshot.dropped_ingress_tenant_full, 8, "{snapshot:?}");
    assert_eq!(snapshot.dropped_ingress_full, 0, "{snapshot:?}");

    write_encounter(&engine, QUIET, "quiet-1");
    let snapshot = engine.dispatch_snapshot();
    assert_eq!(snapshot.ingress_queued, 3, "{snapshot:?}");
    assert_eq!(snapshot.dropped_ingress_full, 0, "{snapshot:?}");
    assert_eq!(snapshot.dropped_ingress_tenant_full, 8, "{snapshot:?}");

    drained(&engine).await;
    assert_eq!(
        events_seen(&engine, QUIET, "sub"),
        1,
        "the other tenant's event was evaluated"
    );

    write_encounter(&engine, BUSY, "busy-after-drain");
    let snapshot = engine.dispatch_snapshot();
    assert_eq!(
        snapshot.ingress_queued, 1,
        "a drained share admits the tenant again: {snapshot:?}"
    );
    assert_eq!(snapshot.dropped_ingress_tenant_full, 8, "{snapshot:?}");
    drained(&engine).await;
}

#[tokio::test]
async fn a_share_equal_to_the_queue_leaves_only_the_global_bound() {
    let engine = engine(4, Some(4));
    for index in 0..6 {
        write_encounter(&engine, BUSY, &format!("busy-{index}"));
    }
    let snapshot = engine.dispatch_snapshot();
    assert_eq!(snapshot.ingress_queued, 4, "{snapshot:?}");
    assert_eq!(snapshot.dropped_ingress_full, 2, "{snapshot:?}");
    assert_eq!(snapshot.dropped_ingress_tenant_full, 0, "{snapshot:?}");
    drained(&engine).await;
}

#[tokio::test]
async fn the_default_share_is_half_the_queue() {
    let engine = engine(8, None);
    for index in 0..8 {
        write_encounter(&engine, BUSY, &format!("busy-{index}"));
    }
    let snapshot = engine.dispatch_snapshot();
    assert_eq!(snapshot.event_queue_capacity_per_tenant, 4);
    assert_eq!(snapshot.ingress_queued, 4, "{snapshot:?}");
    assert_eq!(snapshot.dropped_ingress_tenant_full, 4, "{snapshot:?}");
    drained(&engine).await;
}
