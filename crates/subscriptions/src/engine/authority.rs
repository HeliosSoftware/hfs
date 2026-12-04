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
//!
//! Whatever the maximum age, a notification is sent only while the record
//! grants Search on the resource type of its focus, the grant a Subscription
//! write is judged on (#3443). A topic widened after the Subscription was
//! written, or a second topic with the same canonical, can add types its
//! writer was never judged on; a notification of such a type turns the
//! Subscription `off` the same way. A Subscription with no record is not
//! judged on type.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use helios_auth::{AccessScope, FhirOperation, Principal, ScopeSet, SmartScopePolicy};
use helios_persistence::core::{SubscriptionAuthority, SubscriptionAuthorityStore};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use tracing::{error, warn};

use super::{EngineCore, SchedulerState};
use crate::config::UnrecordedAuthority;
use crate::manager::{SubscriptionSnapshot, SubscriptionStatusCode};

/// Why a Subscription's recorded authority no longer lets it send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lapse {
    /// The record is older than the maximum age.
    Expired { recorded_at: DateTime<Utc> },
    /// There is no record, and unrecorded Subscriptions are stopped.
    Unrecorded,
    /// The record does not grant Search on the notification's focus type.
    Ungranted { resource_type: String },
}

/// Whether `record` grants Search on `resource_type` as a Subscription write
/// requires it: through a `user/` or `system/` scope, judged by
/// [`SmartScopePolicy`] as the REST layer judges the writer. A grant that
/// rests on a `patient/` scope alone does not count, since a delivery cannot
/// be confined to a patient compartment; neither does a record with no
/// scopes.
pub(crate) fn grants_search(record: &SubscriptionAuthority, resource_type: &str) -> bool {
    let writer = Principal {
        scopes: ScopeSet::parse_array(&record.scopes),
        ..Default::default()
    };
    matches!(
        SmartScopePolicy::check(&writer, resource_type, FhirOperation::Search),
        Ok(AccessScope::Unrestricted)
    )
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

/// Judges `record` before a handshake (`focus_type` is `None`) or a
/// notification whose focus is of `focus_type`: against `max_age`, when one
/// is set, and against the Search grant on `focus_type`. A missing record is
/// judged only against `max_age`, by `unrecorded`.
pub(crate) fn judge(
    max_age: Option<chrono::Duration>,
    unrecorded: UnrecordedAuthority,
    record: Option<&SubscriptionAuthority>,
    focus_type: Option<&str>,
    now: DateTime<Utc>,
) -> Option<Lapse> {
    if let Some(reason) = max_age.and_then(|max_age| lapse(max_age, unrecorded, record, now)) {
        return Some(reason);
    }
    match (record, focus_type) {
        (Some(record), Some(resource_type)) if !grants_search(record, resource_type) => {
            Some(Lapse::Ungranted {
                resource_type: resource_type.to_string(),
            })
        }
        _ => None,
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

    /// Whether the subscription may send now. `focus_type` is the resource
    /// type of a notification's focus, `None` for a handshake.
    ///
    /// A recorded authority that does not grant Search on `focus_type`, or
    /// that is older than the maximum authority age, turns the subscription
    /// `off` and answers no; so does a missing record when unrecorded
    /// subscriptions are stopped, and a cancelled read. Without a maximum
    /// age a handshake reads nothing and the answer is yes, and a missing
    /// record is not judged.
    ///
    /// A record that cannot be read is logged and the subscription sends: a
    /// storage outage must not turn every subscription `off` for good.
    pub(super) async fn authority_admits(
        &self,
        snapshot: &SubscriptionSnapshot,
        focus_type: Option<&str>,
        scheduler: &Arc<SchedulerState>,
    ) -> bool {
        let max_age = self
            .config
            .max_authority_age
            .map(|age| chrono::Duration::from_std(age).unwrap_or(chrono::Duration::MAX));
        let store = self.authority_store();
        if max_age.is_none() && (focus_type.is_none() || store.is_none()) {
            return true;
        }
        let subscription = &snapshot.subscription;
        let record = match store {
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
        let Some(reason) = judge(
            max_age,
            self.config.unrecorded_authority,
            record.as_ref(),
            focus_type,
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
                max_age_secs = max_age.map(|age| age.num_seconds()),
                "Turning off subscription: its writer's authority was recorded longer ago than HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS"
            ),
            Lapse::Unrecorded => warn!(
                tenant_id = %subscription.tenant_id,
                subscription_id = %subscription.id,
                "Turning off subscription: no authority is recorded for its writer and HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY=stop"
            ),
            Lapse::Ungranted { resource_type } => warn!(
                tenant_id = %subscription.tenant_id,
                subscription_id = %subscription.id,
                %resource_type,
                "Turning off subscription: its writer's recorded authority does not grant Search on {}, the resource type of the notification's focus",
                resource_type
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

    fn record_with_scopes(scopes: &[&str]) -> SubscriptionAuthority {
        SubscriptionAuthority {
            scopes: scopes.iter().map(ToString::to_string).collect(),
            ..record(chrono::Duration::zero())
        }
    }

    #[test]
    fn search_is_granted_as_a_subscription_write_requires_it() {
        fn granted(scopes: &[&str], resource_type: &str) -> bool {
            grants_search(&record_with_scopes(scopes), resource_type)
        }
        assert!(granted(&["user/Encounter.rs"], "Encounter"));
        assert!(granted(&["system/Encounter.s"], "Encounter"));
        assert!(granted(&["system/*.rs"], "Observation"));
        assert!(granted(&["user/*.cruds"], "Observation"));
        assert!(!granted(&["user/Encounter.rs"], "Observation"));
        assert!(!granted(&["user/Encounter.r"], "Encounter"));
        assert!(!granted(&["patient/Encounter.rs"], "Encounter"));
        assert!(!granted(&["patient/*.rs"], "Observation"));
        assert!(!granted(&["user/*.read"], "Observation"));
        assert!(!granted(&[], "Encounter"));
    }

    #[test]
    fn an_ungranted_focus_type_is_the_reason_named() {
        let now = Utc::now();
        let encounter_only = record_with_scopes(&["user/Encounter.rs"]);
        for max_age in [None, Some(chrono::Duration::hours(1))] {
            assert_eq!(
                judge(
                    max_age,
                    UnrecordedAuthority::Keep,
                    Some(&encounter_only),
                    Some("Encounter"),
                    now
                ),
                None
            );
            assert_eq!(
                judge(
                    max_age,
                    UnrecordedAuthority::Keep,
                    Some(&encounter_only),
                    Some("Observation"),
                    now
                ),
                Some(Lapse::Ungranted {
                    resource_type: "Observation".to_string()
                })
            );
            assert_eq!(
                judge(
                    max_age,
                    UnrecordedAuthority::Keep,
                    Some(&encounter_only),
                    None,
                    now
                ),
                None,
                "a handshake has no focus type"
            );
        }
        assert_eq!(
            judge(
                None,
                UnrecordedAuthority::Stop,
                None,
                Some("Observation"),
                now
            ),
            None,
            "without a maximum age a missing record is not judged"
        );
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
        engine
            .topic_registry()
            .add_topic(TENANT, topic(&["Encounter"]));
        engine
    }

    fn topic(resource_types: &[&str]) -> TopicDefinition {
        TopicDefinition {
            canonical_url: TOPIC.to_string(),
            title: None,
            resource_triggers: resource_types
                .iter()
                .map(|resource_type| ResourceTrigger {
                    resource_type: resource_type.to_string(),
                    interactions: vec![ResourceEventType::Create],
                    fhirpath_criteria: None,
                })
                .collect(),
            can_filter_by: vec![],
            notification_shape: vec![],
        }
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

    fn focus_event(resource_type: &str) -> ResourceEvent {
        ResourceEvent {
            tenant_id: TenantId::new(TENANT),
            fhir_version: FhirVersion::default(),
            resource_type: resource_type.to_string(),
            resource_id: "focus-1".to_string(),
            version_id: "1".to_string(),
            event_type: ResourceEventType::Create,
            resource: Some(json!({"resourceType": resource_type, "id": "focus-1"})),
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
        deliver(
            max_authority_age,
            unrecorded_authority,
            recorded,
            &["Encounter"],
        )
        .await
    }

    /// Registers an `active` subscription (no handshake) on a topic that
    /// triggers on Encounter, widens the topic to `focus_types`, fires one
    /// event of each in order, and returns how many notifications reached the
    /// receiver and the subscription's status afterwards.
    async fn deliver(
        max_authority_age: Option<Duration>,
        unrecorded_authority: UnrecordedAuthority,
        recorded: Option<SubscriptionAuthority>,
        focus_types: &[&str],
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
        engine
            .topic_registry()
            .add_topic(TENANT, topic(focus_types));
        for focus_type in focus_types {
            engine.on_resource_event(focus_event(focus_type)).await;
        }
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

    /// A topic widened after the Subscription was written (#3443): the type
    /// its writer was judged on still delivers, and the first notification
    /// of a type the record does not grant turns it off instead.
    #[tokio::test]
    async fn a_record_delivers_only_the_types_it_grants_search_on() {
        let encounter_only = record_with_scopes(&["user/Encounter.rs"]);
        assert_eq!(
            deliver(
                None,
                UnrecordedAuthority::Keep,
                Some(encounter_only.clone()),
                &["Encounter"]
            )
            .await,
            (1, SubscriptionStatusCode::Active)
        );
        assert_eq!(
            deliver(
                None,
                UnrecordedAuthority::Keep,
                Some(encounter_only.clone()),
                &["Observation"]
            )
            .await,
            (0, SubscriptionStatusCode::Off)
        );
        assert_eq!(
            deliver(
                Some(HOUR),
                UnrecordedAuthority::Keep,
                Some(encounter_only),
                &["Encounter", "Observation", "Encounter"]
            )
            .await,
            (1, SubscriptionStatusCode::Off)
        );
    }

    #[tokio::test]
    async fn a_wildcard_scope_delivers_every_type() {
        for scope in ["system/*.rs", "user/*.s"] {
            assert_eq!(
                deliver(
                    None,
                    UnrecordedAuthority::Keep,
                    Some(record_with_scopes(&[scope])),
                    &["Encounter", "Observation"]
                )
                .await,
                (2, SubscriptionStatusCode::Active),
                "{scope}"
            );
        }
    }

    /// A Subscription write is refused a grant that rests on a `patient/`
    /// scope (#2821), so such a grant does not deliver either.
    #[tokio::test]
    async fn a_patient_scope_does_not_deliver() {
        for scope in ["patient/Encounter.rs", "patient/*.rs"] {
            assert_eq!(
                deliver(
                    None,
                    UnrecordedAuthority::Keep,
                    Some(record_with_scopes(&[scope])),
                    &["Encounter"]
                )
                .await,
                (0, SubscriptionStatusCode::Off),
                "{scope}"
            );
        }
    }

    /// A record with no Search scope grants no type: its writer could not
    /// have written a Subscription on a topic that names one.
    #[tokio::test]
    async fn a_record_with_no_scopes_delivers_nothing() {
        assert_eq!(
            deliver(
                None,
                UnrecordedAuthority::Keep,
                Some(record_with_scopes(&[])),
                &["Encounter"]
            )
            .await,
            (0, SubscriptionStatusCode::Off)
        );
    }

    /// Without a record nothing is judged on type: authentication was
    /// disabled, or the Subscription predates the record.
    #[tokio::test]
    async fn an_unrecorded_subscription_is_not_judged_on_type() {
        assert_eq!(
            deliver(
                None,
                UnrecordedAuthority::Stop,
                None,
                &["Encounter", "Observation"]
            )
            .await,
            (2, SubscriptionStatusCode::Active)
        );
    }

    /// A handshake has no focus, so it is not judged on type; the first
    /// notification is.
    #[tokio::test]
    async fn a_handshake_is_not_judged_on_type() {
        let store = store();
        store
            .record(
                &tenant_context(TENANT),
                "sub-1",
                &record_with_scopes(&["user/Observation.rs"]),
            )
            .await
            .unwrap();
        let server = receiver().await;
        let engine = engine(None, UnrecordedAuthority::Keep, &store);
        engine
            .on_resource_event(subscription_event(
                ResourceEventType::Create,
                "requested",
                &format!("{}/hook", server.uri()),
            ))
            .await;
        let status = |engine: &SubscriptionEngine| {
            engine
                .manager()
                .get_subscription(TENANT, "sub-1")
                .unwrap()
                .status
        };
        assert_eq!(status(&engine), SubscriptionStatusCode::Active);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        engine.on_resource_event(focus_event("Encounter")).await;
        assert_eq!(status(&engine), SubscriptionStatusCode::Off);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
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
