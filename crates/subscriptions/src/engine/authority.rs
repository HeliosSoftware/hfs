//! The recorded authority of a Subscription's writer, checked before every
//! handshake and notification (#3021).
//!
//! The server records who wrote a Subscription, and what their token granted,
//! each time an authenticated caller creates or updates it. With
//! [`SubscriptionConfig::max_authority_age`](crate::SubscriptionConfig::max_authority_age)
//! set, a Subscription whose record is older than that, or that has no record
//! when [`UnrecordedAuthority::Stop`] is configured, is turned `off` instead of
//! sending. `off` is terminal and is written back like any server-driven
//! transition, so the Subscription stays off across a restart until a writer
//! rewrites it, which records their authority afresh.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use helios_persistence::core::{SubscriptionAuthority, SubscriptionAuthorityStore};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use tracing::{error, warn};

use super::{EngineCore, SchedulerState};
use crate::config::UnrecordedAuthority;
use crate::manager::{SubscriptionSnapshot, SubscriptionStatusCode};

/// Why a Subscription's recorded authority no longer lets it send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lapse {
    /// The record is older than the maximum age.
    Expired { recorded_at: DateTime<Utc> },
    /// There is no record, and unrecorded Subscriptions are stopped.
    Unrecorded,
}

/// Judges `record` against `max_age` at `now`.
pub(crate) fn lapse(
    max_age: chrono::Duration,
    unrecorded: UnrecordedAuthority,
    record: Option<&SubscriptionAuthority>,
    now: DateTime<Utc>,
) -> Option<Lapse> {
    match record {
        Some(record) if now.signed_duration_since(record.recorded_at) > max_age => {
            Some(Lapse::Expired {
                recorded_at: record.recorded_at,
            })
        }
        Some(_) => None,
        None => (unrecorded == UnrecordedAuthority::Stop).then_some(Lapse::Unrecorded),
    }
}

fn tenant_context(tenant_id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(tenant_id), TenantPermissions::full_access())
}

