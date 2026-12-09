//! Stored copies of ViewDefinitions ("materialized views") for SQL Queries.
//!
//! A SQL Query on PostgreSQL reads each `depends-on` ViewDefinition as a
//! common table expression over `resources`, so every run extracts every
//! column from every JSON document of the type, and joins carry whole
//! documents. This module keeps the rows of each stored ViewDefinition in an
//! ordinary table instead (`hfs_sof_views.v<key>_<n>`), which a query reads
//! in place of compiling the view. The SQL of those tables comes from
//! [`crate::sof::stored_view`]; the query side is `sof::postgres_native`.
//!
//! These are plain tables, not PostgreSQL `MATERIALIZED VIEW`s: those can
//! only be refreshed whole, and the copies here are current as of every
//! commit.
//!
//! ## How a table stays current
//!
//! Statement-level triggers on `resources` call
//! `hfs_sof_views_maintain()`. For every stored view of a (tenant, resource
//! type) the statement wrote, the function replaces the rows of the written
//! resources, inside the writing transaction. Every write path is covered,
//! including ones added later and other HFS nodes, because the database runs
//! the trigger, not the code that issued the write.
//!
//! A view whose SQL fails on some resource does not fail the write: the
//! function catches the error and marks the view `failed`, which sends
//! queries back to the live path (where the same resource fails the same
//! way, in the query).
//!
//! ## Bulk loads
//!
//! A transaction that sets `hfs.sof_views_defer = on` skips maintenance. The
//! function records the (tenant, resource type) it wrote in
//! `sof_stored_view_stale` instead; while such a row exists the stored views
//! of that type are not read, and once writes of the type have been quiet for
//! ten seconds the reconciler rebuilds them and removes the rows it saw
//! before the rebuild started.
//!
//! ## How a table is built without losing a concurrent write
//!
//! | step | catalog status | what a concurrent write does |
//! |---|---|---|
//! | create the table, register it | `building` | records its resource ids in `sof_stored_view_pending` |
//! | wait for writers already running | | |
//! | fill the table from one snapshot | | |
//! | index, analyze, flip | `catchup` | maintains the table itself |
//! | wait for writers already running | | |
//! | replay the pending ids | | |
//! | flip | `ready` | maintains the table itself; queries read it |
//!
//! The waits matter: a writer whose trigger ran before a status change
//! committed acted on the old status, and may commit after the next step has
//! looked. Waiting until every transaction that was running at the change has
//! ended closes that window without taking a lock that would stall writes.
//! The replay locks each pending resource row (`FOR SHARE`) before it
//! replaces the rows, so it never recomputes from a version a concurrent
//! writer is about to supersede.
//!
//! ## Reconciling
//!
//! [`PostgresBackend::reconcile_stored_views`] makes the catalog match the
//! stored ViewDefinitions of every tenant: it builds a table for a new or
//! changed view (or one whose generated SQL changed with an upgrade),
//! rebuilds after a bulk load, retries a failed view, and drops the table of
//! a deleted one. One node reconciles at a time (a session advisory lock).
//!
//! ## When a pass runs
//!
//! Passes run on an interval, and at once when a ViewDefinition is written:
//! the trigger function sends a `NOTIFY`, which
//! [`PostgresBackend::listen_stored_views`] turns into a
//! [`PostgresBackend::stored_views_changed`]. Every node gets it, so the one
//! that holds the reconcile lock runs another pass after the current one and
//! the write that came too late for that pass is not left to the interval.
//!
//! A SQL Query that needs a view written moments ago waits for its table
//! ([`PostgresBackend::set_stored_views_wait`]); see `sof::postgres_native`.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use serde_json::Value;
use tokio_postgres::AsyncMessage;
use tracing::{debug, info, warn};

use crate::core::sof_runner::{SofError, view_definition_key};
use crate::error::{BackendError, StorageError, StorageResult};
use crate::sof::stored_view::{
    CATALOG_TABLE, DEFER_SETTING, MAINTAIN_SUFFIX, NOTIFY_CHANNEL, PENDING_TABLE, RID, SCHEMA,
    STALE_TABLE, StoredViewPlan, maintain_function, plan_stored_view, qualified_table,
};

use super::PostgresBackend;

/// Advisory-lock namespace of stored views ("HFSV").
const LOCK_NAMESPACE: i32 = 0x4846_5356;
/// Session lock: the one reconciler.
const RECONCILE_LOCK_KEY: i32 = 1;
/// Transaction lock: installing or removing the catalog and triggers.
const INSTALL_LOCK_KEY: i32 = 2;

const MAINTAIN_FUNCTION: &str = "hfs_sof_views_maintain";
const TRUNCATE_FUNCTION: &str = "hfs_sof_views_truncated";

/// The statement triggers on `resources`: name, event, transition table.
const TRIGGERS: &[(&str, &str, &str)] = &[
    ("hfs_sof_views_insert", "INSERT", "NEW TABLE"),
    ("hfs_sof_views_update", "UPDATE", "NEW TABLE"),
    ("hfs_sof_views_delete", "DELETE", "OLD TABLE"),
];
const TRUNCATE_TRIGGER: &str = "hfs_sof_views_truncate";

