//! PostgreSQL implementation of the [`SubscriptionAuthorityStore`] (#3021).
//!
//! One row per (tenant, Subscription id) in `subscription_authority`, created
//! by the v58 migration: the record as JSONB, and a native `recorded_at` for
//! the bounded removal. Every operation is a single statement.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::PostgresBackend;
use crate::core::subscription_authority::{SubscriptionAuthority, SubscriptionAuthorityStore};
use crate::error::{QueryErrorExt, StorageResult};
use crate::tenant::TenantContext;

/// The v57 -> v58 migration body.
pub(super) const CREATE_TABLE_SQL: &str = "
    CREATE TABLE IF NOT EXISTS subscription_authority (
        tenant_id TEXT NOT NULL,
        subscription_id TEXT NOT NULL,
        data JSONB NOT NULL,
        recorded_at TIMESTAMPTZ NOT NULL,
        PRIMARY KEY (tenant_id, subscription_id)
    );";

/// Deletes every record of `tenant_id`, inside the caller's transaction
/// (tenant purge).
pub(super) async fn purge_tenant_in_txn(
    txn: &deadpool_postgres::Transaction<'_>,
    tenant_id: &str,
) -> StorageResult<()> {
    txn.execute(
        "DELETE FROM subscription_authority WHERE tenant_id = $1",
        &[&tenant_id],
    )
    .await
    .or_query_error("purge subscription authority")?;
    Ok(())
}

#[async_trait]
impl SubscriptionAuthorityStore for PostgresBackend {
    async fn record(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        authority: &SubscriptionAuthority,
    ) -> StorageResult<()> {
        let tenant_id = tenant.tenant_id().as_str();
        let data = serde_json::to_value(authority)?;
        let client = self.get_client().await?;
        client
            .execute(
                "INSERT INTO subscription_authority (tenant_id, subscription_id, data, recorded_at)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (tenant_id, subscription_id) DO UPDATE SET
                     data = EXCLUDED.data, recorded_at = EXCLUDED.recorded_at",
                &[&tenant_id, &subscription_id, &data, &authority.recorded_at],
            )
            .await
            .or_query_error("record subscription authority")?;
        Ok(())
    }

    async fn load(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
    ) -> StorageResult<Option<SubscriptionAuthority>> {
        let tenant_id = tenant.tenant_id().as_str();
        let client = self.get_client().await?;
        let row = client
            .query_opt(
                "SELECT data FROM subscription_authority
                  WHERE tenant_id = $1 AND subscription_id = $2",
                &[&tenant_id, &subscription_id],
            )
            .await
            .or_query_error("read subscription authority")?;
        Ok(row
            .map(|row| serde_json::from_value(row.get::<_, Value>(0)))
            .transpose()?)
    }

    async fn remove(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        recorded_by: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let tenant_id = tenant.tenant_id().as_str();
        let client = self.get_client().await?;
        let removed = client
            .execute(
                "DELETE FROM subscription_authority
                  WHERE tenant_id = $1 AND subscription_id = $2 AND recorded_at <= $3",
                &[&tenant_id, &subscription_id, &recorded_by],
            )
            .await
            .or_query_error("remove subscription authority")?;
        Ok(removed > 0)
    }
}