impl EngineCore {
    pub(super) fn authority_store(&self) -> Option<Arc<dyn SubscriptionAuthorityStore>> {
        self.authority_store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Whether the subscription may send now. Without a maximum authority
    /// age nothing is read and the answer is yes. A lapsed authority turns
    /// the subscription `off` and answers no; so does a cancelled read.
    ///
    /// A record that cannot be read is logged and the subscription sends: a
    /// storage outage must not turn every subscription `off` for good.
    pub(super) async fn authority_admits(
        &self,
        snapshot: &SubscriptionSnapshot,
        scheduler: &Arc<SchedulerState>,
    ) -> bool {
        let Some(max_age) = self.config.max_authority_age else {
            return true;
        };
        let max_age = chrono::Duration::from_std(max_age).unwrap_or(chrono::Duration::MAX);
        let subscription = &snapshot.subscription;
        let record = match self.authority_store() {
            None => None,
            Some(store) => {
                let tenant = tenant_context(&subscription.tenant_id);
                match scheduler
                    .run(snapshot, store.load(&tenant, &subscription.id))
                    .await
                {
                    None => return false,
                    Some(Ok(record)) => record,
                    Some(Err(error)) => {
                        error!(
                            tenant_id = %subscription.tenant_id,
                            subscription_id = %subscription.id,
                            %error,
                            "Failed to read the recorded authority of the subscription's writer; sending anyway"
                        );
                        return true;
                    }
                }
            }
        };
        let Some(reason) = lapse(
            max_age,
            self.config.unrecorded_authority,
            record.as_ref(),
            Utc::now(),
        ) else {
            return true;
        };
        // A notification queued behind the one that turned it off finds the
        // subscription off already: it sends nothing and logs nothing.
        if !self
            .transition_status(snapshot, SubscriptionStatusCode::Off, scheduler)
            .await
        {
            return false;
        }
        match reason {
            Lapse::Expired { recorded_at } => warn!(
                tenant_id = %subscription.tenant_id,
                subscription_id = %subscription.id,
                %recorded_at,
                max_age_secs = max_age.num_seconds(),
                "Turning off subscription: its writer's authority was recorded longer ago than HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS"
            ),
            Lapse::Unrecorded => warn!(
                tenant_id = %subscription.tenant_id,
                subscription_id = %subscription.id,
                "Turning off subscription: no authority is recorded for its writer and HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY=stop"
            ),
        }
        false
    }

    /// Removes the record of a deleted or purged subscription, in the
    /// background. Only a record written at or before `recorded_by` goes, so
    /// a removal that runs after the id was written again keeps the new one.
    pub(super) fn forget_authority(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        recorded_by: DateTime<Utc>,
    ) {
        let Some(store) = self.authority_store() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let tenant = tenant_context(tenant_id);
        let subscription_id = subscription_id.to_string();
        runtime.spawn(async move {
            if let Err(error) = store.remove(&tenant, &subscription_id, recorded_by).await {
                warn!(
                    tenant_id = %tenant.tenant_id(),
                    subscription_id = %subscription_id,
                    %error,
                    "Failed to remove the recorded authority of a deleted subscription"
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::SubscriptionEngine;
    use crate::event::{ResourceEvent, ResourceEventType};
    use crate::topics::{ResourceTrigger, TopicDefinition};
    use crate::{SubscriptionConfig, UnrecordedAuthority};
    use helios_fhir::FhirVersion;
    use helios_persistence::backends::sqlite::SqliteBackend;
    use helios_persistence::core::ResourceStorage;
    use serde_json::json;
    use std::time::Duration;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TENANT: &str = "t1";
    const TOPIC: &str = "http://example.org/topic/encounter-start";

    fn record(recorded_ago: chrono::Duration) -> SubscriptionAuthority {
        SubscriptionAuthority {
            subject: "writer".to_string(),
            issuer: "https://idp.example.com".to_string(),
            client_id: None,
            scopes: vec!["user/Encounter.rs".to_string()],
            expires_at: None,
            recorded_at: Utc::now() - recorded_ago,
        }
    }

    #[test]
    fn a_record_lapses_only_past_the_maximum_age() {
        let max = chrono::Duration::hours(1);
        let now = Utc::now();
        let fresh = record(chrono::Duration::minutes(59));
        let old = record(chrono::Duration::minutes(61));
        for policy in [UnrecordedAuthority::Keep, UnrecordedAuthority::Stop] {
            assert_eq!(lapse(max, policy, Some(&fresh), now), None);
            assert_eq!(
                lapse(max, policy, Some(&old), now),
                Some(Lapse::Expired {
                    recorded_at: old.recorded_at
                })
            );
        }
        assert_eq!(lapse(max, UnrecordedAuthority::Keep, None, now), None);
        assert_eq!(
            lapse(max, UnrecordedAuthority::Stop, None, now),
            Some(Lapse::Unrecorded)
        );
    }

    fn store() -> Arc<dyn SubscriptionAuthorityStore> {
        let backend = SqliteBackend::in_memory().expect("in-memory backend");
        backend.init_schema().expect("init schema");
        backend
            .subscription_authority_store()
            .expect("sqlite keeps subscription authority")
    }

    fn engine(
        max_authority_age: Option<Duration>,
        unrecorded_authority: UnrecordedAuthority,
        store: &Arc<dyn SubscriptionAuthorityStore>,
    ) -> SubscriptionEngine {
        let engine = SubscriptionEngine::new(
            SubscriptionConfig {
                max_retries: 0,
                allow_private_endpoints: true,
                max_authority_age,
                unrecorded_authority,
                ..Default::default()
            },
            "http://localhost:8080".to_string(),
        )
        .with_authority_store(Arc::clone(store));
        engine.topic_registry().add_topic(
            TENANT,
            TopicDefinition {
                canonical_url: TOPIC.to_string(),
                title: None,
                resource_triggers: vec![ResourceTrigger {
                    resource_type: "Encounter".to_string(),
                    interactions: vec![ResourceEventType::Create],
                    fhirpath_criteria: None,
                }],
                can_filter_by: vec![],
                notification_shape: vec![],
            },
        );
        engine
    }

    fn subscription_event(
        event_type: ResourceEventType,
        status: &str,
        endpoint: &str,
    ) -> ResourceEvent {
        let mut resource =
            crate::manager::tests::build_subscription_json(TOPIC, "rest-hook", Some(endpoint));
        resource["status"] = json!(status);
        ResourceEvent {
            tenant_id: TenantId::new(TENANT),
            fhir_version: FhirVersion::default(),
            resource_type: "Subscription".to_string(),
            resource_id: "sub-1".to_string(),
            version_id: "1".to_string(),
            event_type,
            resource: (event_type != ResourceEventType::Delete).then_some(resource),
            previous_resource: None,
            timestamp: Utc::now(),
        }
    }

    fn encounter_event() -> ResourceEvent {
        ResourceEvent {
            tenant_id: TenantId::new(TENANT),
            fhir_version: FhirVersion::default(),
            resource_type: "Encounter".to_string(),
            resource_id: "enc-1".to_string(),
            version_id: "1".to_string(),
            event_type: ResourceEventType::Create,
            resource: Some(json!({"resourceType": "Encounter", "id": "enc-1"})),
            previous_resource: None,
            timestamp: Utc::now(),
        }
    }

    async fn receiver() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    /// Registers an `active` subscription (no handshake), fires one matching
    /// event, and returns how many notifications reached the receiver and the
    /// subscription's status afterwards.
    async fn deliver_once(
        max_authority_age: Option<Duration>,
        unrecorded_authority: UnrecordedAuthority,
        recorded: Option<SubscriptionAuthority>,
    ) -> (usize, SubscriptionStatusCode) {
        let store = store();
        if let Some(recorded) = recorded {
            store
                .record(&tenant_context(TENANT), "sub-1", &recorded)
                .await
                .unwrap();
        }
        let server = receiver().await;
        let engine = engine(max_authority_age, unrecorded_authority, &store);
        engine
            .on_resource_event(subscription_event(
                ResourceEventType::Create,
                "active",
                &format!("{}/hook", server.uri()),
            ))
            .await;
        engine.on_resource_event(encounter_event()).await;
        let status = engine
            .manager()
            .get_subscription(TENANT, "sub-1")
            .unwrap()
            .status;
        (server.received_requests().await.unwrap().len(), status)
    }

    const HOUR: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn a_fresh_record_delivers() {
        let fresh = record(chrono::Duration::minutes(5));
        assert_eq!(
            deliver_once(Some(HOUR), UnrecordedAuthority::Keep, Some(fresh)).await,
            (1, SubscriptionStatusCode::Active)
        );
    }

    #[tokio::test]
    async fn an_old_record_turns_the_subscription_off_instead_of_delivering() {
        let old = record(chrono::Duration::hours(2));
        assert_eq!(
            deliver_once(Some(HOUR), UnrecordedAuthority::Keep, Some(old)).await,
            (0, SubscriptionStatusCode::Off)
        );
    }

    #[tokio::test]
    async fn without_a_maximum_age_nothing_changes() {
        let old = record(chrono::Duration::days(400));
        assert_eq!(
            deliver_once(None, UnrecordedAuthority::Stop, Some(old)).await,
            (1, SubscriptionStatusCode::Active)
        );
        assert_eq!(
            deliver_once(None, UnrecordedAuthority::Stop, None).await,
            (1, SubscriptionStatusCode::Active)
        );
    }

    #[tokio::test]
    async fn an_unrecorded_subscription_follows_the_operator_setting() {
        assert_eq!(
            deliver_once(Some(HOUR), UnrecordedAuthority::Keep, None).await,
            (1, SubscriptionStatusCode::Active)
        );
        assert_eq!(
            deliver_once(Some(HOUR), UnrecordedAuthority::Stop, None).await,
            (0, SubscriptionStatusCode::Off)
        );
    }

    /// A `requested` subscription with a lapsed authority is turned off
    /// before its handshake is sent.
    #[tokio::test]
    async fn a_lapsed_authority_sends_no_handshake() {
        let store = store();
        store
            .record(
                &tenant_context(TENANT),
                "sub-1",
                &record(chrono::Duration::hours(2)),
            )
            .await
            .unwrap();
        let server = receiver().await;
        let engine = engine(Some(HOUR), UnrecordedAuthority::Keep, &store);
        engine
            .on_resource_event(subscription_event(
                ResourceEventType::Create,
                "requested",
                &format!("{}/hook", server.uri()),
            ))
            .await;
        assert_eq!(
            engine
                .manager()
                .get_subscription(TENANT, "sub-1")
                .unwrap()
                .status,
            SubscriptionStatusCode::Off
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A delete removes the record, but not one written after the delete.
    #[tokio::test]
    async fn a_delete_removes_the_record_written_before_it() {
        let store = store();
        let tenant = tenant_context(TENANT);
        let engine = engine(None, UnrecordedAuthority::Keep, &store);

        store
            .record(&tenant, "sub-1", &record(chrono::Duration::zero()))
            .await
            .unwrap();
        engine
            .on_resource_event(subscription_event(
                ResourceEventType::Delete,
                "active",
                "https://receiver.example/hook",
            ))
            .await;
        let mut removed = false;
        for _ in 0..200 {
            if store.load(&tenant, "sub-1").await.unwrap().is_none() {
                removed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(removed, "the delete removed the record");

        let mut late_delete =
            subscription_event(ResourceEventType::Delete, "active", "https://r.example");
        late_delete.timestamp = Utc::now() - chrono::Duration::minutes(1);
        store
            .record(&tenant, "sub-1", &record(chrono::Duration::zero()))
            .await
            .unwrap();
        engine.on_resource_event(late_delete).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            store.load(&tenant, "sub-1").await.unwrap().is_some(),
            "a record written after the delete is kept"
        );
    }
}