/// How long writes of a resource type must have been quiet before the views
/// a bulk load left stale are rebuilt.
const STALE_QUIET_SECS: f64 = 10.0;
/// How long a failed view waits before it is built again.
const FAILED_RETRY_SECS: f64 = 300.0;
/// How long a build waits for the transactions running at a status change.
const WRITER_WAIT: Duration = Duration::from_secs(300);
/// Idle time before the listener's connection is probed.
const LISTENER_KEEPALIVE: Duration = Duration::from_secs(60);
/// Resource ids replayed per transaction.
const REPLAY_BATCH: i64 = 2_000;

fn pg_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "postgres".to_string(),
        message,
        source: None,
    })
}

fn db(context: &str) -> impl Fn(tokio_postgres::Error) -> StorageError + '_ {
    move |e| pg_error(format!("stored views: {context}: {e}"))
}

/// What one reconcile pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StoredViewsReport {
    /// Another node holds the reconcile lock; nothing was examined.
    pub skipped: bool,
    /// Tables built or rebuilt.
    pub built: usize,
    /// Builds that failed (the views stay on the live path).
    pub failed: usize,
    /// Views the SQL compiler cannot store.
    pub unsupported: usize,
    /// Tables dropped because their ViewDefinition is gone.
    pub dropped: usize,
    /// Views left stale because their resource type is still being written
    /// by a bulk load.
    pub waiting: usize,
}

