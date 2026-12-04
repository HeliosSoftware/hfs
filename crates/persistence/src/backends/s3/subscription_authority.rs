//! S3 implementation of the [`SubscriptionAuthorityStore`] (#3021).
//!
//! One JSON object per Subscription under the tenant's
//! `bulk/subscription-authority/` prefix, named by the SHA-256 of the
//! Subscription id, like the provider-side submission objects. The record
//! carries the id as a tripwire against key-derivation regressions.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::backend::{S3Backend, TenantLocation};
use crate::core::subscription_authority::{SubscriptionAuthority, SubscriptionAuthorityStore};
use crate::error::{BackendError, StorageError, StorageResult};
use crate::tenant::TenantContext;

/// The stored form.
#[derive(Debug, Serialize, Deserialize)]
struct AuthorityObject {
    subscription_id: String,
    authority: SubscriptionAuthority,
}

fn object_id(subscription_id: &str) -> String {
    let digest = Sha256::digest(subscription_id.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl S3Backend {
    fn authority_key(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
    ) -> StorageResult<(TenantLocation, String)> {
        let location = self.tenant_location(tenant)?;
        let key = location
            .keyspace
            .subscription_authority_key(&object_id(subscription_id));
        Ok((location, key))
    }

    async fn load_authority_object(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
    ) -> StorageResult<Option<(TenantLocation, String, SubscriptionAuthority)>> {
        let (location, key) = self.authority_key(tenant, subscription_id)?;
        let Some((stored, _)) = self
            .get_json_object::<AuthorityObject>(&location.bucket, &key)
            .await?
        else {
            return Ok(None);
        };
        if stored.subscription_id != subscription_id {
            return Err(StorageError::Backend(BackendError::Internal {
                backend_name: "s3".to_string(),
                message: format!(
                    "subscription authority object {key} belongs to a different Subscription"
                ),
                source: None,
            }));
        }
        Ok(Some((location, key, stored.authority)))
    }

    /// Deletes every record of the tenant (tenant purge).
    pub(super) async fn purge_tenant_subscription_authority(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<()> {
        let location = self.tenant_location(tenant)?;
        let prefix = location.keyspace.subscription_authority_prefix();
        self.delete_prefix(&location.bucket, &prefix).await?;
        Ok(())
    }
}

#[async_trait]
impl SubscriptionAuthorityStore for S3Backend {
    async fn record(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        authority: &SubscriptionAuthority,
    ) -> StorageResult<()> {
        let (location, key) = self.authority_key(tenant, subscription_id)?;
        let body = serde_json::to_vec(&AuthorityObject {
            subscription_id: subscription_id.to_string(),
            authority: authority.clone(),
        })?;
        self.put_json_object(&location.bucket, &key, &body, None, None)
            .await?;
        Ok(())
    }

    async fn load(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
    ) -> StorageResult<Option<SubscriptionAuthority>> {
        Ok(self
            .load_authority_object(tenant, subscription_id)
            .await?
            .map(|(_, _, authority)| authority))
    }

    /// Not atomic: a record written between the read and the delete is
    /// removed. S3 offers no conditional delete to bound it.
    async fn remove(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        recorded_by: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let Some((location, key, authority)) =
            self.load_authority_object(tenant, subscription_id).await?
        else {
            return Ok(false);
        };
        if authority.recorded_at > recorded_by {
            return Ok(false);
        }
        self.client
            .delete_object(&location.bucket, &key)
            .await
            .map_err(|e| self.map_client_error(e))?;
        Ok(true)
    }
}
