//! The authority of a Subscription or topic writer over the resource types
//! the topic names.
//!
//! A Subscription delivers, to the endpoint its writer chose, the content or
//! the identifiers of every later write of the resource types its topic
//! triggers on, and a topic decides which types those are. The authorization
//! middleware judges such a write as Create or Update on `Subscription`,
//! `SubscriptionTopic` or `Basic` alone, and the engine registers the
//! committed document without a principal. Every other indirect read path
//! (chained search, SQL-on-FHIR, `$everything`, `$export`) requires the
//! Search grant a direct search on each type would; [`admit_write`] applies
//! the same bound where the principal is known, at the write boundary, so a
//! token granted `Subscription.c` and nothing on `Observation` cannot arrange
//! to receive every Observation written in its tenant.
//!
//! Reading back what a registered Subscription delivers is bounded the same
//! way: `admit_delivery_read` judges `$events`, which lists the resources
//! the Subscription matched, and `$get-ws-binding-token`, which opens its
//! notification stream, by the caller's Search grant on the same types.
//!
//! Without a principal (authentication disabled) or without the engine
//! (nothing is delivered) nothing is judged.
//!
//! The same boundary refuses a Subscription the engine has no room for: one
//! that would take its tenant past the per-tenant registration limit. That
//! needs no principal, so it applies with authentication disabled too.

use helios_auth::Principal;
use helios_fhir::FhirVersion;
use serde_json::Value;

use crate::error::RestResult;
use crate::extractors::TenantExtractor;
use crate::state::AppState;

/// Whether a write of `resource_type` is judged at all: the three types the
/// engine registers a subscription or a topic from.
pub(crate) fn is_judged(resource_type: &str) -> bool {
    cfg!(feature = "subscriptions")
        && matches!(
            resource_type,
            "Subscription" | "SubscriptionTopic" | "Basic"
        )
}

