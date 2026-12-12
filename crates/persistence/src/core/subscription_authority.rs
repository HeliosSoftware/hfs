//! The authority a `Subscription`'s writer held at its last client write
//! (#3021).
//!
//! The REST layer records, per tenant and Subscription id, who wrote the
//! Subscription and what their token granted, each time an authenticated
//! caller creates or updates it. The record is kept outside the resource, in
//! a table (or collection, or object) of its own, so no client write can
//! change it. The subscriptions engine reads it before every delivery to
//! decide whether the authority is still recent enough to act on.

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::error::StorageResult;
use crate::tenant::TenantContext;

/// Who wrote a Subscription, and what their token granted, at the last client
/// write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionAuthority {
    /// The token's `sub` claim.
    pub subject: String,
    /// The token's `iss` claim.
    pub issuer: String,
    /// The OAuth client the token was issued to (`client_id`, else `azp`),
    /// when the token names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The SMART scopes of the token that grant Search, the grant a
    /// Subscription write is judged on.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// When the token expires (`exp`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// When the record was written.
    pub recorded_at: DateTime<Utc>,
}

/// Keeps one [`SubscriptionAuthority`] per tenant and Subscription id.
///
/// Implemented by every backend that can be a primary store (SQLite,
/// PostgreSQL, MongoDB, S3); composites hand out their primary's store. The
/// contract is checked on every backend by
/// `tests/common/subscription_authority_suite.rs`. A tenant purge removes the
/// tenant's records.
#[async_trait]
pub trait SubscriptionAuthorityStore: Send + Sync {
    /// Records `authority` for Subscription `subscription_id`, replacing any
    /// record held for it.
    async fn record(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        authority: &SubscriptionAuthority,
    ) -> StorageResult<()>;

    /// The record held for Subscription `subscription_id`, if any.
    async fn load(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
    ) -> StorageResult<Option<SubscriptionAuthority>>;

    /// Removes the record for Subscription `subscription_id` when it was
    /// recorded at or before `recorded_by`, and reports whether one was
    /// removed. The bound keeps a removal that runs late (after the delete
    /// of a Subscription whose id was then written again) from removing the
    /// record of the later write.
    async fn remove(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        recorded_by: DateTime<Utc>,
    ) -> StorageResult<bool>;
}

/// `at` as fixed-width RFC 3339 text with microseconds, so text comparison
/// orders it as time (the SQLite `recorded_at` column).
pub fn authority_timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_through_json() {
        let authority = SubscriptionAuthority {
            subject: "sub".to_string(),
            issuer: "https://idp.example.com".to_string(),
            client_id: Some("app".to_string()),
            scopes: vec!["user/Encounter.rs".to_string()],
            expires_at: Some(Utc::now()),
            recorded_at: Utc::now(),
        };
        let json = serde_json::to_string(&authority).unwrap();
        assert_eq!(
            serde_json::from_str::<SubscriptionAuthority>(&json).unwrap(),
            authority
        );
    }

    #[test]
    fn timestamps_order_as_text() {
        let earlier = DateTime::parse_from_rfc3339("2026-01-01T09:59:59.999999Z")
            .unwrap()
            .with_timezone(&Utc);
        let later = DateTime::parse_from_rfc3339("2026-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(authority_timestamp(earlier) < authority_timestamp(later));
        assert_eq!(
            authority_timestamp(later),
            "2026-01-01T10:00:00.000000Z".to_string()
        );
    }
}
