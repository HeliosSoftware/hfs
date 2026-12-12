//! WebSocket binding token manager.
//!
//! Generates and validates short-lived opaque tokens used by clients to bind
//! a WebSocket connection to a specific subscription. Tokens are single-use
//! and expire after a configurable lifetime (default 30 seconds per FHIR spec).

use chrono::{DateTime, Duration, Utc};

/// Binding tokens one requester may have outstanding (issued, unused and
/// unexpired) for one subscription. A further request is refused until one is
/// used or expires.
pub const MAX_PENDING_TOKENS_PER_REQUESTER: usize = 16;

/// Binding tokens one subscription may have outstanding across all its
/// requesters.
pub const MAX_PENDING_TOKENS_PER_SUBSCRIPTION: usize = 256;
use dashmap::DashMap;
use uuid::Uuid;

/// Metadata associated with a binding token.
struct WsBindingToken {
    subscription_id: String,
    tenant_id: String,
    requester: Option<String>,
    expires_at: DateTime<Utc>,
}

/// What a consumed binding token grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsBinding {
    /// Tenant the token was issued in.
    pub tenant_id: String,
    /// Subscription the token binds to.
    pub subscription_id: String,
    /// Who requested the token, or `None` for an unidentified caller.
    pub requester: Option<String>,
}

/// Manages short-lived WebSocket binding tokens.
///
/// Clients call `$get-ws-binding-token` to obtain a token, then present it
/// as a query parameter when connecting to the WebSocket endpoint. Tokens
/// are consumed on first use and automatically expire.
pub struct WsBindingTokenManager {
    tokens: DashMap<String, WsBindingToken>,
    token_lifetime_secs: i64,
}

impl WsBindingTokenManager {
    /// Creates a new token manager with the given token lifetime.
    pub fn new(token_lifetime_secs: i64) -> Self {
        Self {
            tokens: DashMap::new(),
            token_lifetime_secs,
        }
    }

    /// Generates a short-lived binding token for a subscription, for a caller
    /// without an identity. Such callers share one allowance; see
    /// [`generate_token_for`](Self::generate_token_for).
    ///
    /// Returns `(token_string, expiration_datetime)`.
    pub fn generate_token(
        &self,
        tenant_id: &str,
        subscription_id: &str,
    ) -> Option<(String, DateTime<Utc>)> {
        self.generate_token_for(tenant_id, subscription_id, None)
    }

    /// Generates a short-lived binding token for a subscription, issued to
    /// `requester`: an opaque key identifying the caller, or `None` for a
    /// caller without an identity.
    ///
    /// Returns `(token_string, expiration_datetime)`, or `None` when the
    /// requester has [`MAX_PENDING_TOKENS_PER_REQUESTER`] outstanding tokens
    /// for the subscription, or the subscription has
    /// [`MAX_PENDING_TOKENS_PER_SUBSCRIPTION`] across all requesters.
    pub fn generate_token_for(
        &self,
        tenant_id: &str,
        subscription_id: &str,
        requester: Option<&str>,
    ) -> Option<(String, DateTime<Utc>)> {
        // Lazily clean up expired tokens.
        self.cleanup_expired();
        let mut pending = 0;
        let mut pending_for_requester = 0;
        for token in self.tokens.iter() {
            if token.tenant_id == tenant_id && token.subscription_id == subscription_id {
                pending += 1;
                if token.requester.as_deref() == requester {
                    pending_for_requester += 1;
                }
            }
        }
        if pending_for_requester >= MAX_PENDING_TOKENS_PER_REQUESTER
            || pending >= MAX_PENDING_TOKENS_PER_SUBSCRIPTION
        {
            return None;
        }

        let token = Uuid::new_v4().to_string();
        let expires_at = Utc::now() + Duration::seconds(self.token_lifetime_secs);

        self.tokens.insert(
            token.clone(),
            WsBindingToken {
                subscription_id: subscription_id.to_string(),
                tenant_id: tenant_id.to_string(),
                requester: requester.map(str::to_string),
                expires_at,
            },
        );

        Some((token, expires_at))
    }

    /// How long an issued token stays valid, in seconds.
    pub fn token_lifetime_secs(&self) -> i64 {
        self.token_lifetime_secs
    }

    /// Validates and consumes a token (single-use).
    ///
    /// Returns the [`WsBinding`] on success, `None` if the token is invalid,
    /// expired, or already consumed.
    pub fn validate_and_consume(&self, token: &str) -> Option<WsBinding> {
        let (_, binding) = self.tokens.remove(token)?;

        if Utc::now() > binding.expires_at {
            return None;
        }

        Some(WsBinding {
            tenant_id: binding.tenant_id,
            subscription_id: binding.subscription_id,
            requester: binding.requester,
        })
    }

