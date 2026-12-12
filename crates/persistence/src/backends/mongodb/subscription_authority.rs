//! MongoDB implementation of the [`SubscriptionAuthorityStore`] (#3021).
//!
//! One document per (tenant, Subscription id) in the `subscription_authority`
//! collection, keyed by a compound `_id`, like `secondary_sync_failures`, so
//! the uniqueness a record needs comes from the collection itself: no extra
//! index and no schema-version step. The record is kept as a JSON string,
//! like `user_settings`, beside a BSON `recorded_at` for the bounded removal.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mongodb::bson::{Document, doc};

use super::MongoBackend;
use super::retry::retry_transient;
use crate::core::subscription_authority::{SubscriptionAuthority, SubscriptionAuthorityStore};
use crate::error::{BackendError, StorageError, StorageResult};
use crate::tenant::TenantContext;

/// Name of the collection holding the records.
pub(crate) const SUBSCRIPTION_AUTHORITY_COLLECTION: &str = "subscription_authority";

fn backend_err(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "mongodb".to_string(),
        message,
        source: None,
    })
}

/// The compound `_id`. Field order is part of a document's identity, so it is
/// built in exactly one place.
fn record_id(tenant_id: &str, subscription_id: &str) -> Document {
    doc! { "tenant_id": tenant_id, "subscription_id": subscription_id }
}

fn bson_datetime(at: DateTime<Utc>) -> mongodb::bson::DateTime {
    mongodb::bson::DateTime::from_millis(at.timestamp_millis())
}

impl MongoBackend {
    async fn authority_collection(&self) -> StorageResult<mongodb::Collection<Document>> {
        Ok(self
            .get_database()
            .await?
            .collection::<Document>(SUBSCRIPTION_AUTHORITY_COLLECTION))
    }

    /// Deletes every record of `tenant_id` (tenant purge).
    pub(super) async fn purge_tenant_subscription_authority(
        &self,
        tenant_id: &str,
    ) -> StorageResult<()> {
        let collection = self.authority_collection().await?;
        retry_transient(|| async {
            collection
                .delete_many(doc! { "_id.tenant_id": tenant_id })
                .await
        })
        .await
        .map_err(|e| backend_err(format!("purge subscription authority: {e}")))?;
        Ok(())
    }
}

#[async_trait]
impl SubscriptionAuthorityStore for MongoBackend {
    async fn record(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        authority: &SubscriptionAuthority,
    ) -> StorageResult<()> {
        let id = record_id(tenant.tenant_id().as_str(), subscription_id);
        let data = serde_json::to_string(authority)?;
        let recorded_at = bson_datetime(authority.recorded_at);
        let collection = self.authority_collection().await?;
        retry_transient(|| async {
            collection
                .replace_one(
                    doc! { "_id": id.clone() },
                    doc! { "_id": id.clone(), "data": data.as_str(), "recorded_at": recorded_at },
                )
                .upsert(true)
                .await
        })
        .await
        .map_err(|e| backend_err(format!("record subscription authority: {e}")))?;
        Ok(())
    }

    async fn load(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
    ) -> StorageResult<Option<SubscriptionAuthority>> {
        let id = record_id(tenant.tenant_id().as_str(), subscription_id);
        let collection = self.authority_collection().await?;
        let document =
            retry_transient(|| async { collection.find_one(doc! { "_id": id.clone() }).await })
                .await
                .map_err(|e| backend_err(format!("read subscription authority: {e}")))?;
        let Some(document) = document else {
            return Ok(None);
        };
        let data = document
            .get_str("data")
            .map_err(|e| backend_err(format!("read subscription authority data: {e}")))?;
        Ok(Some(serde_json::from_str(data)?))
    }

    async fn remove(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        recorded_by: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let id = record_id(tenant.tenant_id().as_str(), subscription_id);
        let recorded_by = bson_datetime(recorded_by);
        let collection = self.authority_collection().await?;
        let result = retry_transient(|| async {
            collection
                .delete_one(doc! { "_id": id.clone(), "recorded_at": { "$lte": recorded_by } })
                .await
        })
        .await
        .map_err(|e| backend_err(format!("remove subscription authority: {e}")))?;
        Ok(result.deleted_count > 0)
    }
}