/// Judges a write of `resource`, the document as it will be stored, by
/// `principal`'s Search grant on every resource type the write's topic
/// names: the triggers and the notification shape of the topic a
/// Subscription references, or of the SubscriptionTopic (R4 backport
/// `Basic`) being written.
///
/// A Subscription whose topic the tenant does not have is refused too: the
/// engine would not register it now, but a rehydration after the topic
/// appears would, and nothing could judge the writer then.
#[cfg(feature = "subscriptions")]
pub(crate) fn admit_write<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: FhirVersion,
    resource_type: &str,
    resource: &Value,
    principal: Option<&Principal>,
) -> RestResult<()>
where
    S: helios_persistence::core::ResourceStorage,
{
    use crate::error::RestError;
    use helios_subscriptions::topics::InMemoryTopicRegistry;

    let Some(engine) = state.subscription_engine() else {
        return Ok(());
    };
    if resource_type == "Subscription" {
        admit_subscription_count(engine.manager(), tenant.tenant_id(), resource)?;
    }
    let Some(principal) = principal else {
        return Ok(());
    };

    match resource_type {
        "Subscription" => {
            // Startup rehydration does not see the stored version: it reads
            // the topic under the version the document's shape implies
            // (`infer_fhir_version`). The write is judged under both readings,
            // so a document shaped for another version than the request's
            // cannot name a topic nobody judged.
            let inferred = helios_subscriptions::rehydrate::infer_fhir_version(
                resource,
                state.config().default_fhir_version,
            );
            let mut topic_urls: Vec<String> = [fhir_version, inferred]
                .into_iter()
                .filter_map(|version| {
                    helios_subscriptions::manager::extract_topic_url(resource, version).ok()
                })
                .collect();
            topic_urls.sort_unstable();
            topic_urls.dedup();
            for topic_url in topic_urls {
                let Some(topic) = engine
                    .topic_registry()
                    .get_topic(tenant.tenant_id(), &topic_url)
                else {
                    return Err(RestError::Forbidden {
                        message: format!(
                            "a Subscription on {topic_url} cannot be judged: the tenant has no \
                             such topic, so the resource types it would deliver are unknown"
                        ),
                    });
                };
                require_search_grants(
                    principal,
                    &format!("a Subscription on {topic_url}"),
                    topic_resource_types(&topic),
                )?;
            }
            Ok(())
        }
        "SubscriptionTopic" => match InMemoryTopicRegistry::parse_topic_resource(resource) {
            Ok(topic) => require_search_grants(
                principal,
                &format!("the SubscriptionTopic {}", topic.canonical_url),
                topic_resource_types(&topic),
            ),
            Err(_) => Ok(()),
        },
        // Whatever version the request names: rehydration registers a stored
        // backport `Basic` topic by its shape alone.
        "Basic" if cfg!(feature = "R4") => {
            match InMemoryTopicRegistry::parse_r4_backport_basic_topic_resource(resource) {
                Ok(Some(topic)) => require_search_grants(
                    principal,
                    &format!("the backport SubscriptionTopic {}", topic.canonical_url),
                    topic_resource_types(&topic),
                ),
                _ => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

#[cfg(not(feature = "subscriptions"))]
pub(crate) fn admit_write<S>(
    _state: &AppState<S>,
    _tenant: &TenantExtractor,
    _fhir_version: FhirVersion,
    _resource_type: &str,
    _resource: &Value,
    _principal: Option<&Principal>,
) -> RestResult<()>
where
    S: helios_persistence::core::ResourceStorage,
{
    Ok(())
}

/// Records `principal` as the writer of Subscription `subscription_id` (#3021):
/// who they are and what their token granted, in the store the engine reads
/// before each handshake and notification. Called once the write committed
/// and before it is reported, so the engine never acts on the write before
/// its record is in place.
///
/// Nothing is recorded for another resource type, without a principal
/// (authentication disabled), or without the engine or its store. A failure
/// is logged and does not fail the request: the Subscription is already
/// stored.
#[cfg(feature = "subscriptions")]
pub(crate) async fn record_writer<S>(
    state: &AppState<S>,
    tenant: &helios_persistence::tenant::TenantContext,
    resource_type: &str,
    subscription_id: &str,
    principal: Option<&Principal>,
) where
    S: helios_persistence::core::ResourceStorage,
{
    if resource_type != "Subscription" {
        return;
    }
    let Some(principal) = principal else {
        return;
    };
    let Some(store) = state
        .subscription_engine()
        .and_then(|engine| engine.authority_store())
    else {
        return;
    };
    if let Err(error) = store
        .record(tenant, subscription_id, &writer_authority(principal))
        .await
    {
        tracing::error!(
            tenant_id = %tenant.tenant_id(),
            subscription_id,
            %error,
            "Failed to record the authority of the Subscription's writer"
        );
    }
}

#[cfg(not(feature = "subscriptions"))]
pub(crate) async fn record_writer<S>(
    _state: &AppState<S>,
    _tenant: &helios_persistence::tenant::TenantContext,
    _resource_type: &str,
    _subscription_id: &str,
    _principal: Option<&Principal>,
) where
    S: helios_persistence::core::ResourceStorage,
{
}

/// The record of `principal` as a Subscription's writer: its identity, the
/// OAuth client its token was issued to, the scopes that grant Search, and
/// the token's expiry.
#[cfg(feature = "subscriptions")]
fn writer_authority(principal: &Principal) -> helios_persistence::core::SubscriptionAuthority {
    use helios_auth::SmartPermissions;

    let client_id = ["client_id", "azp"].into_iter().find_map(|claim| {
        principal
            .custom_claims
            .get(claim)
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    helios_persistence::core::SubscriptionAuthority {
        subject: principal.subject.clone(),
        issuer: principal.issuer.clone(),
        client_id,
        scopes: principal
            .scopes
            .scopes()
            .iter()
            .filter(|scope| scope.permissions.contains(SmartPermissions::SEARCH))
            .map(ToString::to_string)
            .collect(),
        expires_at: Some(principal.expires_at),
        recorded_at: chrono::Utc::now(),
    }
}

/// Judges a read of what the registered Subscription on `topic_url` delivers
/// (its event history or its websocket stream) by `principal`'s Search grant
/// on every resource type the topic names, as [`admit_write`] judges the
/// Subscription's writer.
///
/// A topic the tenant's registry no longer holds is refused: the resource
/// types the Subscription delivered are unknown.
#[cfg(feature = "subscriptions")]
pub(crate) fn admit_delivery_read(
    engine: &helios_subscriptions::SubscriptionEngine,
    tenant_id: &str,
    topic_url: &str,
    principal: Option<&Principal>,
) -> RestResult<()> {
    let Some(principal) = principal else {
        return Ok(());
    };
    let Some(topic) = engine.topic_registry().get_topic(tenant_id, topic_url) else {
        return Err(crate::error::RestError::Forbidden {
            message: format!(
                "a Subscription on {topic_url} cannot be judged: the tenant has no such topic, \
                 so the resource types it delivers are unknown"
            ),
        });
    };
    require_search_grants(
        principal,
        &format!("a Subscription on {topic_url}"),
        topic_resource_types(&topic),
    )
}

/// Refuses a Subscription that would take the tenant past the engine's
/// per-tenant registration limit, before it is stored. A document whose `id`
/// is already registered replaces that registration and always fits.
///
/// The engine enforces the limit again when it registers the committed
/// write; this is what lets the writer see the refusal.
#[cfg(feature = "subscriptions")]
fn admit_subscription_count(
    manager: &helios_subscriptions::manager::SubscriptionManager,
    tenant_id: &str,
    resource: &Value,
) -> RestResult<()> {
    let subscription_id = resource.get("id").and_then(Value::as_str);
    manager
        .check_tenant_capacity(tenant_id, subscription_id)
        .map_err(|error| crate::error::RestError::UnprocessableEntity {
            message: format!("the Subscription cannot be registered: {error}"),
        })
}

/// The resource types a topic names, each once: its triggers and its
/// notification shape.
#[cfg(feature = "subscriptions")]
fn topic_resource_types(topic: &helios_subscriptions::topics::TopicDefinition) -> Vec<&str> {
    let mut types: Vec<&str> = topic
        .resource_triggers
        .iter()
        .map(|trigger| trigger.resource_type.as_str())
        .chain(
            topic
                .notification_shape
                .iter()
                .map(|shape| shape.resource_type.as_str()),
        )
        .collect();
    types.sort_unstable();
    types.dedup();
    types
}

/// Requires an unrestricted Search grant on every resource type `subject`
/// delivers, as a direct search on each would be judged. A grant that rests
/// on a `patient/` scope is refused: a subscription cannot be confined to the
/// launch patient's compartment.
#[cfg(feature = "subscriptions")]
fn require_search_grants<'a>(
    principal: &Principal,
    subject: &str,
    resource_types: impl IntoIterator<Item = &'a str>,
) -> RestResult<()> {
    use crate::error::RestError;
    use helios_auth::{AccessScope, FhirOperation, SmartScopePolicy};

    for resource_type in resource_types {
        match SmartScopePolicy::check(principal, resource_type, FhirOperation::Search) {
            Ok(AccessScope::Unrestricted) => {}
            Ok(AccessScope::PatientCompartment { .. }) => {
                return Err(RestError::Forbidden {
                    message: format!(
                        "{subject} delivers {resource_type}, which this token is granted only by \
                         a patient/ scope; a subscription cannot be confined to the launch \
                         patient's compartment"
                    ),
                });
            }
            Err(error) => {
                return Err(RestError::Forbidden {
                    message: format!("{subject} delivers {resource_type}: {error}"),
                });
            }
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "subscriptions"))]
mod tests {
    use super::*;
    use helios_auth::ScopeSet;
    use helios_subscriptions::topics::{NotificationShape, ResourceTrigger, TopicDefinition};

    fn principal(scopes: &str) -> Principal {
        Principal {
            subject: "sub".to_string(),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        }
    }

    fn topic() -> TopicDefinition {
        TopicDefinition {
            canonical_url: "http://example.org/topics/t".to_string(),
            title: None,
            resource_triggers: vec![
                ResourceTrigger {
                    resource_type: "Encounter".to_string(),
                    interactions: vec![],
                    fhirpath_criteria: None,
                },
                ResourceTrigger {
                    resource_type: "Observation".to_string(),
                    interactions: vec![],
                    fhirpath_criteria: None,
                },
            ],
            can_filter_by: vec![],
            notification_shape: vec![NotificationShape {
                resource_type: "Encounter".to_string(),
                include: vec![],
            }],
        }
    }

    #[test]
    fn a_topic_names_each_type_once() {
        assert_eq!(
            topic_resource_types(&topic()),
            vec!["Encounter", "Observation"]
        );
    }

    #[test]
    fn every_named_type_needs_a_search_grant() {
        let topic = topic();
        let types = topic_resource_types(&topic);
        assert!(
            require_search_grants(
                &principal("user/Subscription.c user/Encounter.rs user/Observation.rs"),
                "a Subscription",
                types.iter().copied()
            )
            .is_ok()
        );
        assert!(
            require_search_grants(
                &principal("user/Subscription.c user/*.rs"),
                "a Subscription",
                types.iter().copied()
            )
            .is_ok()
        );
        let refused = require_search_grants(
            &principal("user/Subscription.c user/Encounter.rs user/Observation.r"),
            "a Subscription",
            types.iter().copied(),
        )
        .unwrap_err();
        assert!(refused.to_string().contains("Observation"), "{refused}");
    }

    #[cfg(feature = "R4")]
    fn stored_subscription(id: Option<&str>) -> Value {
        let mut resource = serde_json::json!({
            "resourceType": "Subscription",
            "status": "requested",
            "reason": "limit",
            "criteria": "http://example.org/topics/t",
            "channel": {
                "type": "rest-hook",
                "endpoint": "https://example.com/webhook",
                "payload": "application/fhir+json"
            }
        });
        if let Some(id) = id {
            resource["id"] = Value::String(id.to_string());
        }
        resource
    }

    #[cfg(feature = "R4")]
    fn manager_at_limit(limit: usize) -> helios_subscriptions::manager::SubscriptionManager {
        let registry =
            std::sync::Arc::new(helios_subscriptions::topics::InMemoryTopicRegistry::new());
        registry.add_topic("t1", topic());
        registry.add_topic("t2", topic());
        let manager = helios_subscriptions::manager::SubscriptionManager::new(
            registry,
            vec!["rest-hook".to_string()],
        )
        .with_max_subscriptions_per_tenant(limit);
        for index in 0..limit {
            let id = format!("sub-{index}");
            manager
                .register(
                    "t1",
                    &id,
                    &stored_subscription(Some(&id)),
                    FhirVersion::default(),
                )
                .expect("register below the limit");
        }
        manager
    }

    #[cfg(feature = "R4")]
    #[test]
    fn a_subscription_past_the_tenant_limit_is_refused_with_the_limit_named() {
        let manager = manager_at_limit(2);

        for new in [stored_subscription(None), stored_subscription(Some("new"))] {
            let refused = admit_subscription_count(&manager, "t1", &new).unwrap_err();
            assert!(
                matches!(refused, crate::error::RestError::UnprocessableEntity { .. }),
                "{refused}"
            );
            let message = refused.to_string();
            assert!(message.contains("maximum of 2"), "{message}");
            assert!(
                message.contains("HFS_SUBSCRIPTION_MAX_SUBSCRIPTIONS_PER_TENANT"),
                "{message}"
            );
        }
    }

    #[cfg(feature = "R4")]
    #[test]
    fn a_registered_subscription_and_another_tenant_are_admitted_at_the_limit() {
        let manager = manager_at_limit(2);

        admit_subscription_count(&manager, "t1", &stored_subscription(Some("sub-0")))
            .expect("an update of a registered Subscription takes no new slot");
        admit_subscription_count(&manager, "t2", &stored_subscription(None))
            .expect("the limit is per tenant");

        assert!(manager.deregister("t1", "sub-1"));
        admit_subscription_count(&manager, "t1", &stored_subscription(None))
            .expect("a deleted Subscription frees its slot");
    }

    #[test]
    fn the_record_keeps_the_writer_and_the_scopes_that_grant_search() {
        let mut principal = principal("user/Encounter.rs user/Observation.c openid");
        principal
            .custom_claims
            .insert("azp".to_string(), serde_json::json!("app"));
        let record = writer_authority(&principal);
        assert_eq!(record.subject, "sub");
        assert_eq!(record.issuer, "https://idp.example.com");
        assert_eq!(record.client_id.as_deref(), Some("app"));
        assert_eq!(record.expires_at, Some(principal.expires_at));
        assert_eq!(record.scopes.len(), 1, "{:?}", record.scopes);
        assert!(record.scopes[0].starts_with("user/Encounter."));

        principal
            .custom_claims
            .insert("client_id".to_string(), serde_json::json!("cli"));
        assert_eq!(
            writer_authority(&principal).client_id.as_deref(),
            Some("cli")
        );
    }

    #[test]
    fn a_patient_scoped_grant_is_refused() {
        let refused = require_search_grants(
            &principal("user/Subscription.c patient/Encounter.rs"),
            "a Subscription",
            ["Encounter"],
        )
        .unwrap_err();
        assert!(refused.to_string().contains("patient/ scope"), "{refused}");
    }
}