fn catalog_ddl() -> String {
    format!(
        "CREATE SCHEMA IF NOT EXISTS {SCHEMA};
         CREATE TABLE IF NOT EXISTS {CATALOG_TABLE} (
             view_key BIGSERIAL PRIMARY KEY,
             tenant_id TEXT NOT NULL,
             view_id TEXT NOT NULL,
             resource_type TEXT NOT NULL,
             definition_key TEXT NOT NULL,
             fhir_version TEXT NOT NULL,
             sql_fingerprint TEXT NOT NULL,
             columns JSONB NOT NULL,
             table_name TEXT,
             status TEXT NOT NULL,
             error TEXT,
             updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
             UNIQUE (tenant_id, view_id)
         );
         CREATE INDEX IF NOT EXISTS idx_sof_stored_views_type
             ON {CATALOG_TABLE} (tenant_id, resource_type);
         CREATE INDEX IF NOT EXISTS idx_sof_stored_views_definition
             ON {CATALOG_TABLE} (tenant_id, definition_key);
         CREATE TABLE IF NOT EXISTS {PENDING_TABLE} (
             view_key BIGINT NOT NULL,
             rid TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_sof_stored_view_pending
             ON {PENDING_TABLE} (view_key);
         CREATE TABLE IF NOT EXISTS {STALE_TABLE} (
             stale_id BIGSERIAL PRIMARY KEY,
             tenant_id TEXT NOT NULL,
             resource_type TEXT NOT NULL,
             noted_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
         );
         CREATE INDEX IF NOT EXISTS idx_sof_stored_view_stale
             ON {STALE_TABLE} (tenant_id, resource_type);"
    )
}

/// The trigger function. `hfs_changed` is the transition table of the
/// statement: the rows it inserted or updated, or the rows it deleted.
///
/// `EXCEPTION WHEN OTHERS` does not catch a cancelled statement, so a
/// statement timeout still ends the write.
fn maintain_function_ddl() -> String {
    format!(
        "CREATE OR REPLACE FUNCTION {MAINTAIN_FUNCTION}() RETURNS trigger
         LANGUAGE plpgsql AS $hfs$
         DECLARE
             v record;
             ids text[];
         BEGIN
             -- Delivered when the transaction commits, once however many
             -- statements of it wrote one.
             IF EXISTS (SELECT 1 FROM hfs_changed c
                         WHERE c.resource_type = 'ViewDefinition') THEN
                 PERFORM pg_notify('{NOTIFY_CHANNEL}', '');
             END IF;
             IF NOT EXISTS (SELECT 1 FROM {CATALOG_TABLE}
                             WHERE status IN ('building', 'catchup', 'ready')) THEN
                 RETURN NULL;
             END IF;
             IF current_setting('{DEFER_SETTING}', true) = 'on' THEN
                 -- One row per (tenant, type) per transaction. Rows of other
                 -- transactions are not reused: a rebuild may be about to
                 -- remove them.
                 INSERT INTO {STALE_TABLE} (tenant_id, resource_type)
                 SELECT DISTINCT c.tenant_id, c.resource_type
                   FROM hfs_changed c
                  WHERE EXISTS (SELECT 1 FROM {CATALOG_TABLE} s
                                 WHERE s.tenant_id = c.tenant_id
                                   AND s.resource_type = c.resource_type
                                   AND s.status IN ('building', 'catchup', 'ready'))
                    AND NOT EXISTS (SELECT 1 FROM {STALE_TABLE} d
                                     WHERE d.tenant_id = c.tenant_id
                                       AND d.resource_type = c.resource_type
                                       AND d.xmin = pg_current_xact_id()::xid);
                 RETURN NULL;
             END IF;
             FOR v IN
                 SELECT s.view_key, s.tenant_id, s.resource_type, s.status, s.table_name
                   FROM {CATALOG_TABLE} s
                  WHERE s.status IN ('building', 'catchup', 'ready')
                    AND (s.tenant_id, s.resource_type) IN
                        (SELECT DISTINCT c.tenant_id, c.resource_type FROM hfs_changed c)
             LOOP
                 SELECT array_agg(c.id) INTO ids
                   FROM hfs_changed c
                  WHERE c.tenant_id = v.tenant_id AND c.resource_type = v.resource_type;
                 IF v.status = 'building' THEN
                     INSERT INTO {PENDING_TABLE} (view_key, rid)
                     SELECT v.view_key, unnest(ids);
                 ELSE
                     BEGIN
                         EXECUTE format('SELECT {SCHEMA}.%I($1)', v.table_name || '{MAINTAIN_SUFFIX}')
                           USING ids;
                     EXCEPTION WHEN OTHERS THEN
                         UPDATE {CATALOG_TABLE}
                            SET status = 'failed', error = SQLERRM, updated_at = now()
                          WHERE view_key = v.view_key
                            AND status = v.status
                            AND table_name IS NOT DISTINCT FROM v.table_name;
                     END;
                 END IF;
             END LOOP;
             RETURN NULL;
         END
         $hfs$;
         CREATE OR REPLACE FUNCTION {TRUNCATE_FUNCTION}() RETURNS trigger
         LANGUAGE plpgsql AS $hfs$
         BEGIN
             INSERT INTO {STALE_TABLE} (tenant_id, resource_type)
             SELECT DISTINCT tenant_id, resource_type FROM {CATALOG_TABLE}
              WHERE status IN ('building', 'catchup', 'ready');
             RETURN NULL;
         END
         $hfs$;"
    )
}

/// One row of the catalog.
#[derive(Debug, Clone)]
struct CatalogRow {
    view_key: i64,
    tenant_id: String,
    view_id: String,
    definition_key: String,
    fhir_version: String,
    sql_fingerprint: String,
    table_name: Option<String>,
    status: String,
    /// Seconds since the row last changed.
    age_secs: f64,
}

/// A stored ViewDefinition resource.
struct StoredDefinition {
    tenant_id: String,
    view_id: String,
    view: Value,
}

/// Why a view is (re)built, for the log line.
#[derive(Debug, Clone, Copy)]
enum BuildReason {
    New,
    DefinitionChanged,
    SqlChanged,
    Interrupted,
    RetryAfterFailure,
    BulkLoad,
}

impl PostgresBackend {
    /// Whether SQL Queries may read stored views (set by
    /// [`enable_stored_views`](Self::enable_stored_views)).
    pub fn stored_views_enabled(&self) -> bool {
        self.stored_views.enabled()
    }

    /// Lets a SQL Query wait for the stored view of a ViewDefinition that was
    /// written less than `wait` ago, instead of compiling it at once. Zero,
    /// the default, never waits. For a process that reconciles; without one,
    /// the wait is for nothing.
    pub fn set_stored_views_wait(&self, wait: Duration) {
        self.stored_views.set_wait(wait);
    }

    /// Returns when a reconcile pass should run before its interval is up. A
    /// request made while nothing waited here is kept.
    pub async fn stored_views_changed(&self) {
        self.stored_views.woken().await;
    }

    /// Listens for written ViewDefinitions on a connection of its own (not
    /// one of the pool's) and reports each through
    /// [`stored_views_changed`](Self::stored_views_changed). Returns only
    /// when the connection fails or ends; call it again then.
    pub async fn listen_stored_views(&self) -> StorageResult<()> {
        let (config, tls) = Self::connection_config(self.config())?;
        let mut config = self
            .config()
            .tls_settings()
            .driver_config(&config)
            .map_err(|e| pg_error(format!("stored views: listener configuration: {e}")))?;
        // Nothing is ever sent on this connection, so only keepalives notice
        // that its peer is gone.
        config.keepalives_idle(LISTENER_KEEPALIVE);
        let connect_timeout = Duration::from_secs(self.config().connect_timeout_secs);
        let (client, mut connection) = tokio::time::timeout(connect_timeout, config.connect(tls))
            .await
            .map_err(|_| pg_error("stored views: listener connect timed out".to_string()))?
            .map_err(db("listener connect"))?;
        let mut messages = futures::stream::poll_fn(|cx| connection.poll_message(cx));
        let listen_sql = format!("LISTEN {NOTIFY_CHANNEL}");
        // The driver sends a statement only while the connection is polled.
        let listen = client.batch_execute(&listen_sql);
        tokio::pin!(listen);
        let mut listening = false;
        loop {
            tokio::select! {
                result = &mut listen, if !listening => {
                    result.map_err(db("listen"))?;
                    listening = true;
                    // Whatever was written while nothing listened.
                    self.stored_views.wake();
                }
                message = messages.next() => match message {
                    Some(Ok(AsyncMessage::Notification(_))) => self.stored_views.wake(),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(db("listener connection")(e)),
                    None => {
                        return Err(pg_error("stored views: listener connection closed".to_string()));
                    }
                },
            }
        }
    }

    /// Creates the catalog, the trigger functions and the triggers on
    /// `resources` if they are missing, and lets SQL Queries read stored
    /// views. Idempotent, and safe to call from several nodes at once.
    ///
    /// Creating a trigger takes a lock on `resources` that waits for running
    /// writes and holds up new ones meanwhile; it is requested with a 10 s
    /// `lock_timeout`, so a busy database fails this call instead of
    /// stalling. Call it again later.
    pub async fn enable_stored_views(&self) -> StorageResult<()> {
        let mut client = self.get_client().await?;
        let tx = client.transaction().await.map_err(db("begin install"))?;
        tx.batch_execute(&format!(
            "SET LOCAL lock_timeout = '10s';
             SELECT pg_advisory_xact_lock({LOCK_NAMESPACE}, {INSTALL_LOCK_KEY})"
        ))
        .await
        .map_err(db("install lock"))?;
        tx.batch_execute(&catalog_ddl())
            .await
            .map_err(db("create catalog"))?;
        tx.batch_execute(&maintain_function_ddl())
            .await
            .map_err(db("create trigger functions"))?;
        let existing: HashSet<String> = tx
            .query(
                "SELECT tgname::text FROM pg_trigger
                  WHERE tgrelid = to_regclass('resources') AND NOT tgisinternal",
                &[],
            )
            .await
            .map_err(db("list triggers"))?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for (name, event, transition) in TRIGGERS {
            if !existing.contains(*name) {
                tx.batch_execute(&format!(
                    "CREATE TRIGGER {name} AFTER {event} ON resources
                         REFERENCING {transition} AS hfs_changed
                         FOR EACH STATEMENT EXECUTE FUNCTION {MAINTAIN_FUNCTION}()"
                ))
                .await
                .map_err(db("create trigger"))?;
            }
        }
        if !existing.contains(TRUNCATE_TRIGGER) {
            tx.batch_execute(&format!(
                "CREATE TRIGGER {TRUNCATE_TRIGGER} AFTER TRUNCATE ON resources
                     FOR EACH STATEMENT EXECUTE FUNCTION {TRUNCATE_FUNCTION}()"
            ))
            .await
            .map_err(db("create truncate trigger"))?;
        }
        tx.commit().await.map_err(db("commit install"))?;
        self.stored_views.set_enabled(true);
        Ok(())
    }

    /// Removes the triggers, the catalog and every stored view table, if they
    /// exist, and sends SQL Queries back to compiling every view. Returns
    /// whether anything was removed.
    ///
    /// For a deployment that turns the feature off: without this, the
    /// triggers of an earlier run would keep maintaining tables no query
    /// reads.
    pub async fn disable_stored_views(&self) -> StorageResult<bool> {
        self.stored_views.set_enabled(false);
        let mut client = self.get_client().await?;
        let installed: bool = client
            .query_one(
                &format!(
                    "SELECT to_regclass('{CATALOG_TABLE}') IS NOT NULL
                         OR to_regproc('{MAINTAIN_FUNCTION}') IS NOT NULL"
                ),
                &[],
            )
            .await
            .map_err(db("probe"))?
            .get(0);
        if !installed {
            return Ok(false);
        }
        let tx = client.transaction().await.map_err(db("begin removal"))?;
        let mut sql = format!(
            "SET LOCAL lock_timeout = '10s';
             SELECT pg_advisory_xact_lock({LOCK_NAMESPACE}, {INSTALL_LOCK_KEY});"
        );
        for (name, _, _) in TRIGGERS {
            sql.push_str(&format!("DROP TRIGGER IF EXISTS {name} ON resources;"));
        }
        sql.push_str(&format!(
            "DROP TRIGGER IF EXISTS {TRUNCATE_TRIGGER} ON resources;
             DROP FUNCTION IF EXISTS {MAINTAIN_FUNCTION}();
             DROP FUNCTION IF EXISTS {TRUNCATE_FUNCTION}();
             DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             DROP TABLE IF EXISTS {PENDING_TABLE};
             DROP TABLE IF EXISTS {STALE_TABLE};
             DROP TABLE IF EXISTS {CATALOG_TABLE};"
        ));
        tx.batch_execute(&sql).await.map_err(db("remove"))?;
        tx.commit().await.map_err(db("commit removal"))?;
        Ok(true)
    }

    /// One reconcile pass; see the module documentation. Does nothing (and
    /// says so in the report) when another node is reconciling, or before
    /// [`enable_stored_views`](Self::enable_stored_views) has succeeded.
    pub async fn reconcile_stored_views(&self) -> StorageResult<StoredViewsReport> {
        if !self.stored_views_enabled() {
            return Ok(StoredViewsReport {
                skipped: true,
                ..Default::default()
            });
        }
        // The lock is held by this session, so the whole pass uses one
        // connection.
        let mut client = self.get_client().await?;
        let locked: bool = client
            .query_one(
                "SELECT pg_try_advisory_lock($1, $2)",
                &[&LOCK_NAMESPACE, &RECONCILE_LOCK_KEY],
            )
            .await
            .map_err(db("reconcile lock"))?
            .get(0);
        if !locked {
            return Ok(StoredViewsReport {
                skipped: true,
                ..Default::default()
            });
        }
        let result = self.reconcile_locked(&mut client).await;
        if let Err(e) = client
            .execute(
                "SELECT pg_advisory_unlock($1, $2)",
                &[&LOCK_NAMESPACE, &RECONCILE_LOCK_KEY],
            )
            .await
        {
            // Closing the connection releases the lock.
            warn!(error = %e, "stored views: could not release the reconcile lock; closing the connection");
            let _ = deadpool_postgres::Object::take(client);
        }
        result
    }

    async fn reconcile_locked(
        &self,
        client: &mut deadpool_postgres::Client,
    ) -> StorageResult<StoredViewsReport> {
        let mut report = StoredViewsReport::default();
        let fhir_version = self.config().fhir_version;
        let version_text = fhir_version.as_mime_param();

        let definitions: Vec<StoredDefinition> = client
            .query(
                "SELECT tenant_id, id, data FROM resources
                  WHERE resource_type = 'ViewDefinition' AND is_deleted = false
                  ORDER BY tenant_id, id",
                &[],
            )
            .await
            .map_err(db("read ViewDefinitions"))?
            .iter()
            .map(|row| StoredDefinition {
                tenant_id: row.get(0),
                view_id: row.get(1),
                view: row.get(2),
            })
            .collect();
        let mut catalog: HashMap<(String, String), CatalogRow> = client
            .query(
                &format!(
                    "SELECT view_key, tenant_id, view_id, definition_key,
                            fhir_version, sql_fingerprint, table_name, status,
                            EXTRACT(EPOCH FROM (now() - updated_at))::float8
                       FROM {CATALOG_TABLE}"
                ),
                &[],
            )
            .await
            .map_err(db("read catalog"))?
            .iter()
            .map(|row| {
                let entry = CatalogRow {
                    view_key: row.get(0),
                    tenant_id: row.get(1),
                    view_id: row.get(2),
                    definition_key: row.get(3),
                    fhir_version: row.get(4),
                    sql_fingerprint: row.get(5),
                    table_name: row.get(6),
                    status: row.get(7),
                    age_secs: row.get(8),
                };
                ((entry.tenant_id.clone(), entry.view_id.clone()), entry)
            })
            .collect();
        // (tenant, type) a bulk load left stale -> whether its writes are quiet.
        let stale: HashMap<(String, String), bool> = client
            .query(
                &format!(
                    "SELECT tenant_id, resource_type,
                            EXTRACT(EPOCH FROM (clock_timestamp() - max(noted_at)))::float8 >= $1
                       FROM {STALE_TABLE} GROUP BY tenant_id, resource_type"
                ),
                &[&STALE_QUIET_SECS],
            )
            .await
            .map_err(db("read stale types"))?
            .iter()
            .map(|row| ((row.get(0), row.get(1)), row.get(2)))
            .collect();

        for definition in &definitions {
            let key = (definition.tenant_id.clone(), definition.view_id.clone());
            let existing = catalog.remove(&key);
            let definition_key = view_definition_key(&definition.view);
            let plan = match plan_stored_view(&definition.view, fhir_version, &definition.tenant_id)
            {
                Ok(plan) => plan,
                Err(SofError::Uncompilable { reason })
                | Err(SofError::InvalidViewDefinition(reason)) => {
                    report.unsupported += 1;
                    let known = existing.as_ref().is_some_and(|row| {
                        row.status == "unsupported" && row.definition_key == definition_key
                    });
                    if !known {
                        self.record_unsupported(
                            client,
                            definition,
                            &definition_key,
                            &reason,
                            existing.as_ref(),
                        )
                        .await?;
                    }
                    continue;
                }
                Err(other) => {
                    warn!(tenant = %definition.tenant_id, view = %definition.view_id, error = %other, "stored views: could not plan a view");
                    report.failed += 1;
                    continue;
                }
            };
            let fingerprint = plan.sql_fingerprint();
            let type_key = (definition.tenant_id.clone(), plan.resource_type.clone());
            let reason = match &existing {
                None => Some(BuildReason::New),
                Some(row) if row.definition_key != definition_key => {
                    Some(BuildReason::DefinitionChanged)
                }
                Some(row)
                    if row.sql_fingerprint != fingerprint || row.fhir_version != version_text =>
                {
                    Some(BuildReason::SqlChanged)
                }
                Some(row) => match row.status.as_str() {
                    "ready" => match stale.get(&type_key) {
                        Some(true) => Some(BuildReason::BulkLoad),
                        Some(false) => {
                            report.waiting += 1;
                            None
                        }
                        None => None,
                    },
                    "failed" if row.age_secs >= FAILED_RETRY_SECS => {
                        Some(BuildReason::RetryAfterFailure)
                    }
                    "failed" => None,
                    // This session holds the reconcile lock, so a build in
                    // progress is one that did not finish.
                    _ => Some(BuildReason::Interrupted),
                },
            };
            let Some(reason) = reason else { continue };
            // A build during a bulk load would be thrown away by the next one.
            if stale.get(&type_key) == Some(&false) {
                report.waiting += usize::from(!matches!(reason, BuildReason::BulkLoad));
                continue;
            }
            let started = Instant::now();
            match self
                .build_stored_view(
                    client,
                    definition,
                    &definition_key,
                    &plan,
                    existing.as_ref(),
                )
                .await
            {
                Ok(rows) => {
                    report.built += 1;
                    info!(
                        tenant = %definition.tenant_id,
                        view = %definition.view_id,
                        resource_type = %plan.resource_type,
                        ?reason,
                        rows,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "stored view built"
                    );
                }
                Err(e) => {
                    report.failed += 1;
                    warn!(tenant = %definition.tenant_id, view = %definition.view_id, ?reason, error = %e, "stored view build failed; the view stays on the live path");
                    let _ = client
                        .execute(
                            &format!(
                                "UPDATE {CATALOG_TABLE}
                                    SET status = 'failed', error = $3, updated_at = now()
                                  WHERE tenant_id = $1 AND view_id = $2"
                            ),
                            &[&definition.tenant_id, &definition.view_id, &e.to_string()],
                        )
                        .await;
                }
            }
        }

        // What is left in `catalog` has no ViewDefinition any more.
        for row in catalog.into_values() {
            client
                .execute(
                    &format!("DELETE FROM {CATALOG_TABLE} WHERE view_key = $1"),
                    &[&row.view_key],
                )
                .await
                .map_err(db("delete catalog row"))?;
            client
                .execute(
                    &format!("DELETE FROM {PENDING_TABLE} WHERE view_key = $1"),
                    &[&row.view_key],
                )
                .await
                .map_err(db("delete pending ids"))?;
            if let Some(table) = &row.table_name {
                drop_table(client, table).await?;
            }
            report.dropped += 1;
            info!(tenant = %row.tenant_id, view = %row.view_id, "stored view dropped: its ViewDefinition is gone");
        }

        self.sweep_stored_views(client).await?;
        Ok(report)
    }

    /// Drops tables no catalog row names (a build that died after creating
    /// one) and stale markers of types that have no stored view left.
    async fn sweep_stored_views(&self, client: &deadpool_postgres::Client) -> StorageResult<()> {
        let orphans: Vec<String> = client
            .query(
                &format!(
                    "SELECT t.tablename::text FROM pg_tables t
                      WHERE t.schemaname = '{SCHEMA}'
                        AND NOT EXISTS (SELECT 1 FROM {CATALOG_TABLE} s
                                         WHERE s.table_name = t.tablename)"
                ),
                &[],
            )
            .await
            .map_err(db("list tables"))?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for table in orphans {
            drop_table(client, &table).await?;
        }
        // A maintenance function whose table is gone (the table is dropped
        // second, so this only follows a hand-dropped table).
        let functions: Vec<String> = client
            .query(
                &format!(
                    "SELECT p.proname::text FROM pg_proc p
                       JOIN pg_namespace n ON n.oid = p.pronamespace
                      WHERE n.nspname = '{SCHEMA}'
                        AND right(p.proname, {suffix_len}) = '{MAINTAIN_SUFFIX}'
                        AND NOT EXISTS (
                            SELECT 1 FROM {CATALOG_TABLE} s
                             WHERE s.table_name || '{MAINTAIN_SUFFIX}' = p.proname)",
                    suffix_len = MAINTAIN_SUFFIX.len()
                ),
                &[],
            )
            .await
            .map_err(db("list maintenance functions"))?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for function in functions {
            let table = function
                .strip_suffix(MAINTAIN_SUFFIX)
                .unwrap_or(&function)
                .to_string();
            drop_table(client, &table).await?;
        }
        client
            .execute(
                &format!(
                    "DELETE FROM {STALE_TABLE} d
                      WHERE NOT EXISTS (SELECT 1 FROM {CATALOG_TABLE} s
                                         WHERE s.tenant_id = d.tenant_id
                                           AND s.resource_type = d.resource_type
                                           AND s.status IN ('building', 'catchup', 'ready'))"
                ),
                &[],
            )
            .await
            .map_err(db("sweep stale markers"))?;
        Ok(())
    }

    async fn record_unsupported(
        &self,
        client: &deadpool_postgres::Client,
        definition: &StoredDefinition,
        definition_key: &str,
        reason: &str,
        existing: Option<&CatalogRow>,
    ) -> StorageResult<()> {
        let resource_type = definition
            .view
            .get("resource")
            .and_then(Value::as_str)
            .unwrap_or("");
        client
            .execute(
                &format!(
                    "INSERT INTO {CATALOG_TABLE}
                         (tenant_id, view_id, resource_type, definition_key, fhir_version,
                          sql_fingerprint, columns, status, error)
                     VALUES ($1, $2, $3, $4, $5, '', '[]'::jsonb, 'unsupported', $6)
                     ON CONFLICT (tenant_id, view_id) DO UPDATE
                        SET resource_type = EXCLUDED.resource_type,
                            definition_key = EXCLUDED.definition_key,
                            fhir_version = EXCLUDED.fhir_version,
                            sql_fingerprint = '', columns = '[]'::jsonb,
                            table_name = NULL,
                            status = 'unsupported', error = EXCLUDED.error,
                            updated_at = now()"
                ),
                &[
                    &definition.tenant_id,
                    &definition.view_id,
                    &resource_type,
                    &definition_key,
                    &self.config().fhir_version.as_mime_param(),
                    &reason,
                ],
            )
            .await
            .map_err(db("record unsupported view"))?;
        debug!(tenant = %definition.tenant_id, view = %definition.view_id, reason, "stored views: view cannot be stored; it runs live");
        if let Some(table) = existing.and_then(|row| row.table_name.as_deref()) {
            drop_table(client, table).await?;
        }
        Ok(())
    }

    /// Builds the table of one view, following the steps in the module
    /// documentation. Returns the number of rows the fill wrote.
    async fn build_stored_view(
        &self,
        client: &mut deadpool_postgres::Client,
        definition: &StoredDefinition,
        definition_key: &str,
        plan: &StoredViewPlan,
        existing: Option<&CatalogRow>,
    ) -> StorageResult<u64> {
        let tenant_id = definition.tenant_id.as_str();
        let columns = Value::Array(
            plan.columns
                .iter()
                .map(|c| Value::String(c.name.clone()))
                .collect(),
        );
        let version_text = self.config().fhir_version.as_mime_param();

        // Register the new table. From this commit on, a write records its
        // resource ids as pending.
        let tx = client.transaction().await.map_err(db("begin register"))?;
        let view_key: i64 = tx
            .query_one(
                &format!(
                    "INSERT INTO {CATALOG_TABLE}
                         (tenant_id, view_id, resource_type, definition_key, fhir_version,
                          sql_fingerprint, columns, status, error)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, 'building', NULL)
                     ON CONFLICT (tenant_id, view_id) DO UPDATE
                        SET resource_type = EXCLUDED.resource_type,
                            definition_key = EXCLUDED.definition_key,
                            fhir_version = EXCLUDED.fhir_version,
                            sql_fingerprint = EXCLUDED.sql_fingerprint,
                            columns = EXCLUDED.columns,
                            status = 'building', error = NULL, updated_at = now()
                     RETURNING view_key"
                ),
                &[
                    &tenant_id,
                    &definition.view_id,
                    &plan.resource_type,
                    &definition_key,
                    &version_text,
                    &plan.sql_fingerprint(),
                    &columns,
                ],
            )
            .await
            .map_err(db("register view"))?
            .get(0);
        let generation: i64 = tx
            .query_one(
                "SELECT (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint",
                &[],
            )
            .await
            .map_err(db("clock"))?
            .get(0);
        let table_name = format!("v{view_key}_{generation}");
        let table = qualified_table(&table_name);
        tx.batch_execute(&plan.create_table_sql(&table))
            .await
            .map_err(db("create table"))?;
        tx.batch_execute(&plan.create_maintain_function_sql(&table_name))
            .await
            .map_err(db("create maintenance function"))?;
        tx.execute(
            &format!("UPDATE {CATALOG_TABLE} SET table_name = $2 WHERE view_key = $1"),
            &[&view_key, &table_name],
        )
        .await
        .map_err(db("register table"))?;
        tx.execute(
            &format!("DELETE FROM {PENDING_TABLE} WHERE view_key = $1"),
            &[&view_key],
        )
        .await
        .map_err(db("clear pending ids"))?;
        tx.commit().await.map_err(db("commit register"))?;

        // Writers that ran their trigger before that commit either saw no
        // view or maintained the previous table. Once they have ended, the
        // previous table has no writer left and no later reader.
        wait_for_running_writers(client).await?;
        if let Some(old) = existing.and_then(|row| row.table_name.as_deref()) {
            drop_table(client, old).await?;
        }

        // Fill from one snapshot. The stale markers visible in it belong to
        // bulk loads whose writes the fill reads, so they are the ones this
        // build settles.
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await
            .map_err(db("begin fill"))?;
        tx.batch_execute("SET LOCAL statement_timeout = 0")
            .await
            .map_err(db("fill settings"))?;
        let settled: Vec<i64> = tx
            .query(
                &format!(
                    "SELECT stale_id FROM {STALE_TABLE}
                      WHERE tenant_id = $1 AND resource_type = $2"
                ),
                &[&tenant_id, &plan.resource_type],
            )
            .await
            .map_err(db("read stale markers"))?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let rows = tx
            .execute(&plan.fill_sql(&table), &[])
            .await
            .map_err(db("fill"))?;
        tx.batch_execute(&format!("CREATE INDEX ON {table} ({RID}); ANALYZE {table}"))
            .await
            .map_err(db("index"))?;
        tx.commit().await.map_err(db("commit fill"))?;

        // From this commit on, a write maintains the table itself.
        let flipped = client
            .execute(
                &format!(
                    "UPDATE {CATALOG_TABLE} SET status = 'catchup', updated_at = now()
                      WHERE view_key = $1 AND status = 'building' AND table_name = $2"
                ),
                &[&view_key, &table_name],
            )
            .await
            .map_err(db("flip to catchup"))?;
        if flipped != 1 {
            return Err(pg_error(
                "stored views: the catalog row changed during the build".to_string(),
            ));
        }
        // Writers that still recorded pending ids must end before the replay
        // reads them.
        wait_for_running_writers(client).await?;
        let maintain_sql = format!("SELECT {}($1)", maintain_function(&table_name));
        loop {
            let ids: Vec<String> = client
                .query(
                    &format!(
                        "SELECT DISTINCT rid FROM {PENDING_TABLE} WHERE view_key = $1 LIMIT $2"
                    ),
                    &[&view_key, &REPLAY_BATCH],
                )
                .await
                .map_err(db("read pending ids"))?
                .iter()
                .map(|row| row.get(0))
                .collect();
            if ids.is_empty() {
                break;
            }
            let tx = client.transaction().await.map_err(db("begin replay"))?;
            tx.batch_execute("SET LOCAL statement_timeout = 0")
                .await
                .map_err(db("replay settings"))?;
            // Lock first, in id order: the next statement's snapshot then
            // holds the version no concurrent writer can supersede before
            // this transaction ends.
            tx.execute(
                "SELECT 1 FROM resources
                  WHERE tenant_id = $1 AND resource_type = $2 AND id = ANY($3)
                  ORDER BY id FOR SHARE",
                &[&tenant_id, &plan.resource_type, &ids],
            )
            .await
            .map_err(db("lock pending resources"))?;
            tx.execute(&maintain_sql, &[&ids])
                .await
                .map_err(db("replay"))?;
            tx.execute(
                &format!("DELETE FROM {PENDING_TABLE} WHERE view_key = $1 AND rid = ANY($2)"),
                &[&view_key, &ids],
            )
            .await
            .map_err(db("clear replayed ids"))?;
            tx.commit().await.map_err(db("commit replay"))?;
        }

        let tx = client.transaction().await.map_err(db("begin ready"))?;
        let ready = tx
            .execute(
                &format!(
                    "UPDATE {CATALOG_TABLE} SET status = 'ready', updated_at = now()
                      WHERE view_key = $1 AND status = 'catchup' AND table_name = $2"
                ),
                &[&view_key, &table_name],
            )
            .await
            .map_err(db("flip to ready"))?;
        if ready != 1 {
            // A write failed in the view's SQL meanwhile and marked it failed.
            return Err(pg_error(
                "stored views: the view failed while it was catching up".to_string(),
            ));
        }
        tx.execute(
            &format!("DELETE FROM {STALE_TABLE} WHERE stale_id = ANY($1)"),
            &[&settled],
        )
        .await
        .map_err(db("settle stale markers"))?;
        tx.commit().await.map_err(db("commit ready"))?;
        Ok(rows)
    }
}

