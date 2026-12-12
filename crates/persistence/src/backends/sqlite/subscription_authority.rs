//! SQLite implementation of the [`SubscriptionAuthorityStore`] (#3021).
//!
//! One row per (tenant, Subscription id) in `subscription_authority`, created
//! by the v51 migration: the record as JSON, and `recorded_at` as fixed-width
//! RFC 3339 text for the bounded removal.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use super::SqliteBackend;
use super::bulk_submit::retry_bookkeeping_on_busy_async;
use crate::core::subscription_authority::{
    SubscriptionAuthority, SubscriptionAuthorityStore, authority_timestamp,
};
use crate::error::{QueryErrorExt, StorageResult};
use crate::tenant::TenantContext;

/// How long a write may retry a shared-cache lock conflict.
const LOCK_RETRY_BUDGET: Duration = Duration::from_secs(5);

/// Creates the table. The body of the v50 -> v51 migration.
pub(crate) fn create_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS subscription_authority (
             tenant_id TEXT NOT NULL,
             subscription_id TEXT NOT NULL,
             data TEXT NOT NULL,
             recorded_at TEXT NOT NULL,
             PRIMARY KEY (tenant_id, subscription_id)
         );",
    )
}

/// Deletes every record of `tenant_id`, inside the caller's transaction
/// (tenant purge).
pub(crate) fn purge_tenant_in_txn(conn: &Connection, tenant_id: &str) -> StorageResult<()> {
    conn.execute(
        "DELETE FROM subscription_authority WHERE tenant_id = ?1",
        params![tenant_id],
    )
    .or_query_error("purge subscription authority")?;
    Ok(())
}

#[async_trait]
impl SubscriptionAuthorityStore for SqliteBackend {
    async fn record(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        authority: &SubscriptionAuthority,
    ) -> StorageResult<()> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let subscription_id = subscription_id.to_string();
        let data = serde_json::to_string(authority)?;
        let recorded_at = authority_timestamp(authority.recorded_at);
        retry_bookkeeping_on_busy_async(
            self,
            "record subscription authority",
            LOCK_RETRY_BUDGET,
            || {
                let tenant_id = tenant_id.clone();
                let subscription_id = subscription_id.clone();
                let data = data.clone();
                let recorded_at = recorded_at.clone();
                move |conn: &Connection| {
                    conn.execute(
                        "INSERT INTO subscription_authority
                             (tenant_id, subscription_id, data, recorded_at)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (tenant_id, subscription_id) DO UPDATE SET
                             data = ?3, recorded_at = ?4",
                        params![tenant_id, subscription_id, data, recorded_at],
                    )
                    .or_query_error("record subscription authority")?;
                    Ok(())
                }
            },
        )
        .await
    }

    async fn load(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
    ) -> StorageResult<Option<SubscriptionAuthority>> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let subscription_id = subscription_id.to_string();
        let data: Option<String> = self
            .run_blocking(move |conn: &Connection| {
                conn.query_row(
                    "SELECT data FROM subscription_authority
                      WHERE tenant_id = ?1 AND subscription_id = ?2",
                    params![tenant_id, subscription_id],
                    |row| row.get(0),
                )
                .optional()
                .or_query_error("read subscription authority")
            })
            .await?;
        Ok(data.map(|data| serde_json::from_str(&data)).transpose()?)
    }

    async fn remove(
        &self,
        tenant: &TenantContext,
        subscription_id: &str,
        recorded_by: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let subscription_id = subscription_id.to_string();
        let recorded_by = authority_timestamp(recorded_by);
        retry_bookkeeping_on_busy_async(
            self,
            "remove subscription authority",
            LOCK_RETRY_BUDGET,
            || {
                let tenant_id = tenant_id.clone();
                let subscription_id = subscription_id.clone();
                let recorded_by = recorded_by.clone();
                move |conn: &Connection| {
                    let removed = conn
                        .execute(
                            "DELETE FROM subscription_authority
                              WHERE tenant_id = ?1 AND subscription_id = ?2
                                AND recorded_at <= ?3",
                            params![tenant_id, subscription_id, recorded_by],
                        )
                        .or_query_error("remove subscription authority")?;
                    Ok(removed > 0)
                }
            },
        )
        .await
    }
}
