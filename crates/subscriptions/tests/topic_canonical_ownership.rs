//! Ownership of a topic canonical URL across a restart.
//!
//! Two stored topic resources in one tenant declare the same canonical URL.
//! Rehydration must register exactly one of them, pick the same one on every
//! restart, and keep it registered when the other resource is deleted.

use chrono::Utc;
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_subscriptions::{
    RehydrationConfig, ResourceEvent, ResourceEventType, SubscriptionConfig, SubscriptionEngine,
};
use serde_json::{Value, json};

const TENANT_ID: &str = "tenant-a";
const TOPIC_URL: &str = "http://example.org/topic/shared";

fn enabled_versions() -> Vec<FhirVersion> {
    vec![
        #[cfg(feature = "R4")]
        FhirVersion::R4,
        #[cfg(feature = "R4B")]
        FhirVersion::R4B,
        #[cfg(feature = "R5")]
        FhirVersion::R5,
        #[cfg(feature = "R6")]
        FhirVersion::R6,
    ]
}

fn topic_resource_type(version: FhirVersion) -> &'static str {
    if version.as_str() == "R4" {
        "Basic"
    } else {
        "SubscriptionTopic"
    }
}

fn topic_resource(version: FhirVersion, id: &str, trigger: &str) -> Value {
    if version.as_str() == "R4" {
        json!({
            "resourceType": "Basic",
            "id": id,
            "code": {
                "coding": [{
                    "system": "http://hl7.org/fhir/fhir-types",
                    "code": "SubscriptionTopic"
                }]
            },
            "extension": [{
                "url": "http://hl7.org/fhir/5.0/StructureDefinition/extension-SubscriptionTopic.url",
                "valueUri": TOPIC_URL
            }, {
                "url": "http://hl7.org/fhir/4.3/StructureDefinition/extension-SubscriptionTopic.resourceTrigger",
                "extension": [{
                    "url": "resource",
                    "valueUri": format!("http://hl7.org/fhir/StructureDefinition/{trigger}")
                }, {
                    "url": "supportedInteraction",
                    "valueCode": "create"
                }]
            }]
        })
    } else {
        json!({
            "resourceType": "SubscriptionTopic",
            "id": id,
            "url": TOPIC_URL,
            "status": "active",
            "resourceTrigger": [{
                "resource": trigger,
                "supportedInteraction": ["create"]
            }]
        })
    }
}

fn storage() -> SqliteBackend {
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite backend");
    backend.init_schema().expect("init schema");
    backend
}

fn fresh_engine() -> SubscriptionEngine {
    SubscriptionEngine::new(
        SubscriptionConfig::default(),
        "http://localhost:8080".to_string(),
    )
}

fn registered_trigger(engine: &SubscriptionEngine) -> String {
    engine
        .topic_registry()
        .get_topic(TENANT_ID, TOPIC_URL)
        .expect("the shared canonical is registered")
        .resource_triggers[0]
        .resource_type
        .clone()
}

#[tokio::test]
async fn rehydration_registers_one_owner_per_canonical_and_keeps_it() {
    for version in enabled_versions() {
        let backend = storage();
        let tenant = TenantContext::new(TenantId::new(TENANT_ID), TenantPermissions::full_access());
        let resource_type = topic_resource_type(version);
        for (id, trigger) in [("topic-a", "Encounter"), ("topic-b", "Observation")] {
            backend
                .create(
                    &tenant,
                    resource_type,
                    topic_resource(version, id, trigger),
                    version,
                )
                .await
                .expect("seed topic");
        }
        let config = RehydrationConfig {
            batch_size: 1,
            handshake_requested: false,
            ..RehydrationConfig::default()
        };

        let engine = fresh_engine();
        let report = engine
            .rehydrate(&backend, TENANT_ID, version, &config)
            .await;
        assert!(report.is_complete(), "{version:?}: {report:?}");
        assert_eq!(report.topics_registered, 1, "{version:?}: {report:?}");
        assert_eq!(report.topics_conflicting, 1, "{version:?}: {report:?}");
        assert_eq!(report.topics_failed, 0, "{version:?}: {report:?}");
        assert_eq!(
            engine.topic_registry().list_topics(TENANT_ID),
            vec![TOPIC_URL.to_string()]
        );
        let winner = registered_trigger(&engine);

        let restarted = fresh_engine();
        restarted
            .rehydrate(&backend, TENANT_ID, version, &config)
            .await;
        assert_eq!(
            registered_trigger(&restarted),
            winner,
            "{version:?}: a restart must not change which resource owns the canonical"
        );

        let again = engine
            .rehydrate(&backend, TENANT_ID, version, &config)
            .await;
        assert_eq!(again.topics_registered, 1, "{version:?}: {again:?}");
        assert_eq!(again.topics_conflicting, 1, "{version:?}: {again:?}");
        assert_eq!(registered_trigger(&engine), winner, "{version:?}");

        let loser_id = if winner == "Encounter" {
            "topic-b"
        } else {
            "topic-a"
        };
        engine
            .on_resource_event(ResourceEvent {
                tenant_id: TenantId::new(TENANT_ID),
                fhir_version: version,
                resource_type: resource_type.to_string(),
                resource_id: loser_id.to_string(),
                version_id: "2".to_string(),
                event_type: ResourceEventType::Delete,
                resource: None,
                previous_resource: None,
                timestamp: Utc::now(),
            })
            .await;
        assert_eq!(
            registered_trigger(&engine),
            winner,
            "{version:?}: deleting the resource that lost the canonical must not withdraw it"
        );
    }
}