/// Drops a stored view's table and its maintenance function.
async fn drop_table(client: &deadpool_postgres::Client, name: &str) -> StorageResult<()> {
    client
        .batch_execute(&format!(
            "DROP FUNCTION IF EXISTS {}(text[]); DROP TABLE IF EXISTS {}",
            maintain_function(name),
            qualified_table(name)
        ))
        .await
        .map_err(db("drop table"))
}

/// Returns once every transaction that had a transaction id when this was
/// called has ended.
///
/// A write gets its id before its trigger runs, so any writer whose trigger
/// read the catalog before the caller's last commit is among them.
async fn wait_for_running_writers(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let horizon: i64 = client
        .query_one("SELECT txid_snapshot_xmax(txid_current_snapshot())", &[])
        .await
        .map_err(db("read transaction horizon"))?
        .get(0);
    let deadline = Instant::now() + WRITER_WAIT;
    loop {
        let ended: bool = client
            .query_one(
                "SELECT txid_snapshot_xmin(txid_current_snapshot()) >= $1",
                &[&horizon],
            )
            .await
            .map_err(db("poll transaction horizon"))?
            .get(0);
        if ended {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(pg_error(format!(
                "stored views: transactions running when the build started were still open \
                 after {} s",
                WRITER_WAIT.as_secs()
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