    /// Removes all expired tokens.
    pub fn cleanup_expired(&self) {
        let now = Utc::now();
        self.tokens.retain(|_, v| v.expires_at > now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_token() {
        let mgr = WsBindingTokenManager::new(30);
        let (token, expiry) = mgr.generate_token("tenant-1", "sub-1").unwrap();

        assert!(!token.is_empty());
        assert!(expiry > Utc::now());
    }

    #[test]
    fn test_validate_and_consume_success() {
        let mgr = WsBindingTokenManager::new(30);
        let (token, _) = mgr.generate_token("tenant-1", "sub-1").unwrap();

        let result = mgr.validate_and_consume(&token);
        assert!(result.is_some());

        let binding = result.unwrap();
        assert_eq!(binding.tenant_id, "tenant-1");
        assert_eq!(binding.subscription_id, "sub-1");
        assert_eq!(binding.requester, None);
    }

    #[test]
    fn a_consumed_token_names_its_requester() {
        let mgr = WsBindingTokenManager::new(30);
        let (token, _) = mgr
            .generate_token_for("tenant-1", "sub-1", Some("alice"))
            .unwrap();
        assert_eq!(
            mgr.validate_and_consume(&token),
            Some(WsBinding {
                tenant_id: "tenant-1".to_string(),
                subscription_id: "sub-1".to_string(),
                requester: Some("alice".to_string()),
            })
        );
    }

    #[test]
    fn test_token_single_use() {
        let mgr = WsBindingTokenManager::new(30);
        let (token, _) = mgr.generate_token("tenant-1", "sub-1").unwrap();

        assert!(mgr.validate_and_consume(&token).is_some());
        assert!(mgr.validate_and_consume(&token).is_none());
    }

    /// A requester has at most `MAX_PENDING_TOKENS_PER_REQUESTER` unused tokens
    /// for a subscription; using one frees a place, and the cap is per
    /// subscription. Callers without an identity are one requester.
    #[test]
    fn a_requester_has_at_most_the_pending_token_cap() {
        let mgr = WsBindingTokenManager::new(30);
        let tokens: Vec<String> = (0..MAX_PENDING_TOKENS_PER_REQUESTER)
            .map(|_| mgr.generate_token("t1", "sub-1").unwrap().0)
            .collect();
        assert!(mgr.generate_token("t1", "sub-1").is_none());
        assert!(mgr.generate_token("t1", "sub-2").is_some());
        assert!(mgr.generate_token("t2", "sub-1").is_some());

        assert!(mgr.validate_and_consume(&tokens[0]).is_some());
        assert!(mgr.generate_token("t1", "sub-1").is_some());
    }

    /// A requester at its cap keeps no other requester, identified or not,
    /// from obtaining a token.
    #[test]
    fn a_requester_at_its_cap_does_not_refuse_another() {
        let mgr = WsBindingTokenManager::new(30);
        for _ in 0..MAX_PENDING_TOKENS_PER_REQUESTER {
            assert!(
                mgr.generate_token_for("t1", "sub-1", Some("mallory"))
                    .is_some()
            );
        }
        assert!(
            mgr.generate_token_for("t1", "sub-1", Some("mallory"))
                .is_none()
        );
        assert!(
            mgr.generate_token_for("t1", "sub-1", Some("owner"))
                .is_some()
        );
        assert!(mgr.generate_token("t1", "sub-1").is_some());
    }

    /// All requesters together have at most
    /// `MAX_PENDING_TOKENS_PER_SUBSCRIPTION` unused tokens.
    #[test]
    fn a_subscription_has_at_most_the_total_pending_token_cap() {
        let mgr = WsBindingTokenManager::new(30);
        for i in 0..MAX_PENDING_TOKENS_PER_SUBSCRIPTION {
            let requester = format!("user-{}", i / MAX_PENDING_TOKENS_PER_REQUESTER);
            assert!(
                mgr.generate_token_for("t1", "sub-1", Some(&requester))
                    .is_some(),
                "token {i} fits"
            );
        }
        assert!(
            mgr.generate_token_for("t1", "sub-1", Some("late"))
                .is_none()
        );
        assert!(
            mgr.generate_token_for("t1", "sub-2", Some("late"))
                .is_some()
        );
    }

    #[test]
    fn test_invalid_token() {
        let mgr = WsBindingTokenManager::new(30);
        assert!(mgr.validate_and_consume("nonexistent-token").is_none());
    }

    #[test]
    fn test_expired_token() {
        let mgr = WsBindingTokenManager::new(0);
        let (token, _) = mgr.generate_token("tenant-1", "sub-1").unwrap();

        // Token expires immediately (0-second lifetime).
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(mgr.validate_and_consume(&token).is_none());
    }

    #[test]
    fn test_cleanup_expired() {
        let mgr = WsBindingTokenManager::new(0);
        mgr.generate_token("t1", "s1").unwrap();
        mgr.generate_token("t1", "s2").unwrap();

        std::thread::sleep(std::time::Duration::from_millis(10));
        mgr.cleanup_expired();

        assert_eq!(mgr.tokens.len(), 0);
    }
}
