//! ResourceStorage and VersionedStorage implementations for PostgreSQL.

use crate::core::transaction::BundleTransactionState;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use deadpool_postgres::GenericClient;
use helios_fhir::FhirVersion;
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::core::history::{
    DifferentialHistoryProvider, HistoryEntry, HistoryMethod, HistoryPage, HistoryParams,
    InstanceHistoryProvider, SystemHistoryProvider, TypeHistoryProvider,
};
use crate::core::transaction::{
    BundleEntry, BundleEntryResult, BundleMethod, BundleProvider, BundleResult, BundleType,
    PatchCandidateValidator, patch_update_result, prepare_bundle_patch,
};
use crate::core::{
    ConditionalCreateResult, ConditionalDeleteResult, ConditionalStorage, ConditionalUpdateResult,
    PurgableStorage, ResourceStorage, SearchProvider, VersionedStorage, bundle_if_match_gate,
    if_match_field_satisfied, normalize_etag,
};
use crate::error::TransactionError;
use crate::error::{
    BackendError, ConcurrencyError, QueryErrorExt, ResourceError, StorageError, StorageResult,
};
use crate::search::SearchParameterExtractor;
use crate::search::reindex::{ReindexIdRange, ReindexSource, ReindexTarget, ResourcePage};
use crate::tenant::{Operation, TenantContext};
use crate::types::Pagination;
use crate::types::SearchQuery;
use crate::types::{CursorValue, Page, PageCursor, PageInfo, StoredResource, merge_update_meta};

use super::PostgresBackend;
use super::bundle_lock_plan::{BundleLockMode, MAX_BUNDLE_LOCK_KEYS, plan_bundle_locks};
use super::cached::{execute_cached, query_cached, query_opt_cached};
use super::cleanup::{GuardedClient, ReindexAdmission};
use super::lock_protocol::{acquire_exclusive_write_gate, acquire_shared_write_locks};
use super::schema::SEARCH_PARAMETER_EPOCH_TABLE;
use super::search::writer::{IndexRow, PostgresSearchIndexWriter};
use super::search_impl::invalid_cursor;

#[cfg(test)]
pub(super) struct ReindexTestHook {
    tenant_id: String,
    panic_first_id: String,
    entered: std::sync::atomic::AtomicUsize,
    barrier: tokio::sync::Barrier,
}

/// Whether a resource being indexed can already have `search_index` rows.
///
/// `Fresh` asserts that nothing is indexed under this id, so the clearing
/// `DELETE` can be skipped — one round trip on paths a bulk import takes for
/// every resource it writes. Two situations establish it:
///
/// - A create that has already inserted the `resources` row — the insert
///   succeeded, so no resource existed under this id, and an index row cannot
///   outlive its resource. Since schema v24 that last part is upheld by the
///   code rather than by a constraint: `purge`, `purge_all` and
///   `purge_tenant_data` each delete the `search_index` rows explicitly before
///   deleting from `resources`. A new deletion path that skipped that would
///   make this assertion false and leave stale rows for a later create to
///   inherit, which is why those call sites carry the obligation in a comment.
/// - A caller that has just run [`PostgresBackend::delete_search_index`], which
///   clears the `search_index` rows and the `resource_fts` row with them.
///
/// Claiming `Fresh` wrongly leaves stale index rows behind — a resource that
/// still matches searches for values it no longer has — so it is an explicit
/// enum rather than a bool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexWrite {
    /// Nothing is indexed under this id.
    Fresh,
    /// The resource may already be indexed; clear it first.
    Replace,
}

#[cfg(test)]
mod reindex_groups_tests {
    use super::*;
    use crate::backends::postgres::PostgresConfig;
    use crate::backends::postgres::lock_protocol::{
        RESOURCE_LOCK_NAMESPACE, resource_key, sorted_resource_keys,
    };
    use crate::tenant::{TenantId, TenantPermissions};
    use futures::FutureExt;
    use serde_json::json;
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::postgres::Postgres;
    use tokio::sync::OnceCell;
    use tokio::time::{Duration, timeout};

    struct SharedPg {
        host: String,
        port: u16,
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    static SHARED_PG: OnceCell<SharedPg> = OnceCell::const_new();

    async fn backend(pool_size: usize) -> PostgresBackend {
        backend_in(pool_size, "postgres").await
    }

    /// A backend over a database of its own, for a test whose rows and
    /// statistics must not leak into the tests sharing `postgres`.
    async fn isolated_backend(pool_size: usize, name: &str) -> PostgresBackend {
        let admin = backend(1).await;
        admin
            .get_client()
            .await
            .expect("admin client")
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .await
            .expect("create database");
        backend_in(pool_size, name).await
    }

    async fn backend_in(pool_size: usize, dbname: &str) -> PostgresBackend {
        let pg = SHARED_PG
            .get_or_init(|| async {
                let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
                let container = crate::container_cleanup::with_cleanup_label(
                    Postgres::default()
                        .with_tag("16-alpine")
                        .with_label("github.run_id", &run_id),
                )
                .start()
                .await
                .expect("start PostgreSQL 16 testcontainer");
                SharedPg {
                    host: container.get_host().await.expect("host").to_string(),
                    port: container.get_host_port_ipv4(5432).await.expect("port"),
                    _container: container,
                }
            })
            .await;
        PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: dbname.into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: pool_size,
            ..Default::default()
        })
        .await
        .expect("backend")
    }

    #[tokio::test]
    async fn single_connection_cleanup() {
        let backend = backend(1).await;
        let mut client = backend.guarded_client().await.expect("client");
        let transaction = client.transaction().await.expect("begin");
        acquire_shared_write_locks(&transaction, "cleanup-one", &[("Patient", "one")])
            .await
            .expect("lock resource");
        drop(transaction);
        drop(client);
        timeout(Duration::from_secs(10), backend.wait_postgres_cleanup())
            .await
            .expect("tracked rollback or discard");
        let client = timeout(Duration::from_secs(10), backend.get_client())
            .await
            .expect("one-connection pool returned")
            .expect("connection usable");
        let value: i32 = client
            .query_one("SELECT 1", &[])
            .await
            .expect("query")
            .get(0);
        assert_eq!(value, 1);
        let observer = self::backend(2).await;
        let observer_client = observer.get_client().await.expect("observer connection");
        let acquired: bool = observer_client
            .query_one(
                "SELECT pg_try_advisory_xact_lock($1, $2)",
                &[
                    &RESOURCE_LOCK_NAMESPACE,
                    &resource_key("cleanup-one", "Patient", "one").unwrap(),
                ],
            )
            .await
            .expect("observe released lock")
            .get(0);
        assert!(acquired, "tracked cleanup must release the server lock");
    }

    #[tokio::test]
    async fn begin_commit_drop_settlement() {
        let backend = backend(1).await;
        let mut client = backend.guarded_client().await.expect("client");
        let transaction = client.transaction().await.expect("begin");
        transaction
            .query_one(
                "SELECT pg_advisory_xact_lock($1, $2)",
                &[
                    &RESOURCE_LOCK_NAMESPACE,
                    &resource_key("commit-one", "Patient", "one").unwrap(),
                ],
            )
            .await
            .expect("lock");
        transaction.commit().await.expect("commit");
        client.mark_settled();
        drop(client);
        timeout(Duration::from_secs(10), backend.wait_postgres_cleanup())
            .await
            .expect("no cleanup pending");
        let second = self::backend(2).await;
        let client = second.get_client().await.expect("independent client");
        let acquired: bool = client
            .query_one(
                "SELECT pg_try_advisory_xact_lock($1, $2)",
                &[
                    &RESOURCE_LOCK_NAMESPACE,
                    &resource_key("commit-one", "Patient", "one").unwrap(),
                ],
            )
            .await
            .expect("try lock")
            .get(0);
        assert!(
            acquired,
            "committed lock must be released to another session"
        );
    }

    #[tokio::test]
    async fn in_flight_commit_drop_settles_before_reuse() {
        let backend = backend(2).await;
        let setup = backend.get_client().await.expect("setup connection");
        setup
            .batch_execute(
                "CREATE TABLE pgi1461_commit_probe (id integer PRIMARY KEY);
                 CREATE FUNCTION pgi1461_commit_delay() RETURNS trigger
                 LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(3); RETURN NEW; END $$;
                 CREATE CONSTRAINT TRIGGER pgi1461_commit_delay_trigger
                 AFTER INSERT ON pgi1461_commit_probe
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
                 EXECUTE FUNCTION pgi1461_commit_delay();",
            )
            .await
            .expect("install commit barrier");
        drop(setup);
        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
        let writer = backend.clone();
        let task = tokio::spawn(async move {
            let mut client = writer.guarded_client().await.expect("writer connection");
            let transaction = client.transaction().await.expect("begin");
            acquire_shared_write_locks(&transaction, "commit-drop", &[("Patient", "commit-drop")])
                .await
                .expect("writer lock");
            transaction
                .execute("INSERT INTO pgi1461_commit_probe VALUES (1)", &[])
                .await
                .expect("deferred trigger insert");
            let pid: i32 = transaction
                .query_one("SELECT pg_backend_pid()", &[])
                .await
                .expect("backend pid")
                .get(0);
            pid_tx.send(pid).expect("observer awaits pid");
            transaction.commit().await.expect("commit response");
            client.mark_settled();
        });
        let pid = timeout(Duration::from_secs(10), pid_rx)
            .await
            .expect("writer reached commit")
            .expect("writer pid");
        let observer = self::backend(2).await;
        let client = observer.get_client().await.expect("observer connection");
        timeout(Duration::from_secs(10), async {
            loop {
                let in_commit: bool = client
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE pid = $1 AND state = 'active' AND query LIKE 'COMMIT%')",
                        &[&pid],
                    )
                    .await
                    .expect("inspect commit")
                    .get(0);
                if in_commit {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("commit entered deferred trigger");
        task.abort();
        let _ = task.await;
        timeout(Duration::from_secs(15), backend.wait_postgres_cleanup())
            .await
            .expect("uncertain commit session discarded");
        let acquired: bool = client
            .query_one(
                "SELECT pg_try_advisory_xact_lock($1, $2)",
                &[
                    &RESOURCE_LOCK_NAMESPACE,
                    &resource_key("commit-drop", "Patient", "commit-drop").unwrap(),
                ],
            )
            .await
            .expect("observe released server lock")
            .get(0);
        assert!(acquired, "server still holds lock after tracked cleanup");
        drop(client);
        let usable = timeout(Duration::from_secs(10), backend.get_client())
            .await
            .expect("pool checkout")
            .expect("usable connection after discard");
        usable
            .query_one("SELECT 1", &[])
            .await
            .expect("usable query");
    }

    #[tokio::test]
    async fn failed_cleanup_discards_broken_session() {
        let backend = backend(1).await;
        let mut client = backend.guarded_client().await.expect("writer connection");
        let transaction = client.transaction().await.expect("begin");
        acquire_shared_write_locks(&transaction, "broken-cleanup", &[("Patient", "broken")])
            .await
            .expect("writer lock");
        let pid: i32 = transaction
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("backend pid")
            .get(0);
        let observer = self::backend(2).await;
        let other = observer.get_client().await.expect("observer connection");
        let terminated: bool = other
            .query_one("SELECT pg_terminate_backend($1)", &[&pid])
            .await
            .expect("terminate broken session")
            .get(0);
        assert!(terminated);
        drop(transaction);
        drop(client);
        timeout(Duration::from_secs(10), backend.wait_postgres_cleanup())
            .await
            .expect("failed rollback discarded the client");
        let acquired: bool = other
            .query_one(
                "SELECT pg_try_advisory_xact_lock($1, $2)",
                &[
                    &RESOURCE_LOCK_NAMESPACE,
                    &resource_key("broken-cleanup", "Patient", "broken").unwrap(),
                ],
            )
            .await
            .expect("observe server lock released")
            .get(0);
        assert!(acquired);
        let replacement = timeout(Duration::from_secs(10), backend.get_client())
            .await
            .expect("pool checkout")
            .expect("replacement connection");
        replacement
            .query_one("SELECT 1", &[])
            .await
            .expect("replacement usable");
    }

    /// The single-key lock path sends the shared gate and the resource key
    /// back to back (`pipelined_gate_and_key`). When the gate statement fails
    /// (here a `lock_timeout` behind a held exclusive gate), the error
    /// reported is the gate's, and the key statement, already on the wire,
    /// takes nothing.
    ///
    /// The "takes nothing" half is checked while the writer is still blocked
    /// on the gate, not after the failure: once the gate statement errors,
    /// PostgreSQL aborts the transaction and releases its transaction-level
    /// advisory locks, so a check made afterwards would pass even if the key
    /// had been taken first. While the gate request waits, the writer must
    /// hold no granted advisory lock and the key must be free.
    #[tokio::test]
    async fn pipelined_gate_failure_reports_the_gate_and_takes_no_key() {
        use crate::backends::postgres::lock_protocol::{TENANT_GATE_NAMESPACE, gate_key};
        use crate::error::{BackendError, StorageError};

        let tenant = "pipelined-gate-fail";
        let backend = backend(1).await;
        let observer = self::backend(2).await;

        // Another session holds the tenant's exclusive gate.
        let mut holder = observer.get_client().await.expect("holder connection");
        let holder_tx = holder.transaction().await.expect("holder begin");
        holder_tx
            .query_one(
                "SELECT pg_advisory_xact_lock($1, $2)",
                &[&TENANT_GATE_NAMESPACE, &gate_key(tenant).unwrap()],
            )
            .await
            .expect("holder takes the exclusive gate");

        // The writer blocks on the gate with a long lock_timeout, so the
        // checks below run while it is still waiting.
        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
        let writer = backend.clone();
        let task = tokio::spawn(async move {
            let mut client = writer.guarded_client().await.expect("writer connection");
            let transaction = client.transaction().await.expect("writer begin");
            transaction
                .batch_execute("SET LOCAL lock_timeout = '5s'")
                .await
                .expect("writer lock_timeout");
            let pid: i32 = transaction
                .query_one("SELECT pg_backend_pid()", &[])
                .await
                .expect("writer pid")
                .get(0);
            pid_tx.send(pid).expect("test awaits pid");
            acquire_shared_write_locks(&transaction, tenant, &[("Patient", "gated")]).await
        });
        let pid = timeout(Duration::from_secs(10), pid_rx)
            .await
            .expect("writer started")
            .expect("writer pid");

        let mut checker = observer.get_client().await.expect("checker connection");
        timeout(Duration::from_secs(4), async {
            loop {
                let waiting: bool = checker
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                          WHERE pid = $1 AND locktype = 'advisory'
                            AND mode = 'ShareLock' AND NOT granted)",
                        &[&pid],
                    )
                    .await
                    .expect("inspect writer wait")
                    .get(0);
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("writer waits on the shared gate");

        // Still blocked on the gate: the key statement, already on the wire,
        // has not run, so the writer holds no advisory lock and the key is
        // free for another session.
        let held: i64 = checker
            .query_one(
                "SELECT count(*) FROM pg_locks
                  WHERE pid = $1 AND locktype = 'advisory' AND granted",
                &[&pid],
            )
            .await
            .expect("inspect writer locks")
            .get(0);
        assert_eq!(held, 0, "the gate-blocked writer holds no advisory lock");
        let check_tx = checker.transaction().await.expect("checker begin");
        let key_free: bool = check_tx
            .query_one(
                "SELECT pg_try_advisory_xact_lock($1, $2)",
                &[
                    &RESOURCE_LOCK_NAMESPACE,
                    &resource_key(tenant, "Patient", "gated").unwrap(),
                ],
            )
            .await
            .expect("try the resource key")
            .get(0);
        assert!(key_free, "the key statement must not have taken the key");
        check_tx.rollback().await.expect("checker releases the key");
        assert!(
            !task.is_finished(),
            "the writer must still be blocked on the gate during the checks"
        );

        // Keep the gate held until the writer's lock_timeout fires.
        let err = timeout(Duration::from_secs(15), task)
            .await
            .expect("writer lock_timeout fired")
            .expect("writer task")
            .expect_err("the gate is held, so the gate statement times out");
        holder_tx.rollback().await.expect("holder rollback");
        match &err {
            StorageError::Backend(BackendError::Internal { message, .. }) => {
                assert!(
                    message.starts_with("failed to acquire shared write gate lock"),
                    "the gate's error is the one reported, got {message:?}"
                );
                assert!(
                    message.contains("55P03"),
                    "the gate's lock_timeout SQLSTATE, got {message:?}"
                );
            }
            other => panic!("expected the gate's Internal lock error, got {other:?}"),
        }

        timeout(Duration::from_secs(10), backend.wait_postgres_cleanup())
            .await
            .expect("failed writer cleaned up");
    }

    #[tokio::test]
    async fn buffer_and_oversized_admission() {
        let backend = backend(2).await.with_reindex_concurrency(4);
        assert_eq!(backend.reindex_width, 2, "pool caps admission");
        let clone = backend.clone();
        let ordinary = backend
            .reindex_admission
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        assert_eq!(clone.reindex_admission.available_permits(), 1);
        let exclusive = clone.reindex_admission.clone().acquire_many_owned(2);
        tokio::pin!(exclusive);
        assert!(
            timeout(Duration::from_millis(30), &mut exclusive)
                .await
                .is_err()
        );
        drop(ordinary);
        let exclusive = timeout(Duration::from_secs(2), exclusive)
            .await
            .expect("oversized lane admitted after ordinary settlement")
            .expect("semaphore open");
        assert_eq!(backend.reindex_admission.available_permits(), 0);
        drop(exclusive);
        assert_eq!(backend.reindex_admission.available_permits(), 2);
    }

    #[tokio::test]
    async fn panic_stops_admission_and_drains() {
        let mut backend = backend(2).await.with_reindex_concurrency(2);
        let tenant = TenantContext::new(
            TenantId::new("panic-reindex-groups"),
            TenantPermissions::full_access(),
        );
        let hook = Arc::new(ReindexTestHook {
            tenant_id: tenant.tenant_id().as_str().to_string(),
            panic_first_id: "p000".to_string(),
            entered: std::sync::atomic::AtomicUsize::new(0),
            barrier: tokio::sync::Barrier::new(2),
        });
        backend.reindex_test_hook = Some(hook.clone());
        let resources: Vec<_> = (0..257)
            .map(|index| {
                StoredResource::new(
                    "Patient",
                    format!("p{index:03}"),
                    tenant.tenant_id().clone(),
                    json!({"resourceType":"Patient","id":format!("p{index:03}")}),
                    FhirVersion::default(),
                )
            })
            .collect();

        let outcome = timeout(
            Duration::from_secs(15),
            std::panic::AssertUnwindSafe(backend.write_search_entries_page(&tenant, &resources))
                .catch_unwind(),
        )
        .await
        .expect("page panic and sibling drain finish");
        assert!(outcome.is_err(), "group panic must unwind the page");
        assert_eq!(
            hook.entered.load(Ordering::SeqCst),
            2,
            "the third group must not be admitted after the panic"
        );
        timeout(Duration::from_secs(10), backend.wait_postgres_cleanup())
            .await
            .expect("all dropped sessions settle");
        assert_eq!(backend.reindex_admission.available_permits(), 2);

        let observer = self::backend(2).await;
        let client = observer.get_client().await.expect("observer connection");
        for id in ["p000", "p128"] {
            let acquired: bool = client
                .query_one(
                    "SELECT pg_try_advisory_xact_lock($1, $2)",
                    &[
                        &RESOURCE_LOCK_NAMESPACE,
                        &resource_key(tenant.tenant_id().as_str(), "Patient", id).unwrap(),
                    ],
                )
                .await
                .expect("observe settled group lock")
                .get(0);
            assert!(acquired, "resource {id} remained locked after page unwind");
        }
    }

    #[tokio::test]
    async fn parent_page_drop_settles_active_group() {
        let mut backend = backend(1).await.with_reindex_concurrency(1);
        let entered = Arc::new(tokio::sync::Notify::new());
        backend.reindex_test_entered = Some(entered.clone());
        backend.reindex_test_pause = Some(Arc::new(tokio::sync::Notify::new()));
        let tenant = TenantContext::new(
            TenantId::new("page-drop-group"),
            TenantPermissions::full_access(),
        );
        let writer = backend.clone();
        let tenant_for_task = tenant.clone();
        let task = tokio::spawn(async move {
            let resource = StoredResource::new(
                "Patient",
                "held",
                tenant_for_task.tenant_id().clone(),
                json!({"resourceType":"Patient","id":"held"}),
                FhirVersion::default(),
            );
            writer
                .write_search_entries_page(&tenant_for_task, &[resource])
                .await
        });
        timeout(Duration::from_secs(10), entered.notified())
            .await
            .expect("group acquired its lock");
        assert_eq!(backend.reindex_admission.available_permits(), 0);
        task.abort();
        let _ = task.await;
        timeout(Duration::from_secs(10), backend.wait_postgres_cleanup())
            .await
            .expect("dropped page cleanup completed");
        assert_eq!(backend.reindex_admission.available_permits(), 1);

        let observer = self::backend(2).await;
        let client = observer.get_client().await.expect("observer connection");
        let acquired: bool = client
            .query_one(
                "SELECT pg_try_advisory_xact_lock($1, $2)",
                &[
                    &RESOURCE_LOCK_NAMESPACE,
                    &resource_key(tenant.tenant_id().as_str(), "Patient", "held").unwrap(),
                ],
            )
            .await
            .expect("observe released server lock")
            .get(0);
        assert!(acquired);
        drop(client);
        let usable = timeout(Duration::from_secs(10), backend.get_client())
            .await
            .expect("pool checkout")
            .expect("usable pool connection");
        usable
            .query_one("SELECT 1", &[])
            .await
            .expect("usable query");
    }

    #[tokio::test]
    async fn oversized_body_releases_ordinary_group_before_replay() {
        let backend = backend(2).await.with_reindex_concurrency(4);
        backend
            .init_schema()
            .await
            .expect("initialize resource tables");
        let tenant = TenantContext::new(
            TenantId::new("oversized-body-group"),
            TenantPermissions::full_access(),
        );
        // The size guard measures the stored (TOAST-compressed) size, so the
        // narrative must not compress: ~9.4 MiB of random hex stays ~9.4 MiB.
        let incompressible: String = (0..300_000)
            .map(|_| uuid::Uuid::new_v4().simple().to_string())
            .collect();
        let body = json!({
            "resourceType": "Patient",
            "id": "large",
            "name": [{"family": "Large"}],
            "text": {"status": "generated",
                     "div": format!("<div xmlns=\"http://www.w3.org/1999/xhtml\">{}</div>",
                                    incompressible)}
        });
        let setup = backend.get_client().await.expect("setup connection");
        setup
            .execute(
                "INSERT INTO resources
                 (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted)
                 VALUES ($1, 'Patient', 'large', '1', $2, statement_timestamp(), FALSE)",
                &[&tenant.tenant_id().as_str(), &body],
            )
            .await
            .expect("persist oversized current row");
        drop(setup);
        let stored = StoredResource::new(
            "Patient",
            "large",
            tenant.tenant_id().clone(),
            body,
            FhirVersion::default(),
        );
        let mut client = backend.guarded_client().await.expect("client");
        let transaction = client.transaction().await.expect("begin");
        acquire_shared_write_locks(
            &transaction,
            tenant.tenant_id().as_str(),
            &[("Patient", "large")],
        )
        .await
        .expect("lock current resource");
        let ordinary = backend
            .current_reindex_resources(&transaction, &tenant, &[&stored], false)
            .await
            .expect("inspect ordinary body budget");
        assert!(
            ordinary.is_none(),
            "a body above 8 MiB needs exclusive admission"
        );
        let exclusive = backend
            .current_reindex_resources(&transaction, &tenant, &[&stored], true)
            .await
            .expect("reread in exclusive lane");
        assert!(exclusive.is_some());
        transaction.rollback().await.expect("rollback inspection");
        client.mark_settled();
        drop(client);

        timeout(
            Duration::from_secs(30),
            backend.write_search_entries(&tenant, &stored),
        )
        .await
        .expect("oversized replay must not wait on its own permit")
        .expect("oversized replacement");
        assert_eq!(backend.reindex_admission.available_permits(), 2);
        timeout(Duration::from_secs(10), backend.wait_postgres_cleanup())
            .await
            .expect("oversized session settled");
    }

    /// A planner/executor disagreement -- an entry that touches a resource the
    /// lock plan did not lock -- is a defect of the server, not a mistake in the
    /// request. The Bundle ends as `RolledBack` (a 500 whose reason is only
    /// logged), not as the `BundleError` (a 400 naming the entry) that blames
    /// the client, and nothing is written.
    ///
    /// The planner and the executor read an entry with one parser, so no
    /// Bundle reaches this through `process_transaction`; the plan is built by
    /// hand and handed to `run_transaction_bundle`, the one step the planner is
    /// not part of.
    #[tokio::test]
    async fn a_plan_violation_ends_the_bundle_as_a_server_error() {
        use crate::backends::postgres::bundle_lock_plan::LockPlan;
        use crate::core::{BundleEntry, BundleMethod};

        let backend = backend(3).await;
        backend.init_schema().await.expect("initialize tables");
        let tenant = TenantContext::new(
            TenantId::new("plan-violation"),
            TenantPermissions::full_access(),
        );
        let entries = vec![
            BundleEntry {
                method: BundleMethod::Put,
                url: "Patient/planned".to_string(),
                resource: Some(json!({"resourceType":"Patient","id":"planned"})),
                ..Default::default()
            },
            BundleEntry {
                method: BundleMethod::Put,
                url: "Patient/unplanned".to_string(),
                resource: Some(json!({"resourceType":"Patient","id":"unplanned"})),
                ..Default::default()
            },
        ];
        let plan = LockPlan {
            resources: vec![("Patient".to_string(), "planned".to_string())],
            minted_creates: true,
            criteria_locks: true,
        };

        let outcome = backend
            .run_transaction_bundle(
                &tenant,
                entries,
                FhirVersion::default(),
                None,
                BundleLockMode::Shared(plan),
            )
            .await;
        match outcome {
            Err(TransactionError::RolledBack { reason }) => {
                assert!(reason.contains("Patient/unplanned"), "{reason}");
                assert!(reason.contains("lock plan"), "{reason}");
            }
            other => panic!("a plan violation must be a RolledBack (500), got {other:?}"),
        }
        let written: i64 = backend
            .get_client()
            .await
            .expect("observer")
            .query_one(
                "SELECT count(*) FROM resources WHERE tenant_id = $1",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .expect("count")
            .get(0);
        assert_eq!(written, 0, "the Bundle must roll back whole");
    }

    #[test]
    fn sorted_signed_keys_deduplicate_opposing_orders() {
        let a = sorted_resource_keys(
            "lock-order",
            &[("Patient", "a"), ("Patient", "b"), ("Patient", "a")],
        )
        .unwrap();
        let b = sorted_resource_keys("lock-order", &[("Patient", "b"), ("Patient", "a")]).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 2);
        assert!(a[0] < a[1]);
    }

    #[test]
    fn colliding_resource_ids_share_one_advisory_key() {
        let first = "99ec5c4e5859bc35";
        let second = "0f395d8816855ccc";
        assert_ne!(first, second);
        assert_eq!(
            resource_key("collision", "Patient", first).unwrap(),
            resource_key("collision", "Patient", second).unwrap()
        );
        let keys =
            sorted_resource_keys("collision", &[("Patient", first), ("Patient", second)]).unwrap();
        assert_eq!(
            keys.len(),
            1,
            "collisions serialize the two full identities"
        );
    }

    /// #1767: every id-range statement reads `idx_resources_reindex_id` with
    /// the range and the cursor as index bounds, under both plan-cache modes,
    /// and the uncapped page never sorts.
    #[tokio::test]
    async fn reindex_id_range_queries_are_bounded_on_the_reindex_id_index() {
        let backend = backend(2).await;
        backend.init_schema().await.expect("schema");
        let tenant = format!("id-range-plan-{}", uuid::Uuid::new_v4().simple());
        let client = backend.get_client().await.expect("client");
        client
            .execute(
                "INSERT INTO resources
                     (tenant_id, resource_type, id, version_id, data, last_updated, fhir_version)
                 SELECT $1, 'Patient', md5(n::text), '1',
                        jsonb_build_object('resourceType', 'Patient'), now(), '4.0'
                 FROM generate_series(1, 20000) AS n",
                &[&tenant],
            )
            .await
            .expect("seed");
        client
            .batch_execute("ANALYZE resources")
            .await
            .expect("analyze");

        // A range of about 1/64 of the type: over a wider share of a table
        // this small, a sequential scan is the cheaper count.
        let range = ReindexIdRange {
            start: Some("40".to_string()),
            end: Some("44".to_string()),
        };
        let (resource_type, after) = ("Patient", "42");
        let (limit, lookahead, cap) = (100i64, 101i64, "1048576".to_string());
        let tenant_id = tenant.as_str();
        let base = || -> Vec<&(dyn tokio_postgres::types::ToSql + Sync)> {
            vec![&tenant_id, &resource_type]
        };

        let mut page_params = base();
        let page_bounds = reindex_id_range_sql(&range, Some(&after), &mut page_params);
        page_params.push(&limit);
        let page_sql = reindex_id_range_page_sql(&page_bounds, page_params.len());

        let mut capped_params = base();
        let capped_bounds = reindex_id_range_sql(&range, Some(&after), &mut capped_params);
        capped_params.push(&lookahead);
        let lookahead_param = capped_params.len();
        capped_params.push(&limit);
        capped_params.push(&cap);
        let capped_sql = reindex_id_range_capped_page_sql(&capped_bounds, lookahead_param, false);
        let capped_stored_sql =
            reindex_id_range_capped_page_sql(&capped_bounds, lookahead_param, true);

        let mut count_params = base();
        let count_bounds = reindex_id_range_sql(&range, None, &mut count_params);
        let count_sql = reindex_id_range_count_sql(&count_bounds);

        for mode in ["force_custom_plan", "force_generic_plan"] {
            client
                .batch_execute(&format!("SET plan_cache_mode = {mode}"))
                .await
                .expect("plan cache mode");
            for (name, sql, params, sorts) in [
                ("page", &page_sql, &page_params, false),
                ("capped", &capped_sql, &capped_params, true),
                ("capped_stored", &capped_stored_sql, &capped_params, true),
                ("count", &count_sql, &count_params, false),
            ] {
                let plan: Vec<String> = client
                    .query(&format!("EXPLAIN {sql}"), params)
                    .await
                    .expect("explain")
                    .iter()
                    .map(|row| row.get(0))
                    .collect();
                let text = plan.join("\n");
                let scan = plan
                    .iter()
                    // A plain or a bitmap scan of the index: which one the
                    // planner picks for the count shifts with the table's
                    // statistics, which other tests in the shared container
                    // move (they seed and ANALYZE their own tenants).
                    .position(|line| {
                        line.contains("using idx_resources_reindex_id on resources")
                            || line.contains("Bitmap Index Scan on idx_resources_reindex_id")
                    })
                    .unwrap_or_else(|| panic!("{mode} {name}: no reindex-id index scan\n{text}"));
                // Printed `(id)::text >= …` at the top level, `id >= …` in a CTE.
                let cond = plan[scan + 1..]
                    .iter()
                    .find(|line| line.trim_start().starts_with("Index Cond:"))
                    .unwrap_or_else(|| panic!("{mode} {name}: no index condition\n{text}"))
                    .replace("(id)::text", "id");
                for bound in ["id >= ", "id < "] {
                    assert!(cond.contains(bound), "{mode} {name}: {bound}\n{text}");
                }
                if name != "count" {
                    assert!(cond.contains("id > "), "{mode} {name}: cursor\n{text}");
                }
                assert!(
                    sorts || !text.contains("Sort"),
                    "{mode} {name}: must not sort\n{text}"
                );
                assert!(
                    !text.contains("Seq Scan on resources"),
                    "{mode} {name}: must not scan the whole table\n{text}"
                );
            }
        }
        client
            .batch_execute("RESET plan_cache_mode")
            .await
            .expect("reset");
        client
            .execute("DELETE FROM resources WHERE tenant_id = $1", &[&tenant])
            .await
            .expect("cleanup");
    }

    /// Right after a bulk load the statistics describe only the first type
    /// loaded (autoanalyze ran mid-load), so the next type is estimated at
    /// about one row. Every capped page must still be one bounded index scan
    /// that never reads `resources` a second time: when a page joined its
    /// keys to their rows, the planner turned an under-estimated page into a
    /// sequential scan of `resources` per page (a hash of the whole type, or
    /// a nested loop walking the whole type once per key, past the statement
    /// timeout at 100k per type).
    /// A database of its own, so no other test's ANALYZE refreshes the
    /// statistics under it.
    #[tokio::test]
    async fn reindex_capped_pages_are_single_index_scans_on_stale_statistics() {
        let admin = backend(2).await;
        let dbname = format!("stale_stats_{}", uuid::Uuid::new_v4().simple());
        admin
            .get_client()
            .await
            .expect("admin client")
            .batch_execute(&format!("CREATE DATABASE {dbname}"))
            .await
            .expect("create database");
        let pg = SHARED_PG.get().expect("shared container");
        let backend = PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: dbname.clone(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 2,
            ..Default::default()
        })
        .await
        .expect("backend");
        backend.init_schema().await.expect("schema");
        let client = backend.get_client().await.expect("client");
        client
            .batch_execute("ALTER TABLE resources SET (autovacuum_enabled = false)")
            .await
            .expect("no autovacuum");
        let seed = |resource_type: &'static str| {
            format!(
                "INSERT INTO resources
                     (tenant_id, resource_type, id, version_id, data, last_updated, fhir_version)
                 SELECT 'stale', '{resource_type}', md5('{resource_type}' || n::text), '1',
                        jsonb_build_object('resourceType', '{resource_type}', 'n', n),
                        TIMESTAMPTZ '2026-01-01' + n * INTERVAL '1 second', '4.0'
                 FROM generate_series(1, 20000) AS n"
            )
        };
        client.batch_execute(&seed("Patient")).await.expect("seed");
        client
            .batch_execute("ANALYZE resources")
            .await
            .expect("analyze");
        client
            .batch_execute(&seed("Observation"))
            .await
            .expect("seed");

        let tenant_id = "stale";
        let resource_type = "Observation";
        let (start, end) = ("4".to_string(), "8".to_string());
        let (cursor_ts, cursor_id): (DateTime<Utc>, String) = {
            let row = client
                .query_one(
                    "SELECT last_updated, id FROM resources
                     WHERE tenant_id = 'stale' AND resource_type = 'Observation'
                     ORDER BY last_updated, id OFFSET 999 LIMIT 1",
                    &[],
                )
                .await
                .expect("cursor row");
            (row.get(0), row.get(1))
        };
        // The time-scoped statements' floor is the type's first row, so their
        // window is the whole type and every page below is a full one.
        let since_ts: DateTime<Utc> = client
            .query_one(
                "SELECT min(last_updated) FROM resources
                 WHERE tenant_id = 'stale' AND resource_type = 'Observation'",
                &[],
            )
            .await
            .expect("since row")
            .get(0);
        let cursor_id = cursor_id.as_str();
        let (lookahead, limit, cap) = (1001i64, 1000i64, "33554432".to_string());
        let range = ReindexIdRange {
            start: Some(start.clone()),
            end: Some(end.clone()),
        };
        let mut ranged_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            vec![&tenant_id, &resource_type];
        let bounds = reindex_id_range_sql(&range, None, &mut ranged_params);
        ranged_params.push(&lookahead);
        let lookahead_param = ranged_params.len();
        ranged_params.extend([&limit as &(dyn tokio_postgres::types::ToSql + Sync), &cap]);
        let ranged_sql = reindex_id_range_capped_page_sql(&bounds, lookahead_param, false);
        let ranged_stored_sql = reindex_id_range_capped_page_sql(&bounds, lookahead_param, true);
        let continuation_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &cursor_ts,
            &cursor_id,
            &lookahead,
            &limit,
            &cap,
        ];
        let initial_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            vec![&tenant_id, &resource_type, &lookahead, &limit, &cap];
        let until_ts = since_ts + chrono::Duration::seconds(15_000);
        let since_initial_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &since_ts,
            &lookahead,
            &limit,
            &cap,
        ];
        let since_continuation_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &cursor_ts,
            &cursor_id,
            &since_ts,
            &lookahead,
            &limit,
            &cap,
        ];
        let window_initial_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &since_ts,
            &until_ts,
            &lookahead,
            &limit,
            &cap,
        ];
        let window_continuation_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &cursor_ts,
            &cursor_id,
            &since_ts,
            &until_ts,
            &lookahead,
            &limit,
            &cap,
        ];
        for mode in ["force_custom_plan", "force_generic_plan"] {
            client
                .batch_execute(&format!("SET plan_cache_mode = {mode}"))
                .await
                .expect("plan cache mode");
            for (name, sql, params) in [
                ("ranged", ranged_sql.as_str(), &ranged_params),
                ("ranged_stored", ranged_stored_sql.as_str(), &ranged_params),
                ("initial", REINDEX_CAPPED_INITIAL_SQL, &initial_params),
                (
                    "initial_stored",
                    REINDEX_CAPPED_INITIAL_STORED_SQL,
                    &initial_params,
                ),
                (
                    "continuation",
                    REINDEX_CAPPED_CONTINUATION_SQL,
                    &continuation_params,
                ),
                (
                    "continuation_stored",
                    REINDEX_CAPPED_CONTINUATION_STORED_SQL,
                    &continuation_params,
                ),
                (
                    "since_initial",
                    REINDEX_SINCE_CAPPED_INITIAL_SQL,
                    &since_initial_params,
                ),
                (
                    "since_initial_stored",
                    REINDEX_SINCE_CAPPED_INITIAL_STORED_SQL,
                    &since_initial_params,
                ),
                (
                    "since_continuation",
                    REINDEX_SINCE_CAPPED_CONTINUATION_SQL,
                    &since_continuation_params,
                ),
                (
                    "since_continuation_stored",
                    REINDEX_SINCE_CAPPED_CONTINUATION_STORED_SQL,
                    &since_continuation_params,
                ),
                (
                    "window_initial",
                    REINDEX_WINDOW_CAPPED_INITIAL_SQL,
                    &window_initial_params,
                ),
                (
                    "window_initial_stored",
                    REINDEX_WINDOW_CAPPED_INITIAL_STORED_SQL,
                    &window_initial_params,
                ),
                (
                    "window_continuation",
                    REINDEX_WINDOW_CAPPED_CONTINUATION_SQL,
                    &window_continuation_params,
                ),
                (
                    "window_continuation_stored",
                    REINDEX_WINDOW_CAPPED_CONTINUATION_STORED_SQL,
                    &window_continuation_params,
                ),
            ] {
                let plan: Vec<String> = client
                    .query(&format!("EXPLAIN {sql}"), params)
                    .await
                    .expect("explain")
                    .iter()
                    .map(|row| row.get(0))
                    .collect();
                let text = plan.join("\n");
                assert!(
                    !text.contains("Seq Scan on resources"),
                    "{mode} {name}: a page on stale statistics scans the whole table\n{text}"
                );
                // One scan fetches the page: nothing reads `resources` again
                // by primary key, for a row's size or for its body.
                assert!(
                    !text.contains("resources_pkey"),
                    "{mode} {name}: a capped page reads resources again by primary key\n{text}"
                );
                let rows = client.query(sql, params).await.expect("page");
                assert!(rows.len() >= 999, "{mode} {name}: a full page");
            }
        }
        drop(client);
        drop(backend);
        admin
            .get_client()
            .await
            .expect("admin client")
            .batch_execute(&format!("DROP DATABASE {dbname} WITH (FORCE)"))
            .await
            .expect("drop database");
    }

    /// A keyset continuation must be an index seek on `idx_resources_search`,
    /// not a filter over the slice: with the cursor 10,000 rows into a
    /// 20,000-row type the planner may discard the cursor row itself and
    /// nothing before it, for the capped and the uncapped statement of the
    /// unranged and of the time-scoped walk, under both plan-cache modes.
    /// Without the redundant `last_updated >= $3` conjunct every page
    /// re-walked the slice from its start (page p cost O(p)).
    #[tokio::test]
    async fn reindex_keyset_continuation_seeks_on_the_search_index() {
        let backend = backend(2).await;
        backend.init_schema().await.expect("schema");
        let tenant = format!("keyset-plan-{}", uuid::Uuid::new_v4().simple());
        let client = backend.get_client().await.expect("client");
        client
            .execute(
                "INSERT INTO resources
                     (tenant_id, resource_type, id, version_id, data, last_updated, fhir_version)
                 SELECT $1, 'Patient', md5(n::text), '1',
                        jsonb_build_object('resourceType', 'Patient'),
                        TIMESTAMPTZ '2026-01-01' + n * INTERVAL '1 second', '4.0'
                 FROM generate_series(1, 20000) AS n",
                &[&tenant],
            )
            .await
            .expect("seed");
        client
            .batch_execute("ANALYZE resources")
            .await
            .expect("analyze");
        // The time-scoped statements' floor is the type's first row, so their
        // window is the whole type: the floor bounds nothing, and only the
        // cursor's own bound keeps a page off the rows before the cursor.
        let since_ts: DateTime<Utc> = client
            .query_one(
                "SELECT min(last_updated) FROM resources
                 WHERE tenant_id = $1 AND resource_type = 'Patient' AND is_deleted = FALSE",
                &[&tenant],
            )
            .await
            .expect("since row")
            .get(0);
        let cursor_row = client
            .query_one(
                "SELECT last_updated, id FROM resources
                 WHERE tenant_id = $1 AND resource_type = 'Patient' AND is_deleted = FALSE
                 ORDER BY last_updated, id OFFSET 9999 LIMIT 1",
                &[&tenant],
            )
            .await
            .expect("cursor row");
        let cursor_ts: DateTime<Utc> = cursor_row.get(0);
        let cursor_id: String = cursor_row.get(1);
        let cursor_id = cursor_id.as_str();
        let tenant_id = tenant.as_str();
        let resource_type = "Patient";
        let (limit, lookahead, cap) = (1000i64, 1001i64, "33554432".to_string());
        let capped_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &cursor_ts,
            &cursor_id,
            &lookahead,
            &limit,
            &cap,
        ];
        let uncapped_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            vec![&tenant_id, &resource_type, &cursor_ts, &cursor_id, &limit];
        let since_capped_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &cursor_ts,
            &cursor_id,
            &since_ts,
            &lookahead,
            &limit,
            &cap,
        ];
        let until_ts = cursor_ts + chrono::Duration::seconds(9_500);
        let since_uncapped_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &cursor_ts,
            &cursor_id,
            &since_ts,
            &limit,
        ];
        let window_capped_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &cursor_ts,
            &cursor_id,
            &since_ts,
            &until_ts,
            &lookahead,
            &limit,
            &cap,
        ];
        let window_uncapped_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &tenant_id,
            &resource_type,
            &cursor_ts,
            &cursor_id,
            &since_ts,
            &until_ts,
            &limit,
        ];

        for mode in ["force_custom_plan", "force_generic_plan"] {
            client
                .batch_execute(&format!("SET plan_cache_mode = {mode}"))
                .await
                .expect("plan cache mode");
            for (name, sql, params) in [
                ("capped", REINDEX_CAPPED_CONTINUATION_SQL, &capped_params),
                (
                    "uncapped",
                    REINDEX_UNCAPPED_CONTINUATION_SQL,
                    &uncapped_params,
                ),
                (
                    "since_capped",
                    REINDEX_SINCE_CAPPED_CONTINUATION_SQL,
                    &since_capped_params,
                ),
                (
                    "since_uncapped",
                    REINDEX_SINCE_CONTINUATION_SQL,
                    &since_uncapped_params,
                ),
                (
                    "window_capped",
                    REINDEX_WINDOW_CAPPED_CONTINUATION_SQL,
                    &window_capped_params,
                ),
                (
                    "window_uncapped",
                    REINDEX_WINDOW_CONTINUATION_SQL,
                    &window_uncapped_params,
                ),
            ] {
                let plan: Vec<String> = client
                    .query(&format!("EXPLAIN (ANALYZE, BUFFERS) {sql}"), params)
                    .await
                    .expect("explain")
                    .iter()
                    .map(|row| row.get(0))
                    .collect();
                let text = plan.join("\n");
                // The page walk must seek on a (tenant_id, [resource_type,]
                // last_updated, …) index: `idx_resources_search`, or the
                // planner's alternative `idx_resources_updated` on a small
                // table (plain or bitmap index scan, depending on the shared
                // testcontainer's table stats). On the time-scoped statements
                // the `since` floor alone already puts a `last_updated >=`
                // bound in `Index Cond:`, so for them `removed <= 1` below is
                // what proves the seek starts at the cursor's timestamp and
                // does not walk up from `since`.
                let scan = plan
                    .iter()
                    .position(|line| {
                        line.contains("using idx_resources_search on resources")
                            || line.contains("using idx_resources_updated on resources")
                            || line.contains("Bitmap Index Scan on idx_resources_search")
                            || line.contains("Bitmap Index Scan on idx_resources_updated")
                    })
                    .unwrap_or_else(|| panic!("{mode} {name}: no keyset index scan\n{text}"));
                // The scan node's own detail lines run up to the next plan node.
                let node: Vec<&String> = plan[scan + 1..]
                    .iter()
                    .take_while(|line| {
                        !line.contains("->") && !line.trim_start().starts_with("CTE ")
                    })
                    .collect();
                let cond = node
                    .iter()
                    .find(|line| line.trim_start().starts_with("Index Cond:"))
                    .unwrap_or_else(|| panic!("{mode} {name}: no index condition\n{text}"));
                assert!(
                    cond.contains("last_updated >= "),
                    "{mode} {name}: the cursor floor is not an index bound\n{text}"
                );
                if name.starts_with("window_") {
                    assert!(
                        cond.contains("last_updated < "),
                        "{mode} {name}: the window upper bound is not an index bound\n{text}"
                    );
                }
                // For a Bitmap Index Scan, PostgreSQL attaches `Rows Removed by
                // Filter:` to the enclosing Bitmap Heap Scan node above it.
                let filter_lines: Vec<&String> = if plan[scan].contains("Bitmap Index Scan") {
                    let heap = plan[..scan]
                        .iter()
                        .rposition(|line| line.contains("Bitmap Heap Scan on resources"))
                        .unwrap_or_else(|| panic!("{mode} {name}: no bitmap heap scan\n{text}"));
                    plan[heap + 1..scan]
                        .iter()
                        .take_while(|line| !line.contains("->"))
                        .collect()
                } else {
                    node
                };
                let removed: i64 = filter_lines
                    .iter()
                    .filter_map(|line| line.trim_start().strip_prefix("Rows Removed by Filter: "))
                    .map(|n| n.trim().parse::<i64>().expect("rows removed"))
                    .sum();
                assert!(
                    removed <= 1,
                    "{mode} {name}: the continuation walked {removed} rows before the cursor\n{text}"
                );
                assert!(
                    !text.contains("Seq Scan on resources"),
                    "{mode} {name}: the page scans the whole table\n{text}"
                );
                assert!(
                    !text.contains("resources_pkey"),
                    "{mode} {name}: the page reads resources again by primary key\n{text}"
                );
                let rows = client.query(sql, params).await.expect("page");
                assert_eq!(
                    rows.len(),
                    1000,
                    "{mode} {name}: a full page follows the cursor"
                );
                let first_id: String = rows[0].get(0);
                let first_ts: DateTime<Utc> = rows[0].get(3);
                assert!(
                    (first_ts, first_id.as_str()) > (cursor_ts, cursor_id),
                    "{mode} {name}: the page starts after the cursor"
                );
            }
        }
        client
            .batch_execute("RESET plan_cache_mode")
            .await
            .expect("reset");
        client
            .execute("DELETE FROM resources WHERE tenant_id = $1", &[&tenant])
            .await
            .expect("cleanup");
    }

    /// `id_range_boundaries` splits a UUID-keyed type on the hex space with
    /// two bounded reads of `idx_resources_reindex_id` and no count, splits
    /// any other type at equal positions of its id order, and leaves a type
    /// below `streams × min_per_stream` on one stream.
    #[tokio::test]
    async fn id_range_boundaries_split_uuid_and_other_types() {
        let backend = Arc::new(backend(2).await);
        backend.init_schema().await.expect("schema");
        let tenant_name = format!("split-{}", uuid::Uuid::new_v4().simple());
        let tenant = TenantContext::new(
            TenantId::new(tenant_name.clone()),
            TenantPermissions::full_access(),
        );
        let client = backend.get_client().await.expect("client");
        client
            .execute(
                "INSERT INTO resources
                     (tenant_id, resource_type, id, version_id, data, last_updated, fhir_version)
                 SELECT $1, 'Patient', gen_random_uuid()::text, '1',
                        jsonb_build_object('resourceType', 'Patient'), now(), '4.0'
                 FROM generate_series(1, 2000)",
                &[&tenant_name],
            )
            .await
            .expect("seed uuids");
        client
            .execute(
                "INSERT INTO resources
                     (tenant_id, resource_type, id, version_id, data, last_updated, fhir_version)
                 SELECT $1, 'Observation', 'obs-' || lpad(n::text, 5, '0'), '1',
                        jsonb_build_object('resourceType', 'Observation'), now(), '4.0'
                 FROM generate_series(1, 400) AS n",
                &[&tenant_name],
            )
            .await
            .expect("seed plain ids");
        // A deleted row is not a live resource: it must not shift the split.
        client
            .execute(
                "UPDATE resources SET is_deleted = TRUE
                 WHERE tenant_id = $1 AND resource_type = 'Observation' AND id = 'obs-00001'",
                &[&tenant_name],
            )
            .await
            .expect("delete one");

        let uuid_split = backend
            .id_range_boundaries(&tenant, "Patient", 4, 100)
            .await
            .expect("uuid split");
        assert_eq!(uuid_split, ["40", "80", "c0"]);

        let plain_split = backend
            .id_range_boundaries(&tenant, "Observation", 4, 10)
            .await
            .expect("plain split");
        // 399 live rows: positions 99, 199, 299 of `obs-00002..obs-00400`.
        assert_eq!(plain_split, ["obs-00101", "obs-00201", "obs-00301"]);

        let too_small = backend
            .id_range_boundaries(&tenant, "Observation", 4, 100)
            .await
            .expect("no split");
        assert!(too_small.is_empty(), "{too_small:?}");
        assert!(
            backend
                .id_range_boundaries(&tenant, "Patient", 1, 1)
                .await
                .expect("one stream")
                .is_empty()
        );

        client
            .execute(
                "DELETE FROM resources WHERE tenant_id = $1",
                &[&tenant_name],
            )
            .await
            .expect("cleanup");
    }

    /// #1911: the cross-tenant count can be answered by an index-only scan of
    /// the narrow v49 index `idx_resources_live_tenant`. Sequential and bitmap
    /// scans are switched off: a table this small is cheaper to read whole,
    /// and the synthetic rows carry no patient references, which leaves the
    /// live-row GIN `idx_resources_patient_refs_v1` nearly empty and so a
    /// cheap bitmap source. What the test pins is that the index is usable
    /// for the exact statement and beats the wider `idx_resources_reindex_id`;
    /// the natural choice without hints was measured on a ~19M-resource
    /// corpus. Its own database keeps the `VACUUM ANALYZE` and the rows away
    /// from the plan tests sharing `postgres`.
    #[tokio::test]
    async fn count_by_tenant_plans_through_the_live_tenant_index() {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let backend = isolated_backend(2, &format!("live_tenant_plan_{suffix}")).await;
        backend.init_schema().await.expect("schema");
        let prefix = format!("live-tenant-plan-{suffix}");
        let mut client = backend.get_client().await.expect("client");
        client
            .execute(
                "INSERT INTO resources
                     (tenant_id, resource_type, id, version_id, data, last_updated,
                      fhir_version, is_deleted)
                 SELECT $1 || '-' || (n % 4), 'Patient', md5(n::text), '1',
                        jsonb_build_object('resourceType', 'Patient'), now(), '4.0',
                        n % 10 = 0
                 FROM generate_series(1, 20000) AS n",
                &[&prefix],
            )
            .await
            .expect("seed");
        client
            .batch_execute("VACUUM ANALYZE resources")
            .await
            .expect("vacuum analyze");

        let tx = client.transaction().await.expect("begin");
        tx.batch_execute("SET LOCAL enable_seqscan = off; SET LOCAL enable_bitmapscan = off")
            .await
            .expect("disable sequential and bitmap scans");
        let plan: Vec<String> = tx
            .query(
                &format!(
                    "EXPLAIN (COSTS OFF) {}",
                    PostgresBackend::COUNT_BY_TENANT_SQL
                ),
                &[],
            )
            .await
            .expect("explain")
            .iter()
            .map(|row| row.get(0))
            .collect();
        tx.rollback().await.expect("rollback");
        let text = plan.join("\n");
        assert!(
            text.contains("Index Only Scan using idx_resources_live_tenant on resources"),
            "count_by_tenant must read idx_resources_live_tenant\n{text}"
        );

        // v60: versioned per-type `_summary=count` also resolves via an
        // Index Only Scan of `idx_resources_live_tenant` instead of scanning
        // the `resources` heap.
        let tx = client.transaction().await.expect("begin versioned count");
        tx.batch_execute("SET LOCAL enable_seqscan = off; SET LOCAL enable_bitmapscan = off")
            .await
            .expect("disable sequential and bitmap scans");
        let versioned_plan: Vec<String> = tx
            .query(
                "EXPLAIN (COSTS OFF) SELECT COUNT(*) FROM resources \
                 WHERE tenant_id = $1 AND resource_type = $2 \
                   AND is_deleted = FALSE AND fhir_version = $3",
                &[&format!("{prefix}-0"), &"Patient", &"4.0"],
            )
            .await
            .expect("explain versioned count")
            .iter()
            .map(|row| row.get(0))
            .collect();
        tx.rollback().await.expect("rollback");
        let versioned_text = versioned_plan.join("\n");
        assert!(
            versioned_text.contains("Index Only Scan using idx_resources_live_tenant on resources"),
            "versioned per-type count must read idx_resources_live_tenant\n{versioned_text}"
        );

        // Generic-plan point read safety check: `id` is deliberately excluded
        // from `idx_resources_live_tenant`, so even under `force_generic_plan`
        // point reads continue to pick `resources_pkey`.
        let tx = client.transaction().await.expect("begin generic read");
        tx.batch_execute(
            "SET LOCAL plan_cache_mode = force_generic_plan;
             PREPARE hfs_v60_point_read(text, text, text) AS
                 SELECT version_id, data, last_updated, fhir_version
                 FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2
                   AND id = $3 AND is_deleted = FALSE;",
        )
        .await
        .expect("prepare generic point read");
        let point_plan: Vec<String> = tx
            .query(
                &format!(
                    "EXPLAIN (COSTS OFF) EXECUTE hfs_v60_point_read('{prefix}-0', 'Patient', '0')"
                ),
                &[],
            )
            .await
            .expect("explain generic point read")
            .iter()
            .map(|row| row.get(0))
            .collect();
        tx.batch_execute("DEALLOCATE hfs_v60_point_read")
            .await
            .expect("deallocate");
        tx.rollback().await.expect("rollback");
        let point_text = point_plan.join("\n");
        assert!(
            point_text.contains("Index Scan using resources_pkey on resources"),
            "generic-plan point read must still choose resources_pkey\n{point_text}"
        );
    }
}

/// The full-text upsert, shared by the first attempt and the truncating retry.
///
/// `ON CONFLICT` names the columns of the UNIQUE `idx_fts_lookup` created in
/// schema v28. Column order in the target list is the table's, not the index's.
///
/// # The `WHERE` on the `DO UPDATE` is the point
///
/// Without it, every rewrite of a resource replaces this row unconditionally:
/// a new heap tuple, a dead one left behind for autovacuum, and a fresh entry
/// in **both** GIN indexes — whether or not a single lexeme changed. The
/// decomposition on the docstring of the retired single-resource FTS writer puts that at 24% (GIN)
/// plus 12% (heap and unique index) of the statement, i.e. **36% of every
/// update's full-text cost is spent writing the row it already had**.
///
/// The `WHERE` makes the write conditional on the vectors actually differing.
/// What it cannot avoid is `to_tsvector` itself — the other 63% — because the
/// comparison needs the new vector to compare against. So the guard converts an
/// unchanged-text update from `tokenise + heap + 2 GIN` into `tokenise +
/// compare`, and leaves a changed-text update paying one extra `tsvector`
/// comparison (an O(lexemes) memcmp over ~5 KB, against the two GIN inserts it
/// is deciding about).
///
/// This is not a benchmark-shaped optimisation, but the benchmark is its best
/// case and that is worth stating plainly: the crud suite's `PUT` sends back a
/// byte-identical body, so **every** one of its 261,459 updates takes the skip.
/// A deployment whose updates change the narrative takes none of it and pays
/// the comparison. The reason to do it anyway is that rewriting an index entry
/// to the same value is never right: it is dead tuples, WAL and autovacuum work
/// with no reader consequence, and `search_index` in the same run left 8.7M dead
/// tuples and four autovacuum passes over a 22M-row table competing for the
/// same four cores.
///
/// `IS DISTINCT FROM`, not `<>`: `narrative_tsvector` is NULL on any row
/// written before the vectors were bound directly (v26), and `NULL <> x` is
/// NULL, which would suppress the update and strand that row unfixed forever.
///
/// Correctness of the skip rests on these two columns being the only thing the
/// statement writes. They are: `narrative_text` and `full_content` are
/// write-only leftovers that this statement has not bound since v26, and the
/// three key columns are what the conflict matched on.
const FTS_UPSERT_SQL: &str = "\
INSERT INTO resource_fts (resource_id, resource_type, tenant_id, narrative_tsvector, content_tsvector) \
VALUES ($1, $2, $3, to_tsvector('english', $4), to_tsvector('english', $5)) \
ON CONFLICT (tenant_id, resource_type, resource_id) DO UPDATE \
SET narrative_tsvector = EXCLUDED.narrative_tsvector, content_tsvector = EXCLUDED.content_tsvector \
WHERE resource_fts.content_tsvector IS DISTINCT FROM EXCLUDED.content_tsvector \
   OR resource_fts.narrative_tsvector IS DISTINCT FROM EXCLUDED.narrative_tsvector";

/// Removes a resource's FTS row when it has no searchable text.
const FTS_DELETE_SQL: &str =
    "DELETE FROM resource_fts WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3";

/// The page writer's version of [`FTS_UPSERT_SQL`]: the same row for up to
/// [`FTS_BATCH_SIZE`] resources per statement.
///
/// Same target table, same five columns, same conflict target, same
/// `IS DISTINCT FROM` guard, same two `to_tsvector('english', …)` calls — the
/// only difference is where the rows come from. Instead of five scalars, four
/// parallel `text[]` arrays are expanded by `unnest`, which walks them in
/// lockstep; the caller pushes one element into each array per resource, so
/// they are equal length by construction. `tenant_id` stays a scalar (`$1`),
/// which is the only shape a page can have: `$reindex` pages one tenant at a
/// time. Both of those are what let the statement be fixed text — a single
/// prepared statement per connection under `execute_cached`, rather than one
/// prepare per resource.
///
/// # No truncating retry here
///
/// The single-resource FTS writer retries an oversized input against
/// `FTS_MAX_INPUT_BYTES`, which assumes the session is still usable: true for
/// an ordinary write, which runs without an explicit transaction. This
/// statement runs inside the page's managed transaction, where a
/// `program_limit_exceeded` has aborted the current group back to its savepoint,
/// and a grouped statement cannot say which row was too large. The page writer
/// replays only that group under per-resource savepoints, keeping earlier FTS
/// groups and `search_index` work, and truncates only oversized inputs (see
/// `postgres_integration_reindex_page_recovers_oversized_fts_without_replaying_search_parameters`).
const FTS_BATCH_UPSERT_SQL: &str = "\
INSERT INTO resource_fts (tenant_id, resource_type, resource_id, narrative_tsvector, content_tsvector) \
SELECT $1::text, batch.resource_type, batch.resource_id, \
to_tsvector('english', batch.narrative), to_tsvector('english', batch.full_content) \
FROM unnest($2::text[], $3::text[], $4::text[], $5::text[]) \
AS batch(resource_type, resource_id, narrative, full_content) \
ON CONFLICT (tenant_id, resource_type, resource_id) DO UPDATE \
SET narrative_tsvector = EXCLUDED.narrative_tsvector, content_tsvector = EXCLUDED.content_tsvector \
WHERE resource_fts.content_tsvector IS DISTINCT FROM EXCLUDED.content_tsvector \
   OR resource_fts.narrative_tsvector IS DISTINCT FROM EXCLUDED.narrative_tsvector";

/// Resources per statement in [`FTS_BATCH_UPSERT_SQL`].
///
/// A cap on one statement's bind payload and workset — not a page size, and
/// not a byte ceiling. The page is whatever the caller asked for, and this
/// splits it: an operator's `POST $reindex` defaults to `batchSize` 100, so
/// that page is one statement, while the automatic deferred rebuild after a
/// bulk import defaults to `HFS_REINDEX_BATCH_SIZE`, whose 1,000 makes it ten
/// statements over this same code. Nothing here bounds the bytes a group
/// carries — the four `text[]` parameters are as large as the resources in
/// them — and a group whose input is too large for one `to_tsvector` fails
/// that group, which is replayed per resource and truncated there (see
/// [`FTS_BATCH_UPSERT_SQL`]).
///
/// The three things this number trades off: the parameters one statement binds
/// (four `text[]` arrays of up to this many elements), the text a reindex page
/// holds twice at once (the staged `SearchableContent`, on top of the `data`
/// the page's resources already carry — ~70 KB for a group at the corpus's
/// measured mean 688-byte content), and the work one aborted transaction
/// throws away before the per-resource fallback repeats it.
const FTS_BATCH_SIZE: usize = 100;

/// How much text a single retry hands `to_tsvector` after it has refused the
/// whole thing.
///
/// Postgres caps a `tsvector` at 1 MB. The worst *observed* expansion on real
/// data is 1.74x (a Synthea `Provenance`: 751,802 input bytes, a 1,308,960-byte
/// vector). The worst the default parser can produce is bounded at 5x: a
/// hyphenated run yields the compound plus each of its parts, so at most 2x in
/// lexeme bytes, and a lexeme costs a further 4-byte entry plus 2 bytes per
/// position over an input that must spend at least two bytes per lexeme, so at
/// most 3x again. 128 KiB therefore cannot reach the limit even adversarially,
/// and it is far more text than a resource whose `_content` someone searches.
///
/// This is a retry bound, not a cap on indexing: a resource is truncated only
/// after Postgres has already refused the whole thing.
const FTS_MAX_INPUT_BYTES: usize = 128 * 1024;

/// `s` cut to at most `max` bytes, never mid-character.
fn truncate_on_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn internal_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "postgres".to_string(),
        message,
        source: None,
    })
}

pub(super) fn internal_postgres_error(
    message: String,
    error: tokio_postgres::Error,
) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "postgres".to_string(),
        message,
        source: Some(Box::new(error)),
    })
}

fn classify_standalone_reindex_error(error: StorageError) -> StorageError {
    let StorageError::Backend(BackendError::Internal {
        backend_name,
        message,
        source: Some(source),
    }) = error
    else {
        return error;
    };
    if backend_name != "postgres" {
        return StorageError::Backend(BackendError::Internal {
            backend_name,
            message,
            source: Some(source),
        });
    }
    let driver_error = match source.downcast::<tokio_postgres::Error>() {
        Ok(driver_error) => *driver_error,
        Err(source) => {
            return StorageError::Backend(BackendError::Internal {
                backend_name,
                message,
                source: Some(source),
            });
        }
    };
    match crate::error::classify_postgres_error("", driver_error) {
        BackendError::Timeout { backend_name, .. } => {
            StorageError::Backend(BackendError::Timeout {
                backend_name,
                message,
            })
        }
        BackendError::Unavailable { backend_name, .. } => {
            StorageError::Backend(BackendError::Unavailable {
                backend_name,
                message,
            })
        }
        BackendError::Internal {
            backend_name,
            message: _,
            source,
        } => StorageError::Backend(BackendError::Internal {
            backend_name,
            message,
            source,
        }),
        other => StorageError::Backend(other),
    }
}

#[allow(dead_code)]
fn serialization_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::SerializationError { message })
}

#[async_trait]

impl ResourceStorage for PostgresBackend {
    fn backend_name(&self) -> &'static str {
        "postgres"
    }

    async fn readiness_check(&self) -> Result<(), BackendError> {
        <Self as crate::core::Backend>::health_check(self).await
    }

    fn bulk_write_concurrency(&self) -> usize {
        // Bulk seeding is round-trip bound; the pool absorbs parallel writers.
        8
    }

    fn is_cluster_shared(&self) -> bool {
        true
    }

    fn sof_terminology_store(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::core::sof_terminology::SofTerminologyStore>> {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn subscription_authority_store(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::core::subscription_authority::SubscriptionAuthorityStore>>
    {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn sof_runner(&self) -> Option<std::sync::Arc<dyn crate::core::sof_runner::SofRunner>> {
        use crate::sof::postgres::PgInDbRunner;
        let fhir_version = self.config().fhir_version;
        tracing::info!(
            runner = "postgres-indb",
            ?fhir_version,
            "Creating SofRunner"
        );
        Some(std::sync::Arc::new(
            PgInDbRunner::new(self.pool())
                .with_fhir_version(fhir_version)
                .with_search_offloaded(self.is_search_offloaded())
                .with_search_registries(std::sync::Arc::clone(self.tenant_registries()))
                .with_tls_connector(self.tls_connector.clone())
                .with_multitable_prefilter(self.config().sof_multitable_prefilter)
                .with_sql_query_decorrelate(self.config().sof_decorrelate)
                .with_scalar_foreach_fusion(self.config().sof_scalar_foreach_fusion),
        ))
    }

    async fn create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<StoredResource> {
        tenant.check_permission(Operation::Create, resource_type)?;

        let mut client = self.guarded_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Extract or generate ID
        let id = resource
            .get("id")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(crate::types::new_resource_id);

        // Ensure the resource has correct type and id
        let mut resource = resource;
        if let Some(obj) = resource.as_object_mut() {
            obj.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
            obj.insert("id".to_string(), Value::String(id.clone()));
        }
        debug_assert!(
            !resource.is_object()
                || resource.get("id").and_then(Value::as_str) == Some(id.as_str()),
            "resources.data->>'id' must match resources.id on create"
        );

        let now = Utc::now();
        let version_id = "1";
        let fhir_version_str = fhir_version.as_mime_param();
        let is_deleted = false;

        // Resource row, history row and the existence check in one statement.
        //
        // The check used to be its own `SELECT` — a round trip per create, on the
        // path a bulk import takes for every resource — and it was racy besides:
        // two concurrent creates of the same id could both pass it and one would
        // then fail on the primary key with an internal error instead of
        // `AlreadyExists`. `ON CONFLICT DO NOTHING` decides it atomically.
        //
        // On conflict the CTE yields no row, so the history insert selects
        // nothing and the statement reports zero rows affected — one signal for
        // both writes. A soft-deleted resource still occupies its primary key, so
        // it conflicts too, exactly as the old check treated it.
        // Guarded foreground create: one transaction holds the advisory write
        // lock, the resource/history insert, and the search/FTS index writes.
        // `SearchParameter` takes the exclusive tenant gate; every other type
        // takes the shared gate plus its own resource key.
        let transaction = client
            .transaction()
            .await
            .map_err(|e| internal_error(format!("Failed to begin create: {e}")))?;
        let write_result: StorageResult<()> = async {
            if resource_type == "SearchParameter" {
                acquire_exclusive_write_gate(&transaction, tenant_id).await?;
            } else {
                acquire_shared_write_locks(&transaction, tenant_id, &[(resource_type, id.as_str())])
                    .await?;
            }
            let inserted = execute_cached(
                &transaction,
                "WITH ins AS (
                     INSERT INTO resources (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                     ON CONFLICT (tenant_id, resource_type, id) DO NOTHING
                     RETURNING tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version
                 )
                 INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
                 SELECT tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version FROM ins",
                &[&tenant_id, &resource_type, &id, &version_id, &resource, &now, &is_deleted, &fhir_version_str],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to insert resource: {}", e)))?;

            if inserted == 0 {
                return Err(StorageError::Resource(ResourceError::AlreadyExists {
                    resource_type: resource_type.to_string(),
                    id: id.clone(),
                }));
            }

            let extractor = self
                .write_extractor(
                    &transaction,
                    tenant_id,
                    !self.is_search_offloaded(),
                    resource_type == "SearchParameter",
                )
                .await?;
            self.index_resource_guarded(
                &transaction,
                &extractor,
                tenant_id,
                resource_type,
                &id,
                now,
                IndexWrite::Fresh,
                &resource,
            )
            .await?;
            if resource_type == "SearchParameter"
                && self.tenant_registries().create_affects_overlay(&resource)
            {
                mark_search_parameter_dirty_pg(&transaction, tenant_id, &[&resource]).await?;
            }
            Ok(())
        }
        .await;
        match write_result {
            Ok(()) => {
                transaction
                    .commit()
                    .await
                    .map_err(|e| internal_error(format!("Failed to commit create: {e}")))?;
                client.mark_settled();
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .map_err(|e| internal_error(format!("Failed to rollback create: {e}")))?;
                client.mark_settled();
                return Err(error);
            }
        }
        drop(client);

        // An overlay-affecting SearchParameter write: reload the stored cache
        // and drop the per-tenant registries so they rebuild. Seeded spec
        // copies never affect the overlay (see `create_affects_overlay`),
        // which keeps bulk seeding from triggering an O(n²) reload storm.
        if resource_type == "SearchParameter"
            && self.tenant_registries().create_affects_overlay(&resource)
        {
            if let Err(e) = self.reload_stored_cache().await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        // Return the stored resource with updated metadata
        Ok(StoredResource::from_storage(
            resource_type,
            &id,
            version_id,
            tenant.tenant_id().clone(),
            resource,
            now,
            now,
            None,
            fhir_version,
        ))
    }

    async fn create_or_update(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<(StoredResource, bool)> {
        // Unconditional PUT is last-writer-wins at the API surface, but every
        // branch below is a check-then-act on the `read`: the row can be
        // created, bumped, deleted or restored by another writer (on this or
        // another instance) between the read and the write. Each write is a
        // compare-and-swap, so a lost race surfaces as a typed error rather
        // than corrupting anything — and because *this* method decides
        // existence itself, none of those errors is a legitimate answer from
        // it: `VersionConflict` from `update`, `AlreadyExists` from `create`,
        // and `NotFound` from `update` (the row was deleted underneath it) or
        // `restore_deleted` (another PUT restored the tombstone first) all
        // mean "re-read and go again". A
        // bounded number of retries absorbs the race; the last attempt's
        // error propagates so a pathological caller cannot spin forever.
        const MAX_CAS_RETRIES: usize = 3;
        let mut attempts = 0;
        let mut resource = resource;
        loop {
            // Each attempt consumes a body; keep a copy only while a retry is
            // still possible so the final attempt moves rather than clones.
            let body = if attempts < MAX_CAS_RETRIES {
                resource.clone()
            } else {
                std::mem::take(&mut resource)
            };

            let result = match self.read(tenant, resource_type, id).await {
                // Update existing (preserves original FHIR version)
                Ok(Some(current)) => self
                    .update(tenant, &current, body)
                    .await
                    .map(|updated| (updated, false)),
                // Create new with specific ID
                Ok(None) => {
                    let mut body = body;
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert("id".to_string(), Value::String(id.to_string()));
                    }
                    self.create(tenant, resource_type, body, fhir_version)
                        .await
                        .map(|created| (created, true))
                }
                // A deleted resource is brought back to life by a subsequent
                // update (FHIR http.html#delete), continuing the existing
                // version chain rather than being rejected with `Gone`.
                Err(StorageError::Resource(ResourceError::Gone { .. })) => self
                    .restore_deleted(tenant, resource_type, id, body)
                    .await
                    .map(|restored| (restored, true)),
                Err(e) => Err(e),
            };

            match result {
                Err(
                    StorageError::Concurrency(ConcurrencyError::VersionConflict { .. })
                    | StorageError::Resource(
                        ResourceError::NotFound { .. } | ResourceError::AlreadyExists { .. },
                    ),
                ) if attempts < MAX_CAS_RETRIES => {
                    attempts += 1;
                    continue;
                }
                other => return other,
            }
        }
    }

    async fn read(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let row = query_opt_cached(
            &client,
            "SELECT version_id, data, last_updated, is_deleted, deleted_at, fhir_version
                 FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
            &[&tenant_id, &resource_type, &id],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to read resource: {}", e)))?;

        match row {
            Some(row) => {
                let version_id: String = row.get(0);
                let data: Value = row.get(1);
                let last_updated: DateTime<Utc> = row.get(2);
                let is_deleted: bool = row.get(3);
                let deleted_at: Option<DateTime<Utc>> = row.get(4);
                let fhir_version_str: String = row.get(5);

                // If deleted, return Gone error
                if is_deleted {
                    return Err(StorageError::Resource(ResourceError::Gone {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                        deleted_at,
                    }));
                }

                let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                    .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                Ok(Some(StoredResource::from_storage(
                    resource_type,
                    id,
                    version_id,
                    tenant.tenant_id().clone(),
                    data,
                    last_updated,
                    last_updated,
                    None,
                    fhir_version,
                )))
            }
            None => Ok(None),
        }
    }

    async fn update(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        // Tags and security labels the update leaves out are kept (#2562).
        let mut resource = resource;
        merge_update_meta(current.content(), &mut resource);
        self.store_update(tenant, current, resource).await
    }

    async fn update_verbatim(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        self.store_update(tenant, current, resource).await
    }

    async fn delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<()> {
        self.soft_delete(tenant, resource_type, id, None).await
    }

    async fn delete_versioned(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        self.soft_delete(tenant, resource_type, id, Some(expected_version))
            .await
    }

    async fn count(
        &self,
        tenant: &TenantContext,
        resource_type: Option<&str>,
    ) -> StorageResult<u64> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let count: i64 = if self.has_fast_type_counts() {
            if let Some(rt) = resource_type {
                let sql = super::schema::fast_type_count_scalar_sql(
                    "tenant_id = $1 AND resource_type = $2",
                );
                let row = client
                    .query_one(&sql, &[&tenant_id, &rt])
                    .await
                    .or_query_error("Failed to count resources")?;
                row.get(0)
            } else {
                let sql = super::schema::fast_type_count_scalar_sql("tenant_id = $1");
                let row = client
                    .query_one(&sql, &[&tenant_id])
                    .await
                    .or_query_error("Failed to count resources")?;
                row.get(0)
            }
        } else if let Some(rt) = resource_type {
            let row = client
                .query_one(
                    "SELECT COUNT(*) FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE",
                    &[&tenant_id, &rt],
                )
                .await
                .or_query_error("Failed to count resources")?;
            row.get(0)
        } else {
            let row = client
                .query_one(
                    "SELECT COUNT(*) FROM resources WHERE tenant_id = $1 AND is_deleted = FALSE",
                    &[&tenant_id],
                )
                .await
                .or_query_error("Failed to count resources")?;
            row.get(0)
        };

        Ok(count.max(0) as u64)
    }

    async fn count_by_day(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> StorageResult<Vec<crate::core::DailyResourceCount>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // `last_updated` is `TIMESTAMPTZ`; normalise to UTC before truncating to a
        // calendar day so buckets are stable regardless of the session time zone.
        // The `(tenant_id, last_updated)` index supports the `>= $3` range scan.
        let rows = client
            .query(
                "SELECT (last_updated AT TIME ZONE 'UTC')::date AS day, COUNT(*)::bigint AS n \
                 FROM resources \
                 WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE \
                   AND last_updated >= $3 \
                 GROUP BY day ORDER BY day",
                &[&tenant_id, &resource_type, &since],
            )
            .await
            .or_query_error("Failed to count resources by day")?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let day: chrono::NaiveDate = row.get(0);
            let n: i64 = row.get(1);
            out.push(crate::core::DailyResourceCount {
                day,
                count: n.max(0) as u64,
            });
        }
        Ok(out)
    }

    async fn count_deltas_by_bucket(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
        bucket_seconds: i64,
    ) -> StorageResult<Vec<crate::core::ResourceCountDelta>> {
        if bucket_seconds <= 0 {
            return Err(internal_error(
                "count_deltas_by_bucket: bucket_seconds must be positive".to_string(),
            ));
        }
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let since_bound = crate::core::bucket_floor(since, bucket_seconds);

        // Floor each version's `last_updated` to its epoch-aligned bucket:
        // epoch seconds / width, floored, scaled back, then read as a timestamptz.
        // Epoch arithmetic is timezone-independent, so buckets are stable whatever
        // the session TimeZone. The `(tenant_id, last_updated)` history index
        // supports the `>= $3` range scan. Delta rule per the trait doc: creation
        // `+1`, delete `-1`, plain update `0`.
        //
        // `$4::bigint` is cast explicitly: `EXTRACT(EPOCH FROM ...)` is `numeric`, so
        // without it Postgres infers the parameter as `numeric` too and rejects the
        // `i64` we bind.
        let rows = client
            .query(
                "SELECT to_timestamp( \
                          (FLOOR(EXTRACT(EPOCH FROM last_updated) / $4::bigint) * $4::bigint) \
                          ::double precision \
                        ) AS bucket, \
                        SUM(CASE WHEN is_deleted THEN -1 \
                                 WHEN version_id = '1' THEN 1 \
                                 ELSE 0 END)::bigint AS delta \
                 FROM resource_history \
                 WHERE tenant_id = $1 AND resource_type = $2 AND last_updated >= $3 \
                 GROUP BY bucket \
                 HAVING SUM(CASE WHEN is_deleted THEN -1 \
                                 WHEN version_id = '1' THEN 1 \
                                 ELSE 0 END) <> 0 \
                 ORDER BY bucket",
                &[&tenant_id, &resource_type, &since_bound, &bucket_seconds],
            )
            .await
            .or_query_error("Failed to count resource deltas")?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let bucket_start: DateTime<Utc> = row.get(0);
            let delta: i64 = row.get(1);
            out.push(crate::core::ResourceCountDelta {
                bucket_start,
                delta,
            });
        }
        Ok(out)
    }

    async fn count_deltas_by_type_and_bucket(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
        since: DateTime<Utc>,
        bucket_seconds: i64,
    ) -> StorageResult<Vec<(String, crate::core::ResourceCountDelta)>> {
        if resource_types.is_empty() {
            return Ok(Vec::new());
        }
        if bucket_seconds <= 0 {
            return Err(internal_error(
                "count_deltas_by_type_and_bucket: bucket_seconds must be positive".to_string(),
            ));
        }
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let since_bound = crate::core::bucket_floor(since, bucket_seconds);
        let mut types: Vec<&str> = resource_types.to_vec();
        types.sort_unstable();
        types.dedup();

        // One scan for every requested type (#1078): the same epoch bucketing,
        // `$4::bigint` cast (see `count_deltas_by_bucket`) and delta rule, over
        // the `(tenant_id, last_updated)` history index's `>= $3` range, with
        // `resource_type = ANY($2)` filtering it and splitting the grouping —
        // so each type's rows equal its per-type call's.
        let rows = client
            .query(
                "SELECT resource_type, \
                        to_timestamp( \
                          (FLOOR(EXTRACT(EPOCH FROM last_updated) / $4::bigint) * $4::bigint) \
                          ::double precision \
                        ) AS bucket, \
                        SUM(CASE WHEN is_deleted THEN -1 \
                                 WHEN version_id = '1' THEN 1 \
                                 ELSE 0 END)::bigint AS delta \
                 FROM resource_history \
                 WHERE tenant_id = $1 AND resource_type = ANY($2) AND last_updated >= $3 \
                 GROUP BY resource_type, bucket \
                 HAVING SUM(CASE WHEN is_deleted THEN -1 \
                                 WHEN version_id = '1' THEN 1 \
                                 ELSE 0 END) <> 0 \
                 ORDER BY resource_type, bucket",
                &[&tenant_id, &types, &since_bound, &bucket_seconds],
            )
            .await
            .or_query_error("Failed to count resource deltas by type")?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let resource_type: String = row.get(0);
            let bucket_start: DateTime<Utc> = row.get(1);
            let delta: i64 = row.get(2);
            out.push((
                resource_type,
                crate::core::ResourceCountDelta {
                    bucket_start,
                    delta,
                },
            ));
        }
        Ok(out)
    }

    async fn activity_histogram(
        &self,
        tenant: &TenantContext,
        since: DateTime<Utc>,
    ) -> StorageResult<Vec<crate::core::ActivityCell>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Normalise to UTC, then EXTRACT weekday (DOW: 0=Sunday..6=Saturday) and
        // hour (0..23) so the grid matches the SQL/Mongo backends and JS's
        // `Date.getDay()`. The `(tenant_id, last_updated)` history index backs
        // the `>= $2` range scan.
        let rows = client
            .query(
                "SELECT EXTRACT(DOW FROM (last_updated AT TIME ZONE 'UTC'))::int AS wd, \
                        EXTRACT(HOUR FROM (last_updated AT TIME ZONE 'UTC'))::int AS hr, \
                        COUNT(*)::bigint AS n \
                 FROM resource_history \
                 WHERE tenant_id = $1 AND last_updated >= $2 \
                 GROUP BY wd, hr",
                &[&tenant_id, &since],
            )
            .await
            .or_query_error("Failed to compute activity histogram")?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let wd: i32 = row.get(0);
            let hr: i32 = row.get(1);
            let n: i64 = row.get(2);
            out.push(crate::core::ActivityCell {
                weekday: wd.clamp(0, 6) as u8,
                hour: hr.clamp(0, 23) as u8,
                count: n.max(0) as u64,
            });
        }
        Ok(out)
    }

    async fn count_all_types(&self, tenant: &TenantContext) -> StorageResult<Vec<(String, u64)>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let sql: std::borrow::Cow<'static, str> = if self.has_fast_type_counts() {
            std::borrow::Cow::Owned(super::schema::fast_type_count_grouped_sql(
                "resource_type",
                Some("tenant_id = $1"),
            ))
        } else {
            std::borrow::Cow::Borrowed(
                "SELECT resource_type, COUNT(*)::bigint FROM resources \
                 WHERE tenant_id = $1 AND is_deleted = FALSE \
                 GROUP BY resource_type",
            )
        };
        let rows = client
            .query(sql.as_ref(), &[&tenant_id])
            .await
            .or_query_error("Failed to count all types")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let rt: String = row.get(0);
            let n: i64 = row.get(1);
            out.push((rt, n.max(0) as u64));
        }
        Ok(out)
    }

    async fn count_by_types(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
    ) -> StorageResult<Vec<(String, u64)>> {
        // An empty `IN ()` is invalid SQL; nothing to count.
        if resource_types.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        if self.has_fast_type_counts() {
            let types: Vec<&str> = resource_types.to_vec();
            let sql = super::schema::fast_type_count_grouped_sql(
                "resource_type",
                Some("tenant_id = $1 AND resource_type = ANY($2::text[])"),
            );
            let rows = client
                .query(&sql, &[&tenant_id, &types])
                .await
                .or_query_error("Failed to count by types")?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let rt: String = row.get(0);
                let n: i64 = row.get(1);
                out.push((rt, n.max(0) as u64));
            }
            return Ok(out);
        }

        // Bind tenant_id as $1 and each requested type as $2, $3, ...; the type
        // names are bound as parameters, never interpolated into the SQL text.
        let placeholders = (0..resource_types.len())
            .map(|i| format!("${}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT resource_type, COUNT(*)::bigint FROM resources \
             WHERE tenant_id = $1 AND is_deleted = FALSE AND resource_type IN ({}) \
             GROUP BY resource_type",
            placeholders
        );

        // Owned bind values in $1..$n order: tenant first, then the requested types.
        let mut query_params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> =
            Vec::with_capacity(resource_types.len() + 1);
        query_params.push(Box::new(tenant_id.to_string()));
        for rt in resource_types {
            query_params.push(Box::new(rt.to_string()));
        }
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = query_params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        let rows = client
            .query(&sql, &param_refs)
            .await
            .or_query_error("Failed to count by types")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let rt: String = row.get(0);
            let n: i64 = row.get(1);
            out.push((rt, n.max(0) as u64));
        }
        Ok(out)
    }

    async fn count_by_tenant(&self) -> StorageResult<Vec<(String, u64)>> {
        // Cross-tenant admin aggregate (see trait docs): no tenant filter. It
        // scans every live row, so it can run for seconds; `query_owned` keeps
        // its session out of the pool until PostgreSQL answers, even if this
        // caller is dropped first (#1826), and bounds it with the count's own
        // budget, below the HTTP request timeout by default, so REST callers
        // get a `504` rather than a `408` (#1911).
        let sql = if self.has_fast_type_counts() {
            super::schema::COUNT_BY_TENANT_FAST_SQL
        } else {
            Self::COUNT_BY_TENANT_SQL
        };
        let rows = self
            .query_owned(
                sql,
                "Failed to count by tenant",
                self.config()
                    .effective_count_by_tenant_statement_timeout_ms(),
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let tid: String = row.get(0);
            let n: i64 = row.get(1);
            out.push((tid, n.max(0) as u64));
        }
        Ok(out)
    }

    async fn discover_tenants(
        &self,
        _req: &crate::core::DiscoveryRequest,
    ) -> StorageResult<crate::core::TenantDiscovery> {
        // The grouped count already spans every tenant in one query, so it is
        // complete discovery of live resources; the request budget is moot.
        Ok(crate::core::TenantDiscovery::from_grouped_counts(
            self.count_by_tenant().await?,
            crate::core::CountBasis::LiveResources,
        ))
    }

    async fn tenant_has_resources(&self, tenant: &TenantContext) -> StorageResult<bool> {
        // `EXISTS` stops at the first live row. `idx_resources_reindex_id`
        // (`(tenant_id, resource_type, id) WHERE is_deleted = FALSE`) leads with
        // `tenant_id` and holds live rows only, so this is one index probe
        // rather than the cross-tenant `GROUP BY` of `count_by_tenant` (#1912).
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let row = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM resources WHERE tenant_id = $1 AND is_deleted = FALSE)",
                &[&tenant_id],
            )
            .await
            .or_query_error("Failed to probe tenant resources")?;
        Ok(row.get(0))
    }

    fn supports_type_counts(&self) -> bool {
        true
    }

    async fn latest_write_marker(
        &self,
        tenant: &TenantContext,
        recent_since: Option<DateTime<Utc>>,
    ) -> StorageResult<Option<crate::core::WriteMarker>> {
        /// Cap on `recent_writes`: a change detector, not a figure (#1078).
        const RECENT_CAP: i64 = 10_000;

        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Both probes ride `idx_history_updated (tenant_id, last_updated)`: the
        // newest timestamp is one backward index step (no sort), and the recent
        // count walks the `>= $2` range only until the inner `LIMIT` stops it.
        // One round trip for both.
        let (latest, recent_writes) = match recent_since {
            Some(since) => {
                let row = client
                    .query_one(
                        "SELECT \
                           (SELECT last_updated FROM resource_history \
                             WHERE tenant_id = $1 ORDER BY last_updated DESC LIMIT 1), \
                           (SELECT COUNT(*)::bigint FROM \
                             (SELECT 1 FROM resource_history \
                               WHERE tenant_id = $1 AND last_updated >= $2 LIMIT $3) recent)",
                        &[&tenant_id, &since, &RECENT_CAP],
                    )
                    .await
                    .or_query_error("Failed to query latest write marker")?;
                let latest: Option<DateTime<Utc>> = row.get(0);
                let n: i64 = row.get(1);
                (latest, Some(n.max(0) as u64))
            }
            None => {
                let row = client
                    .query_opt(
                        "SELECT last_updated FROM resource_history \
                         WHERE tenant_id = $1 ORDER BY last_updated DESC LIMIT 1",
                        &[&tenant_id],
                    )
                    .await
                    .or_query_error("Failed to query latest write marker")?;
                (row.map(|r| r.get::<_, DateTime<Utc>>(0)), None)
            }
        };

        Ok(Some(crate::core::WriteMarker {
            latest,
            recent_writes,
        }))
    }

    fn supports_tenant_registry(&self) -> bool {
        true
    }

    async fn list_tenants(&self) -> StorageResult<Vec<crate::core::TenantRecord>> {
        let client = self.get_client().await?;
        let rows = client
            .query(
                "SELECT id, display_name, created_at FROM tenants \
                 ORDER BY created_at ASC, id ASC",
                &[],
            )
            .await
            .map_err(|e| internal_error(format!("query list_tenants: {e}")))?;
        Ok(rows
            .iter()
            .map(|row| crate::core::TenantRecord {
                id: row.get(0),
                display_name: row.get(1),
                created_at: row.get(2),
            })
            .collect())
    }

    async fn get_tenant(&self, id: &str) -> StorageResult<Option<crate::core::TenantRecord>> {
        let client = self.get_client().await?;
        let row = client
            .query_opt(
                "SELECT id, display_name, created_at FROM tenants WHERE id = $1",
                &[&id],
            )
            .await
            .map_err(|e| internal_error(format!("query get_tenant: {e}")))?;
        Ok(row.map(|row| crate::core::TenantRecord {
            id: row.get(0),
            display_name: row.get(1),
            created_at: row.get(2),
        }))
    }

    async fn register_tenant(
        &self,
        id: &str,
        display_name: Option<&str>,
    ) -> StorageResult<crate::core::TenantRecord> {
        // Backstop for the canonical tenant-id contract (issue #385). As with
        // SQLite, PostgreSQL keys tenants by an exact-match, case-sensitive
        // `tenant_id` column and has no derivation to protect — this keeps the
        // precondition uniform across every implementation.
        self.ensure_canonical_tenant_id(id)?;
        let client = self.get_client().await?;
        // Plain INSERT so a duplicate id surfaces as a constraint error; the
        // admin handler pre-checks existence and returns 409, so reaching here
        // with a duplicate is a race and a 500 is acceptable.
        let row = client
            .query_one(
                "INSERT INTO tenants (id, display_name) VALUES ($1, $2) \
                 RETURNING id, display_name, created_at",
                &[&id, &display_name],
            )
            .await
            .map_err(|e| internal_error(format!("register_tenant: {e}")))?;
        Ok(crate::core::TenantRecord {
            id: row.get(0),
            display_name: row.get(1),
            created_at: row.get(2),
        })
    }

    async fn deregister_tenant(&self, id: &str) -> StorageResult<bool> {
        crate::tenant::ensure_mutable_tenant(id)?;
        let client = self.get_client().await?;
        let changed = client
            .execute("DELETE FROM tenants WHERE id = $1", &[&id])
            .await
            .map_err(|e| internal_error(format!("deregister_tenant: {e}")))?;
        Ok(changed > 0)
    }

    async fn purge_tenant_data(&self, id: &str) -> StorageResult<u64> {
        crate::tenant::ensure_mutable_tenant(id)?;
        let mut client = self.guarded_client().await?;
        let tx = client.transaction().await.or_query_error("purge begin")?;
        acquire_exclusive_write_gate(&tx, id).await?;
        // Count current-version rows first (soft-deleted included) so we can
        // report what was removed.
        let removed: i64 = tx
            .query_one(
                "SELECT COUNT(*)::bigint FROM resources WHERE tenant_id = $1",
                &[&id],
            )
            .await
            .or_query_error("purge count")?
            .get(0);
        // These deletes are the only thing that removes the dependent rows:
        // `search_index` has no foreign key to `resources` (schema v24) and
        // nothing cascades. Same order as purge/purge_all.
        let epoch_delete =
            format!("DELETE FROM {SEARCH_PARAMETER_EPOCH_TABLE} WHERE tenant_id = $1");
        for sql in [
            "DELETE FROM search_index WHERE tenant_id = $1",
            "DELETE FROM search_index_dirty WHERE tenant_id = $1",
            "DELETE FROM resource_fts WHERE tenant_id = $1",
            "DELETE FROM resource_history WHERE tenant_id = $1",
            "DELETE FROM resources WHERE tenant_id = $1",
            // After `resources`, whose SearchParameter deletes bump it. A
            // cached overlay fingerprint includes the row's `xmin`, so a row
            // re-created later at a lower epoch still reads as a change.
            epoch_delete.as_str(),
        ] {
            tx.execute(sql, &[&id])
                .await
                .or_query_error("purge delete")?;
        }
        if self.has_fast_type_counts() {
            tx.execute(
                "SELECT pg_advisory_xact_lock($1, 0)",
                &[&super::schema::FAST_TYPE_COUNTS_COMPACT_LOCK_NAMESPACE],
            )
            .await
            .or_query_error("lock fast type counts compaction for tenant purge")?;
            tx.execute(
                "DELETE FROM resource_type_count_deltas WHERE tenant_id = $1",
                &[&id],
            )
            .await
            .or_query_error("purge resource_type_count_deltas")?;
            tx.execute(
                "DELETE FROM resource_type_counts WHERE tenant_id = $1",
                &[&id],
            )
            .await
            .or_query_error("purge resource_type_counts")?;
        }
        // Per-user settings are keyed by user, not tenant, so they are not swept
        // by the deletes above — but a client stores PHI-derived query strings in
        // them, which belong to this tenant (issue #313). Same transaction, so an
        // offboarding cannot half-apply.
        // Provider-side Bulk Submit submissions are tenant-keyed rows (#772).
        tx.execute(
            "DELETE FROM bulk_provider_submissions WHERE tenant_id = $1",
            &[&id],
        )
        .await
        .or_query_error("purge provider submissions")?;
        // Bulk Data Submit consumer state, export jobs and the secondary-sync
        // failure ledger all carry `tenant_id`; `bulk_submission_changes`
        // keeps the full prior body of every updated resource (#2279). Children
        // first, then parents, even though most of them cascade.
        for sql in [
            "DELETE FROM bulk_submission_changes WHERE tenant_id = $1",
            "DELETE FROM bulk_entry_results WHERE tenant_id = $1",
            "DELETE FROM bulk_manifest_file_progress WHERE tenant_id = $1",
            "DELETE FROM bulk_submit_files WHERE tenant_id = $1",
            "DELETE FROM bulk_manifests WHERE tenant_id = $1",
            "DELETE FROM bulk_submissions WHERE tenant_id = $1",
            // After `bulk_manifests`: marking a manifest pending locks its row
            // and then the checkpoint, so this order cannot deadlock with it.
            "DELETE FROM search_reindex_checkpoints WHERE tenant_id = $1",
            "DELETE FROM secondary_sync_failures WHERE tenant_id = $1",
            // Export progress/files have no `tenant_id`; they hang off the job.
            "DELETE FROM bulk_export_files WHERE job_id IN \
             (SELECT id FROM bulk_export_jobs WHERE tenant_id = $1)",
            "DELETE FROM bulk_export_progress WHERE job_id IN \
             (SELECT id FROM bulk_export_jobs WHERE tenant_id = $1)",
            "DELETE FROM bulk_export_jobs WHERE tenant_id = $1",
        ] {
            tx.execute(sql, &[&id])
                .await
                .or_query_error("purge bulk state")?;
        }
        // SQL query terminology relations are tenant-keyed rows (#2185).
        super::sof_terminology::purge_tenant_in_txn(&tx, id).await?;
        // The recorded authority of the tenant's Subscription writers (#3021).
        super::subscription_authority::purge_tenant_in_txn(&tx, id).await?;
        let settings = PostgresBackend::purge_tenant_settings_in_txn(&tx, id).await?;
        tx.commit().await.or_query_error("purge commit")?;
        client.mark_settled();
        drop(client);
        if let Err(error) = self.reload_stored_cache().await {
            tracing::warn!("SearchParameter cache reload after tenant purge failed: {error}");
        }
        if settings > 0 {
            tracing::info!(
                tenant = %id,
                documents = settings,
                "purged tenant-scoped content from user settings documents"
            );
        }
        Ok(removed.max(0) as u64)
    }
}

impl PostgresBackend {
    /// Stores `resource` as the next version of `current`, exactly as given.
    ///
    /// The body of both [`ResourceStorage::update`] (which merges `current`'s
    /// tags and security labels in first, #2562) and
    /// [`ResourceStorage::update_verbatim`].
    async fn store_update(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        let resource_type = current.resource_type();
        tenant.check_permission(Operation::Update, resource_type)?;

        let mut client = self.guarded_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let id = current.id();

        // The expected version is `current`'s, and the UPDATE below only matches a
        // row that still carries it — so the new version follows from what the
        // caller already read, with no round trip to ask what is stored.
        let expected_version = current.version_id().to_string();
        let new_version: u64 = expected_version.parse().unwrap_or(0) + 1;
        let new_version_str = new_version.to_string();

        // Ensure the resource has correct type and id
        let mut resource = resource;
        if let Some(obj) = resource.as_object_mut() {
            obj.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
            obj.insert("id".to_string(), Value::String(id.to_string()));
        }
        debug_assert!(
            !resource.is_object() || resource.get("id").and_then(Value::as_str) == Some(id),
            "resources.data->>'id' must match resources.id on update"
        );

        let now = Utc::now();
        let fhir_version_str = current.fhir_version().as_mime_param();

        // Version check, update and history row in one statement. The check used
        // to be a separate `SELECT` — a round trip on every update, and a
        // check-then-act besides: a concurrent writer could bump the version in
        // between and this update would overwrite it while reporting success.
        // Folding the expected version into the `WHERE` makes the two atomic.
        //
        // Zero rows means the update matched nothing; which of the two reasons it
        // was costs a query, but only on the path that is already failing.
        //
        // Guarded foreground update: one transaction holds the advisory write
        // lock, the resource/history write, and the search/FTS index writes.
        // `SearchParameter` takes the exclusive tenant gate; every other type
        // takes the shared gate plus its own resource key.
        let transaction = client
            .transaction()
            .await
            .map_err(|e| internal_error(format!("Failed to begin update: {e}")))?;
        let write_result: StorageResult<()> = async {
            if resource_type == "SearchParameter" {
                acquire_exclusive_write_gate(&transaction, tenant_id).await?;
            } else {
                acquire_shared_write_locks(&transaction, tenant_id, &[(resource_type, id)]).await?;
            }
            let updated = execute_cached(
                &transaction,
                "WITH upd AS (
                     UPDATE resources SET version_id = $1, data = $2, last_updated = $3
                     WHERE tenant_id = $4 AND resource_type = $5 AND id = $6
                       AND is_deleted = FALSE AND version_id = $7
                     RETURNING tenant_id, resource_type, id, version_id, data, last_updated, is_deleted
                 )
                 INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
                 SELECT tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, $8 FROM upd",
                &[
                    &new_version_str,
                    &resource,
                    &now,
                    &tenant_id,
                    &resource_type,
                    &id,
                    &expected_version,
                    &fhir_version_str,
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to update resource: {}", e)))?;

            if updated == 0 {
                let actual = transaction
                    .query_opt(
                        "SELECT version_id FROM resources
                     WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND is_deleted = FALSE",
                        &[&tenant_id, &resource_type, &id],
                    )
                    .await
                    .map_err(|e| internal_error(format!("Failed to get current version: {}", e)))?;

                return match actual {
                    Some(row) => Err(StorageError::Concurrency(
                        ConcurrencyError::VersionConflict {
                            resource_type: resource_type.to_string(),
                            id: id.to_string(),
                            expected_version,
                            actual_version: row.get::<_, String>(0),
                        },
                    )),
                    None => Err(StorageError::Resource(ResourceError::NotFound {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                    })),
                };
            }

            // Re-index the resource. `Replace` clears the old `search_index` rows
            // inside the same statement that writes the new ones — the clearing
            // `DELETE` used to be a `delete_search_index` call of its own here, i.e.
            // a second statement and a second round trip binding the same three
            // parameters. The `resource_fts` row stays either way:
            // `index_fts_content_guarded` upserts over it on the same connection.
            let extractor = self
                .write_extractor(
                    &transaction,
                    tenant_id,
                    !self.is_search_offloaded(),
                    resource_type == "SearchParameter",
                )
                .await?;
            self.index_resource_guarded(
                &transaction,
                &extractor,
                tenant_id,
                resource_type,
                id,
                now,
                IndexWrite::Replace,
                &resource,
            )
            .await?;
            if resource_type == "SearchParameter" {
                mark_search_parameter_dirty_pg(
                    &transaction,
                    tenant_id,
                    &[current.content(), &resource],
                )
                .await?;
            }
            Ok(())
        }
        .await;
        match write_result {
            Ok(()) => {
                transaction
                    .commit()
                    .await
                    .map_err(|e| internal_error(format!("Failed to commit update: {e}")))?;
                client.mark_settled();
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .map_err(|e| internal_error(format!("Failed to rollback update: {e}")))?;
                client.mark_settled();
                return Err(error);
            }
        }
        drop(client);

        // A SearchParameter write invalidates the tenant overlays.
        if resource_type == "SearchParameter" {
            if let Err(e) = self.reload_stored_cache().await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        Ok(StoredResource::from_storage(
            resource_type,
            id,
            new_version_str,
            tenant.tenant_id().clone(),
            resource,
            now,
            now,
            None,
            current.fhir_version(),
        ))
    }
}

// ============================================================================
// Owned Reads
// ============================================================================

impl PostgresBackend {
    /// Runs one parameterless read on a pooled session that a spawned task,
    /// not the caller, owns until PostgreSQL has answered it (#1826), under a
    /// statement budget of its own (#1911).
    ///
    /// tokio-postgres keeps a sent request running after its future is
    /// dropped, and the pool's `RecyclingMethod::Fast` re-pools a dropped
    /// client without waiting for it. A caller abandoned mid-statement (the
    /// REST `TimeoutLayer`, a disconnected UI request) would therefore hand
    /// the next checkout a session still busy on the server, and that
    /// checkout's statement would queue behind it. Here dropping the caller
    /// drops only the `JoinHandle`: the task keeps the session checked out
    /// until the response arrives — `statement_timeout_ms` bounds how long —
    /// and only then returns it to the pool. Nothing is cancelled, so no late
    /// cancel can reach a session a later checkout already holds. The cost
    /// is that an abandoned statement keeps its pool slot until it settles.
    ///
    /// The read runs in its own `READ ONLY` transaction opened with `SET
    /// LOCAL statement_timeout = statement_timeout_ms`, so the budget covers
    /// this statement alone and ends with the transaction: the session goes
    /// back to the pool with the pool-wide `statement_timeout` it was opened
    /// with. When the budget expires PostgreSQL ends the statement with
    /// `57014`, classified as [`BackendError::Timeout`]. Three round trips
    /// (`BEGIN` + `SET LOCAL`, the read, `COMMIT`/`ROLLBACK`) are noise beside
    /// a read worth owning.
    ///
    /// The session goes back to the pool once the transaction is closed:
    /// `COMMIT` after rows, `ROLLBACK` after a server `ERROR` (the budget
    /// expiring included). Any other failure (a closed socket, a `FATAL`
    /// termination, a failed `BEGIN` or close) — or the task itself being
    /// dropped, as at runtime shutdown — leaves the [`GuardedClient`]
    /// unsettled, which rolls back and discards the session instead of
    /// re-pooling it.
    ///
    /// Only [`ResourceStorage::count_by_tenant`] uses this today. Other raw
    /// `get_client()` reads that callers can abandon (`count_all_types`,
    /// `count_by_types`, `latest_write_marker`, `list_tenants`) are follow-ups.
    async fn query_owned(
        &self,
        sql: &'static str,
        context: &'static str,
        statement_timeout_ms: u64,
    ) -> StorageResult<Vec<tokio_postgres::Row>> {
        // A number from validated configuration, never request text.
        let begin =
            format!("BEGIN READ ONLY; SET LOCAL statement_timeout = {statement_timeout_ms}");
        let mut client = self.guarded_client().await?;
        let owner = tokio::spawn(async move {
            if let Err(error) = client.batch_execute(&begin).await {
                // Transaction state unknown: leave it unsettled.
                return Err(error);
            }
            let result = client.query(sql, &[]).await;
            let server_error = |error: &tokio_postgres::Error| {
                error.as_db_error().is_some_and(|db| {
                    db.parsed_severity() == Some(tokio_postgres::error::Severity::Error)
                })
            };
            let close = match &result {
                Ok(_) => Some("COMMIT"),
                Err(error) if server_error(error) => Some("ROLLBACK"),
                // Closed socket or FATAL: nothing to close on this session.
                Err(_) => None,
            };
            if let Some(close) = close {
                match client.batch_execute(close).await {
                    Ok(()) => client.mark_settled(),
                    // Rows already read stand; the session is discarded.
                    Err(error) if result.is_ok() => {
                        tracing::warn!("{context}: {close} failed; discarding session: {error}");
                    }
                    Err(_) => {}
                }
            }
            drop(client);
            result
        });
        match owner.await {
            Ok(result) => result.or_query_error(context),
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => Err(internal_error(format!(
                "{context}: query task ended: {error}"
            ))),
        }
    }
}

// ============================================================================
// Search Index Helpers
// ============================================================================

impl PostgresBackend {
    /// Soft-deletes a resource, optionally only at `expected_version`
    /// ([`ResourceStorage::delete`] / [`ResourceStorage::delete_versioned`]).
    async fn soft_delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: Option<&str>,
    ) -> StorageResult<()> {
        tenant.check_permission(Operation::Delete, resource_type)?;

        let mut client = self.guarded_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let now = Utc::now();

        // Soft delete the resource and write its deletion history row, in one
        // statement, deriving the tombstone's version from the row itself.
        //
        // Three things used to be separate here: a `SELECT version_id`, an
        // `UPDATE` compare-and-swapping against it, and an `INSERT` of the
        // history row. The `INSERT` was folded into the `UPDATE` first; this
        // folds in the `SELECT` too, so a delete is one round trip where it was
        // three. On the crud suite that is 275,382 statements and 275,382
        // occupied-connection round trips removed from a workload that already
        // demands ~36 cores' worth of PostgreSQL execution on a 4-core host —
        // the round trip, not the 0.06 ms of execution behind it, is what is
        // being bought back.
        //
        // ## Why this is *more* atomic, not less
        //
        // The read-then-CAS it replaces was correct but pessimistic. Under READ
        // COMMITTED, a writer landing between the `SELECT` and the `UPDATE`
        // meant the `version_id = <stale>` predicate matched nothing, and this
        // returned `NotFound` — a 404 for a resource that plainly existed and
        // was live. Computing `version_id + 1` inside the `UPDATE`'s target list
        // removes the window rather than detecting it: PostgreSQL takes the row
        // lock, and if the row was concurrently updated it re-evaluates both the
        // qualifier and the target list against the *committed new* version of
        // the tuple (EvalPlanQual). So the tombstone's version is always exactly
        // one more than whatever version is current at the instant the row is
        // locked, never one more than a version that has since moved on.
        //
        // That is what preserves the primary-key fix the CAS was introduced for.
        // `resource_history` is keyed `PRIMARY KEY (tenant_id, resource_type,
        // id, version_id)` (schema.rs). The failure the CAS prevented was a
        // history row computed from a stale read colliding with one a concurrent
        // writer had already inserted. A version derived from the locked row
        // cannot be stale, so it cannot collide — the invariant is enforced by
        // construction instead of by a guard that has to lose a race to notice.
        //
        // A concurrent *delete* is still resolved correctly and still costs
        // nothing extra: the loser re-evaluates `is_deleted = FALSE` against the
        // committed tombstone, matches no row, and reports `NotFound`, which is
        // exactly what it reported before.
        //
        // ## What changes, stated plainly
        //
        // An unconditional `DELETE` that races a concurrent `UPDATE` now
        // succeeds — deleting the version that writer just committed — where it
        // used to fail with `NotFound`. That is a deliberate correction: FHIR's
        // delete interaction (https://hl7.org/fhir/http.html#delete) carries no
        // precondition of its own, so "delete the current state" is the right
        // reading and the 404 was spurious. Callers that *do* want a
        // precondition use `If-Match`, which is evaluated above this layer.
        //
        // ## The versioned form (#1404)
        //
        // `If-Match` on `DELETE` used to be evaluated above this layer against
        // an earlier read and followed by this unconditional statement —
        // check-then-act, so a writer landing in between was deleted along with
        // the version the client named. `expected_version` threads the
        // precondition into the statement: `$5 IS NULL OR version_id = $5` is
        // evaluated on the locked row, and re-evaluated by EvalPlanQual against
        // the committed tuple if a writer got there first, so the comparison and
        // the delete cannot be separated. With no expected version the
        // predicate is constant-true and the statement is the one above.
        //
        // ## The version arithmetic
        //
        // `version_id` is `TEXT`, so the increment is guarded rather than a bare
        // cast: a non-numeric value would make `::bigint` raise 22P02 and turn a
        // delete into a 500. The `CASE` reproduces the Rust it replaces —
        // `current_version.parse::<u64>().unwrap_or(0) + 1` — for every value
        // this server can have written (`'7'` -> 8, `'007'` -> 8, `''` and
        // `'abc'` -> 1, matching `unwrap_or(0)`). `CASE` does not evaluate the
        // branch it did not select, so the cast never runs on a value the regex
        // rejected. Version ids are server-issued decimal integers on every
        // write path in this backend, so the fallback is unreachable in
        // practice and is here only so that it degrades the same way the Rust
        // did rather than differently.
        //
        // `RETURNING` feeds the history row from the tuple just written, so the
        // deletion entry carries the resource's own `fhir_version` without
        // making a round trip through the client. As in `create` and `update`,
        // no matching row means the CTE yields nothing, the insert selects
        // nothing, and the statement reports zero rows affected — one signal for
        // both writes. One statement is also one implicit transaction: the
        // tombstone lands with the delete or neither does.
        //
        // ## The tombstone stores `'null'::jsonb`, not the resource
        //
        // A deletion entry is the record that the resource was deleted, not a
        // version of the resource: FHIR gives it `request.method = DELETE` and
        // no `resource` in a history Bundle, and `410 Gone` on a vread of that
        // version. `history_entry_to_json` has always omitted the body, and the
        // vread handler now answers `410`, so nothing can ask for these bytes.
        //
        // Storing them was not free. `data` is a JSONB body of a few kilobytes;
        // the `UPDATE` above does not touch that column, so `resources` keeps
        // its existing TOAST datum untouched, but a TOAST pointer cannot be
        // shared across tables — inserting it into `resource_history` detoasts
        // the value, re-compresses it, writes it, and puts the whole body in the
        // WAL a second time. That was 10.6% of the crud suite's Postgres
        // execution time on run 33213565802 for a row no reader can reach.
        //
        // `'null'::jsonb` rather than `NULL` because `resource_history.data` is
        // `NOT NULL` (schema v1) and both `vread` and the history readers deserialise
        // the column into a `serde_json::Value` with a non-nullable `FromSql`;
        // a SQL `NULL` would panic in `row.get`, and widening the column would
        // put a migration and six read sites in the way of a write-path change.
        // `Value::Null` reaches the same readers as a well-formed value that
        // renders as `null`, and they already discard it for a deleted version.
        //
        // Rows written by an older build keep their bodies and are read back
        // exactly as before; nothing needs backfilling, because the only reader
        // was already dropping the value on the floor.
        let transaction = client
            .transaction()
            .await
            .map_err(|e| internal_error(format!("Failed to begin delete: {e}")))?;
        let write_result: StorageResult<()> = async {
            if resource_type == "SearchParameter" {
                acquire_exclusive_write_gate(&transaction, tenant_id).await?;
            } else {
                acquire_shared_write_locks(&transaction, tenant_id, &[(resource_type, id)]).await?;
            }
            let updated = execute_cached(
                &transaction,
                "WITH del AS (
                     UPDATE resources
                     SET is_deleted = TRUE,
                         deleted_at = $1,
                         last_updated = $1,
                         version_id = ((CASE WHEN version_id ~ '^[0-9]+$' THEN version_id::bigint ELSE 0 END) + 1)::text
                     WHERE tenant_id = $2 AND resource_type = $3 AND id = $4
                       AND is_deleted = FALSE
                       AND ($5::text IS NULL OR version_id = $5::text)
                     RETURNING tenant_id, resource_type, id, version_id, last_updated, is_deleted, fhir_version
                 )
                 INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
                 SELECT tenant_id, resource_type, id, version_id, 'null'::jsonb, last_updated, is_deleted, fhir_version FROM del",
                &[&now, &tenant_id, &resource_type, &id, &expected_version],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to delete resource: {}", e)))?;

            if updated == 0 {
            // Matched nothing. For a versioned delete that is either "nothing
            // live" or "live at another version"; telling them apart costs a
            // query, but only on the path that is already failing.
            if let Some(expected) = expected_version {
                let actual = transaction
                    .query_opt(
                        "SELECT version_id FROM resources
                         WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND is_deleted = FALSE",
                        &[&tenant_id, &resource_type, &id],
                    )
                    .await
                    .map_err(|e| internal_error(format!("Failed to get current version: {}", e)))?;
                if let Some(row) = actual {
                    return Err(StorageError::Concurrency(
                        ConcurrencyError::VersionConflict {
                            resource_type: resource_type.to_string(),
                            id: id.to_string(),
                            expected_version: expected.to_string(),
                            actual_version: row.get::<_, String>(0),
                        },
                    ));
                }
            }
                return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
                }));
            }

        // Delete search index entries (skip when search is offloaded)
            if !self.is_search_offloaded() {
                execute_cached(
                    &transaction,
                    "DELETE FROM search_index WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
                    &[&tenant_id, &resource_type, &id],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to delete search index: {}", e)))?;
                execute_cached(
                    &transaction,
                    "DELETE FROM resource_fts WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
                    &[&tenant_id, &resource_type, &id],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to delete FTS index: {e}")))?;
            }
            if resource_type == "SearchParameter" {
                let sp_data: Option<Value> = transaction
                    .query_opt(
                        "SELECT data FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
                        &[&tenant_id, &resource_type, &id],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("Failed to read deleted SearchParameter data: {e}"))
                    })?
                    .map(|row| row.get(0));
                match sp_data {
                    Some(data) => {
                        mark_search_parameter_dirty_pg(&transaction, tenant_id, &[&data]).await?;
                    }
                    None => {
                        mark_search_index_dirty_pg(&transaction, tenant_id, "*", None).await?;
                    }
                }
            }
            Ok(())
        }
        .await;
        match write_result {
            Ok(()) => {
                transaction
                    .commit()
                    .await
                    .map_err(|e| internal_error(format!("Failed to commit delete: {e}")))?;
                client.mark_settled();
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .map_err(|e| internal_error(format!("Failed to rollback delete: {e}")))?;
                client.mark_settled();
                return Err(error);
            }
        }
        drop(client);

        // A SearchParameter delete invalidates the tenant overlays.
        if resource_type == "SearchParameter" {
            if let Err(e) = self.reload_stored_cache().await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        Ok(())
    }

    /// Brings a soft-deleted resource back to life with new content.
    ///
    /// FHIR permits a deleted resource to be restored by a subsequent update
    /// ([http.html#delete](https://hl7.org/fhir/http.html#delete)), so a `PUT`
    /// onto a deleted id must succeed instead of failing with `Gone`. The
    /// restored resource continues the existing version chain (the deletion
    /// record keeps its version, the restore gets the next one) and keeps the
    /// FHIR version the resource was originally stored under.
    ///
    /// The tombstone is re-read inside the transaction, under the same
    /// per-resource advisory lock every other write path takes, so two PUTs
    /// racing onto one tombstone serialize: the winner restores it, and the
    /// loser finds no deleted row and reports `NotFound`, which
    /// `create_or_update` turns into a fresh read-and-retry (landing on
    /// `update`). Returns `NotFound` only under such a concurrent write — the
    /// caller has already established a tombstone exists.
    async fn restore_deleted(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        tenant.check_permission(Operation::Update, resource_type)?;
        let mut client = self.guarded_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let mut resource = resource;
        if let Some(obj) = resource.as_object_mut() {
            obj.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
            obj.insert("id".to_string(), Value::String(id.to_string()));
        }
        debug_assert!(
            !resource.is_object() || resource.get("id").and_then(Value::as_str) == Some(id),
            "resources.data->>'id' must match resources.id on restore_deleted"
        );

        let now = Utc::now();
        let transaction = client
            .transaction()
            .await
            .map_err(|e| internal_error(format!("Failed to begin restore: {e}")))?;
        let write_result: StorageResult<(String, String)> = async {
            if resource_type == "SearchParameter" {
                acquire_exclusive_write_gate(&transaction, tenant_id).await?;
            } else {
                acquire_shared_write_locks(&transaction, tenant_id, &[(resource_type, id)]).await?;
            }
            let row = transaction
                .query_opt(
                    "SELECT version_id, fhir_version FROM resources
                     WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND is_deleted = TRUE",
                    &[&tenant_id, &resource_type, &id],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to read deleted resource: {e}")))?;
            let Some(row) = row else {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            };
            let deleted_version: String = row.get(0);
            let fhir_version_str: String = row.get(1);
            let new_version_str = (deleted_version.parse::<u64>().unwrap_or(0) + 1).to_string();
            let is_deleted = false;
            execute_cached(
                &transaction,
                "UPDATE resources
                 SET version_id = $1, data = $2, last_updated = $3, is_deleted = FALSE, deleted_at = NULL
                 WHERE tenant_id = $4 AND resource_type = $5 AND id = $6",
                &[&new_version_str, &resource, &now, &tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to restore resource: {e}")))?;
            execute_cached(
                &transaction,
                "INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[&tenant_id, &resource_type, &id, &new_version_str, &resource, &now, &is_deleted, &fhir_version_str],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to insert restore history: {e}")))?;
            let extractor = self
                .write_extractor(
                    &transaction,
                    tenant_id,
                    !self.is_search_offloaded(),
                    resource_type == "SearchParameter",
                )
                .await?;
            self.index_resource_guarded(
                &transaction,
                &extractor,
                tenant_id,
                resource_type,
                id,
                now,
                IndexWrite::Replace,
                &resource,
            )
            .await?;
            if resource_type == "SearchParameter" {
                mark_search_parameter_dirty_pg(&transaction, tenant_id, &[&resource]).await?;
            }
            Ok((new_version_str, fhir_version_str))
        }
        .await;
        let (new_version_str, fhir_version_str) = match write_result {
            Ok(result) => {
                transaction
                    .commit()
                    .await
                    .map_err(|e| internal_error(format!("Failed to commit restore: {e}")))?;
                client.mark_settled();
                result
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .map_err(|e| internal_error(format!("Failed to rollback restore: {e}")))?;
                client.mark_settled();
                return Err(error);
            }
        };
        drop(client);

        // A restored SearchParameter re-enters the tenant overlays.
        if resource_type == "SearchParameter" {
            if let Err(e) = self.reload_stored_cache().await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        let fhir_version = FhirVersion::from_storage(&fhir_version_str)
            .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

        Ok(StoredResource::from_storage(
            resource_type,
            id,
            new_version_str,
            tenant.tenant_id().clone(),
            resource,
            now,
            now,
            None,
            fhir_version,
        ))
    }

    /// Indexes a mutation on its already guarded transaction connection.
    ///
    /// The caller holds the advisory write lock and an open transaction on
    /// `client`, and passes an [`SearchParameterExtractor`] read from the
    /// persisted overlay inside that same transaction (see
    /// [`PostgresBackend::authoritative_extractor`]). `index_fts_content_guarded`
    /// finishes the write on the same connection.
    // Eight arguments, all of them distinct identity/coordinate values the
    // write path already has in hand; bundling them into a struct would add a
    // move on the hottest indexing path without removing a single argument.
    #[allow(clippy::too_many_arguments)]
    async fn index_resource_guarded<C>(
        &self,
        client: &C,
        extractor: &SearchParameterExtractor,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        last_updated: DateTime<Utc>,
        mode: IndexWrite,
        resource: &Value,
    ) -> StorageResult<()>
    where
        C: GenericClient + Sync + ?Sized,
    {
        if self.is_search_offloaded() {
            mark_search_index_dirty_offloaded_pg(client, tenant_id, resource_type).await?;
            return Ok(());
        }

        let (mut rows, extraction_incomplete) =
            match extractor.extract_checked(resource, resource_type) {
                Ok((values, incomplete)) => (
                    PostgresSearchIndexWriter::build_rows(
                        resource_type,
                        resource_id,
                        last_updated,
                        self.index_layout(),
                        self.max_composite_rows(),
                        values,
                    ),
                    incomplete,
                ),
                Err(error) => {
                    // Ordinary CRUD has always kept the resource when top-level
                    // extraction fails. Replace clears its old top-level rows.
                    tracing::warn!(
                        "Dynamic extraction failed for {resource_type}/{resource_id}: {error}"
                    );
                    (Vec::new(), true)
                }
            };
        for contained in extractor.extract_contained(resource) {
            rows.extend(PostgresSearchIndexWriter::build_contained_rows(
                (resource_type, resource_id),
                (&contained.contained_type, &contained.local_id),
                &contained.values,
            ));
        }

        match mode {
            IndexWrite::Fresh => {
                PostgresSearchIndexWriter::insert_rows(
                    client,
                    tenant_id,
                    resource_type,
                    resource_id,
                    &rows,
                )
                .await?;
            }
            IndexWrite::Replace => {
                PostgresSearchIndexWriter::replace_rows(
                    client,
                    tenant_id,
                    resource_type,
                    resource_id,
                    &rows,
                )
                .await?;
            }
        }
        if extraction_incomplete {
            mark_search_index_dirty_pg(client, tenant_id, resource_type, None).await?;
        }
        self.index_fts_content_guarded(client, tenant_id, resource_type, resource_id, resource)
            .await
    }

    /// A failed `to_tsvector` statement aborts its savepoint, not the mutation.
    ///
    /// `SAVEPOINT`, the FTS statement and `RELEASE SAVEPOINT` are sent back to
    /// back and answered together, so the success path costs one round trip
    /// instead of three. The FTS statement is prepared (through the
    /// connection's statement cache) *before* anything is sent, so each of the
    /// three requests is fully written to the connection's request queue on its
    /// future's first poll; `join3` polls them in argument order, tokio-postgres
    /// writes requests in queue order and PostgreSQL runs one connection's
    /// messages strictly in order. The server therefore sees exactly the
    /// sequence the awaited version sent.
    ///
    /// On failure the end state is the old one too. If the FTS statement fails,
    /// the transaction is aborted and the pipelined `RELEASE` fails with
    /// `25P02` without touching the savepoint stack, which is the state the old
    /// code left before it decided what to do: a `program_limit_exceeded`
    /// still rolls back to `guarded_fts`, retries truncated and releases; any
    /// other error is still returned with the transaction aborted.
    ///
    /// Precondition: `client` must be inside an open transaction. Every
    /// caller runs it in the mutation's transaction. There a `SAVEPOINT`
    /// fails only when the transaction is already aborted, which makes the
    /// other two fail with `25P02` as well, and it is reported as before.
    /// Outside a transaction the guard does not hold: `SAVEPOINT` fails with
    /// `25P01` (`no_active_sql_transaction`), but the pipelined FTS statement
    /// has already been sent and runs, and autocommits, as its own implicit
    /// transaction before the error is seen.
    pub(super) async fn index_fts_content_guarded<C>(
        &self,
        client: &C,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
    ) -> StorageResult<()>
    where
        C: deadpool_postgres::GenericClient + ?Sized,
    {
        if !self.fts_table_exists(client).await? {
            return Ok(());
        }
        let content = extract_searchable_content(resource);
        let sql = if content.is_empty() {
            FTS_DELETE_SQL
        } else {
            FTS_UPSERT_SQL
        };
        let statement = client
            .prepare_cached(sql)
            .await
            .map_err(|e| Self::fatal_fts_error(e, &content))?;
        let upsert_params: [&(dyn tokio_postgres::types::ToSql + Sync); 5] = [
            &resource_id,
            &resource_type,
            &tenant_id,
            &content.narrative,
            &content.full_content,
        ];
        let delete_params: [&(dyn tokio_postgres::types::ToSql + Sync); 3] =
            [&tenant_id, &resource_type, &resource_id];
        let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = if content.is_empty() {
            &delete_params
        } else {
            &upsert_params
        };
        let (savepoint, fts, release) = futures::future::join3(
            client.batch_execute("SAVEPOINT guarded_fts"),
            client.execute(&statement, params),
            client.batch_execute("RELEASE SAVEPOINT guarded_fts"),
        )
        .await;
        savepoint.map_err(|e| internal_error(format!("Failed to create FTS savepoint: {e}")))?;
        match fts {
            Ok(_) => {
                release.map_err(|e| internal_error(format!("Failed to release FTS savepoint: {e}")))
            }
            Err(error) => match Self::page_fts_error(error, content) {
                PageFtsError::ProgramLimitExceeded { content, .. } => {
                    client
                        .batch_execute("ROLLBACK TO SAVEPOINT guarded_fts")
                        .await
                        .map_err(|e| {
                            internal_error(format!("Failed to rollback FTS savepoint: {e}"))
                        })?;
                    Self::retry_truncated_fts(
                        client,
                        tenant_id,
                        resource_type,
                        resource_id,
                        &content,
                    )
                    .await?;
                    client
                        .batch_execute("RELEASE SAVEPOINT guarded_fts")
                        .await
                        .map_err(|e| {
                            internal_error(format!("Failed to release FTS savepoint: {e}"))
                        })
                }
                PageFtsError::Other(error) => Err(error),
            },
        }
    }

    /// Whether `resource_fts` exists, asked of the catalog at most once.
    ///
    /// This used to be an `information_schema.tables` lookup on every resource
    /// write. `information_schema` views are joins over the system catalogs, so
    /// that is not a free question, and the answer cannot change while the
    /// instance is serving: the table is created by `initialize_schema` and
    /// only migrations touch it, both of which run at startup under an advisory
    /// lock before any request is accepted.
    async fn fts_table_exists<C>(&self, client: &C) -> StorageResult<bool>
    where
        C: deadpool_postgres::GenericClient + ?Sized,
    {
        if let Some(known) = self.fts_table_exists.get() {
            return Ok(*known);
        }
        let exists = client
            .query_opt(
                "SELECT 1 FROM information_schema.tables WHERE table_name = 'resource_fts'",
                &[],
            )
            .await
            .map_err(|e| {
                let message = format!("Failed to check FTS table: {e}");
                internal_postgres_error(message, e)
            })?
            .is_some();
        let _ = self.fts_table_exists.set(exists);
        Ok(exists)
    }

    /// Index full-text search content for _text and _content searches.
    ///
    /// Populates the resource_fts table using PostgreSQL tsvector/tsquery.
    ///
    /// The write is an upsert keyed on `idx_fts_lookup`, which schema v28 makes
    /// UNIQUE. Two things follow from that. A rewrite no longer needs its own
    /// `DELETE` — `update` and `restore` leave the row alone and this statement
    /// replaces it in place, which removes one statement and one round trip from
    /// every update. And a
    /// duplicate `resource_fts` row is now impossible: `search_text` /
    /// `search_content` join `resources` to `resource_fts`, so a duplicate used
    /// to return the same resource twice in a `_text` / `_content` page.
    ///
    /// # Where the remaining cost is, measured
    ///
    /// This statement is still the single most expensive one in the crud suite
    /// after `search_index`: 2,597.9 s over 550,764 calls on run 33128380492,
    /// **4.717 ms to write one row**, 20% of the suite. The obvious suspect is
    /// GIN maintenance on `content_tsvector`, which is built from every string
    /// in the resource. It is not the answer. Decomposed on local Postgres 18.6
    /// over a 60,000-resource corpus (mean content 688 bytes, 61 lexemes), four
    /// clients, same statement, arms differing only in what the table carries:
    ///
    /// ```text
    /// arm                                        ms/call    share
    /// full upsert, both GIN indexes               0.1610     100%
    /// same, GIN indexes dropped                   0.1218      76%
    /// `to_tsvector` alone, nothing written        0.1020      63%
    /// ```
    ///
    /// So roughly **63% of this statement is `to_tsvector` running in the
    /// Postgres backend**, 24% is GIN, and 12% is the heap and unique-index
    /// write. And the tokeniser is linear in input bytes, not per call — 120,
    /// 688 and 2,752-byte inputs cost 0.021, 0.076 and 0.319 ms of tokenisation,
    /// a flat ~0.11 us/byte (~9 MB/s) across a 23x range.
    ///
    /// That redirects the obvious optimisations. GIN pending-list tuning has a
    /// 24% ceiling and measured +4.5% at `gin_pending_list_limit = 32MB`, inside
    /// noise; `fastupdate = off` was measured by an earlier seat at **2.24x
    /// slower** and must stay on. Deduplicating words before tokenising was
    /// tried and did nothing (545-byte deduplicated input, 0.0868 ms, against
    /// 688 bytes at 0.0841 ms) — it also changes `ts_rank` ordering for
    /// `_content` while leaving `@@` membership identical, so it costs
    /// semantics for no gain.
    ///
    /// The only lever that moves this is **fewer bytes reaching `to_tsvector`**,
    /// and `_content` is defined as the whole resource, so the bytes are the
    /// feature. What is left is therefore a policy decision rather than an
    /// optimisation: making the `content_tsvector` half optional would return
    /// most of 2,597.9 s to a deployment that does not use `_content`. It is
    /// deliberately not done here — the benchmark issues no `_text` or
    /// `_content` query at all, so switching it off would buy 20% of crud
    /// without buying any user anything, and a silently unindexed `_content`
    /// that answers with an empty page is worse than a slow one. The numbers are
    /// recorded so the choice can be made with them rather than guessed at.
    ///
    /// # A defect this does not fix
    ///
    /// `PostgresTransaction` (`transaction.rs`) writes `resources`,
    /// `resource_history` and `search_index`, and never `resource_fts`. A
    /// resource created through a bundle therefore has no full-text row and is
    /// invisible to `_text` and `_content` on this backend until something
    /// re-indexes it. That is pre-existing and unfiled. It is left alone here
    /// deliberately: the fix adds a `to_tsvector` per bundle entry, which is
    /// cost on the import path, and it belongs with a decision about the
    /// paragraph above rather than inside a performance change.
    async fn execute_fts_statement<C>(
        client: &C,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        content: &SearchableContent,
    ) -> Result<(), tokio_postgres::Error>
    where
        C: deadpool_postgres::GenericClient + ?Sized,
    {
        if content.is_empty() {
            execute_cached(
                client,
                FTS_DELETE_SQL,
                &[&tenant_id, &resource_type, &resource_id],
            )
            .await?;
            return Ok(());
        }

        execute_cached(
            client,
            FTS_UPSERT_SQL,
            &[
                &resource_id,
                &resource_type,
                &tenant_id,
                &content.narrative,
                &content.full_content,
            ],
        )
        .await?;
        Ok(())
    }

    async fn retry_truncated_fts<C>(
        client: &C,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        content: &SearchableContent,
    ) -> StorageResult<()>
    where
        C: deadpool_postgres::GenericClient + ?Sized,
    {
        let narrative = truncate_on_char_boundary(&content.narrative, FTS_MAX_INPUT_BYTES);
        let full_content = truncate_on_char_boundary(&content.full_content, FTS_MAX_INPUT_BYTES);
        tracing::warn!(
            "FTS content for {}/{} exceeds PostgreSQL's 1 MB tsvector limit; \
             indexing the first {} bytes of narrative and content only",
            resource_type,
            resource_id,
            FTS_MAX_INPUT_BYTES,
        );
        let truncated = SearchableContent {
            narrative: narrative.to_string(),
            full_content: full_content.to_string(),
        };
        Self::execute_fts_statement(client, tenant_id, resource_type, resource_id, &truncated)
            .await
            .map_err(|e| {
                let message = format!("Failed to insert FTS content: {e}");
                internal_postgres_error(message, e)
            })
    }

    async fn index_fts_content_page<C>(
        &self,
        client: &C,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
    ) -> Result<(), PageFtsError>
    where
        C: deadpool_postgres::GenericClient + ?Sized,
    {
        if !self
            .fts_table_exists(client)
            .await
            .map_err(PageFtsError::Other)?
        {
            return Ok(());
        }

        let content = extract_searchable_content(resource);
        match Self::execute_fts_statement(client, tenant_id, resource_type, resource_id, &content)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => Err(Self::page_fts_error(error, content)),
        }
    }

    /// Classifies a failed FTS statement for `content`: the 1 MB `tsvector`
    /// cap is retryable truncated, anything else is fatal.
    fn page_fts_error(error: tokio_postgres::Error, content: SearchableContent) -> PageFtsError {
        if error.code() == Some(&tokio_postgres::error::SqlState::PROGRAM_LIMIT_EXCEEDED) {
            return PageFtsError::ProgramLimitExceeded { error, content };
        }
        PageFtsError::Other(Self::fatal_fts_error(error, &content))
    }

    /// A failed FTS statement for `content` as a storage error.
    fn fatal_fts_error(error: tokio_postgres::Error, content: &SearchableContent) -> StorageError {
        let message = if content.is_empty() {
            format!("Failed to delete empty FTS index: {error}")
        } else {
            format!("Failed to insert FTS content: {error}")
        };
        internal_postgres_error(message, error)
    }

    /// Writes one FTS group. Its arrays are dropped before the caller replays
    /// an oversized group, keeping extracted text bounded to one group.
    async fn index_fts_content_group<C>(
        client: &C,
        tenant_id: &str,
        group: &[&StoredResource],
    ) -> Result<(), BatchFtsError>
    where
        C: deadpool_postgres::GenericClient + ?Sized,
    {
        debug_assert!(!group.is_empty() && group.len() <= FTS_BATCH_SIZE);
        let mut resource_types = Vec::with_capacity(group.len());
        let mut resource_ids = Vec::with_capacity(group.len());
        let mut narratives = Vec::with_capacity(group.len());
        let mut full_contents = Vec::with_capacity(group.len());
        let mut empty_types: Vec<&str> = Vec::new();
        let mut empty_ids: Vec<&str> = Vec::new();

        for resource in group {
            let content = extract_searchable_content(resource.content());
            if content.is_empty() {
                empty_types.push(resource.resource_type());
                empty_ids.push(resource.id());
                continue;
            }
            resource_types.push(resource.resource_type().to_string());
            resource_ids.push(resource.id().to_string());
            narratives.push(content.narrative);
            full_contents.push(content.full_content);
        }

        if !empty_ids.is_empty() {
            execute_cached(
                client,
                "DELETE FROM resource_fts
                     WHERE tenant_id = $1
                       AND (resource_type, resource_id) IN (
                           SELECT * FROM unnest($2::text[], $3::text[])
                       )",
                &[&tenant_id, &empty_types, &empty_ids],
            )
            .await
            .map_err(|e| {
                let message = format!("Failed to delete empty FTS index: {e}");
                BatchFtsError::Other(internal_postgres_error(message, e))
            })?;
        }

        if resource_types.is_empty() {
            return Ok(());
        }

        execute_cached(
            client,
            FTS_BATCH_UPSERT_SQL,
            &[
                &tenant_id,
                &resource_types,
                &resource_ids,
                &narratives,
                &full_contents,
            ],
        )
        .await
        .map_err(|error| {
            if error.code() == Some(&tokio_postgres::error::SqlState::PROGRAM_LIMIT_EXCEEDED) {
                BatchFtsError::ProgramLimitExceeded(error)
            } else {
                let message = format!("Failed to insert FTS content: {error}");
                BatchFtsError::Other(internal_postgres_error(message, error))
            }
        })?;
        Ok(())
    }

    /// Saves successful groups and search-parameter writes in one transaction.
    /// Only a group with an oversized FTS vector is replayed per resource.
    async fn index_reindex_fts_groups(
        &self,
        transaction: &deadpool_postgres::Transaction<'_>,
        tenant_id: &str,
        resources: &[&StoredResource],
    ) -> StorageResult<()> {
        if resources.is_empty() || !self.fts_table_exists(transaction).await? {
            return Ok(());
        }

        // chunks() supplies the nonempty, bounded groups required by the
        // group helper. Release each savepoint before reusing its name.
        for group in resources.chunks(FTS_BATCH_SIZE) {
            reindex_fts_savepoint_command(transaction, "SAVEPOINT reindex_fts_group")
                .await
                .map_err(|e| {
                    let message = format!("Failed to create FTS group savepoint: {e}");
                    internal_postgres_error(message, e)
                })?;

            match Self::index_fts_content_group(transaction, tenant_id, group).await {
                Ok(()) => {}
                Err(BatchFtsError::Other(error)) => return Err(error),
                Err(BatchFtsError::ProgramLimitExceeded(error)) => {
                    reindex_fts_savepoint_command(
                        transaction,
                        "ROLLBACK TO SAVEPOINT reindex_fts_group",
                    )
                    .await
                    .map_err(|e| {
                        let message = format!(
                            "Failed to rollback FTS group after PROGRAM_LIMIT_EXCEEDED: {e}"
                        );
                        internal_postgres_error(message, e)
                    })?;
                    tracing::debug!(
                        "Recovering PostgreSQL reindex FTS group after PROGRAM_LIMIT_EXCEEDED: {}",
                        error
                    );

                    for resource in group {
                        reindex_fts_savepoint_command(
                            transaction,
                            "SAVEPOINT reindex_fts_resource",
                        )
                        .await
                        .map_err(|e| {
                            let message = format!("Failed to create FTS resource savepoint: {e}");
                            internal_postgres_error(message, e)
                        })?;

                        let attempt = self
                            .index_fts_content_page(
                                transaction,
                                tenant_id,
                                resource.resource_type(),
                                resource.id(),
                                resource.content(),
                            )
                            .await;
                        match attempt {
                            Ok(()) => {}
                            Err(PageFtsError::ProgramLimitExceeded { content, error }) => {
                                reindex_fts_savepoint_command(
                                    transaction,
                                    "ROLLBACK TO SAVEPOINT reindex_fts_resource",
                                )
                                .await
                                .map_err(|e| {
                                    let message = format!(
                                        "Failed to rollback FTS resource after PROGRAM_LIMIT_EXCEEDED: {e}"
                                    );
                                    internal_postgres_error(message, e)
                                })?;
                                tracing::debug!(
                                    "Retrying PostgreSQL reindex FTS resource after PROGRAM_LIMIT_EXCEEDED: {}",
                                    error
                                );
                                Self::retry_truncated_fts(
                                    transaction,
                                    tenant_id,
                                    resource.resource_type(),
                                    resource.id(),
                                    &content,
                                )
                                .await?;
                            }
                            Err(PageFtsError::Other(error)) => return Err(error),
                        }
                        reindex_fts_savepoint_command(
                            transaction,
                            "RELEASE SAVEPOINT reindex_fts_resource",
                        )
                        .await
                        .map_err(|e| {
                            let message = format!("Failed to release FTS resource savepoint: {e}");
                            internal_postgres_error(message, e)
                        })?;
                    }
                }
            }

            reindex_fts_savepoint_command(transaction, "RELEASE SAVEPOINT reindex_fts_group")
                .await
                .map_err(|e| {
                    let message = format!("Failed to release FTS group savepoint: {e}");
                    internal_postgres_error(message, e)
                })?;
        }

        Ok(())
    }

    /// Removes a resource from search entirely: its `search_index` rows and its
    /// `resource_fts` row. Returns how many `search_index` rows went.
    ///
    /// This used to take an `FtsRow` telling it whether to drop the full-text
    /// row, because a *re-indexing* caller — `update`, `restore` — wanted only
    /// the `search_index` half cleared: the full-text write is an upsert against
    /// the UNIQUE `idx_fts_lookup` (schema v28) and replaces the row in place, so
    /// deleting it first was one statement and one round trip of pure waste
    /// (227.3 s over a 5-minute crud run's 192,825 updates, measured on run
    /// 33086933938).
    ///
    /// Those callers no longer come here at all. Clearing the `search_index`
    /// rows is now folded into the statement that writes the new ones
    /// (`IndexWrite::Replace` -> `PostgresSearchIndexWriter::replace_rows`),
    /// which removes a second statement and round trip on top of the one the
    /// `FtsRow` split removed. What is left is the one caller that means
    /// "unindex this resource" — `delete_search_entries`, the `$reindex` clear —
    /// and it always wanted both halves gone, so the parameter had one possible
    /// value and is now implicit.
    ///
    /// The obligation the enum carried is still real and now lives here: a
    /// caller that removes `search_index` rows and does *not* rewrite them must
    /// take the `resource_fts` row too, or the resource stays matchable by
    /// `_text` / `_content` after it has stopped matching everything else.
    pub(crate) async fn delete_search_index<C>(
        &self,
        client: &C,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
    ) -> StorageResult<u64>
    where
        C: GenericClient + ?Sized,
    {
        // When search is offloaded to a secondary backend, skip local index cleanup
        if self.is_search_offloaded() {
            return Ok(0);
        }

        // Delete from main search index
        let deleted = execute_cached(
                client,
                "DELETE FROM search_index WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
                &[&tenant_id, &resource_type, &resource_id],
            )
            .await
            .map_err(|e| {
                let message = format!("Failed to delete search index: {e}");
                internal_postgres_error(message, e)
            })?;

        // The full-text row goes with them.
        execute_cached(
            client,
            "DELETE FROM resource_fts WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
            &[&tenant_id, &resource_type, &resource_id],
        )
        .await
        .map_err(|e| {
            let message = format!("Failed to delete FTS index: {e}");
            internal_postgres_error(message, e)
        })?;

        Ok(deleted)
    }

    /// Resolves the stored row of each supplied resource under the group's
    /// locks: the live mask (deleted or missing rows index as nothing), and
    /// for each live one whether the supplied copy *is* that row.
    ///
    /// A group indexes the current stored body, never the caller's copy, and
    /// used to re-read every body to be sure. The copies the reindex driver
    /// supplies come from this backend's own page fetch, so almost always
    /// they still are the stored row: the metadata read now returns the
    /// row's `version_id` and `last_updated`, and a supplied copy carrying
    /// both (`last_updated` compared at PostgreSQL's microsecond precision)
    /// is used as it is. Every writer of `resources.data` — create, update,
    /// delete, restore, the bulk-submit paths — assigns a new `version_id`
    /// *and* a new `last_updated`, and a purge removes the row, so an
    /// unchanged pair means an unchanged body; a purge-and-recreate reuses
    /// version `1` but not the timestamp. Only the mismatches are re-read.
    /// A resource whose re-read finds no live row after all is reported as
    /// not live. The size guard that sends a group whose live bodies exceed
    /// 8 MiB to the per-resource path measures `pg_column_size(data)` — the
    /// stored, possibly compressed size — rather than serialising every body
    /// to text to measure it.
    ///
    /// Returns `None` for the oversized-group signal, otherwise the per-input
    /// re-read bodies (`None` where the supplied copy is current) and the
    /// live mask.
    async fn current_reindex_resources<C>(
        &self,
        client: &C,
        tenant: &TenantContext,
        resources: &[&StoredResource],
        exclusive_lane: bool,
    ) -> StorageResult<Option<(Vec<Option<StoredResource>>, Vec<bool>)>>
    where
        C: GenericClient + Sync,
    {
        struct CurrentRow {
            deleted: bool,
            version_id: String,
            last_updated: DateTime<Utc>,
            stored_bytes: i64,
        }
        let tenant_id = tenant.tenant_id().as_str();
        let resource_types: Vec<&str> = resources
            .iter()
            .map(|resource| resource.resource_type())
            .collect();
        let resource_ids: Vec<&str> = resources.iter().map(|resource| resource.id()).collect();
        let metadata = client
            .query(
                "SELECT resource_type, id, is_deleted, version_id, last_updated,
                        pg_column_size(data)::bigint
                 FROM resources WHERE tenant_id = $1 AND (resource_type, id) IN
                 (SELECT * FROM unnest($2::text[], $3::text[]))",
                &[&tenant_id, &resource_types, &resource_ids],
            )
            .await
            .or_query_error("Failed to inspect current reindex rows")?;
        let mut current = HashMap::with_capacity(metadata.len());
        for row in metadata {
            let key = (row.get::<_, String>(0), row.get::<_, String>(1));
            current.insert(
                key,
                CurrentRow {
                    deleted: row.get::<_, bool>(2),
                    version_id: row.get::<_, String>(3),
                    last_updated: row.get::<_, DateTime<Utc>>(4),
                    stored_bytes: row.get::<_, i64>(5),
                },
            );
        }
        let body_bytes: u64 = current
            .values()
            .filter(|row| !row.deleted)
            .map(|row| row.stored_bytes.max(0) as u64)
            .sum();
        if body_bytes > 8 * 1024 * 1024 && !exclusive_lane {
            return Ok(None);
        }
        let mut live = Vec::with_capacity(resources.len());
        let mut reread_types = Vec::new();
        let mut reread_ids = Vec::new();
        for supplied in resources {
            let key = (
                supplied.resource_type().to_string(),
                supplied.id().to_string(),
            );
            match current.get(&key) {
                Some(row) if !row.deleted => {
                    live.push(true);
                    let unchanged = row.version_id == supplied.version_id()
                        && row.last_updated.timestamp_micros()
                            == supplied.last_modified().timestamp_micros();
                    if !unchanged {
                        reread_types.push(supplied.resource_type());
                        reread_ids.push(supplied.id());
                    }
                }
                _ => live.push(false),
            }
        }
        let mut reread = HashMap::with_capacity(reread_ids.len());
        if !reread_ids.is_empty() {
            let rows = client
                .query(
                    "SELECT resource_type, id, version_id, data, last_updated, fhir_version
                     FROM resources WHERE tenant_id = $1 AND is_deleted = FALSE
                       AND (resource_type, id) IN
                       (SELECT * FROM unnest($2::text[], $3::text[]))",
                    &[&tenant_id, &reread_types, &reread_ids],
                )
                .await
                .or_query_error("Failed to load current reindex bodies")?;
            for row in &rows {
                let resource_type: String = row.get(0);
                let id: String = row.get(1);
                let version_id: String = row.get(2);
                let data: Value = row.get(3);
                let last_updated: DateTime<Utc> = row.get(4);
                let version: String = row.get(5);
                let fhir_version = FhirVersion::from_storage(&version)
                    .unwrap_or_else(FhirVersion::default_enabled);
                reread.insert(
                    (resource_type.clone(), id.clone()),
                    StoredResource::from_storage(
                        &resource_type,
                        &id,
                        version_id,
                        tenant.tenant_id().clone(),
                        data,
                        last_updated,
                        last_updated,
                        None,
                        fhir_version,
                    ),
                );
            }
        }
        let mut resolved = Vec::with_capacity(resources.len());
        for (index, supplied) in resources.iter().enumerate() {
            if !live[index] {
                resolved.push(None);
                continue;
            }
            let key = (
                supplied.resource_type().to_string(),
                supplied.id().to_string(),
            );
            let needs_reread = reread_types
                .iter()
                .zip(&reread_ids)
                .any(|(t, i)| *t == supplied.resource_type() && *i == supplied.id());
            if !needs_reread {
                resolved.push(None);
                continue;
            }
            match reread.remove(&key) {
                Some(resource) => resolved.push(Some(resource)),
                None => {
                    // Gone between the two statements: index it as nothing,
                    // as a row the metadata read had already found missing.
                    live[index] = false;
                    resolved.push(None);
                }
            }
        }
        Ok(Some((resolved, live)))
    }

    #[cfg(test)]
    async fn write_reindex_page_individually(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
    ) -> Vec<StorageResult<usize>> {
        let _fallback_span = crate::perf::span(crate::perf::Phase::ReindexFallback);
        let should_classify = !self.is_search_offloaded();
        let mut results = Vec::with_capacity(resources.len());
        for resource in resources {
            let result = match self
                .delete_search_entries(tenant, resource.resource_type(), resource.id())
                .await
            {
                Ok(_) => self.write_search_entries(tenant, resource).await,
                Err(error) => Err(error),
            };
            if should_classify {
                results.push(result.map_err(classify_standalone_reindex_error));
            } else {
                results.push(result);
            }
        }
        results
    }

    async fn write_reindex_group_individually(
        &self,
        tenant: &TenantContext,
        resources: &[&StoredResource],
        permit: Option<Arc<ReindexAdmission>>,
    ) -> Vec<StorageResult<usize>> {
        let _fallback_span = crate::perf::span(crate::perf::Phase::ReindexFallback);
        // This is the last attempt a resource gets: the single-resource group
        // below runs with `allow_replay` false, so its error is what the caller
        // reports. Classify it by SQL cause here, as the standalone reindex
        // does, so a timeout or a lost connection is not reported as an
        // internal failure. Offloaded search has its own writer and its errors
        // are not `tokio_postgres` ones, so leave those alone.
        let should_classify = !self.is_search_offloaded();
        let mut results = Vec::with_capacity(resources.len());
        for resource in resources {
            let result = Box::pin(self.write_reindex_group(
                tenant,
                &[*resource],
                false,
                false,
                permit.clone(),
            ))
            .await
            .into_iter()
            .next()
            .expect("one reindex input has one result");
            if should_classify {
                results.push(result.map_err(classify_standalone_reindex_error));
            } else {
                results.push(result);
            }
        }
        results
    }
}

// ============================================================================
// VersionedStorage Implementation
// ============================================================================

#[async_trait]
impl VersionedStorage for PostgresBackend {
    async fn vread(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        version_id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let row = client
            .query_opt(
                "SELECT data, last_updated, is_deleted, fhir_version
                 FROM resource_history
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND version_id = $4",
                &[&tenant_id, &resource_type, &id, &version_id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to read version: {}", e)))?;

        match row {
            Some(row) => {
                let data: Value = row.get(0);
                let last_updated: DateTime<Utc> = row.get(1);
                let is_deleted: bool = row.get(2);
                let fhir_version_str: String = row.get(3);

                // For deleted versions, use last_updated as deleted_at
                let deleted_at = if is_deleted { Some(last_updated) } else { None };

                let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                    .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                Ok(Some(StoredResource::from_storage(
                    resource_type,
                    id,
                    version_id,
                    tenant.tenant_id().clone(),
                    data,
                    last_updated,
                    last_updated,
                    deleted_at,
                    fhir_version,
                )))
            }
            None => Ok(None),
        }
    }

    async fn update_with_match(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        // Read current resource
        let current = self.read(tenant, resource_type, id).await?.ok_or_else(|| {
            StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            })
        })?;

        // Check version match. `expected_version` may arrive in any ETag
        // spelling (`W/"1"`, `"1"`, `1`), so normalise both sides — same as the
        // MongoDB and S3 backends.
        // `expected_version` is the client's `If-Match` field value, which is a
        // LIST and is satisfied when any listed tag matches (issue #311).
        if !if_match_field_satisfied(expected_version, current.version_id()) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: normalize_etag(expected_version).to_string(),
                    actual_version: current.version_id().to_string(),
                },
            ));
        }

        // Perform update
        self.update(tenant, &current, resource).await
    }

    async fn delete_with_match(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check version match
        let row = client
            .query_opt(
                "SELECT version_id FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND is_deleted = FALSE",
                &[&tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to get current version: {}", e)))?;

        let current_version = match row {
            Some(row) => row.get::<_, String>(0),
            None => {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
        };

        let expected = normalize_etag(expected_version);
        if !if_match_field_satisfied(expected_version, &current_version) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: expected.to_string(),
                    actual_version: current_version,
                },
            ));
        }

        drop(client);
        // Delete exactly the version the precondition was evaluated against.
        // A plain `delete` here was check-then-act: a writer landing after the
        // read above was deleted along with the version the client named
        // (#1404).
        self.delete_versioned(tenant, resource_type, id, &current_version)
            .await
    }

    async fn list_versions(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Vec<String>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let rows = client
            .query(
                "SELECT version_id FROM resource_history
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3
                 ORDER BY CAST(version_id AS INTEGER) ASC",
                &[&tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to list versions: {}", e)))?;

        let versions: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        Ok(versions)
    }
}

// ============================================================================
// InstanceHistoryProvider Implementation
// ============================================================================

#[async_trait]
impl InstanceHistoryProvider for PostgresBackend {
    async fn history_instance(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Build the query with filters
        let mut sql = String::from(
            "SELECT version_id, data, last_updated, is_deleted, fhir_version
             FROM resource_history
             WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
        );
        let mut param_index: usize = 4;
        let mut query_params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
            Box::new(tenant_id.to_string()),
            Box::new(resource_type.to_string()),
            Box::new(id.to_string()),
        ];

        // Apply deleted filter
        if !params.include_deleted {
            sql.push_str(" AND is_deleted = FALSE");
        }

        // Apply since filter
        if let Some(since) = &params.since {
            sql.push_str(&format!(" AND last_updated >= ${}", param_index));
            query_params.push(Box::new(*since));
            param_index += 1;
        }

        // Apply before filter
        if let Some(before) = &params.before {
            sql.push_str(&format!(" AND last_updated < ${}", param_index));
            query_params.push(Box::new(*before));
            param_index += 1;
        }

        // Apply cursor filter if present. The cursor is exactly `[version]`,
        // written for this instance (its `resource_id` is the id); any other
        // cursor is a bad request, never "no cursor" (#2402).
        if let Some(cursor) = params.pagination.cursor_value() {
            let [CursorValue::String(version_str)] = cursor.sort_values() else {
                return Err(invalid_cursor(cursor));
            };
            if cursor.resource_id() != id {
                return Err(invalid_cursor(cursor));
            }
            let version_int = version_str
                .parse::<i64>()
                .map_err(|_| invalid_cursor(cursor))?;
            // Without the cast PostgreSQL infers int4 from the left
            // side, and the i64 bind fails with WrongType (#2398).
            sql.push_str(&format!(
                " AND CAST(version_id AS INTEGER) < ${}::bigint",
                param_index
            ));
            query_params.push(Box::new(version_int));
            param_index += 1;
        }

        // Order by version descending (newest first) and limit
        let limit = params.pagination.count as i64 + 1; // +1 to detect if there are more
        sql.push_str(&format!(
            " ORDER BY CAST(version_id AS INTEGER) DESC LIMIT ${}",
            param_index
        ));
        query_params.push(Box::new(limit));

        // Execute the query
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = query_params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        let rows = client
            .query(&sql, &param_refs)
            .await
            .or_query_error("Failed to query history")?;

        let mut entries = Vec::new();
        let mut last_version: Option<String> = None;

        for row in &rows {
            // Stop if we've collected enough items (we fetched count+1 to detect more)
            if entries.len() >= params.pagination.count as usize {
                break;
            }

            let version_id: String = row.get(0);
            let data: Value = row.get(1);
            let last_updated: DateTime<Utc> = row.get(2);
            let is_deleted: bool = row.get(3);
            let fhir_version_str: String = row.get(4);

            let deleted_at = if is_deleted { Some(last_updated) } else { None };

            let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

            let resource = StoredResource::from_storage(
                resource_type,
                id,
                &version_id,
                tenant.tenant_id().clone(),
                data,
                last_updated,
                last_updated,
                deleted_at,
                fhir_version,
            );

            // Determine the method based on version and deletion status
            let method = if is_deleted {
                HistoryMethod::Delete
            } else if version_id == "1" {
                HistoryMethod::Post
            } else {
                HistoryMethod::Put
            };

            last_version = Some(version_id);

            entries.push(HistoryEntry {
                resource,
                method,
                timestamp: last_updated,
            });
        }

        // Determine if there are more results
        let has_more = rows.len() > params.pagination.count as usize;

        // Build page info
        let page_info = if let (true, Some(version)) = (has_more, last_version) {
            let cursor = PageCursor::new(vec![CursorValue::String(version)], id.to_string());
            PageInfo::with_next(cursor)
        } else {
            PageInfo::end()
        };

        Ok(Page::new(entries, page_info))
    }

    async fn history_instance_count(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<u64> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let row = client
            .query_one(
                "SELECT COUNT(*) FROM resource_history
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
                &[&tenant_id, &resource_type, &id],
            )
            .await
            .or_query_error("Failed to count history")?;

        let count: i64 = row.get(0);
        Ok(count as u64)
    }

    async fn delete_instance_history(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<u64> {
        let mut client = self.guarded_client().await?;
        let transaction = client
            .transaction()
            .await
            .or_query_error("Failed to begin guarded history delete")?;
        let tenant_id = tenant.tenant_id().as_str();
        let result: StorageResult<u64> = async {
            acquire_shared_write_locks(&transaction, tenant_id, &[(resource_type, id)]).await?;

            // First, verify the resource exists
            let exists = transaction
            .query_opt(
                "SELECT 1 FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
                &[&tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to check resource existence: {}", e)))?;

            if exists.is_none() {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }

            // Get the current version from resources table (to preserve it)
            let current_row = transaction
                .query_one(
                    "SELECT version_id FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
                    &[&tenant_id, &resource_type, &id],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to get current version: {}", e)))?;

            let current_version: String = current_row.get(0);

            // Delete all history entries EXCEPT the current version
            let deleted = transaction
                .execute(
                    "DELETE FROM resource_history
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND version_id != $4",
                    &[&tenant_id, &resource_type, &id, &current_version],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to delete history: {}", e)))?;

            Ok(deleted)
        }
        .await;
        match result {
            Ok(deleted) => {
                transaction
                    .commit()
                    .await
                    .or_query_error("Failed to commit history delete")?;
                client.mark_settled();
                Ok(deleted)
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .or_query_error("Failed to rollback history delete")?;
                client.mark_settled();
                Err(error)
            }
        }
    }

    async fn delete_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        version_id: &str,
    ) -> StorageResult<()> {
        let mut client = self.guarded_client().await?;
        let transaction = client
            .transaction()
            .await
            .or_query_error("Failed to begin guarded version delete")?;
        let tenant_id = tenant.tenant_id().as_str();
        let result: StorageResult<()> = async {
        acquire_shared_write_locks(&transaction, tenant_id, &[(resource_type, id)]).await?;

        // First, get the current version to ensure we're not deleting it
        let current_row = transaction
            .query_opt(
                "SELECT version_id FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
                &[&tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to get current version: {}", e)))?;

        let current_version = match current_row {
            Some(row) => row.get::<_, String>(0),
            None => {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
        };

        // Prevent deletion of the current version
        if version_id == current_version {
            return Err(StorageError::Validation(
                crate::error::ValidationError::InvalidResource {
                    message: format!(
                        "Cannot delete current version {} of {}/{}. Use DELETE on the resource instead.",
                        version_id, resource_type, id
                    ),
                    details: vec![],
                },
            ));
        }

        // Check if the version exists in history
        let version_exists = transaction
            .query_opt(
                "SELECT 1 FROM resource_history
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND version_id = $4",
                &[&tenant_id, &resource_type, &id, &version_id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to check version existence: {}", e)))?;

        if version_exists.is_none() {
            return Err(StorageError::Resource(ResourceError::VersionNotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
                version_id: version_id.to_string(),
            }));
        }

        // Delete the specific version
        transaction
            .execute(
                "DELETE FROM resource_history
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND version_id = $4",
                &[&tenant_id, &resource_type, &id, &version_id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to delete version: {}", e)))?;

        Ok(())
        }.await;
        match result {
            Ok(()) => {
                transaction
                    .commit()
                    .await
                    .or_query_error("Failed to commit version delete")?;
                client.mark_settled();
                Ok(())
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .or_query_error("Failed to rollback version delete")?;
                client.mark_settled();
                Err(error)
            }
        }
    }
}

/// The boundary instant of a type/system history or `modified_since` cursor,
/// as the `DateTime<Utc>` its `$n::timestamptz` parameter must bind as
/// (#2398): `tokio_postgres` will not bind a `String` to `TIMESTAMPTZ` (see
/// `bulk_export::push_export_window`). The string was written by
/// `DateTime::to_rfc3339` from the row's `last_updated`, which prints as many
/// fractional digits as the value has, so it round-trips PostgreSQL's
/// microseconds exactly. Cursors are unkeyed base64 JSON any client can craft,
/// so one whose timestamp does not parse is a bad request (400), not a server
/// fault (#1120). The timestamp is position 0 of every type history, system
/// history and `modified_since` cursor; a cursor of the wrong shape is refused
/// at the call site before this runs (#2402).
fn cursor_timestamp(cursor: &PageCursor, value: &str) -> StorageResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| invalid_cursor(cursor))
}

#[cfg(test)]
mod history_cursor_timestamp_tests {
    use super::*;
    use crate::error::SearchError;

    fn cursor() -> PageCursor {
        PageCursor::new(
            vec![
                CursorValue::String("not-a-timestamp".to_string()),
                CursorValue::String("x".to_string()),
            ],
            "Patient",
        )
    }

    #[test]
    fn cursor_timestamp_round_trips_to_rfc3339_exactly() {
        let cursor = cursor();
        let whole_second = DateTime::parse_from_rfc3339("2001-02-03T04:05:06Z")
            .unwrap()
            .with_timezone(&Utc);
        for sub_second in [
            chrono::Duration::zero(),
            chrono::Duration::milliseconds(789),
            chrono::Duration::microseconds(789_012),
            chrono::Duration::microseconds(1),
        ] {
            let instant = whole_second + sub_second;
            // The encoding the history readers use for the next cursor.
            assert_eq!(
                cursor_timestamp(&cursor, &instant.to_rfc3339()).unwrap(),
                instant,
                "{}",
                instant.to_rfc3339()
            );
        }

        // An offset is converted to the same UTC instant.
        assert_eq!(
            cursor_timestamp(&cursor, "2001-02-03T05:05:06.789012+01:00").unwrap(),
            cursor_timestamp(&cursor, "2001-02-03T04:05:06.789012Z").unwrap(),
        );
    }

    #[test]
    fn cursor_timestamp_rejects_unparseable_value_as_invalid_cursor() {
        let cursor = cursor();
        for value in ["not-a-timestamp", "", "2001-02-03"] {
            match cursor_timestamp(&cursor, value) {
                Err(StorageError::Search(SearchError::InvalidCursor { cursor: got })) => {
                    assert_eq!(got, cursor.encode(), "{value:?}");
                }
                other => panic!("{value:?}: expected InvalidCursor, got {other:?}"),
            }
        }
    }
}

// ============================================================================
// TypeHistoryProvider Implementation
// ============================================================================

#[async_trait]
impl TypeHistoryProvider for PostgresBackend {
    async fn history_type(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Build the query with filters
        let mut sql = String::from(
            "SELECT id, version_id, data, last_updated, is_deleted, fhir_version,
                    CAST(version_id AS INTEGER)
             FROM resource_history
             WHERE tenant_id = $1 AND resource_type = $2",
        );
        let mut param_index: usize = 3;
        let mut query_params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
            Box::new(tenant_id.to_string()),
            Box::new(resource_type.to_string()),
        ];

        // Apply deleted filter
        if !params.include_deleted {
            sql.push_str(" AND is_deleted = FALSE");
        }

        // Apply since filter
        if let Some(since) = &params.since {
            sql.push_str(&format!(" AND last_updated >= ${}", param_index));
            query_params.push(Box::new(*since));
            param_index += 1;
        }

        // Apply before filter
        if let Some(before) = &params.before {
            sql.push_str(&format!(" AND last_updated < ${}", param_index));
            query_params.push(Box::new(*before));
            param_index += 1;
        }

        // Apply cursor filter if present. The cursor is the full ORDER BY key,
        // (last_updated, id, version), all descending; any other shape is a bad
        // request, never "no cursor" (#2402).
        if let Some(cursor) = params.pagination.cursor_value() {
            let [
                CursorValue::String(timestamp),
                CursorValue::String(cursor_id),
                CursorValue::Number(cursor_version),
            ] = cursor.sort_values()
            else {
                return Err(invalid_cursor(cursor));
            };
            // Another type's history cursor has this shape too, and would skip
            // versions of this one.
            if cursor.resource_id() != resource_type {
                return Err(invalid_cursor(cursor));
            }
            let boundary = cursor_timestamp(cursor, timestamp)?;
            // The version is bound as bigint: a bare parameter next to the int4
            // CAST would be inferred as int4, which tokio_postgres will not
            // bind an i64 to.
            let (t, i, v) = (param_index, param_index + 1, param_index + 2);
            sql.push_str(&format!(
                " AND (last_updated < ${t}::timestamptz OR (last_updated = ${t}::timestamptz AND (id < ${i} OR (id = ${i} AND CAST(version_id AS INTEGER) < ${v}::bigint))))"
            ));
            query_params.push(Box::new(boundary));
            query_params.push(Box::new(cursor_id.clone()));
            query_params.push(Box::new(*cursor_version));
            param_index += 3;
        }

        // Order by last_updated descending (newest first), then by id and version
        let limit = params.pagination.count as i64 + 1;
        sql.push_str(&format!(
            " ORDER BY last_updated DESC, id DESC, CAST(version_id AS INTEGER) DESC LIMIT ${}",
            param_index
        ));
        query_params.push(Box::new(limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = query_params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        let rows = client
            .query(&sql, &param_refs)
            .await
            .or_query_error("Failed to query type history")?;

        let mut entries = Vec::new();
        let mut last_entry: Option<(String, String, i64)> = None; // (last_updated, id, version)

        for row in &rows {
            if entries.len() >= params.pagination.count as usize {
                break;
            }

            let row_id: String = row.get(0);
            let version_id: String = row.get(1);
            let data: Value = row.get(2);
            let last_updated: DateTime<Utc> = row.get(3);
            let is_deleted: bool = row.get(4);
            let fhir_version_str: String = row.get(5);
            // int4: reading it as i64 would panic.
            let version_key: i32 = row.get(6);

            let deleted_at = if is_deleted { Some(last_updated) } else { None };

            let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

            let resource = StoredResource::from_storage(
                resource_type,
                &row_id,
                &version_id,
                tenant.tenant_id().clone(),
                data,
                last_updated,
                last_updated,
                deleted_at,
                fhir_version,
            );

            let method = if is_deleted {
                HistoryMethod::Delete
            } else if version_id == "1" {
                HistoryMethod::Post
            } else {
                HistoryMethod::Put
            };

            last_entry = Some((last_updated.to_rfc3339(), row_id, i64::from(version_key)));

            entries.push(HistoryEntry {
                resource,
                method,
                timestamp: last_updated,
            });
        }

        // Determine if there are more results
        let has_more = rows.len() > params.pagination.count as usize;

        // Build page info
        let page_info = if let (true, Some((timestamp, id, version))) = (has_more, last_entry) {
            let cursor = PageCursor::new(
                vec![
                    CursorValue::String(timestamp),
                    CursorValue::String(id),
                    CursorValue::Number(version),
                ],
                resource_type.to_string(),
            );
            PageInfo::with_next(cursor)
        } else {
            PageInfo::end()
        };

        Ok(Page::new(entries, page_info))
    }

    async fn history_type_count(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let row = client
            .query_one(
                "SELECT COUNT(*) FROM resource_history
                 WHERE tenant_id = $1 AND resource_type = $2",
                &[&tenant_id, &resource_type],
            )
            .await
            .or_query_error("Failed to count type history")?;

        let count: i64 = row.get(0);
        Ok(count as u64)
    }
}

// ============================================================================
// SystemHistoryProvider Implementation
// ============================================================================

#[async_trait]
impl SystemHistoryProvider for PostgresBackend {
    async fn history_system(
        &self,
        tenant: &TenantContext,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Build the query with filters
        let mut sql = String::from(
            "SELECT resource_type, id, version_id, data, last_updated, is_deleted, fhir_version,
                    CAST(version_id AS INTEGER)
             FROM resource_history
             WHERE tenant_id = $1",
        );
        let mut param_index: usize = 2;
        let mut query_params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> =
            vec![Box::new(tenant_id.to_string())];

        // Apply deleted filter
        if !params.include_deleted {
            sql.push_str(" AND is_deleted = FALSE");
        }

        // Apply since filter
        if let Some(since) = &params.since {
            sql.push_str(&format!(" AND last_updated >= ${}", param_index));
            query_params.push(Box::new(*since));
            param_index += 1;
        }

        // Apply before filter
        if let Some(before) = &params.before {
            sql.push_str(&format!(" AND last_updated < ${}", param_index));
            query_params.push(Box::new(*before));
            param_index += 1;
        }

        // Apply cursor filter if present. The cursor is the full ORDER BY key,
        // (last_updated, resource_type, id, version), all descending; any other
        // shape is a bad request, never "no cursor" (#2402).
        if let Some(cursor) = params.pagination.cursor_value() {
            let [
                CursorValue::String(timestamp),
                CursorValue::String(cursor_type),
                CursorValue::String(cursor_id),
                CursorValue::Number(cursor_version),
            ] = cursor.sort_values()
            else {
                return Err(invalid_cursor(cursor));
            };
            if cursor.resource_id() != "system" {
                return Err(invalid_cursor(cursor));
            }
            let boundary = cursor_timestamp(cursor, timestamp)?;
            // The version is bound as bigint, as in history_type.
            let (t, r, i, v) = (
                param_index,
                param_index + 1,
                param_index + 2,
                param_index + 3,
            );
            sql.push_str(&format!(
                " AND (last_updated < ${t}::timestamptz OR (last_updated = ${t}::timestamptz AND (resource_type < ${r} OR (resource_type = ${r} AND (id < ${i} OR (id = ${i} AND CAST(version_id AS INTEGER) < ${v}::bigint))))))"
            ));
            query_params.push(Box::new(boundary));
            query_params.push(Box::new(cursor_type.clone()));
            query_params.push(Box::new(cursor_id.clone()));
            query_params.push(Box::new(*cursor_version));
            param_index += 4;
        }

        // Order by last_updated descending (newest first), then by
        // resource_type, id and version
        let limit = params.pagination.count as i64 + 1;
        sql.push_str(&format!(
            " ORDER BY last_updated DESC, resource_type DESC, id DESC, CAST(version_id AS INTEGER) DESC LIMIT ${}",
            param_index
        ));
        query_params.push(Box::new(limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = query_params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        let rows = client
            .query(&sql, &param_refs)
            .await
            .or_query_error("Failed to query system history")?;

        let mut entries = Vec::new();
        let mut last_entry: Option<(String, String, String, i64)> = None;

        for row in &rows {
            if entries.len() >= params.pagination.count as usize {
                break;
            }

            let row_resource_type: String = row.get(0);
            let row_id: String = row.get(1);
            let version_id: String = row.get(2);
            let data: Value = row.get(3);
            let last_updated: DateTime<Utc> = row.get(4);
            let is_deleted: bool = row.get(5);
            let fhir_version_str: String = row.get(6);
            // int4: reading it as i64 would panic.
            let version_key: i32 = row.get(7);

            let deleted_at = if is_deleted { Some(last_updated) } else { None };

            let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

            let resource = StoredResource::from_storage(
                &row_resource_type,
                &row_id,
                &version_id,
                tenant.tenant_id().clone(),
                data,
                last_updated,
                last_updated,
                deleted_at,
                fhir_version,
            );

            let method = if is_deleted {
                HistoryMethod::Delete
            } else if version_id == "1" {
                HistoryMethod::Post
            } else {
                HistoryMethod::Put
            };

            last_entry = Some((
                last_updated.to_rfc3339(),
                row_resource_type,
                row_id,
                i64::from(version_key),
            ));

            entries.push(HistoryEntry {
                resource,
                method,
                timestamp: last_updated,
            });
        }

        let has_more = rows.len() > params.pagination.count as usize;

        let page_info =
            if let (true, Some((timestamp, resource_type, id, version))) = (has_more, last_entry) {
                let cursor = PageCursor::new(
                    vec![
                        CursorValue::String(timestamp),
                        CursorValue::String(resource_type),
                        CursorValue::String(id),
                        CursorValue::Number(version),
                    ],
                    "system".to_string(),
                );
                PageInfo::with_next(cursor)
            } else {
                PageInfo::end()
            };

        Ok(Page::new(entries, page_info))
    }

    async fn history_system_count(&self, tenant: &TenantContext) -> StorageResult<u64> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let row = client
            .query_one(
                "SELECT COUNT(*) FROM resource_history WHERE tenant_id = $1",
                &[&tenant_id],
            )
            .await
            .or_query_error("Failed to count system history")?;

        let count: i64 = row.get(0);
        Ok(count as u64)
    }
}

// ============================================================================
// DifferentialHistoryProvider Implementation
// ============================================================================

#[async_trait]
impl DifferentialHistoryProvider for PostgresBackend {
    async fn modified_since(
        &self,
        tenant: &TenantContext,
        resource_type: Option<&str>,
        since: DateTime<Utc>,
        pagination: &Pagination,
    ) -> StorageResult<Page<StoredResource>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Build query for current versions of resources modified since timestamp
        let mut sql = String::from(
            "SELECT resource_type, id, version_id, data, last_updated, fhir_version
             FROM resources
             WHERE tenant_id = $1 AND last_updated > $2 AND is_deleted = FALSE",
        );
        let mut param_index: usize = 3;
        let mut query_params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> =
            vec![Box::new(tenant_id.to_string()), Box::new(since)];

        // Filter by resource type if specified
        if let Some(rt) = resource_type {
            sql.push_str(&format!(" AND resource_type = ${}", param_index));
            query_params.push(Box::new(rt.to_string()));
            param_index += 1;
        }

        // Apply cursor filter if present. The cursor is the full ORDER BY key,
        // (last_updated, resource_type, id), all ascending, with or without a
        // type filter; any other shape is a bad request, never "no cursor"
        // (#2402).
        if let Some(cursor) = pagination.cursor_value() {
            let [
                CursorValue::String(timestamp),
                CursorValue::String(cursor_type),
                CursorValue::String(cursor_id),
            ] = cursor.sort_values()
            else {
                return Err(invalid_cursor(cursor));
            };
            if cursor.resource_id() != "modified_since" {
                return Err(invalid_cursor(cursor));
            }
            let boundary = cursor_timestamp(cursor, timestamp)?;
            let (t, r, i) = (param_index, param_index + 1, param_index + 2);
            sql.push_str(&format!(
                " AND (last_updated > ${t}::timestamptz OR (last_updated = ${t}::timestamptz AND (resource_type > ${r} OR (resource_type = ${r} AND id > ${i}))))"
            ));
            query_params.push(Box::new(boundary));
            query_params.push(Box::new(cursor_type.clone()));
            query_params.push(Box::new(cursor_id.clone()));
            param_index += 3;
        }

        // Order by last_updated ascending (oldest first for sync), then by
        // resource_type and id: ids are only unique within a type
        let limit = pagination.count as i64 + 1;
        sql.push_str(&format!(
            " ORDER BY last_updated ASC, resource_type ASC, id ASC LIMIT ${}",
            param_index
        ));
        query_params.push(Box::new(limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = query_params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        let rows = client
            .query(&sql, &param_refs)
            .await
            .map_err(|e| internal_error(format!("Failed to query modified resources: {}", e)))?;

        let mut resources = Vec::new();
        let mut last_entry: Option<(String, String, String)> = None; // (last_updated, type, id)

        for row in &rows {
            if resources.len() >= pagination.count as usize {
                break;
            }

            let row_resource_type: String = row.get(0);
            let row_id: String = row.get(1);
            let version_id: String = row.get(2);
            let data: Value = row.get(3);
            let last_updated: DateTime<Utc> = row.get(4);
            let fhir_version_str: String = row.get(5);

            let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

            let resource = StoredResource::from_storage(
                &row_resource_type,
                &row_id,
                &version_id,
                tenant.tenant_id().clone(),
                data,
                last_updated,
                last_updated,
                None,
                fhir_version,
            );

            last_entry = Some((last_updated.to_rfc3339(), row_resource_type, row_id));
            resources.push(resource);
        }

        let has_more = rows.len() > pagination.count as usize;

        let page_info = if let (true, Some((timestamp, resource_type, id))) = (has_more, last_entry)
        {
            let cursor = PageCursor::new(
                vec![
                    CursorValue::String(timestamp),
                    CursorValue::String(resource_type),
                    CursorValue::String(id),
                ],
                "modified_since".to_string(),
            );
            PageInfo::with_next(cursor)
        } else {
            PageInfo::end()
        };

        Ok(Page::new(resources, page_info))
    }
}

// ============================================================================
// PurgableStorage Implementation
// ============================================================================

#[async_trait]
impl PurgableStorage for PostgresBackend {
    async fn purge(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<()> {
        let mut client = self.guarded_client().await?;
        let tx = client
            .transaction()
            .await
            .or_query_error("Failed to begin guarded operation")?;
        let tenant_id = tenant.tenant_id().as_str();
        if resource_type == "SearchParameter" {
            acquire_exclusive_write_gate(&tx, tenant_id).await?;
        } else {
            acquire_shared_write_locks(&tx, tenant_id, &[(resource_type, id)]).await?;
        }

        // Check if resource exists (in any state)
        let exists = tx
            .query_opt(
                "SELECT 1 FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
                &[&tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to check resource: {}", e)))?;

        if exists.is_none() {
            // Also check history in case it was already purged from main table
            let history_exists = tx
                .query_opt(
                    "SELECT 1 FROM resource_history WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
                    &[&tenant_id, &resource_type, &id],
                )
                .await
                .or_query_error("Failed to check history")?;

            if history_exists.is_none() {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
        }

        // Removing the index rows is REQUIRED, not just ordering: `search_index`
        // has no foreign key to `resources` (schema v24), so nothing cascades.
        tx.execute(
            "DELETE FROM search_index WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
            &[&tenant_id, &resource_type, &id],
        )
        .await
        .or_query_error("Failed to purge search index")?;

        // The bulk-submit change log keeps this resource's prior body; blank it
        // (the row stays so submission counters remain coherent) (#2279).
        tx.execute(
            if self.skip_null_purge_updates {
                "UPDATE bulk_submission_changes SET previous_content = NULL \
             WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3 \
               AND previous_content IS NOT NULL"
            } else {
                "UPDATE bulk_submission_changes SET previous_content = NULL \
             WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3"
            },
            &[&tenant_id, &resource_type, &id],
        )
        .await
        .or_query_error("Failed to purge change-log content")?;
        tx.execute(
            "DELETE FROM secondary_sync_failures \
             WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
            &[&tenant_id, &resource_type, &id],
        )
        .await
        .or_query_error("Failed to purge sync failures")?;

        // Delete from FTS table
        let _ = tx
            .execute(
                "DELETE FROM resource_fts WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
                &[&tenant_id, &resource_type, &id],
            )
            .await;

        // Delete from history table (before resources due to FK)
        tx.execute(
            "DELETE FROM resource_history WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
            &[&tenant_id, &resource_type, &id],
        )
        .await
        .or_query_error("Failed to purge resource history")?;

        if resource_type == "SearchParameter" {
            let sp_data: Option<Value> = tx
                .query_opt(
                    "SELECT data FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
                    &[&tenant_id, &resource_type, &id],
                )
                .await
                .or_query_error("Failed to read purged SearchParameter data")?
                .map(|row| row.get(0));
            match sp_data {
                Some(data) => mark_search_parameter_dirty_pg(&tx, tenant_id, &[&data]).await?,
                None => mark_search_index_dirty_pg(&tx, tenant_id, "*", None).await?,
            }
        }

        // Delete from resources table
        tx.execute(
            "DELETE FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
            &[&tenant_id, &resource_type, &id],
        )
        .await
        .or_query_error("Failed to purge resource")?;

        tx.commit().await.or_query_error("Failed to commit purge")?;
        client.mark_settled();
        drop(client);
        if resource_type == "SearchParameter" {
            if let Err(error) = self.reload_stored_cache().await {
                tracing::warn!("SearchParameter cache reload after purge failed: {error}");
            }
        }
        Ok(())
    }

    async fn purge_all(&self, tenant: &TenantContext, resource_type: &str) -> StorageResult<u64> {
        let mut client = self.guarded_client().await?;
        let tx = client
            .transaction()
            .await
            .or_query_error("Failed to begin guarded operation")?;
        let tenant_id = tenant.tenant_id().as_str();
        acquire_exclusive_write_gate(&tx, tenant_id).await?;

        // Count how many we're about to delete
        let row = tx
            .query_one(
                "SELECT COUNT(DISTINCT id) FROM resources WHERE tenant_id = $1 AND resource_type = $2",
                &[&tenant_id, &resource_type],
            )
            .await
            .or_query_error("Failed to count resources")?;
        let count: i64 = row.get(0);

        // Removing the index rows is REQUIRED, not just ordering: `search_index`
        // has no foreign key to `resources` (schema v24), so nothing cascades.
        tx.execute(
            "DELETE FROM search_index WHERE tenant_id = $1 AND resource_type = $2",
            &[&tenant_id, &resource_type],
        )
        .await
        .or_query_error("Failed to purge search index")?;
        delete_reindex_checkpoint_pg(&tx, tenant_id).await?;

        // See `purge`: blank prior bodies kept by the bulk-submit change log.
        tx.execute(
            if self.skip_null_purge_updates {
                "UPDATE bulk_submission_changes SET previous_content = NULL \
             WHERE tenant_id = $1 AND resource_type = $2 \
               AND previous_content IS NOT NULL"
            } else {
                "UPDATE bulk_submission_changes SET previous_content = NULL \
             WHERE tenant_id = $1 AND resource_type = $2"
            },
            &[&tenant_id, &resource_type],
        )
        .await
        .or_query_error("Failed to purge change-log content")?;
        tx.execute(
            "DELETE FROM secondary_sync_failures WHERE tenant_id = $1 AND resource_type = $2",
            &[&tenant_id, &resource_type],
        )
        .await
        .or_query_error("Failed to purge sync failures")?;

        // Delete from FTS table
        let _ = tx
            .execute(
                "DELETE FROM resource_fts WHERE tenant_id = $1 AND resource_type = $2",
                &[&tenant_id, &resource_type],
            )
            .await;

        // Delete from history table
        tx.execute(
            "DELETE FROM resource_history WHERE tenant_id = $1 AND resource_type = $2",
            &[&tenant_id, &resource_type],
        )
        .await
        .or_query_error("Failed to purge resource history")?;

        if resource_type == "SearchParameter" {
            mark_search_index_dirty_pg(&tx, tenant_id, "*", None).await?;
        }

        // Delete from resources table
        tx.execute(
            "DELETE FROM resources WHERE tenant_id = $1 AND resource_type = $2",
            &[&tenant_id, &resource_type],
        )
        .await
        .or_query_error("Failed to purge resources")?;

        tx.commit()
            .await
            .or_query_error("Failed to commit purge all")?;
        client.mark_settled();
        drop(client);
        if resource_type == "SearchParameter" {
            if let Err(error) = self.reload_stored_cache().await {
                tracing::warn!("SearchParameter cache reload after purge all failed: {error}");
            }
        }
        Ok(count as u64)
    }
}

// ============================================================================
// ConditionalStorage Implementation
// ============================================================================

/// Why conditional criteria cannot be resolved inside a transaction when
/// search is offloaded to a secondary backend (#511, #859).
const OFFLOADED_CONDITIONAL_REFUSAL: &str = "conditional criteria cannot be resolved inside a \
     transaction when search is offloaded to a secondary backend; submit the entry in a batch \
     Bundle instead";

#[async_trait]
impl ConditionalStorage for PostgresBackend {
    fn supports_conditional(&self, interaction: crate::core::ConditionalInteraction) -> bool {
        // One declaration: the capability list the contract test pins (#1384).
        crate::core::Backend::supports(self, interaction.capability())
    }

    async fn conditional_create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        search_params: &str,
        fhir_version: FhirVersion,
    ) -> StorageResult<ConditionalCreateResult> {
        // Find matching resources based on search parameters
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                // No match - create the resource
                let created = self
                    .create(tenant, resource_type, resource, fhir_version)
                    .await?;
                Ok(ConditionalCreateResult::Created(created))
            }
            1 => {
                // Exactly one match - return the existing resource
                Ok(ConditionalCreateResult::Exists(
                    matches.into_iter().next().unwrap(),
                ))
            }
            n => {
                // Multiple matches - error condition
                Ok(ConditionalCreateResult::MultipleMatches(n))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn conditional_update(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        search_params: &str,
        upsert: bool,
        fhir_version: FhirVersion,
        if_match: &crate::core::EntityTagPrecondition,
    ) -> StorageResult<ConditionalUpdateResult> {
        // Find matching resources based on search parameters
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                // `If-Match` names a version; nothing matched, so nothing
                // can carry it and the create below must not run (#1381).
                crate::core::conditional_if_match_gate(if_match, resource_type, None)?;
                if upsert {
                    // No match, but upsert is true - create new resource
                    let created = self
                        .create(tenant, resource_type, resource, fhir_version)
                        .await?;
                    Ok(ConditionalUpdateResult::Created(created))
                } else {
                    // No match and no upsert
                    Ok(ConditionalUpdateResult::NoMatch)
                }
            }
            1 => {
                // Exactly one match - update it (preserves existing FHIR version).
                // `update` compares-and-swaps on `existing`'s version, the one
                // `If-Match` is evaluated against here.
                let existing = matches.into_iter().next().unwrap();
                crate::core::conditional_if_match_gate(if_match, resource_type, Some(&existing))?;
                let updated = self.update(tenant, &existing, resource).await?;
                Ok(ConditionalUpdateResult::Updated(updated))
            }
            n => {
                // Multiple matches - error condition
                Ok(ConditionalUpdateResult::MultipleMatches(n))
            }
        }
    }

    async fn conditional_delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params: &str,
        if_match: &crate::core::EntityTagPrecondition,
    ) -> StorageResult<ConditionalDeleteResult> {
        // Find matching resources based on search parameters
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                // No match. A supplied `If-Match` fails against it, as it
                // does on `DELETE [type]/[id]` for a missing resource.
                crate::core::conditional_if_match_gate(if_match, resource_type, None)?;
                Ok(ConditionalDeleteResult::NoMatch)
            }
            1 => {
                // Exactly one match - delete it
                let existing = matches.into_iter().next().unwrap();
                crate::core::conditional_if_match_gate(if_match, resource_type, Some(&existing))?;
                crate::core::delete_under_precondition(self, tenant, if_match, &existing).await?;
                Ok(ConditionalDeleteResult::Deleted(existing))
            }
            n => {
                // Multiple matches - error condition
                Ok(ConditionalDeleteResult::MultipleMatches(n))
            }
        }
    }

    /// The criteria resolver the provided
    /// [`ConditionalStorage::conditional_patch`] is written in terms of: this
    /// backend has no patch code of its own (#1406).
    async fn resolve_conditional_matches(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        self.find_matching_resources(tenant, resource_type, search_params)
            .await
    }
}

impl PostgresBackend {
    /// Find resources matching the given search parameters.
    ///
    /// Uses the SearchProvider implementation to leverage the pre-computed search index.
    async fn find_matching_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params_str: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        let Some(query) = self.conditional_query(tenant, resource_type, search_params_str)? else {
            return Ok(Vec::new());
        };

        // Use the SearchProvider implementation
        let result = <Self as SearchProvider>::search(self, tenant, &query).await?;

        Ok(result.resources.items)
    }

    /// Resolves conditional criteria on the transaction's own client, so the
    /// match set includes what earlier entries of the same bundle wrote (#511).
    /// Buffered creates are flushed first, exactly as `read` does, so they are
    /// visible too; a bundle that puts `ifNoneExist` on every entry therefore
    /// forfeits create batching, which is the correct trade.
    ///
    /// The string form `ifNoneExist` carries is parsed here and handed to the
    /// typed [`ConditionalTransaction::find_matching`], so both criteria
    /// forms run one search body (#859).
    async fn find_matching_resources_in_tx(
        &self,
        tenant: &TenantContext,
        tx: &mut crate::backends::postgres::transaction::PostgresTransaction,
        resource_type: &str,
        search_params_str: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        use crate::core::ConditionalTransaction;

        let Some(query) = self.conditional_query(tenant, resource_type, search_params_str)? else {
            return Ok(Vec::new());
        };
        tx.find_matching(resource_type, &query.parameters).await
    }

    /// Builds the search a conditional interaction's criteria describe, or
    /// `None` when the criteria are empty — matching everything would be the
    /// literal reading, but no conditional interaction means that.
    ///
    /// The parsing is [`crate::search::build_conditional_query`], shared by
    /// every backend so criteria mean what they mean as a direct search
    /// (#1312).
    fn conditional_query(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params_str: &str,
    ) -> StorageResult<Option<SearchQuery>> {
        let registry_arc = self.tenant_registry(tenant.tenant_id().as_str());
        let registry = registry_arc.read();
        crate::search::build_conditional_query(
            &registry,
            resource_type,
            search_params_str,
            crate::search::ResourceTypeScope::version(self.config().fhir_version),
        )
    }
}

// ============================================================================
// BundleProvider Implementation
// ============================================================================

#[async_trait]
impl BundleProvider for PostgresBackend {
    /// PostgreSQL provides real ACID transactions; `PostgresBackend` also
    /// implements [`TransactionProvider`](crate::core::TransactionProvider),
    /// and `process_transaction` runs inside one, so a failure unwinds
    /// completely.
    fn supports_atomic_transactions(&self) -> bool {
        true
    }

    /// With search offloaded to a secondary backend the local index is empty
    /// for every row, so an in-transaction search would always find nothing
    /// and every conditional write would create the duplicate its criteria
    /// exist to prevent.
    fn supports_conditional_in_transaction(&self) -> bool {
        !self.is_search_offloaded()
    }

    async fn process_transaction_with_patch_validator(
        &self,
        tenant: &TenantContext,
        entries: Vec<BundleEntry>,
        fhir_version: helios_fhir::FhirVersion,
        validator: Option<&dyn PatchCandidateValidator>,
    ) -> Result<BundleResult, TransactionError> {
        // Work out which locks the bundle needs from its entries, before
        // BEGIN (#1637). Most bundles take the tenant gate shared plus a key
        // for each explicit id they address, so bundles that touch different
        // resources run at the same time; a bundle that writes a
        // SearchParameter, addresses an entry by search criteria, cannot be
        // classified or is too large for the lock table takes the exclusive
        // gate, as every bundle once did.
        let lock_mode = plan_bundle_locks(&entries, MAX_BUNDLE_LOCK_KEYS);
        match &lock_mode {
            BundleLockMode::Shared(plan) => tracing::debug!(
                lock_mode = "shared",
                resource_keys = plan.resources.len(),
                entries = entries.len(),
                "transaction bundle lock plan"
            ),
            BundleLockMode::Exclusive(reason) => tracing::debug!(
                lock_mode = "exclusive",
                reason = ?reason,
                entries = entries.len(),
                "transaction bundle lock plan"
            ),
        }
        self.run_transaction_bundle(tenant, entries, fhir_version, validator, lock_mode)
            .await
    }
}

/// Names the bundle entry responsible for a transaction error.
///
/// A conflict found while flushing buffered creates belongs to the entry whose
/// `create` produced the row, not to whichever entry happened to be in flight
/// when the flush ran. Everything else belongs to the entry that raised it.
fn attribute_entry_error(
    tx: &super::transaction::PostgresTransaction,
    create_entry_index: &[usize],
    fallback: usize,
    error: &StorageError,
) -> (usize, String) {
    match tx.deferred_conflict() {
        Some(conflict) => (
            create_entry_index
                .get(conflict.ordinal)
                .copied()
                .unwrap_or(fallback),
            format!(
                "Entry processing failed: {}/{} already exists",
                conflict.resource_type, conflict.id
            ),
        ),
        None => (fallback, format!("Entry processing failed: {}", error)),
    }
}

impl PostgresBackend {
    /// Runs a transaction Bundle under `lock_mode`: begins the transaction the
    /// mode describes, processes the entries in order and commits.
    ///
    /// The mode is chosen by the caller (`plan_bundle_locks`) rather than here,
    /// so a test can run a Bundle under a plan the planner would never have
    /// produced and see how a planner/executor disagreement ends.
    pub(super) async fn run_transaction_bundle(
        &self,
        tenant: &TenantContext,
        entries: Vec<BundleEntry>,
        fhir_version: helios_fhir::FhirVersion,
        validator: Option<&dyn PatchCandidateValidator>,
        lock_mode: BundleLockMode,
    ) -> Result<BundleResult, TransactionError> {
        use crate::core::transaction::{Transaction, TransactionOptions, TransactionProvider};

        let options = TransactionOptions::new().fhir_version(fhir_version);

        // Start a transaction
        let begun = match lock_mode {
            BundleLockMode::Shared(plan) => {
                self.begin_bundle_transaction(tenant, options, plan).await
            }
            BundleLockMode::Exclusive(_) => self.begin_transaction(tenant, options).await,
        };
        let mut tx = begun
            // Losing the tenant write gate, or a resource key of the plan, to a
            // statement timeout, a lock timeout, a deadlock or a full lock
            // table ends the bundle as `Transient` (a retryable 503, #1637);
            // other begin failures stay `RolledBack`.
            .map_err(super::lock_protocol::bundle_begin_error)?;

        let mut results = Vec::with_capacity(entries.len());
        let mut error_info: Option<(usize, String)> = None;
        let mut patch_error: Option<TransactionError> = None;
        // Set when an entry failed for a reason that is not its own: a
        // criteria lock wait that PostgreSQL ended (a retryable `Transient`),
        // or a resource the lock plan did not cover (a server error). Neither
        // is reported against the entry as a `BundleError` (#1637).
        let mut aborted: Option<TransactionError> = None;

        // URL-borne conditional entries (`PUT/DELETE [type]?[criteria]`)
        // resolve against the transaction's starting view before any entry is
        // written, and an overlap between resolved identities and the other
        // entries fails the bundle (R4 §3.1.0.11.2; #859). Nothing is
        // buffered yet, so no flush precedes these searches.
        let targets = match crate::core::resolve_conditional_targets(
            &mut tx,
            &entries,
            (!self.supports_conditional_in_transaction()).then_some(OFFLOADED_CONDITIONAL_REFUSAL),
        )
        .await
        {
            Ok(targets) => targets,
            Err(e) => {
                let _ = Box::new(tx).rollback().await;
                return Err(e);
            }
        };

        // `create` no longer sends its insert on the spot — the transaction
        // batches consecutive creates and flushes them together, which is what
        // takes a 1,632-entry import bundle from 3,264 statements to 26. A
        // conflict is therefore discovered at flush time, after later entries
        // have already been processed, so the entry index has to be recovered
        // rather than read off the loop counter. This maps the transaction's
        // n-th `create` call back to the entry that made it.
        let mut create_entry_index: Vec<usize> = Vec::with_capacity(entries.len());

        // Pin the identity of every entry an earlier entry (or itself)
        // references by `urn:uuid`, so forward references resolve (#1934);
        // the rest resolve as their entries run. The state then refuses a
        // second write to one identity (R4 transaction rules).
        let mut entries = entries;
        let references = match crate::core::transaction::pin_forward_references(
            &mut entries,
            &targets,
            &mut PostgresBundleMatches {
                backend: self,
                tenant,
                tx: &mut tx,
            },
        )
        .await
        {
            Ok(references) => references,
            Err((index, error)) => {
                let _ = Box::new(tx).rollback().await;
                return Err(TransactionError::BundleError {
                    index,
                    message: error.to_string(),
                });
            }
        };
        let mut bundle_state = BundleTransactionState::new(references);

        // Whether any entry in this transaction writes a SearchParameter that
        // affects this tenant's cached overlay (#787: transaction-bundle writes
        // never invalidated the registry, so a SearchParameter POSTed inside a
        // Bundle — e.g. by Inferno's US Core setup — never took effect until
        // the TTL cache refresh). Mirrors the non-transactional create/update/
        // delete checks below (create is conditional via `create_affects_overlay`;
        // update/delete are unconditional).
        let mut search_param_overlay_changed = false;

        // Process each entry within the transaction
        for (idx, entry) in entries.iter_mut().enumerate() {
            let used_references = entry
                .resource
                .as_mut()
                .map(|resource| bundle_state.resolve(resource))
                .unwrap_or_default();
            let delete_target = (entry.method == BundleMethod::Delete)
                .then(|| {
                    targets
                        .get(&idx)
                        .and_then(|target| target.identity())
                        .or_else(|| {
                            self.parse_url(&entry.url)
                                .ok()
                                .map(|(kind, id)| format!("{kind}/{id}"))
                        })
                })
                .flatten();

            let creates_before = tx.creates_seen();
            let result = self
                .process_bundle_entry_tx(
                    tenant,
                    &mut tx,
                    entry,
                    fhir_version,
                    validator,
                    targets.get(&idx),
                )
                .await;
            for _ in creates_before..tx.creates_seen() {
                create_entry_index.push(idx);
            }

            match result {
                Ok(entry_result) => {
                    if entry_result.status >= 400 {
                        if entry.method == BundleMethod::Patch {
                            patch_error = Some(TransactionError::PatchEntry {
                                index: idx,
                                status: entry_result.status,
                                outcome: entry_result.outcome.clone().unwrap_or_default(),
                            });
                        } else if let Some(refusal) =
                            crate::core::update_create_refusal(idx, entry, &entry_result)
                        {
                            patch_error = Some(refusal);
                        }
                        error_info = Some((
                            idx,
                            format!("Entry failed with status {}", entry_result.status),
                        ));
                        break;
                    }

                    // A delete that found nothing to delete is a `204` like a
                    // real one, but changed nothing (#2523).
                    if !search_param_overlay_changed
                        && entry_result.effect != crate::core::BundleEntryEffect::NotFound
                    {
                        search_param_overlay_changed =
                            match entry_result.status {
                                // Created (POST, or PUT-as-create): only overlay-affecting
                                // creates need to invalidate (see `create_affects_overlay`).
                                201 => entry_result
                                    .resource
                                    .as_ref()
                                    .filter(|r| {
                                        r.get("resourceType").and_then(|v| v.as_str())
                                            == Some("SearchParameter")
                                    })
                                    .is_some_and(|r| {
                                        self.tenant_registries().create_affects_overlay(r)
                                    }),
                                // Updated (PUT/PATCH): unconditional, like the
                                // non-transactional update path.
                                200 => {
                                    entry_result.resource.as_ref().and_then(|r| {
                                        r.get("resourceType").and_then(|v| v.as_str())
                                    }) == Some("SearchParameter")
                                }
                                // Deleted: the emptied result carries no resource, so
                                // take the type from the entry's URL instead.
                                204 => crate::core::conditional_resource_type(entry)
                                    .map(|resource_type| resource_type == "SearchParameter")
                                    .or_else(|| {
                                        self.parse_url(&entry.url).ok().map(|(resource_type, _)| {
                                            resource_type == "SearchParameter"
                                        })
                                    })
                                    .unwrap_or(false),
                                _ => false,
                            };
                    }

                    if let Err(message) =
                        bundle_state.record(entry, &entry_result, delete_target, used_references)
                    {
                        error_info = Some((idx, message));
                        break;
                    }

                    results.push(entry_result);
                }
                Err(e) => {
                    if let Some(transient) = super::lock_protocol::transient_bundle_error(&e) {
                        // The criteria lock wait that PostgreSQL ended --
                        // deadlock victim, timeout, full lock table -- changed
                        // nothing and an unchanged retry can succeed: a
                        // retryable 503, not an entry failure. No other
                        // statement's failure is marked this way, so a timeout
                        // on an index or full-text write stays a BundleError.
                        aborted = Some(transient);
                    } else if let Some(reason) = tx.plan_violation() {
                        // The planner and the executor disagreed about what the
                        // Bundle touches. That is the server's defect, so it is
                        // a 500, not a 400 telling the client its entry is
                        // wrong; the reason is for the log.
                        aborted = Some(TransactionError::RolledBack {
                            reason: reason.to_string(),
                        });
                    } else {
                        error_info = Some(attribute_entry_error(&tx, &create_entry_index, idx, &e));
                    }
                    break;
                }
            }
        }

        if let Some(aborted) = aborted {
            let _ = Box::new(tx).rollback().await;
            return Err(aborted);
        }

        // Send whatever is still buffered before committing, so a conflict in
        // the last batch is reported as the bundle error it is — with the
        // offending entry's index — rather than as a bare commit failure.
        if error_info.is_none() {
            if let Err(e) = tx.flush().await {
                let last = entries.len().saturating_sub(1);
                error_info = Some(attribute_entry_error(&tx, &create_entry_index, last, &e));
            }
        }

        // Handle error or commit
        if let Some((index, message)) = error_info {
            let _ = Box::new(tx).rollback().await;
            return Err(patch_error.unwrap_or(TransactionError::BundleError { index, message }));
        }

        // Commit the transaction
        Box::new(tx)
            .commit()
            .await
            .map_err(|e| TransactionError::RolledBack {
                reason: format!("Commit failed: {}", e),
            })?;

        // A committed SearchParameter write in this transaction changes this
        // tenant's cached overlay. Unlike SQLite's synchronous, DB-backed
        // per-tenant loader (which just needs `invalidate` — it re-queries
        // storage lazily on next access), Postgres's loader reads a
        // synchronous in-memory cache (`stored_by_tenant`) that only
        // `reload_stored_cache` refreshes from the database; every other
        // SearchParameter write path on this backend (create/update/delete)
        // already calls it for the same reason (#787).
        if search_param_overlay_changed {
            if let Err(e) = self.reload_stored_cache().await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        Ok(BundleResult {
            bundle_type: BundleType::Transaction,
            entries: results,
        })
    }

    /// Process a single bundle entry within a transaction.
    ///
    /// `target` is the pre-pass resolution of a URL-borne conditional entry
    /// (#859): its `PUT` updates the match or creates, its `DELETE` deletes
    /// the match or is a no-op `204`, without re-resolving the criteria.
    async fn process_bundle_entry_tx(
        &self,
        tenant: &TenantContext,
        tx: &mut super::transaction::PostgresTransaction,
        entry: &BundleEntry,
        bundle_version: helios_fhir::FhirVersion,
        validator: Option<&dyn PatchCandidateValidator>,
        target: Option<&crate::core::ConditionalTarget>,
    ) -> StorageResult<BundleEntryResult> {
        use crate::core::transaction::Transaction;

        match entry.method {
            BundleMethod::Get => {
                let (resource_type, id) = self.parse_url(&entry.url)?;
                match tx.read(&resource_type, &id).await? {
                    Some(resource) => Ok(crate::core::bundle_read_result(
                        resource,
                        entry.if_none_match.as_deref(),
                    )),
                    None => Ok(BundleEntryResult::error(
                        404,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{"severity": "error", "code": "not-found"}]
                        }),
                    )),
                }
            }
            BundleMethod::Post => {
                let resource = entry.resource.clone().ok_or_else(|| {
                    StorageError::Validation(crate::error::ValidationError::MissingRequiredField {
                        field: "resource".to_string(),
                    })
                })?;

                let resource_type = resource
                    .get("resourceType")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .ok_or_else(|| {
                        StorageError::Validation(
                            crate::error::ValidationError::MissingRequiredField {
                                field: "resourceType".to_string(),
                            },
                        )
                    })?;

                if let Some(criteria) = entry.if_none_exist.as_deref() {
                    // With search offloaded to a secondary backend the local
                    // index is empty for every row, so an in-transaction
                    // search would always find nothing and this arm would
                    // create the duplicate `ifNoneExist` exists to prevent.
                    // Refuse the entry instead; the bundle rolls back (#511).
                    if self.is_search_offloaded() {
                        return Ok(crate::core::not_supported_entry(
                            OFFLOADED_CONDITIONAL_REFUSAL,
                        ));
                    }
                    let mut matches = self
                        .find_matching_resources_in_tx(tenant, tx, &resource_type, criteria)
                        .await?;
                    // Nothing matched, so this entry is about to create. A
                    // Bundle that shares the tenant gate with others (#1637)
                    // takes the lock for these criteria if it is free,
                    // searches again, and creates only on a miss. If another
                    // Bundle holds it, this one waits for that Bundle to end
                    // without taking the lock and searches again: a match is
                    // that Bundle's resource and needs no lock, so the Bundles
                    // that waited go on together (#1747). Only if it still
                    // misses does it take the lock and search a third time. A
                    // match needs no lock, as nothing is written. Under the
                    // exclusive gate nobody can interleave and this is
                    // skipped.
                    if matches.is_empty() {
                        let lock = tx.lock_criteria(&resource_type, criteria).await?;
                        if lock != super::transaction::CriteriaLock::Unneeded {
                            matches = self
                                .find_matching_resources_in_tx(tenant, tx, &resource_type, criteria)
                                .await?;
                        }
                        if lock == super::transaction::CriteriaLock::Waited
                            && matches.is_empty()
                            && tx.hold_criteria(&resource_type, criteria).await?
                        {
                            matches = self
                                .find_matching_resources_in_tx(tenant, tx, &resource_type, criteria)
                                .await?;
                        }
                    }
                    if let Some(gated) = crate::core::bundle_if_none_exist_gate(matches) {
                        return Ok(gated);
                    }
                }

                let created = tx.create(&resource_type, resource).await?;
                Ok(BundleEntryResult::created(created))
            }
            BundleMethod::Put => {
                let resource = entry.resource.clone().ok_or_else(|| {
                    StorageError::Validation(crate::error::ValidationError::MissingRequiredField {
                        field: "resource".to_string(),
                    })
                })?;

                if let Some(target) = target {
                    return Ok(match &target.resolved {
                        Some(existing) => crate::core::conditional_update_entry(
                            tx.update(existing, resource).await?,
                        ),
                        // Nothing matched, so this would create: refused
                        // when the entry may only update (#3611).
                        None if entry.update_only => {
                            crate::core::update_create_refused_entry(&entry.url)
                        }
                        None => BundleEntryResult::created(
                            tx.create(&target.resource_type, resource).await?,
                        ),
                    });
                }

                let (resource_type, id) = self.parse_url(&entry.url)?;

                let existing = tx.read(&resource_type, &id).await?;

                // `ifMatch` is a list and is satisfied when any listed tag
                // matches; this used to compare the whole field value against
                // `existing.etag()` as one raw string, so a multi-valued header
                // could never match and `*` was unsupported (issue #311). An
                // absent resource now also fails a supplied `ifMatch` instead of
                // silently creating.
                if let Some(failure) = bundle_if_match_gate(
                    entry.if_match.as_deref(),
                    existing.as_ref().map(|r| r.version_id()),
                ) {
                    return Ok(failure);
                }

                match existing {
                    Some(existing) => {
                        let updated = tx.update(&existing, resource).await?;
                        Ok(BundleEntryResult::updated(updated))
                    }
                    // No current resource, so this would create or restore:
                    // refused when the entry may only update (#3611).
                    None if entry.update_only => Ok(crate::core::update_create_refused_entry(
                        &format!("{resource_type}/{id}"),
                    )),
                    None => {
                        let mut resource_with_id = resource;
                        resource_with_id["id"] = serde_json::json!(id);
                        // A deleted id is restored, as the same PUT outside a
                        // Bundle is; only an id never stored creates (#2145).
                        if let Some(deleted) = tx
                            .read_including_deleted(&resource_type, &id)
                            .await?
                            .filter(|r| r.is_deleted())
                        {
                            let restored = tx.restore(&deleted, resource_with_id).await?;
                            return Ok(BundleEntryResult::created(restored));
                        }
                        let created = tx.create(&resource_type, resource_with_id).await?;
                        Ok(BundleEntryResult::created(created))
                    }
                }
            }
            BundleMethod::Delete => {
                if let Some(target) = target {
                    return Ok(match &target.resolved {
                        Some(existing) => {
                            tx.delete(&target.resource_type, existing.id()).await?;
                            crate::core::conditional_delete_entry(existing)
                        }
                        None => BundleEntryResult::delete_not_found(),
                    });
                }

                let (resource_type, id) = self.parse_url(&entry.url)?;

                // Honor `ifMatch` on DELETE — previously ignored here, so a
                // client asking to delete only the version it had reviewed could
                // destroy a concurrent amendment with no 412. The read is
                // skipped entirely when no precondition was supplied.
                if entry.if_match.is_some() {
                    let existing = tx.read(&resource_type, &id).await?;
                    if let Some(failure) = bundle_if_match_gate(
                        entry.if_match.as_deref(),
                        existing.as_ref().map(|r| r.version_id()),
                    ) {
                        return Ok(failure);
                    }
                }

                // Nothing to delete — never there, or already deleted — is a
                // `204` no-op (#2523), the entry MongoDB and a conditional no-match
                // already answer, not a failure of the whole Bundle. The
                // transaction's `delete` returns `NotFound` from its existence
                // check, before it writes anything. With `ifMatch` the gate above
                // has already answered an absent resource.
                match tx.delete(&resource_type, &id).await {
                    Ok(()) => Ok(BundleEntryResult::deleted()),
                    Err(StorageError::Resource(ResourceError::NotFound { .. })) => {
                        Ok(BundleEntryResult::delete_not_found())
                    }
                    Err(e) => Err(e),
                }
            }
            BundleMethod::Patch => {
                // A conditional patch (`PATCH [type]?[criteria]`) was resolved,
                // and its `ifMatch` gated, in the pre-pass (#1535); an instance
                // patch reads its row and gates here.
                let (resource_type, existing, missing) = match target {
                    Some(target) => (
                        target.resource_type.clone(),
                        target.resolved.clone(),
                        format!("no {} matches {}", target.resource_type, entry.url),
                    ),
                    None => {
                        let (resource_type, id) = self.parse_url(&entry.url)?;
                        // Transaction::read flushes pending creates before
                        // looking up the row, so an earlier PUT-as-create is
                        // visible here.
                        let existing = tx.read(&resource_type, &id).await?;
                        if let Some(failure) = bundle_if_match_gate(
                            entry.if_match.as_deref(),
                            existing.as_ref().map(|r| r.version_id()),
                        ) {
                            return Ok(failure);
                        }
                        let missing = format!("{resource_type}/{id} not found");
                        (resource_type, existing, missing)
                    }
                };
                if resource_type == "AuditEvent" {
                    return Ok(BundleEntryResult::error(
                        405,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{"severity": "error", "code": "not-supported", "details": {"text": "AuditEvent resources are immutable"}}]
                        }),
                    ));
                }
                let Some(existing) = existing else {
                    return Ok(BundleEntryResult::error(
                        404,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{"severity": "error", "code": "not-found", "details": {"text": missing}}]
                        }),
                    ));
                };
                let candidate = match prepare_bundle_patch(
                    tenant,
                    &resource_type,
                    &existing,
                    entry.resource.as_ref(),
                    bundle_version,
                    validator,
                )
                .await
                {
                    Ok(candidate) => candidate,
                    Err(failure) => return Ok(*failure),
                };
                patch_update_result(tx.update(&existing, candidate).await)
            }
        }
    }

    /// Parse a FHIR URL into resource type and ID.
    fn parse_url(&self, url: &str) -> StorageResult<(String, String)> {
        parse_resource_url(url)
    }
}

/// The open transaction's conditional search, lent to reference pinning.
struct PostgresBundleMatches<'a> {
    backend: &'a PostgresBackend,
    tenant: &'a TenantContext,
    tx: &'a mut super::transaction::PostgresTransaction,
}

#[async_trait]
impl crate::core::transaction::BundleMatchSource for PostgresBundleMatches<'_> {
    async fn find_matches(
        &mut self,
        resource_type: &str,
        criteria: &str,
    ) -> StorageResult<Option<Vec<StoredResource>>> {
        // With search offloaded the local index is empty, so a match here
        // would be meaningless; the POST arm refuses the entry (#511).
        if self.backend.is_search_offloaded() {
            return Ok(None);
        }
        self.backend
            .find_matching_resources_in_tx(self.tenant, self.tx, resource_type, criteria)
            .await
            .map(Some)
    }

    fn note_minted(&mut self, resource_type: &str, id: &str) {
        self.tx.note_pinned_mint(resource_type, id);
    }
}

/// Parse a FHIR URL into resource type and ID.
///
/// The one parser of an instance-addressed entry URL. The transaction Bundle
/// executor reads an entry's identity with it, and the lock plan derived before
/// `BEGIN` (`bundle_lock_plan`) reads the same entry with the same function, so
/// a planned key and an executed key cannot disagree.
pub(super) fn parse_resource_url(url: &str) -> StorageResult<(String, String)> {
    let path = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .map(|s| s.find('/').map(|i| &s[i..]).unwrap_or(s))
        .unwrap_or(url);

    let path = path.trim_start_matches('/');
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    if parts.len() >= 2 {
        let len = parts.len();
        Ok((parts[len - 2].to_string(), parts[len - 1].to_string()))
    } else {
        Err(StorageError::Validation(
            crate::error::ValidationError::InvalidReference {
                reference: url.to_string(),
                message: "URL must be in format ResourceType/id".to_string(),
            },
        ))
    }
}

// ============================================================================
// ReindexSource Implementation — PostgreSQL is a primary, so it is where
// resources are read from during a reindex.
// ============================================================================

/// Maximum number of distinct resource IDs bound in one reindex lookup.
const REINDEX_IDS_QUERY_SIZE: usize = 1000;

/// Defines one byte-capped page statement under both of its size measures,
/// from a single copy of its text: `$head`, the size expression, `$tail`.
/// `$decoded` sizes a row by `octet_length(data::text)`; `$stored` sizes it
/// by `pg_column_size(data)` and carries `$marker` with a `_stored` suffix,
/// so the two stay apart in `pg_stat_statements`.
macro_rules! capped_page_sql {
    (
        $(#[$attr:meta])*
        $decoded:ident,
        $stored:ident,
        $marker:literal,
        $head:literal,
        $tail:literal $(,)?
    ) => {
        $(#[$attr])*
        const $decoded: &str = concat!(
            "\n/* ",
            $marker,
            " */\n",
            $head,
            "octet_length(data::text)::bigint",
            $tail
        );
        const $stored: &str = concat!(
            "\n/* ",
            $marker,
            "_stored */\n",
            $head,
            "pg_column_size(data)::bigint",
            $tail
        );
    };
}

// A byte-capped page is one scan of `resources`. `page` reads the lookahead
// window, `limit + 1` rows in keyset order, bodies included; `ranked` numbers
// those rows and keeps a running total of their sizes; the outer query
// returns the prefix that fits the count limit and the byte cap. The first
// row is always admitted, so a row larger than the cap still advances the
// walk. `has_more` is true when the window holds a row the page did not
// admit, and the lookahead row makes that exact at the end of the type.
//
// By default a row's size is `octet_length(data::text)`: the decoded JSON text
// byte length, matching SQLite/MongoDB and preserving the decoded-memory bound
// of `HFS_REINDEX_BATCH_BYTES`. When `HFS_PG_REINDEX_STORED_BYTES_CAP=true` is
// opted into, the `*_STORED_SQL` variants instead size rows by
// `pg_column_size(data)` (stored bytes after TOAST compression), reading only
// the value header / 18-byte TOAST pointer so unadmitted wide rows are never
// detoasted.
//
// Neither variant ever joins back to `resources`, so the planner has no join
// order or method to choose. That matters right after a bulk load, when the
// statistics are stale: autoanalyze ran while only the first type was loaded,
// so a later type is estimated at about one row, and a page that joined its
// keys to their rows became a hash of the whole type or a nested loop over a
// sequential scan.
//
// MATERIALIZED fixes the ranked window before the count and byte filter;
// without that fence PostgreSQL 16 can return a row whose ordinal exceeds the
// count limit.
capped_page_sql!(
    REINDEX_CAPPED_INITIAL_SQL,
    REINDEX_CAPPED_INITIAL_STORED_SQL,
    "hfs_reindex_capped_initial",
    r#"WITH ranked AS MATERIALIZED (
    SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
           row_number() OVER (ORDER BY last_updated ASC, id ASC) AS ordinal,
           sum(content_bytes) OVER (
               ORDER BY last_updated ASC, id ASC ROWS UNBOUNDED PRECEDING
           ) AS running_bytes
    FROM (
        SELECT id, version_id, data, last_updated, fhir_version,
               "#,
    r#" AS content_bytes
        FROM resources
        WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
        ORDER BY last_updated ASC, id ASC LIMIT $3
    ) page
)
SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
       EXISTS (
           SELECT 1 FROM ranked
           WHERE ordinal > $4
              OR (ordinal > 1 AND running_bytes > $5::text::numeric)
       ) AS has_more
FROM ranked
WHERE ordinal <= $4 AND (ordinal = 1 OR running_bytes <= $5::text::numeric)
ORDER BY ordinal ASC
"#
);

// The keyset continuation carries a redundant `last_updated >= $3` next to
// the `(last_updated, id)` tuple comparison: the planner turns the simple
// conjunct into an index bound on `idx_resources_search`, while the `OR` form
// alone stays a filter, so without it every page re-walks the slice from its
// start and discards everything before the cursor (page p costs O(p); a
// 7.3 M type walks ~N²/2000 entries over its rebuild). Same rows either way.
capped_page_sql!(
    REINDEX_CAPPED_CONTINUATION_SQL,
    REINDEX_CAPPED_CONTINUATION_STORED_SQL,
    "hfs_reindex_capped_continuation",
    r#"WITH ranked AS MATERIALIZED (
    SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
           row_number() OVER (ORDER BY last_updated ASC, id ASC) AS ordinal,
           sum(content_bytes) OVER (
               ORDER BY last_updated ASC, id ASC ROWS UNBOUNDED PRECEDING
           ) AS running_bytes
    FROM (
        SELECT id, version_id, data, last_updated, fhir_version,
               "#,
    r#" AS content_bytes
        FROM resources
        WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
          AND last_updated >= $3
          AND (last_updated > $3 OR (last_updated = $3 AND id > $4))
        ORDER BY last_updated ASC, id ASC LIMIT $5
    ) page
)
SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
       EXISTS (
           SELECT 1 FROM ranked
           WHERE ordinal > $6
              OR (ordinal > 1 AND running_bytes > $7::text::numeric)
       ) AS has_more
FROM ranked
WHERE ordinal <= $6 AND (ordinal = 1 OR running_bytes <= $7::text::numeric)
ORDER BY ordinal ASC
"#
);

/// The uncapped keyset continuation, with the same redundant
/// `last_updated >= $3` index bound as [`REINDEX_CAPPED_CONTINUATION_SQL`].
const REINDEX_UNCAPPED_CONTINUATION_SQL: &str = "/* hfs_reindex_continuation */
SELECT id, version_id, data, last_updated, fhir_version FROM resources
WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
  AND last_updated >= $3
  AND (last_updated > $3 OR (last_updated = $3 AND id > $4))
ORDER BY last_updated ASC, id ASC LIMIT $5";

// The time-scoped walk's statements (#945 L3): the unscoped ones with one
// more conjunct, `last_updated >= $since`, on every page — the first and each
// continuation alike. On `idx_resources_search (tenant_id, resource_type,
// last_updated DESC, id ASC) WHERE is_deleted = FALSE` that bound is an index
// condition, so a page reads the window's rows and nothing before them.
const REINDEX_SINCE_INITIAL_SQL: &str = r#"
/* hfs_reindex_since_initial */
SELECT id, version_id, data, last_updated, fhir_version FROM resources
WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
  AND last_updated >= $3
ORDER BY last_updated ASC, id ASC LIMIT $4
"#;

/// The time-scoped keyset continuation. It has two lower bounds on
/// `last_updated`, the `since` floor (`$5`) and the cursor's timestamp (`$3`),
/// and needs both as index bounds. With the floor alone every page's scan
/// starts at `since` and the keyset `OR`, a filter, discards each row up to
/// the cursor (page p costs O(p)), as [`REINDEX_CAPPED_CONTINUATION_SQL`]
/// describes for the unscoped walk. With the cursor's bound alone a cursor
/// older than `since` would read rows from before the window.
///
/// They are two plain conjuncts, not `GREATEST($3, $5)`: the B-tree scan
/// starts at the tighter of the two under a custom and a generic plan alike,
/// and each parameter takes its type from the column it is compared with.
/// `GREATEST` over two untyped parameters resolves to `text`, and the
/// statement does not prepare without a cast.
const REINDEX_SINCE_CONTINUATION_SQL: &str = r#"
/* hfs_reindex_since_continuation */
SELECT id, version_id, data, last_updated, fhir_version FROM resources
WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
  AND last_updated >= $5
  AND last_updated >= $3
  AND (last_updated > $3 OR (last_updated = $3 AND id > $4))
ORDER BY last_updated ASC, id ASC LIMIT $6
"#;

// The single-scan capped page of REINDEX_CAPPED_*_SQL (same size measure, same
// admission rule), plus the `since` floor.
capped_page_sql!(
    REINDEX_SINCE_CAPPED_INITIAL_SQL,
    REINDEX_SINCE_CAPPED_INITIAL_STORED_SQL,
    "hfs_reindex_since_capped_initial",
    r#"WITH ranked AS MATERIALIZED (
    SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
           row_number() OVER (ORDER BY last_updated ASC, id ASC) AS ordinal,
           sum(content_bytes) OVER (
               ORDER BY last_updated ASC, id ASC ROWS UNBOUNDED PRECEDING
           ) AS running_bytes
    FROM (
        SELECT id, version_id, data, last_updated, fhir_version,
               "#,
    r#" AS content_bytes
        FROM resources
        WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
          AND last_updated >= $3
        ORDER BY last_updated ASC, id ASC LIMIT $4
    ) page
)
SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
       EXISTS (
           SELECT 1 FROM ranked
           WHERE ordinal > $5
              OR (ordinal > 1 AND running_bytes > $6::text::numeric)
       ) AS has_more
FROM ranked
WHERE ordinal <= $5 AND (ordinal = 1 OR running_bytes <= $6::text::numeric)
ORDER BY ordinal ASC
"#
);

capped_page_sql!(
    /// The capped time-scoped continuation: its `page` walk carries the two
    /// `last_updated` bounds of [`REINDEX_SINCE_CONTINUATION_SQL`].
    REINDEX_SINCE_CAPPED_CONTINUATION_SQL,
    REINDEX_SINCE_CAPPED_CONTINUATION_STORED_SQL,
    "hfs_reindex_since_capped_continuation",
    r#"WITH ranked AS MATERIALIZED (
    SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
           row_number() OVER (ORDER BY last_updated ASC, id ASC) AS ordinal,
           sum(content_bytes) OVER (
               ORDER BY last_updated ASC, id ASC ROWS UNBOUNDED PRECEDING
           ) AS running_bytes
    FROM (
        SELECT id, version_id, data, last_updated, fhir_version,
               "#,
    r#" AS content_bytes
        FROM resources
        WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
          AND last_updated >= $5
          AND last_updated >= $3
          AND (last_updated > $3 OR (last_updated = $3 AND id > $4))
        ORDER BY last_updated ASC, id ASC LIMIT $6
    ) page
)
SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
       EXISTS (
           SELECT 1 FROM ranked
           WHERE ordinal > $7
              OR (ordinal > 1 AND running_bytes > $8::text::numeric)
       ) AS has_more
FROM ranked
WHERE ordinal <= $7 AND (ordinal = 1 OR running_bytes <= $8::text::numeric)
ORDER BY ordinal ASC
"#
);

// Bounded half-open time-window statements (`[since, until)`) for multi-stream
// time-scoped reindexes. Each stream walks `idx_resources_search` in ascending
// `last_updated` order — preserving heap locality — bounded above by `until`.
const REINDEX_WINDOW_INITIAL_SQL: &str = r#"
/* hfs_reindex_window_initial */
SELECT id, version_id, data, last_updated, fhir_version FROM resources
WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
  AND last_updated >= $3 AND last_updated < $4
ORDER BY last_updated ASC, id ASC LIMIT $5
"#;

const REINDEX_WINDOW_CONTINUATION_SQL: &str = r#"
/* hfs_reindex_window_continuation */
SELECT id, version_id, data, last_updated, fhir_version FROM resources
WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
  AND last_updated >= $5
  AND last_updated >= $3
  AND last_updated < $6
  AND (last_updated > $3 OR (last_updated = $3 AND id > $4))
ORDER BY last_updated ASC, id ASC LIMIT $7
"#;

capped_page_sql!(
    REINDEX_WINDOW_CAPPED_INITIAL_SQL,
    REINDEX_WINDOW_CAPPED_INITIAL_STORED_SQL,
    "hfs_reindex_window_capped_initial",
    r#"WITH ranked AS MATERIALIZED (
    SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
           row_number() OVER (ORDER BY last_updated ASC, id ASC) AS ordinal,
           sum(content_bytes) OVER (
               ORDER BY last_updated ASC, id ASC ROWS UNBOUNDED PRECEDING
           ) AS running_bytes
    FROM (
        SELECT id, version_id, data, last_updated, fhir_version,
               "#,
    r#" AS content_bytes
        FROM resources
        WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
          AND last_updated >= $3 AND last_updated < $4
        ORDER BY last_updated ASC, id ASC LIMIT $5
    ) page
)
SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
       EXISTS (
           SELECT 1 FROM ranked
           WHERE ordinal > $6
              OR (ordinal > 1 AND running_bytes > $7::text::numeric)
       ) AS has_more
FROM ranked
WHERE ordinal <= $6 AND (ordinal = 1 OR running_bytes <= $7::text::numeric)
ORDER BY ordinal ASC
"#
);

capped_page_sql!(
    REINDEX_WINDOW_CAPPED_CONTINUATION_SQL,
    REINDEX_WINDOW_CAPPED_CONTINUATION_STORED_SQL,
    "hfs_reindex_window_capped_continuation",
    r#"WITH ranked AS MATERIALIZED (
    SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
           row_number() OVER (ORDER BY last_updated ASC, id ASC) AS ordinal,
           sum(content_bytes) OVER (
               ORDER BY last_updated ASC, id ASC ROWS UNBOUNDED PRECEDING
           ) AS running_bytes
    FROM (
        SELECT id, version_id, data, last_updated, fhir_version,
               "#,
    r#" AS content_bytes
        FROM resources
        WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
          AND last_updated >= $5
          AND last_updated >= $3
          AND last_updated < $6
          AND (last_updated > $3 OR (last_updated = $3 AND id > $4))
        ORDER BY last_updated ASC, id ASC LIMIT $7
    ) page
)
SELECT id, version_id, data, last_updated, fhir_version, content_bytes,
       EXISTS (
           SELECT 1 FROM ranked
           WHERE ordinal > $8
              OR (ordinal > 1 AND running_bytes > $9::text::numeric)
       ) AS has_more
FROM ranked
WHERE ordinal <= $8 AND (ordinal = 1 OR running_bytes <= $9::text::numeric)
ORDER BY ordinal ASC
"#
);

/// O(1) index probe on `idx_resources_search`: `true` iff no live row of
/// `(tenant_id, resource_type)` predates `$3`.
const REINDEX_COVERS_ALL_SINCE_SQL: &str = r#"
/* hfs_reindex_covers_all_since */
SELECT NOT EXISTS (
    SELECT 1 FROM resources
    WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
      AND last_updated < $3
)
"#;

/// Conformance resource types seeded into the default tenant at server first
/// start. Exempted from the whole-store coverage check of a time-scoped bulk
/// index rebuild (`HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE`): ordinary
/// manifests never name them and may arrive long after first start, and while
/// indexes are dropped searches on them merely run unindexed (slower, never
/// wrong), just like every other type in the window.
const STORE_COVERAGE_SEEDED_TYPES: &[&str] = &["CompartmentDefinition", "SearchParameter"];

/// `true` iff a live non-seeded row exists in a tenant other than `$1`.
/// `tenant_id` is `NOT NULL`, so each scalar subquery is `NULL` exactly when
/// no such row exists on its side.
const STORE_COVERAGE_OTHER_TENANT_SQL: &str = r#"
/* hfs_reindex_other_tenant_exists */
SELECT (
    SELECT tenant_id FROM resources
    WHERE is_deleted = FALSE
      AND tenant_id < $1
      AND resource_type NOT IN ('CompartmentDefinition', 'SearchParameter')
    ORDER BY tenant_id DESC
    LIMIT 1
) IS NOT NULL OR (
    SELECT tenant_id FROM resources
    WHERE is_deleted = FALSE
      AND tenant_id > $1
      AND resource_type NOT IN ('CompartmentDefinition', 'SearchParameter')
    ORDER BY tenant_id ASC
    LIMIT 1
) IS NOT NULL
"#;

/// Bounded index-only probes on `idx_resources_search` for timestamp-window
/// stream splitting: read the `last_updated` at a small offset from the bottom
/// or top of `[since, +inf)`.
const REINDEX_SINCE_PROBE_ASC_SQL: &str = r#"
/* hfs_reindex_since_probe_asc */
SELECT last_updated FROM resources
WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
  AND last_updated >= $3
ORDER BY last_updated ASC, id ASC
OFFSET $4 LIMIT 1
"#;

const REINDEX_SINCE_PROBE_DESC_SQL: &str = r#"
/* hfs_reindex_since_probe_desc */
SELECT last_updated FROM resources
WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
  AND last_updated >= $3
ORDER BY last_updated DESC, id DESC
OFFSET $4 LIMIT 1
"#;

/// The `(last_updated, id)` keyset cursor of the unranged and time-scoped
/// walks, `"<rfc3339>|<id>"`. A token with any other component count
/// restarts the walk, as the unscoped page fetch always did.
fn parse_reindex_keyset_cursor(
    cursor: Option<&str>,
) -> StorageResult<Option<(DateTime<Utc>, String)>> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    let parts: Vec<&str> = cursor.split('|').collect();
    if parts.len() != 2 {
        return Ok(None);
    }
    let ts = DateTime::parse_from_rfc3339(parts[0])
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| internal_error(format!("Invalid cursor timestamp: {}", e)))?;
    Ok(Some((ts, parts[1].to_string())))
}

fn decode_reindex_page_row(
    row: &tokio_postgres::Row,
    tenant: &TenantContext,
    resource_type: &str,
) -> StoredResource {
    let id: String = row.get(0);
    let version_id: String = row.get(1);
    let data: Value = row.get(2);
    let last_updated: DateTime<Utc> = row.get(3);
    let fhir_version_str: String = row.get(4);
    let fhir_version = FhirVersion::from_storage(&fhir_version_str)
        .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

    StoredResource::from_storage(
        resource_type,
        id,
        version_id,
        tenant.tenant_id().clone(),
        data,
        last_updated,
        last_updated,
        None,
        fhir_version,
    )
}

#[async_trait]
impl ReindexSource for PostgresBackend {
    fn with_id_range(
        self: Arc<Self>,
        range: ReindexIdRange,
    ) -> StorageResult<Arc<dyn ReindexSource>> {
        Ok(Arc::new(RangedPostgresReindexSource {
            backend: self,
            range,
        }))
    }

    fn with_updated_since(
        self: Arc<Self>,
        since: DateTime<Utc>,
    ) -> StorageResult<Arc<dyn ReindexSource>> {
        Ok(Arc::new(SincePostgresReindexSource {
            backend: self,
            since,
            until: None,
        }))
    }

    async fn covers_all_since(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> StorageResult<Option<bool>> {
        self.covers_all_reindex_since(tenant, resource_type, since)
            .await
            .map(Some)
    }

    async fn covers_all_store_since(
        &self,
        tenant: &TenantContext,
        resource_types: &[String],
        since: DateTime<Utc>,
    ) -> StorageResult<Option<bool>> {
        self.covers_all_store_reindex_since(tenant, resource_types, since)
            .await
            .map(Some)
    }

    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        // The listing yields a few dozen types, but it has to read every live
        // row of the tenant to find them, so its cost follows the tenant's
        // size. A system-level `$reindex` lists first, and a failed listing
        // fails the whole job before it counts or indexes anything (#2040).
        // Lift the timeout for this one statement, as `count_resources` does;
        // the session keeps it afterwards.
        let tenant_id = tenant.tenant_id().as_str();
        let mut client = self.get_client().await?;
        let tx = client
            .transaction()
            .await
            .or_query_error("Failed to begin resource type listing")?;
        tx.batch_execute("SET LOCAL statement_timeout = 0")
            .await
            .or_query_error("Failed to lift statement timeout for resource type listing")?;
        let rows = tx
            .query(
                "SELECT DISTINCT resource_type FROM resources WHERE tenant_id = $1 AND is_deleted = FALSE",
                &[&tenant_id],
            )
            .await
            .or_query_error("Failed to query resource types")?;
        tx.commit()
            .await
            .or_query_error("Failed to finish resource type listing")?;

        let types: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        Ok(types)
    }

    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        if self.has_fast_type_counts() {
            let client = self.get_client().await?;
            let sql =
                super::schema::fast_type_count_scalar_sql("tenant_id = $1 AND resource_type = $2");
            let row = client
                .query_one(&sql, &[&tenant.tenant_id().as_str(), &resource_type])
                .await
                .or_query_error("Failed to count resources")?;
            return Ok(row.get::<_, i64>(0).max(0) as u64);
        }
        // The count only sizes the job's progress, yet a failed count fails the
        // whole rebuild before it indexes anything. Right after a bulk load it
        // visits every freshly written row (`is_deleted` is in no index), and at
        // the #939 corpus (7.7 M Observation) that outlived the default 30 s
        // `statement_timeout` on both attempts of the deferred rebuild. Lift the
        // timeout for this one statement; the pages that follow keep it.
        let mut client = self.get_client().await?;
        let tx = client
            .transaction()
            .await
            .or_query_error("Failed to begin reindex count")?;
        tx.batch_execute("SET LOCAL statement_timeout = 0")
            .await
            .or_query_error("Failed to lift statement timeout for reindex count")?;
        let row = tx
            .query_one(
                "SELECT COUNT(*) FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE",
                &[&tenant.tenant_id().as_str(), &resource_type],
            )
            .await
            .or_query_error("Failed to count resources")?;
        tx.commit()
            .await
            .or_query_error("Failed to finish reindex count")?;
        Ok(row.get::<_, i64>(0) as u64)
    }

    /// The keyset page reads only `resources`, which a page write never
    /// touches (`search_index` and `resource_fts` do), on its own pooled
    /// connection; so the next page may be fetched while this one is
    /// written.
    fn may_prefetch_page(&self, cursor: &str) -> bool {
        let _ = cursor;
        true
    }

    /// Split points over `idx_resources_reindex_id`'s `id COLLATE "C"` order
    /// (see [`crate::search::reindex_split`]): a few bounded index walks, and
    /// a count only when the ids are not UUIDs.
    async fn id_range_boundaries(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        streams: usize,
        min_per_stream: u64,
    ) -> StorageResult<Vec<String>> {
        let tenant_id = tenant.tenant_id().as_str();
        crate::search::reindex_split::split_boundaries(
            streams,
            min_per_stream,
            |offset, limit, descending| async move {
                let client = self.get_client().await?;
                let rows = query_cached(
                    &client,
                    reindex_ids_at_sql(descending),
                    &[
                        &tenant_id,
                        &resource_type,
                        &(limit.min(i64::MAX as u64) as i64),
                        &(offset.min(i64::MAX as u64) as i64),
                    ],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to read resource ids: {e}")))?;
                Ok(rows.iter().map(|row| row.get::<_, String>(0)).collect())
            },
            || self.count_resources(tenant, resource_type),
        )
        .await
    }

    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Parse cursor if provided (format: "last_updated|id")
        let (cursor_ts, cursor_id) = if let Some(c) = cursor {
            let parts: Vec<&str> = c.split('|').collect();
            if parts.len() == 2 {
                let ts = DateTime::parse_from_rfc3339(parts[0])
                    .map(|dt| dt.with_timezone(&Utc))
                    .map_err(|e| internal_error(format!("Invalid cursor timestamp: {}", e)))?;
                (Some(ts), Some(parts[1].to_string()))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let rows = if let (Some(ts), Some(id)) = (&cursor_ts, &cursor_id) {
            client
                .query(
                    REINDEX_UNCAPPED_CONTINUATION_SQL,
                    &[
                        &tenant_id,
                        &resource_type,
                        ts,
                        &id.as_str(),
                        &(limit as i64),
                    ],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to fetch resources page: {}", e)))?
        } else {
            client
                .query(
                    "SELECT id, version_id, data, last_updated, fhir_version FROM resources
                     WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
                     ORDER BY last_updated ASC, id ASC LIMIT $3",
                    &[&tenant_id, &resource_type, &(limit as i64)],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to fetch resources page: {}", e)))?
        };

        let resources: Vec<StoredResource> = rows
            .iter()
            .map(|row| decode_reindex_page_row(row, tenant, resource_type))
            .collect();

        // Determine next cursor
        let next_cursor = if resources.len() == limit as usize {
            resources
                .last()
                .map(|r| format!("{}|{}", r.last_modified().to_rfc3339(), r.id()))
        } else {
            None
        };

        Ok(ResourcePage {
            resources,
            next_cursor,
            skipped: Vec::new(),
        })
    }

    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        let unique: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique: Vec<&str> = unique.into_iter().collect();
        unique.sort_unstable();

        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let mut found = Vec::with_capacity(unique.len());
        for batch in unique.chunks(REINDEX_IDS_QUERY_SIZE) {
            let rows = query_cached(
                &client,
                "/* hfs_reindex_by_ids */
                 SELECT id, version_id, data, last_updated, fhir_version
                 FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2
                   AND is_deleted = FALSE AND id = ANY($3::text[])",
                &[&tenant_id, &resource_type, &batch],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to fetch resources by IDs: {e}")))?;
            found.extend(
                rows.iter()
                    .map(|row| decode_reindex_page_row(row, tenant, resource_type)),
            );
        }
        Ok(found)
    }

    async fn fetch_resources_page_capped(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ResourcePage> {
        if limit == 0 {
            return Ok(ResourcePage {
                resources: Vec::new(),
                next_cursor: None,
                skipped: Vec::new(),
            });
        }
        if max_bytes == 0 {
            return self
                .fetch_resources_page(tenant, resource_type, cursor, limit)
                .await;
        }

        // Keep the uncapped PostgreSQL cursor parser's behavior, including
        // restarting for a token with a component count other than two.
        let (cursor_ts, cursor_id) = if let Some(c) = cursor {
            let parts: Vec<&str> = c.split('|').collect();
            if parts.len() == 2 {
                let ts = DateTime::parse_from_rfc3339(parts[0])
                    .map(|dt| dt.with_timezone(&Utc))
                    .map_err(|e| internal_error(format!("Invalid cursor timestamp: {}", e)))?;
                (Some(ts), Some(parts[1].to_string()))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let lookahead = i64::from(limit) + 1;
        let count_limit = i64::from(limit);
        let byte_cap = max_bytes.to_string();
        let rows = if let (Some(ts), Some(id)) = (&cursor_ts, &cursor_id) {
            let sql = if self.reindex_stored_bytes_cap {
                REINDEX_CAPPED_CONTINUATION_STORED_SQL
            } else {
                REINDEX_CAPPED_CONTINUATION_SQL
            };
            query_cached(
                &client,
                sql,
                &[
                    &tenant_id,
                    &resource_type,
                    ts,
                    &id.as_str(),
                    &lookahead,
                    &count_limit,
                    &byte_cap,
                ],
            )
            .await
        } else {
            let sql = if self.reindex_stored_bytes_cap {
                REINDEX_CAPPED_INITIAL_STORED_SQL
            } else {
                REINDEX_CAPPED_INITIAL_SQL
            };
            query_cached(
                &client,
                sql,
                &[
                    &tenant_id,
                    &resource_type,
                    &lookahead,
                    &count_limit,
                    &byte_cap,
                ],
            )
            .await
        }
        .map_err(|e| internal_error(format!("Failed to fetch resources page: {}", e)))?;

        let has_more = rows.first().is_some_and(|row| row.get::<_, bool>(6));
        let resources: Vec<StoredResource> = rows
            .iter()
            .map(|row| decode_reindex_page_row(row, tenant, resource_type))
            .collect();
        let next_cursor = if has_more {
            resources
                .last()
                .map(|r| format!("{}|{}", r.last_modified().to_rfc3339(), r.id()))
        } else {
            None
        };
        Ok(ResourcePage {
            resources,
            next_cursor,
            skipped: Vec::new(),
        })
    }

    /// `ANALYZE`s what searches read; without `force`, only a table for which it
    /// is due ([`ANALYZE_DUE_SQL`]). A server that lost power also lost the
    /// counters autovacuum decides by, so it may not do this by itself, and a
    /// count over a rebuilt type outlived `statement_timeout`.
    async fn refresh_planner_statistics(&self, force: bool) {
        // With search offloaded `search_index` is not used.
        let tables: &[&str] = if self.is_search_offloaded() {
            &["resources"]
        } else {
            &["resources", "search_index"]
        };
        for table in tables {
            if let Err(error) = self.analyze(table, force).await {
                tracing::warn!(
                    table,
                    error = %error,
                    "could not refresh the planner statistics after a search index rebuild; searches may be slow until ANALYZE runs"
                );
            }
        }
    }
}

/// Whether the table `$1` has no statistics, or more than twice the pages it had
/// when they were taken. Analyzing a large `search_index` takes longer than the
/// rebuild of a small manifest, so one that has them is left to autovacuum.
/// `VACUUM` and `CREATE INDEX` bring `relpages` up to date and leave the
/// statistics old, so this misses growth that one of them followed. The name
/// resolves through the connection's `search_path`, as in the `ANALYZE`.
const ANALYZE_DUE_SQL: &str = "\
    SELECT NOT EXISTS (SELECT 1 FROM pg_stats s \
                       WHERE s.schemaname = n.nspname AND s.tablename = c.relname) \
        OR pg_relation_size(c.oid) / current_setting('block_size')::bigint \
           > 2 * greatest(c.relpages, 1)::bigint \
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
    WHERE c.oid = to_regclass($1::text)";

impl PostgresBackend {
    /// One transaction per table, so that the lock on one is not held while the
    /// other is analyzed.
    async fn analyze(&self, table: &str, force: bool) -> StorageResult<()> {
        let mut client = self.get_client().await?;
        let due = force
            || client
                .query_one(ANALYZE_DUE_SQL, &[&table])
                .await
                .or_query_error("Failed to read the table's statistics")?
                .get(0);
        if !due {
            return Ok(());
        }
        let tx = client
            .transaction()
            .await
            .or_query_error("Failed to begin ANALYZE")?;
        // The request timeout does not apply; waiting for a VACUUM or a schema
        // change to let go of the table does have a limit.
        tx.batch_execute("SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = '30s'")
            .await
            .or_query_error("Failed to set the ANALYZE timeouts")?;
        tx.batch_execute(&format!("ANALYZE {table}"))
            .await
            .or_query_error("Failed to ANALYZE")?;
        tx.commit().await.or_query_error("Failed to commit ANALYZE")
    }

    /// Live resources of `resource_type` with an id in `range` (#1767),
    /// counted over `idx_resources_reindex_id`. The statement timeout is
    /// lifted for the count as in [`ReindexSource::count_resources`]: a
    /// range open on one side can still cover most of a large type.
    async fn count_reindex_range(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        range: &ReindexIdRange,
    ) -> StorageResult<u64> {
        let tenant_id = tenant.tenant_id().as_str();
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            vec![&tenant_id, &resource_type];
        let bounds = reindex_id_range_sql(range, None, &mut params);
        let sql = reindex_id_range_count_sql(&bounds);
        let mut client = self.get_client().await?;
        let tx = client
            .transaction()
            .await
            .or_query_error("Failed to begin reindex count")?;
        tx.batch_execute("SET LOCAL statement_timeout = 0")
            .await
            .or_query_error("Failed to lift statement timeout for reindex count")?;
        let row = tx
            .query_one(&sql, &params)
            .await
            .or_query_error("Failed to count resources")?;
        tx.commit()
            .await
            .or_query_error("Failed to finish reindex count")?;
        Ok(row.get::<_, i64>(0) as u64)
    }

    /// One page of an id-range view (#1767). It walks
    /// `idx_resources_reindex_id (tenant_id, resource_type, id COLLATE "C")`
    /// in id order with the last id read as the cursor, so the range and the
    /// cursor are both bounds of that index and each page reads only its own
    /// rows. The unranged walk's `(last_updated, id)` order would leave the
    /// range a filter over the whole type. A byte-capped page follows the
    /// unranged capped page's rule: it never exceeds `max_bytes` unless it
    /// holds exactly one resource.
    ///
    /// Ids never change, so a resource updated during the run cannot move
    /// behind the cursor. One created behind it is indexed by its own write,
    /// or, when ingest defers indexing, by the deferred rebuild that ingest
    /// schedules for its types.
    async fn fetch_reindex_id_range_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        after_id: Option<&str>,
        limit: u32,
        max_bytes: u64,
        range: &ReindexIdRange,
    ) -> StorageResult<ResourcePage> {
        if limit == 0 {
            return Ok(ResourcePage {
                resources: Vec::new(),
                next_cursor: None,
                skipped: Vec::new(),
            });
        }
        let tenant_id = tenant.tenant_id().as_str();
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            vec![&tenant_id, &resource_type];
        let bounds = reindex_id_range_sql(range, after_id.as_ref(), &mut params);
        let count_limit = i64::from(limit);
        let lookahead = count_limit + 1;
        let byte_cap = max_bytes.to_string();
        let sql = if max_bytes == 0 {
            params.push(&count_limit);
            reindex_id_range_page_sql(&bounds, params.len())
        } else {
            params.push(&lookahead);
            let lookahead_param = params.len();
            params.push(&count_limit);
            params.push(&byte_cap);
            reindex_id_range_capped_page_sql(
                &bounds,
                lookahead_param,
                self.reindex_stored_bytes_cap,
            )
        };

        let client = self.get_client().await?;
        let rows = query_cached(&client, &sql, &params)
            .await
            .map_err(|e| internal_error(format!("Failed to fetch resources page: {}", e)))?;
        let has_more = if max_bytes == 0 {
            rows.len() == limit as usize
        } else {
            rows.first().is_some_and(|row| row.get::<_, bool>(5))
        };
        let resources: Vec<StoredResource> = rows
            .iter()
            .map(|row| decode_reindex_page_row(row, tenant, resource_type))
            .collect();
        let next_cursor = if has_more {
            resources.last().map(|r| r.id().to_string())
        } else {
            None
        };
        Ok(ResourcePage {
            resources,
            next_cursor,
            skipped: Vec::new(),
        })
    }
}

/// Appends the `id` bounds of an id-range page or count to a statement whose
/// parameters so far are `params` (#1767): `id >= start`, `id < end` and,
/// for a continuation page, `id > after_id`. Every bound compares
/// `id COLLATE "C"`, byte by byte as [`ReindexIdRange`] does, not in the
/// database's collation, and so matches `idx_resources_reindex_id`.
fn reindex_id_range_sql<'a>(
    range: &'a ReindexIdRange,
    after_id: Option<&'a &'a str>,
    params: &mut Vec<&'a (dyn tokio_postgres::types::ToSql + Sync)>,
) -> String {
    let mut sql = String::new();
    for (op, value) in [(">=", range.start.as_ref()), ("<", range.end.as_ref())] {
        if let Some(value) = value {
            params.push(value);
            sql.push_str(&format!(" AND id COLLATE \"C\" {op} ${}", params.len()));
        }
    }
    if let Some(after_id) = after_id {
        params.push(after_id);
        sql.push_str(&format!(" AND id COLLATE \"C\" > ${}", params.len()));
    }
    sql
}

/// `$3` ids of a type from position `$4` of its `id COLLATE "C"` order,
/// ascending or descending: the reads behind
/// [`ReindexSource::id_range_boundaries`], each a bounded walk of
/// `idx_resources_reindex_id`.
fn reindex_ids_at_sql(descending: bool) -> &'static str {
    if descending {
        "/* hfs_reindex_ids_at_desc */
         SELECT id FROM resources
         WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
         ORDER BY id COLLATE \"C\" DESC LIMIT $3 OFFSET $4"
    } else {
        "/* hfs_reindex_ids_at */
         SELECT id FROM resources
         WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
         ORDER BY id COLLATE \"C\" LIMIT $3 OFFSET $4"
    }
}

/// The id-range count over `bounds` from [`reindex_id_range_sql`].
fn reindex_id_range_count_sql(bounds: &str) -> String {
    format!(
        "/* hfs_reindex_id_range_count */
         SELECT COUNT(*) FROM resources
         WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{bounds}"
    )
}

/// The uncapped id-range page over `bounds` from [`reindex_id_range_sql`],
/// with the page size bound to `${limit_param}`.
fn reindex_id_range_page_sql(bounds: &str, limit_param: usize) -> String {
    format!(
        "/* hfs_reindex_id_range */
         SELECT id, version_id, data, last_updated, fhir_version FROM resources
         WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{bounds}
         ORDER BY id COLLATE \"C\" LIMIT ${limit_param}"
    )
}

/// The byte-capped id-range page over `bounds` from [`reindex_id_range_sql`]:
/// the unranged capped page's statement in id order. Binds the lookahead
/// (`limit + 1`) at `${lookahead_param}`, then the page size and the byte cap
/// in the two parameters after it.
fn reindex_id_range_capped_page_sql(
    bounds: &str,
    lookahead_param: usize,
    stored_bytes_cap: bool,
) -> String {
    let count_param = lookahead_param + 1;
    let cap_param = lookahead_param + 2;
    let (marker, size_expr) = if stored_bytes_cap {
        (
            "hfs_reindex_id_range_capped_stored",
            "pg_column_size(data)::bigint",
        )
    } else {
        (
            "hfs_reindex_id_range_capped",
            "octet_length(data::text)::bigint",
        )
    };
    format!(
        r#"/* {marker} */
WITH ranked AS MATERIALIZED (
    SELECT id, version_id, data, last_updated, fhir_version,
           row_number() OVER (ORDER BY id COLLATE "C") AS ordinal,
           sum(content_bytes) OVER (
               ORDER BY id COLLATE "C" ROWS UNBOUNDED PRECEDING
           ) AS running_bytes
    FROM (
        SELECT id, version_id, data, last_updated, fhir_version,
               {size_expr} AS content_bytes
        FROM resources
        WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{bounds}
        ORDER BY id COLLATE "C" LIMIT ${lookahead_param}
    ) page
)
SELECT id, version_id, data, last_updated, fhir_version,
       EXISTS (
           SELECT 1 FROM ranked
           WHERE ordinal > ${count_param}
              OR (ordinal > 1 AND running_bytes > ${cap_param}::text::numeric)
       ) AS has_more
FROM ranked
WHERE ordinal <= ${count_param}
  AND (ordinal = 1 OR running_bytes <= ${cap_param}::text::numeric)
ORDER BY ordinal ASC
"#
    )
}

impl PostgresBackend {
    /// O(1) probe on `idx_resources_search` checking whether every live row of
    /// `(tenant, resource_type)` has `last_updated >= since`.
    async fn covers_all_reindex_since(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let row = query_cached(
            &client,
            REINDEX_COVERS_ALL_SINCE_SQL,
            &[&tenant_id, &resource_type, &since],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to probe since coverage: {e}")))?;
        Ok(row.first().is_some_and(|r| r.get::<_, bool>(0)))
    }

    /// Checks whether `(tenant, resource_types, since)` covers every live
    /// non-seeded row across EVERY resource type and EVERY tenant in
    /// `resources`, using O(#types) seeks on the indexes that lead with
    /// `tenant_id` (`idx_resources_search` among them) and no scan of the
    /// table, whether or not it has been analyzed since the load:
    ///
    /// 1. No live non-seeded row exists in any other tenant (`tenant_id < $1`
    ///    or `> $1`).
    /// 2. At least one non-seeded live type exists in `tenant` (found via a
    ///    recursive skip-scan over `(tenant_id, resource_type)`), and every
    ///    non-seeded live type in `tenant` is present in `resource_types`.
    /// 3. For every non-seeded live type in `tenant`, no live row has
    ///    `last_updated < since`.
    ///
    /// Server-seeded conformance types ([`STORE_COVERAGE_SEEDED_TYPES`]:
    /// `SearchParameter`, `CompartmentDefinition`) are exempted from all three
    /// checks so ordinary initial manifests qualify even without naming them
    /// or arriving within the `updatedSince` margin of first start.
    async fn covers_all_store_reindex_since(
        &self,
        tenant: &TenantContext,
        resource_types: &[String],
        since: DateTime<Utc>,
    ) -> StorageResult<bool> {
        if resource_types.is_empty() {
            return Ok(false);
        }
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        // 1. Any live non-seeded row in another tenant? Each subquery reads the
        //    nearest live `tenant_id` on either side of `$1` from an index that
        //    leads with it. They are scalar subqueries and not `EXISTS (...)`:
        //    the planner drops `ORDER BY` and `LIMIT` inside `EXISTS`, and on a
        //    table with no statistics yet (the rebuild follows the load at
        //    once) it then reads the whole table twice to find no row.
        let other_tenant_exists: bool =
            query_cached(&client, STORE_COVERAGE_OTHER_TENANT_SQL, &[&tenant_id])
                .await
                .map_err(|e| {
                    internal_error(format!("Failed to probe cross-tenant store coverage: {e}"))
                })?
                .first()
                .is_some_and(|r| r.get::<_, bool>(0));
        if other_tenant_exists {
            return Ok(false);
        }

        // 2. Discover every live resource type in `tenant` with an O(#types)
        //    loose index scan over `(tenant_id, resource_type)`, then exempt
        //    server-seeded conformance types.
        let live_type_rows = query_cached(
            &client,
            "/* hfs_reindex_live_types_skip_scan */
             WITH RECURSIVE live_types(rt) AS (
                 (
                     SELECT resource_type
                     FROM resources
                     WHERE tenant_id = $1 AND is_deleted = FALSE
                     ORDER BY resource_type ASC
                     LIMIT 1
                 )
                 UNION ALL
                 SELECT next_rt.resource_type
                 FROM live_types lt
                 CROSS JOIN LATERAL (
                     SELECT resource_type
                     FROM resources
                     WHERE tenant_id = $1
                       AND is_deleted = FALSE
                       AND resource_type > lt.rt
                     ORDER BY resource_type ASC
                     LIMIT 1
                 ) AS next_rt
             )
             SELECT rt FROM live_types",
            &[&tenant_id],
        )
        .await
        .map_err(|e| {
            internal_error(format!(
                "Failed to probe live types for store coverage: {e}"
            ))
        })?;
        let non_seeded_live_types: Vec<String> = live_type_rows
            .iter()
            .map(|r| r.get::<_, String>(0))
            .filter(|rt| !STORE_COVERAGE_SEEDED_TYPES.contains(&rt.as_str()))
            .collect();
        if non_seeded_live_types.is_empty() {
            return Ok(false);
        }
        let requested: std::collections::HashSet<&str> =
            resource_types.iter().map(String::as_str).collect();
        if !non_seeded_live_types
            .iter()
            .all(|rt| requested.contains(rt.as_str()))
        {
            return Ok(false);
        }

        // 3. Every non-seeded live type in `tenant` must have all live rows at
        //    or after `since`.
        for rt in &non_seeded_live_types {
            let rt_str = rt.as_str();
            let covered = query_cached(
                &client,
                REINDEX_COVERS_ALL_SINCE_SQL,
                &[&tenant_id, &rt_str, &since],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to probe since coverage: {e}")))?
            .first()
            .is_some_and(|r| r.get::<_, bool>(0));
            if !covered {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Probes the `last_updated` timestamp at `offset` rows from the start
    /// (`descending = false`) or end (`descending = true`) of `[since, +inf)`
    /// on `idx_resources_search`.
    async fn probe_reindex_since_timestamp(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
        offset: u64,
        descending: bool,
    ) -> StorageResult<Option<DateTime<Utc>>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let sql = if descending {
            REINDEX_SINCE_PROBE_DESC_SQL
        } else {
            REINDEX_SINCE_PROBE_ASC_SQL
        };
        let off = offset.min(i64::MAX as u64) as i64;
        let rows = query_cached(&client, sql, &[&tenant_id, &resource_type, &since, &off])
            .await
            .map_err(|e| internal_error(format!("Failed to probe reindex timestamp: {e}")))?;
        Ok(rows.first().map(|row| row.get(0)))
    }

    /// Live resources of `resource_type` stored in `[since, until)`, or at
    /// or after `since` when `until` is `None` (#945 L3): an index range on
    /// `idx_resources_search`, not the full-type count — but with the same
    /// lifted statement timeout, since a failed count still fails the whole
    /// rebuild.
    async fn count_reindex_since(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
        until: Option<DateTime<Utc>>,
    ) -> StorageResult<u64> {
        let mut client = self.get_client().await?;
        let tx = client
            .transaction()
            .await
            .or_query_error("Failed to begin reindex count")?;
        tx.batch_execute("SET LOCAL statement_timeout = 0")
            .await
            .or_query_error("Failed to lift statement timeout for reindex count")?;
        let tenant_id = tenant.tenant_id().as_str();
        let row = match until {
            Some(until) => {
                tx.query_one(
                    "SELECT COUNT(*) FROM resources
                     WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
                       AND last_updated >= $3 AND last_updated < $4",
                    &[&tenant_id, &resource_type, &since, &until],
                )
                .await
            }
            None => {
                // Indented as it was before the bounded arm above joined it:
                // the text reaches PostgreSQL verbatim, so a statement log
                // shows this count unchanged.
                tx.query_one(
                    "SELECT COUNT(*) FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
                   AND last_updated >= $3",
                    &[&tenant_id, &resource_type, &since],
                )
                .await
            }
        }
        .or_query_error("Failed to count resources")?;
        tx.commit()
            .await
            .or_query_error("Failed to finish reindex count")?;
        Ok(row.get::<_, i64>(0) as u64)
    }

    /// The planner's estimate of what [`Self::count_reindex_since`] counts:
    /// the rows it expects the same predicate to match, read from the plan
    /// of an `EXPLAIN` that executes nothing. It comes from the table's
    /// statistics, so it is as fresh as the last `ANALYZE`. Unlike the count
    /// it keeps the session's statement timeout: there is no scan to wait
    /// for. `None` when the plan carries no usable row count, which leaves
    /// the caller to count.
    async fn estimate_reindex_since(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> StorageResult<Option<u64>> {
        let client = self.get_client().await?;
        // `SELECT 1` and not `COUNT(*)`: the plan of an aggregate estimates
        // the one row it returns, not the rows it reads.
        let row = client
            .query_one(
                "EXPLAIN (FORMAT JSON) SELECT 1 FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE
                   AND last_updated >= $3",
                &[&tenant.tenant_id().as_str(), &resource_type, &since],
            )
            .await
            .or_query_error("Failed to estimate resources")?;
        // `[{"Plan": {"Plan Rows": <n>, ...}}]`: one statement, whose root
        // node's row estimate is the statement's.
        let explained: serde_json::Value = row.get(0);
        let estimate = explained
            .as_array()
            .and_then(|statements| statements.first())
            .and_then(|statement| statement.get("Plan"))
            .and_then(|root| root.get("Plan Rows"))
            .and_then(serde_json::Value::as_f64)
            .filter(|rows| rows.is_finite() && *rows >= 0.0)
            .map(|rows| rows.round() as u64);
        Ok(estimate)
    }

    /// One page of the time-scoped walk (#945 L3): the unranged
    /// `(last_updated, id)` walk, its cursor included, over rows stored in
    /// `[since, until)` (or `[since, +inf)` when `until` is `None`). A
    /// byte-capped page follows the unranged capped page's rule: it never
    /// exceeds `max_bytes` unless it holds exactly one resource.
    #[allow(clippy::too_many_arguments)]
    async fn fetch_reindex_since_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
        since: DateTime<Utc>,
        until: Option<DateTime<Utc>>,
    ) -> StorageResult<ResourcePage> {
        if limit == 0 {
            return Ok(ResourcePage {
                resources: Vec::new(),
                next_cursor: None,
                skipped: Vec::new(),
            });
        }
        let keyset = parse_reindex_keyset_cursor(cursor)?;
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let count_limit = i64::from(limit);
        let lookahead = count_limit + 1;
        let byte_cap = max_bytes.to_string();
        let rows = match (until, &keyset, max_bytes) {
            (None, None, 0) => {
                query_cached(
                    &client,
                    REINDEX_SINCE_INITIAL_SQL,
                    &[&tenant_id, &resource_type, &since, &count_limit],
                )
                .await
            }
            (None, Some((ts, id)), 0) => {
                query_cached(
                    &client,
                    REINDEX_SINCE_CONTINUATION_SQL,
                    &[
                        &tenant_id,
                        &resource_type,
                        ts,
                        &id.as_str(),
                        &since,
                        &count_limit,
                    ],
                )
                .await
            }
            (None, None, _) => {
                let sql = if self.reindex_stored_bytes_cap {
                    REINDEX_SINCE_CAPPED_INITIAL_STORED_SQL
                } else {
                    REINDEX_SINCE_CAPPED_INITIAL_SQL
                };
                query_cached(
                    &client,
                    sql,
                    &[
                        &tenant_id,
                        &resource_type,
                        &since,
                        &lookahead,
                        &count_limit,
                        &byte_cap,
                    ],
                )
                .await
            }
            (None, Some((ts, id)), _) => {
                let sql = if self.reindex_stored_bytes_cap {
                    REINDEX_SINCE_CAPPED_CONTINUATION_STORED_SQL
                } else {
                    REINDEX_SINCE_CAPPED_CONTINUATION_SQL
                };
                query_cached(
                    &client,
                    sql,
                    &[
                        &tenant_id,
                        &resource_type,
                        ts,
                        &id.as_str(),
                        &since,
                        &lookahead,
                        &count_limit,
                        &byte_cap,
                    ],
                )
                .await
            }
            (Some(until), None, 0) => {
                query_cached(
                    &client,
                    REINDEX_WINDOW_INITIAL_SQL,
                    &[&tenant_id, &resource_type, &since, &until, &count_limit],
                )
                .await
            }
            (Some(until), Some((ts, id)), 0) => {
                query_cached(
                    &client,
                    REINDEX_WINDOW_CONTINUATION_SQL,
                    &[
                        &tenant_id,
                        &resource_type,
                        ts,
                        &id.as_str(),
                        &since,
                        &until,
                        &count_limit,
                    ],
                )
                .await
            }
            (Some(until), None, _) => {
                let sql = if self.reindex_stored_bytes_cap {
                    REINDEX_WINDOW_CAPPED_INITIAL_STORED_SQL
                } else {
                    REINDEX_WINDOW_CAPPED_INITIAL_SQL
                };
                query_cached(
                    &client,
                    sql,
                    &[
                        &tenant_id,
                        &resource_type,
                        &since,
                        &until,
                        &lookahead,
                        &count_limit,
                        &byte_cap,
                    ],
                )
                .await
            }
            (Some(until), Some((ts, id)), _) => {
                let sql = if self.reindex_stored_bytes_cap {
                    REINDEX_WINDOW_CAPPED_CONTINUATION_STORED_SQL
                } else {
                    REINDEX_WINDOW_CAPPED_CONTINUATION_SQL
                };
                query_cached(
                    &client,
                    sql,
                    &[
                        &tenant_id,
                        &resource_type,
                        ts,
                        &id.as_str(),
                        &since,
                        &until,
                        &lookahead,
                        &count_limit,
                        &byte_cap,
                    ],
                )
                .await
            }
        }
        .map_err(|e| internal_error(format!("Failed to fetch resources page: {}", e)))?;

        let has_more = if max_bytes == 0 {
            rows.len() == limit as usize
        } else {
            rows.first().is_some_and(|row| row.get::<_, bool>(6))
        };
        let resources: Vec<StoredResource> = rows
            .iter()
            .map(|row| decode_reindex_page_row(row, tenant, resource_type))
            .collect();
        let next_cursor = if has_more {
            resources
                .last()
                .map(|r| format!("{}|{}", r.last_modified().to_rfc3339(), r.id()))
        } else {
            None
        };
        Ok(ResourcePage {
            resources,
            next_cursor,
            skipped: Vec::new(),
        })
    }
}

/// A time-scoped view of a [`PostgresBackend`] (#945 L3): its count, its
/// estimate and its pages read only rows whose `last_updated` falls in
/// `[since, until)` (or `[since, +inf)` when `until` is `None`), in the
/// unranged walk's own `(last_updated, id)` order with its own cursor.
struct SincePostgresReindexSource {
    backend: Arc<PostgresBackend>,
    since: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
}

#[async_trait]
impl ReindexSource for SincePostgresReindexSource {
    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        self.backend.list_resource_types(tenant).await
    }

    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        self.backend
            .count_reindex_since(tenant, resource_type, self.since, self.until)
            .await
    }

    async fn estimate_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<Option<u64>> {
        self.backend
            .estimate_reindex_since(tenant, resource_type, self.since)
            .await
    }

    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage> {
        self.fetch_resources_page_capped(tenant, resource_type, cursor, limit, 0)
            .await
    }

    async fn fetch_resources_page_capped(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ResourcePage> {
        self.backend
            .fetch_reindex_since_page(
                tenant,
                resource_type,
                cursor,
                limit,
                max_bytes,
                self.since,
                self.until,
            )
            .await
    }

    /// Prefetches as the unranged source does, but only in an operation that
    /// opted into `HFS_REINDEX_TIME_SCOPED_PARALLEL`: this view's
    /// `may_prefetch_page` stays at the trait's `false`, so without the opt-in
    /// its pages are fetched one after another, as they always were.
    fn may_prefetch_time_scoped_page(&self, cursor: &str) -> bool {
        self.backend.may_prefetch_page(cursor)
    }

    async fn covers_all_since(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> StorageResult<Option<bool>> {
        if self.until.is_some() {
            return Ok(None);
        }
        self.backend
            .covers_all_reindex_since(tenant, resource_type, since)
            .await
            .map(Some)
    }

    async fn covers_all_store_since(
        &self,
        tenant: &TenantContext,
        resource_types: &[String],
        since: DateTime<Utc>,
    ) -> StorageResult<Option<bool>> {
        if self.until.is_some() {
            return Ok(None);
        }
        self.backend
            .covers_all_store_reindex_since(tenant, resource_types, since)
            .await
            .map(Some)
    }

    /// Partitions `[since, +inf)` into up to `streams` disjoint half-open
    /// timestamp windows `[since, b_0), [b_0, b_1), ..., [b_k, +inf)` on
    /// `idx_resources_search`, keeping sequential `last_updated` heap locality
    /// instead of scattering reads across random UUID `id` ranges.
    ///
    /// A slice of fewer than `streams * min_per_stream` rows is not split.
    /// A larger one is cut evenly in time across the span
    /// [`Self::split_span`] finds. When every row of the slice shares one
    /// microsecond there is no time to cut, and the type is split by id
    /// range instead ([`Self::id_range_partitions`]).
    async fn stream_partitions(
        self: Arc<Self>,
        tenant: &TenantContext,
        resource_type: &str,
        streams: usize,
        min_per_stream: u64,
    ) -> StorageResult<Vec<Arc<dyn ReindexSource>>> {
        if streams < 2 || self.until.is_some() {
            return Ok(Vec::new());
        }
        // The row that makes the slice large enough to split. Its timestamp
        // is also where the dense part of the slice starts.
        let threshold = (streams as u64).saturating_mul(min_per_stream).max(1);
        let Some(dense_start) = self
            .timestamp_at(tenant, resource_type, threshold.saturating_sub(1), false)
            .await?
        else {
            return Ok(Vec::new());
        };
        let Some((lo, hi)) = self
            .split_span(tenant, resource_type, dense_start, min_per_stream)
            .await?
        else {
            return self
                .id_range_partitions(tenant, resource_type, streams, min_per_stream)
                .await;
        };

        let boundaries =
            crate::search::reindex_split::time_window_boundaries(self.since, lo, hi, streams);
        if boundaries.is_empty() {
            return Ok(Vec::new());
        }
        let mut partitions: Vec<Arc<dyn ReindexSource>> = Vec::with_capacity(boundaries.len() + 1);
        let mut lower = self.since;
        for upper in boundaries {
            partitions.push(self.window(lower, Some(upper)));
            lower = upper;
        }
        partitions.push(self.window(lower, None));
        Ok(partitions)
    }

    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        self.backend
            .fetch_resources_by_ids(tenant, resource_type, ids)
            .await
    }

    async fn refresh_planner_statistics(&self, force: bool) {
        self.backend.refresh_planner_statistics(force).await;
    }
}

impl SincePostgresReindexSource {
    /// This view's backend narrowed to `[since, until)` instead.
    fn window(&self, since: DateTime<Utc>, until: Option<DateTime<Utc>>) -> Arc<dyn ReindexSource> {
        Arc::new(Self {
            backend: self.backend.clone(),
            since,
            until,
        })
    }

    /// The `last_updated` of the row `offset` places from the start of this
    /// view's slice, or from its end when `descending`. `None` when the slice
    /// has no such row.
    async fn timestamp_at(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        offset: u64,
        descending: bool,
    ) -> StorageResult<Option<DateTime<Utc>>> {
        self.backend
            .probe_reindex_since_timestamp(tenant, resource_type, self.since, offset, descending)
            .await
    }

    /// The span of time [`ReindexSource::stream_partitions`] cuts into even
    /// windows. It runs from `dense_start`, the timestamp of the slice's
    /// `streams * min_per_stream`-th row, to the timestamp `min_per_stream`
    /// rows before the slice's end. Leaving the two ends out keeps a few
    /// early or late rows (an earlier manifest inside the `since` margin,
    /// say) from stretching the span until most windows are empty; the first
    /// and last windows are open-ended, so those rows are still read.
    ///
    /// When that span is empty, the slice's first and last timestamps are
    /// used. `None` when those are equal too: every row shares one
    /// microsecond.
    async fn split_span(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        dense_start: DateTime<Utc>,
        min_per_stream: u64,
    ) -> StorageResult<Option<(DateTime<Utc>, DateTime<Utc>)>> {
        let dense_end = self
            .timestamp_at(
                tenant,
                resource_type,
                min_per_stream.saturating_sub(1),
                true,
            )
            .await?;
        if let Some(dense_end) = dense_end
            && dense_end > dense_start
        {
            return Ok(Some((dense_start, dense_end)));
        }
        let first = self.timestamp_at(tenant, resource_type, 0, false).await?;
        let last = self.timestamp_at(tenant, resource_type, 0, true).await?;
        Ok(match (first, last) {
            (Some(first), Some(last)) if last > first => Some((first, last)),
            _ => None,
        })
    }

    /// The type split by id range, for a slice with no span of time to cut.
    /// Id-range views have no time floor, so they stand in for this view
    /// only when its slice is the whole type. Empty otherwise, and when the
    /// type offers no split points.
    async fn id_range_partitions(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        streams: usize,
        min_per_stream: u64,
    ) -> StorageResult<Vec<Arc<dyn ReindexSource>>> {
        if !self
            .backend
            .covers_all_reindex_since(tenant, resource_type, self.since)
            .await?
        {
            return Ok(Vec::new());
        }
        let boundaries = self
            .backend
            .id_range_boundaries(tenant, resource_type, streams, min_per_stream)
            .await?;
        crate::search::reindex::id_ranges_from_boundaries(boundaries, streams)
            .into_iter()
            .map(|range| self.backend.clone().with_id_range(range))
            .collect()
    }
}

/// An id-range view of a [`PostgresBackend`] (#1767): its count and pages
/// read only ids in `range`, walking `idx_resources_reindex_id` rather than
/// the unranged `(last_updated, id)` order. Its cursor is the last id read.
struct RangedPostgresReindexSource {
    backend: Arc<PostgresBackend>,
    range: ReindexIdRange,
}

#[async_trait]
impl ReindexSource for RangedPostgresReindexSource {
    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        self.backend.list_resource_types(tenant).await
    }

    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        self.backend
            .count_reindex_range(tenant, resource_type, &self.range)
            .await
    }

    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage> {
        self.fetch_resources_page_capped(tenant, resource_type, cursor, limit, 0)
            .await
    }

    async fn fetch_resources_page_capped(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ResourcePage> {
        self.backend
            .fetch_reindex_id_range_page(
                tenant,
                resource_type,
                cursor,
                limit,
                max_bytes,
                &self.range,
            )
            .await
    }

    /// As the unranged source: the id-order page reads only `resources`.
    fn may_prefetch_page(&self, cursor: &str) -> bool {
        self.backend.may_prefetch_page(cursor)
    }

    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        let in_range: Vec<String> = ids
            .iter()
            .filter(|id| self.range.contains(id))
            .cloned()
            .collect();
        self.backend
            .fetch_resources_by_ids(tenant, resource_type, &in_range)
            .await
    }
}

// ============================================================================
// Reindex page preparation — the database-free half of a page write, spread
// across a process-wide pool when a page is worth it (#1142).
//
// `write_search_entries_page` used to extract, marshal and shape every
// resource of a page on the thread that was about to run the page's SQL. That
// preparation is pure CPU — FHIRPath evaluation over whole documents,
// contained-resource flattening, row building — and it is independent per
// resource, so it is the one part of a page write that can leave the writer's
// critical path without moving a statement, a transaction boundary or an
// error.
//
// Nothing here touches the database. The connection is acquired, and the
// transaction opened, only after preparation has returned and its admission
// permit has been dropped; the pool never holds a `deadpool` client, and a
// page never waits for the pool — an unusable pool only means the page is
// prepared on the calling thread, exactly as it was before.
// ============================================================================

/// Pages shorter than this are prepared on the calling thread.
///
/// Preparation is per-resource FHIRPath extraction, which is microseconds of
/// work for a resource, so below this size the pool's hand-off costs more than
/// it saves. The reindex driver's default page is 100 resources, and the
/// deferred ingest path reindexes in pages of 1000, so every ordinary page is
/// well past this threshold.
const REINDEX_PREPARE_MIN_PAGE: usize = 16;

/// Width of the static prepare pool: one core is left to the thread that runs
/// the page's SQL and to everything else the process is serving, clamped to
/// four because a reindex competes with live traffic for the same machine.
/// A one-core machine ends at `1`, which [`ReindexPrepareEnv::plan`] reads as
/// "no parallelism to win" and prepares inline.
fn reindex_prepare_width() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).clamp(1, 4))
        .unwrap_or(1)
}

/// The pool a page's preparation runs on, built once per process.
///
/// A failure to build is remembered exactly like a success: the page path
/// falls back to the calling thread, and the one warning
/// [`init_reindex_prepare_pool`] emits is the only trace it leaves — however
/// many pages take that fallback afterwards.
fn reindex_prepare_pool() -> &'static Result<rayon::ThreadPool, String> {
    static POOL: OnceLock<Result<rayon::ThreadPool, String>> = OnceLock::new();
    POOL.get_or_init(|| {
        init_reindex_prepare_pool(
            || {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(reindex_prepare_width())
                    .thread_name(|index| format!("hfs-pg-reindex-{index}"))
                    .build()
            },
            |message| tracing::warn!("{message}"),
        )
    })
}

/// Turns a pool construction result into what [`reindex_prepare_pool`]'s
/// `OnceLock` remembers.
///
/// `notify_failure` runs only for a failure, and only the `OnceLock`'s one
/// initializer call can reach it, so a failed build warns exactly once per
/// process. Split from the build itself so a test can inject a failing build
/// without touching — or exhausting — the process-global pool.
fn init_reindex_prepare_pool<E: std::fmt::Display>(
    build: impl FnOnce() -> Result<rayon::ThreadPool, E>,
    notify_failure: impl FnOnce(&str),
) -> Result<rayon::ThreadPool, String> {
    match build() {
        Ok(pool) => Ok(pool),
        Err(error) => {
            let message = format!(
                "Failed to build the PostgreSQL reindex prepare pool; reindex pages will be \
                 prepared on the calling thread: {error}"
            );
            notify_failure(&message);
            Err(message)
        }
    }
}

/// The one permit that admits a page to the static pool, process-global.
///
/// The pool is shared by every reindex page in the process, and an admitted
/// page occupies it for its whole preparation. Without this, a second page —
/// another job, or this backend used from somewhere else — would queue its
/// work behind the first and pay that page's latency. Admission is
/// deliberately nonblocking: preparing on the calling thread is always
/// correct, so a busy pool is a reason to fall back, never a reason to wait.
fn reindex_prepare_gate() -> &'static Semaphore {
    static GATE: OnceLock<Semaphore> = OnceLock::new();
    GATE.get_or_init(|| Semaphore::new(1))
}

/// Whether this thread may block on the pool: `block_in_place` is legal only
/// inside a multi-thread Tokio runtime. It panics on a current-thread runtime
/// (there is no other worker to hand the reactor to) and outside a runtime
/// altogether, so both take the sequential path.
fn tokio_multi_thread_runtime() -> bool {
    tokio::runtime::Handle::try_current().is_ok_and(|handle| {
        matches!(
            handle.runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread
        )
    })
}

/// Why a page's preparation stayed on the calling thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReindexPrepareFallback {
    /// Fewer than [`REINDEX_PREPARE_MIN_PAGE`] resources.
    SmallPage,
    /// The caller is not inside a multi-thread Tokio runtime, so
    /// `block_in_place` is not legal.
    NotMultiThreadRuntime,
    /// The static pool failed to build (see [`reindex_prepare_pool`]).
    PoolUnavailable,
    /// The pool has a single worker: handing the work over cannot overlap it
    /// with anything.
    SingleWorker,
    /// Another page holds the process-global admission permit.
    GateBusy,
}

impl ReindexPrepareFallback {
    /// Stable name for the `hfs_perf` marker.
    fn label(self) -> &'static str {
        match self {
            ReindexPrepareFallback::SmallPage => "small_page",
            ReindexPrepareFallback::NotMultiThreadRuntime => "not_multi_thread_runtime",
            ReindexPrepareFallback::PoolUnavailable => "pool_unavailable",
            ReindexPrepareFallback::SingleWorker => "single_worker",
            ReindexPrepareFallback::GateBusy => "gate_busy",
        }
    }
}

/// What a page's preparation will do, decided before any permit is claimed.
enum ReindexPreparePlan<'a> {
    /// The pool is usable for this page.
    Parallel {
        pool: &'a rayon::ThreadPool,
        workers: usize,
    },
    /// Prepare on the calling thread.
    Sequential(ReindexPrepareFallback),
}

/// How one page's database-free preparation actually ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReindexPrepareMode {
    /// Spread across `workers` pool threads.
    Parallel { workers: usize },
    /// On the calling thread, for the stated reason.
    Sequential(ReindexPrepareFallback),
}

impl ReindexPrepareMode {
    /// Stable name for the `hfs_perf` marker.
    fn label(self) -> &'static str {
        match self {
            ReindexPrepareMode::Parallel { .. } => "parallel",
            ReindexPrepareMode::Sequential(_) => "sequential",
        }
    }

    /// The fallback reason, for the marker; `None` when the pool ran.
    fn fallback(self) -> Option<ReindexPrepareFallback> {
        match self {
            ReindexPrepareMode::Parallel { .. } => None,
            ReindexPrepareMode::Sequential(reason) => Some(reason),
        }
    }

    /// Pool threads the page was spread across (`1` when it was not).
    fn workers(self) -> usize {
        match self {
            ReindexPrepareMode::Parallel { workers } => workers,
            ReindexPrepareMode::Sequential(_) => 1,
        }
    }
}

/// The pool, admission gate and runtime facts one page's preparation is
/// decided from.
///
/// Production fills this from the process statics
/// ([`ReindexPrepareEnv::process`]); a test constructs it with a private pool
/// and a private gate, which is what makes admission, fallback and worker
/// counts deterministic on any machine.
struct ReindexPrepareEnv<'a> {
    /// The pool to use, or the remembered reason it could not be built.
    pool: &'a Result<rayon::ThreadPool, String>,
    /// The admission permit's semaphore.
    gate: &'a Semaphore,
    /// Whether the calling thread is inside a multi-thread Tokio runtime.
    multi_thread_runtime: bool,
}

impl<'a> ReindexPrepareEnv<'a> {
    /// The process-wide environment: the static pool, the static gate, and the
    /// runtime flavor of the thread that is asking.
    fn process() -> Self {
        Self {
            pool: reindex_prepare_pool(),
            gate: reindex_prepare_gate(),
            multi_thread_runtime: tokio_multi_thread_runtime(),
        }
    }

    /// Decides how a page of `len` items will be prepared, without claiming
    /// anything.
    ///
    /// Everything that can rule the pool out — page size, runtime flavor, pool
    /// existence and width — is checked before [`Self::admit`], so an
    /// ineligible page never touches the process-global permit.
    fn plan(&self, len: usize) -> ReindexPreparePlan<'_> {
        if len < REINDEX_PREPARE_MIN_PAGE {
            return ReindexPreparePlan::Sequential(ReindexPrepareFallback::SmallPage);
        }
        if !self.multi_thread_runtime {
            return ReindexPreparePlan::Sequential(ReindexPrepareFallback::NotMultiThreadRuntime);
        }
        let pool = match self.pool {
            Ok(pool) => pool,
            Err(_) => {
                return ReindexPreparePlan::Sequential(ReindexPrepareFallback::PoolUnavailable);
            }
        };
        let workers = pool.current_num_threads();
        if workers < 2 {
            return ReindexPreparePlan::Sequential(ReindexPrepareFallback::SingleWorker);
        }
        ReindexPreparePlan::Parallel { pool, workers }
    }

    /// Nonblocking admission: claims the process-global permit, or reports
    /// `GateBusy` immediately.
    fn admit(&self) -> Result<tokio::sync::SemaphorePermit<'a>, ReindexPrepareFallback> {
        self.gate
            .try_acquire()
            .map_err(|_| ReindexPrepareFallback::GateBusy)
    }
}

/// Prepares `len` items with `prepare`, spreading them across `env`'s pool
/// when the page is eligible and the admission permit is free, and returns the
/// results in input order together with the mode that ran.
///
/// Order is part of the contract: every downstream vector of a page write is
/// zipped against the caller's `resources` slice, so a pooled and an inline
/// preparation must produce the same sequence. Rayon's indexed `collect`
/// preserves it.
///
/// The permit lives exactly as long as this call: it is claimed after the
/// decision, held across the parallel preparation, and released before the
/// caller runs a single statement.
fn prepare_reindex_items<T, F>(
    env: &ReindexPrepareEnv<'_>,
    len: usize,
    prepare: F,
) -> (ReindexPrepareMode, Vec<T>)
where
    F: Fn(usize) -> T + Sync,
    T: Send,
{
    use rayon::prelude::*;

    let sequential = |reason: ReindexPrepareFallback| {
        let results: Vec<T> = (0..len).map(&prepare).collect();
        (ReindexPrepareMode::Sequential(reason), results)
    };

    match env.plan(len) {
        ReindexPreparePlan::Sequential(reason) => sequential(reason),
        ReindexPreparePlan::Parallel { pool, workers } => {
            debug_assert!(workers >= 2, "a one-worker pool is a sequential plan");
            match env.admit() {
                Err(reason) => sequential(reason),
                Ok(permit) => {
                    // `plan` established that the runtime is multi-thread, so
                    // `block_in_place` is legal here: it hands this worker's
                    // other work to the runtime for the duration instead of
                    // stalling the worker inside the pool wait below.
                    let results = tokio::task::block_in_place(|| {
                        pool.install(|| (0..len).into_par_iter().map(&prepare).collect::<Vec<T>>())
                    });
                    drop(permit);
                    (ReindexPrepareMode::Parallel { workers }, results)
                }
            }
        }
    }
}

/// Records which preparation path this process took.
///
/// At most one marker per process, and only for a page at or above the
/// parallelism threshold — the first page whose decision says anything about
/// the pool — so a profiling run learns whether the parallel path engaged (and
/// if not, why) without a line per page. [`crate::perf::enabled`] is a
/// compile-time `false` without `--cfg perf_phases`, so an ordinary build
/// folds this away, and a profiling build without `HFS_PERF_PHASES` emits
/// nothing either.
fn note_reindex_prepare_mode(page_len: usize, mode: ReindexPrepareMode) {
    if page_len < REINDEX_PREPARE_MIN_PAGE || !crate::perf::enabled() {
        return;
    }
    static NOTED: AtomicBool = AtomicBool::new(false);
    if NOTED.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::info!(
        target: "hfs_perf",
        process_global = true,
        prepare_mode = mode.label(),
        fallback = mode.fallback().map(ReindexPrepareFallback::label),
        workers = mode.workers(),
        "postgres reindex page preparation mode"
    );
}

impl PostgresBackend {
    /// The database-free half of one current-snapshot reindex page item: the
    /// resource's own `search_index` rows followed by its contained resources'
    /// rows, or the extraction error that sends the resource down the written
    /// fallback.
    ///
    /// Unlike the retired per-item preparation, which built a fresh extractor
    /// per item from the cached tenant registry, this takes the authoritative
    /// extractor the caller read from the persisted overlay inside the page's
    /// guarded transaction, so reindex rows reflect the overlay snapshot the
    /// resolved bodies were read under.
    fn prepare_current_reindex_item(
        &self,
        extractor: &SearchParameterExtractor,
        resource: &StoredResource,
    ) -> Result<PreparedReindexItem, StorageError> {
        let resource_type = resource.resource_type();
        let resource_id = resource.id();
        let content = resource.content();
        let (values, incomplete) =
            extractor
                .extract_checked(content, resource_type)
                .map_err(|error| {
                    internal_error(format!("Search parameter extraction failed: {error}"))
                })?;
        let mut rows = PostgresSearchIndexWriter::build_rows(
            resource_type,
            resource_id,
            resource.last_modified(),
            self.index_layout(),
            self.max_composite_rows(),
            values,
        );
        for contained in extractor.extract_contained(content) {
            rows.extend(PostgresSearchIndexWriter::build_contained_rows(
                (resource_type, resource_id),
                (&contained.contained_type, &contained.local_id),
                &contained.values,
            ));
        }
        Ok(PreparedReindexItem { rows, incomplete })
    }

    /// Prepares a whole current-snapshot page without touching the database,
    /// in the page's input order.
    ///
    /// `live` is the mask from the guarded metadata pass: only live resources
    /// are prepared, and deleted or missing slots stay `None` so the caller
    /// can skip them without shifting positions. Full-text preparation is
    /// *not* part of this: the FTS writer runs inside the page's
    /// transaction, where its oversize retry can still roll the page back and
    /// repeat it per resource.
    fn prepare_current_reindex_page(
        &self,
        extractor: &SearchParameterExtractor,
        resources: &[&StoredResource],
        live: &[bool],
    ) -> Vec<Option<Result<PreparedReindexItem, StorageError>>> {
        let _span = crate::perf::span(crate::perf::Phase::ReindexExtract);
        let (mode, prepared) =
            prepare_reindex_items(&ReindexPrepareEnv::process(), resources.len(), |index| {
                live[index].then(|| self.prepare_current_reindex_item(extractor, resources[index]))
            });
        note_reindex_prepare_mode(resources.len(), mode);
        prepared
    }
}

struct PreparedReindexItem {
    rows: Vec<IndexRow>,
    incomplete: bool,
}

/// Resources a reindex group extracts at a time on the prepare pool.
const REINDEX_EXTRACT_CHUNK: usize = 16;

/// Index rows one reindex group transaction writes before the group is cut.
///
/// A group is 128 resources, which at the corpus's 16-24 rows per resource is
/// 2-3k rows and never reaches this. The cap is for the types that do not
/// look like that: a Synthea `Provenance` carries ~1,400 `target` rows, so
/// 128 of them are ~180k rows in one transaction. Reaching the cap used to
/// roll the group back — after extracting all of it — and replay it one
/// resource per transaction, each with its own locks, current-row read,
/// registry read and second extraction; now the group is *cut* at the
/// resource where the rows stop fitting, the resources before the cut are
/// written as planned, and the rest continue as a group of their own
/// (`write_reindex_group`), extracted once. The check runs at
/// [`REINDEX_EXTRACT_CHUNK`] boundaries, so a transaction may exceed the cap
/// by up to one chunk's rows. A single resource whose rows alone exceed it
/// still takes the exclusive lane on its own. Sized so that a cut group of
/// Provenance-shaped resources is ~11 resources per transaction, at ~16 MB
/// of marshalled rows; the insert itself is chunked at
/// `MULTI_BATCH_ROWS` whatever the group holds.
const REINDEX_GROUP_ROW_CAP: usize = 16_384;

impl PostgresBackend {
    async fn write_reindex_group(
        &self,
        tenant: &TenantContext,
        resources: &[&StoredResource],
        allow_replay: bool,
        exclusive_lane: bool,
        existing_permit: Option<Arc<ReindexAdmission>>,
    ) -> Vec<StorageResult<usize>> {
        if resources.is_empty() {
            return Vec::new();
        }
        let _page_span = crate::perf::span(crate::perf::Phase::ReindexPage);

        let permit = if let Some(existing) = existing_permit {
            if !existing.is_active() {
                let acquired = match self.reindex_admission.clone().acquire_owned().await {
                    Ok(acquired) => acquired,
                    Err(error) => {
                        return resources
                            .iter()
                            .map(|_| {
                                Err(internal_error(format!("Reindex admission closed: {error}")))
                            })
                            .collect();
                    }
                };
                existing.install(acquired);
            }
            existing
        } else {
            let admission = if exclusive_lane {
                self.reindex_admission
                    .clone()
                    .acquire_many_owned(self.reindex_width as u32)
                    .await
            } else {
                self.reindex_admission.clone().acquire_owned().await
            };
            match admission {
                Ok(acquired) => ReindexAdmission::new(acquired),
                Err(error) => {
                    return resources
                        .iter()
                        .map(|_| Err(internal_error(format!("Reindex admission closed: {error}"))))
                        .collect();
                }
            }
        };
        let tenant_id = tenant.tenant_id().as_str();

        let connection_span = crate::perf::span(crate::perf::Phase::ReindexConnection);
        let connection = self.get_client().await;
        drop(connection_span);
        let raw_client = match connection {
            Ok(client) => client,
            Err(error) => {
                if !allow_replay {
                    return vec![Err(error)];
                }
                tracing::warn!(
                    "Failed to acquire a connection for batched PostgreSQL reindex; retrying the page per resource: {error}"
                );
                return self
                    .write_reindex_group_individually(tenant, resources, Some(permit))
                    .await;
            }
        };
        let mut client = GuardedClient::new(
            raw_client,
            self.cleanup_tracker.clone(),
            Some(permit.clone()),
        );

        let transaction_result = client.transaction().await;
        if let Err(error) = &transaction_result {
            let error = error.to_string();
            drop(transaction_result);
            drop(client);
            self.cleanup_tracker.wait().await;
            if !allow_replay {
                return vec![Err(internal_error(format!(
                    "Failed to begin reindex replacement: {error}"
                )))];
            }
            tracing::warn!(
                "Failed to begin batched PostgreSQL reindex; retrying the page per resource: {error}"
            );
            return self
                .write_reindex_group_individually(tenant, resources, Some(permit))
                .await;
        }
        let transaction = transaction_result.expect("transaction error handled above");
        let guarded = async {
            let locks_span = crate::perf::span(crate::perf::Phase::ReindexLocks);
            acquire_shared_write_locks(
                &transaction,
                tenant_id,
                &resources
                    .iter()
                    .map(|resource| (resource.resource_type(), resource.id()))
                    .collect::<Vec<_>>(),
            )
            .await?;
            drop(locks_span);
            #[cfg(test)]
            if let Some(hook) = &self.reindex_test_hook {
                if allow_replay && hook.tenant_id == tenant_id {
                    hook.entered.fetch_add(1, Ordering::SeqCst);
                    hook.barrier.wait().await;
                    if resources[0].id() == hook.panic_first_id {
                        panic!("injected reindex group panic");
                    }
                }
            }
            #[cfg(test)]
            if let (Some(entered), Some(pause)) =
                (&self.reindex_test_entered, &self.reindex_test_pause)
            {
                entered.notify_one();
                pause.notified().await;
            }
            let current_span = crate::perf::span(crate::perf::Phase::ReindexCurrent);
            let current = self
                .current_reindex_resources(&transaction, tenant, resources, exclusive_lane)
                .await?;
            drop(current_span);
            let Some((reread, live)) = current else {
                return Ok::<_, StorageError>(None);
            };
            let registry_span = crate::perf::span(crate::perf::Phase::ReindexRegistry);
            let extractor = self
                .authoritative_extractor(&transaction, tenant_id)
                .await?;
            drop(registry_span);
            Ok::<_, StorageError>(Some((reread, live, extractor)))
        }
        .await;
        let (reread, live, extractor) = match guarded {
            Ok(Some(guarded)) => guarded,
            Ok(None) => {
                let rolled_back = transaction.rollback().await.is_ok();
                if rolled_back {
                    client.mark_settled();
                }
                drop(client);
                self.cleanup_tracker.wait().await;
                permit.release();
                if resources.len() == 1 {
                    return Box::pin(
                        self.write_reindex_group(tenant, resources, false, true, None),
                    )
                    .await;
                }
                return self
                    .write_reindex_group_individually(tenant, resources, Some(permit))
                    .await;
            }
            Err(error) => {
                let rolled_back = transaction.rollback().await.is_ok();
                if rolled_back {
                    client.mark_settled();
                }
                drop(client);
                self.cleanup_tracker.wait().await;
                if !allow_replay {
                    return vec![Err(error)];
                }
                tracing::warn!(
                    "Failed to prepare guarded reindex group; replaying individually: {error}"
                );
                return self
                    .write_reindex_group_individually(tenant, resources, Some(permit))
                    .await;
            }
        };
        let supplied_resources = resources;
        // The body each resource is indexed from: the stored row, which is
        // the supplied copy unless `current_reindex_resources` re-read it.
        let resources: Vec<&StoredResource> = reread
            .iter()
            .zip(supplied_resources)
            .map(|(current, supplied)| current.as_ref().unwrap_or(supplied))
            .collect();
        let mut rows_by_resource: Vec<Vec<IndexRow>> = Vec::with_capacity(resources.len());
        let mut extraction_errors: Vec<Option<StorageError>> = Vec::with_capacity(resources.len());
        let mut extraction_incomplete: Vec<bool> = Vec::with_capacity(resources.len());
        let mut retained_rows = 0usize;
        // Where this transaction's share of the group ends (see
        // `REINDEX_GROUP_ROW_CAP`): every resource when the rows fit, the
        // index of the first resource that does not otherwise.
        let mut head_len = resources.len();
        'chunks: for (resource_chunk, live_chunk) in resources
            .chunks(REINDEX_EXTRACT_CHUNK)
            .zip(live.chunks(REINDEX_EXTRACT_CHUNK))
        {
            for prepared in
                self.prepare_current_reindex_page(&extractor, resource_chunk, live_chunk)
            {
                match prepared {
                    None => {
                        rows_by_resource.push(Vec::new());
                        extraction_errors.push(None);
                        extraction_incomplete.push(false);
                    }
                    Some(Ok(PreparedReindexItem { rows, incomplete })) => {
                        if !exclusive_lane && rows.len() > REINDEX_GROUP_ROW_CAP {
                            // Oversized on its own: it is rebuilt alone in the
                            // exclusive lane, after everything before it.
                            head_len = rows_by_resource.len();
                            break 'chunks;
                        }
                        retained_rows += rows.len();
                        rows_by_resource.push(rows);
                        extraction_errors.push(None);
                        extraction_incomplete.push(incomplete);
                    }
                    Some(Err(error)) => {
                        rows_by_resource.push(Vec::new());
                        extraction_errors.push(Some(error));
                        extraction_incomplete.push(true);
                    }
                }
            }
            if !exclusive_lane
                && retained_rows >= REINDEX_GROUP_ROW_CAP
                && rows_by_resource.len() < resources.len()
            {
                // The cap is reached at a chunk boundary: write what is
                // extracted, and the rest of the group follows in a
                // transaction of its own, extracted once.
                head_len = rows_by_resource.len();
                break;
            }
        }
        if head_len == 0 {
            // The first resource alone exceeds the cap. As before, it is
            // rebuilt on its own in the exclusive lane (the one-resource
            // group below releases the ordinary permit and asks for the
            // lane); the rest of the group then follows as a group.
            drop(rows_by_resource);
            drop(extraction_errors);
            drop(reread);
            let rolled_back = transaction.rollback().await.is_ok();
            if rolled_back {
                client.mark_settled();
            }
            drop(client);
            self.cleanup_tracker.wait().await;
            if supplied_resources.len() == 1 {
                permit.release();
                return Box::pin(self.write_reindex_group(
                    tenant,
                    supplied_resources,
                    false,
                    true,
                    None,
                ))
                .await;
            }
            let mut results = self
                .write_reindex_group_individually(
                    tenant,
                    &supplied_resources[..1],
                    Some(permit.clone()),
                )
                .await;
            results.extend(
                Box::pin(self.write_reindex_group(
                    tenant,
                    &supplied_resources[1..],
                    allow_replay,
                    false,
                    Some(permit),
                ))
                .await,
            );
            return results;
        }
        rows_by_resource.truncate(head_len);
        extraction_errors.truncate(head_len);
        extraction_incomplete.truncate(head_len);
        let head_supplied = &supplied_resources[..head_len];
        let resources = &resources[..head_len];
        let live = &live[..head_len];
        let resource_types: Vec<&str> = resources
            .iter()
            .map(|resource| resource.resource_type())
            .collect();
        let resource_ids: Vec<&str> = resources.iter().map(|resource| resource.id()).collect();

        let batch_result: StorageResult<()> = async {
            let search_delete_span = crate::perf::span(crate::perf::Phase::ReindexSearchDelete);
            let deleted = execute_cached(
                &transaction,
                "DELETE FROM search_index
                 WHERE tenant_id = $1
                   AND (resource_type, resource_id) IN (
                       SELECT * FROM unnest($2::text[], $3::text[])
                   )",
                &[&tenant_id, &resource_types, &resource_ids],
            )
            .await;
            drop(search_delete_span);
            deleted.map_err(|e| {
                let message = format!("Failed to delete search index page: {e}");
                internal_postgres_error(message, e)
            })?;

            // Every resource whose extraction succeeded reaches
            // `index_reindex_fts_groups` later in this same transaction, and
            // that call decides each row's fate from the content: non-empty
            // content keeps the row and replaces its stored vectors in place
            // through the `idx_fts_lookup` upsert, which withholds the write
            // when they are already equal; empty content deletes the row. Neither
            // branch needs the row gone first, so those pairs are left alone
            // until their own write lands. A resource whose extraction failed
            // gets no later call at all, and nothing else would remove its row,
            // so those pairs are the only ones that have to be deleted here.
            // Derive them together, and skip the statement entirely when the
            // page has no failures.
            let failed_pairs: Vec<(&str, &str)> = resources
                .iter()
                .zip(&extraction_errors)
                .zip(live)
                .filter(|((_, error), live)| error.is_some() || !**live)
                .map(|((resource, _), _)| (resource.resource_type(), resource.id()))
                .collect();

            if !failed_pairs.is_empty() {
                let failed_types: Vec<&str> = failed_pairs
                    .iter()
                    .map(|(resource_type, _)| *resource_type)
                    .collect();
                let failed_ids: Vec<&str> = failed_pairs
                    .iter()
                    .map(|(_, resource_id)| *resource_id)
                    .collect();
                let fts_delete_span = crate::perf::span(crate::perf::Phase::ReindexFtsDelete);
                let deleted = execute_cached(
                    &transaction,
                    "DELETE FROM resource_fts
                     WHERE tenant_id = $1
                       AND (resource_type, resource_id) IN (
                           SELECT * FROM unnest($2::text[], $3::text[])
                       )",
                    &[&tenant_id, &failed_types, &failed_ids],
                )
                .await;
                drop(fts_delete_span);
                deleted.map_err(|e| {
                    let message = format!("Failed to delete FTS index page: {e}");
                    internal_postgres_error(message, e)
                })?;
            }

            let valid_batches: Vec<(&str, &str, &[IndexRow])> = resources
                .iter()
                .zip(&rows_by_resource)
                .zip(&extraction_errors)
                .zip(live)
                .filter_map(|(((resource, rows), error), live)| {
                    (error.is_none() && *live).then_some((
                        resource.resource_type(),
                        resource.id(),
                        rows.as_slice(),
                    ))
                })
                .collect();
            let search_insert_span = crate::perf::span(crate::perf::Phase::ReindexSearchInsert);
            let inserted = PostgresSearchIndexWriter::insert_rows_multi(
                &transaction,
                tenant_id,
                &valid_batches,
            )
            .await;
            drop(search_insert_span);
            inserted?;
            crate::perf::add_rows(
                crate::perf::Phase::ReindexSearchInsert,
                valid_batches
                    .iter()
                    .map(|(_, _, rows)| rows.len() as u64)
                    .sum(),
            );

            let fts_span = crate::perf::span(crate::perf::Phase::ReindexFts);
            // Resources are unique in a resolved page, as required by the
            // grouped upsert's ON CONFLICT. Search-index writes above each
            // group savepoint survive a group rollback. A non-size FTS failure
            // still abandons this transaction for the whole-page individual path.
            let fts_batch: Vec<&StoredResource> = resources
                .iter()
                .zip(&extraction_errors)
                .zip(live)
                .filter(|((_, error), live)| error.is_none() && **live)
                .map(|((resource, _), _)| *resource)
                .collect();
            self.index_reindex_fts_groups(&transaction, tenant_id, &fts_batch)
                .await?;
            drop(fts_span);
            let mut dirty_types: Vec<&str> = Vec::new();
            for ((resource, incomplete), is_live) in
                resources.iter().zip(&extraction_incomplete).zip(live)
            {
                if *is_live && *incomplete {
                    let rt = resource.resource_type();
                    if !dirty_types.contains(&rt) {
                        dirty_types.push(rt);
                    }
                }
            }
            for rt in dirty_types {
                mark_search_index_dirty_pg(&transaction, tenant_id, rt, None).await?;
            }
            Ok(())
        }
        .await;

        let head_results: Vec<StorageResult<usize>> = 'head: {
            if let Err(error) = batch_result {
                // Dropping the managed transaction schedules a rollback. Drop the
                // pooled client too, so a one-connection pool can service the
                // per-resource fallback. Protocol ordering makes the rollback run
                // before the next borrower can issue a query.
                tracing::warn!(
                    "Batched PostgreSQL reindex failed; retrying the page per resource: {error}"
                );
                let rolled_back = transaction.rollback().await.is_ok();
                if rolled_back {
                    client.mark_settled();
                }
                drop(client);
                self.cleanup_tracker.wait().await;
                if !allow_replay {
                    break 'head vec![Err(error)];
                }
                break 'head self
                    .write_reindex_group_individually(tenant, head_supplied, Some(permit.clone()))
                    .await;
            }

            let commit_span = crate::perf::span(crate::perf::Phase::ReindexCommit);
            let committed = transaction.commit().await;
            drop(commit_span);
            if committed.is_ok() {
                client.mark_settled();
            }
            drop(client);
            if committed.is_err() {
                self.cleanup_tracker.wait().await;
            }
            if let Err(error) = committed {
                // Commit consumes the transaction, so its result can be uncertain.
                // The fallback remains idempotent because it deletes every
                // resource's rows before writing them again.
                tracing::warn!(
                    "Failed to commit batched PostgreSQL reindex; retrying the page per resource: {error}"
                );
                if !allow_replay {
                    break 'head vec![Err(internal_error(format!(
                        "Failed to commit reindex replacement: {error}"
                    )))];
                }
                break 'head self
                    .write_reindex_group_individually(tenant, head_supplied, Some(permit.clone()))
                    .await;
            }

            rows_by_resource
                .into_iter()
                .zip(extraction_errors)
                .zip(live)
                .map(|((rows, error), is_live)| match error {
                    Some(error) => Err(error),
                    None => Ok(if *is_live { rows.len() } else { 0 }),
                })
                .collect()
        };
        if head_len == supplied_resources.len() {
            return head_results;
        }
        // The resources past the cut: their own transaction, locks, current
        // rows and extraction, on this group's admission.
        let mut results = head_results;
        results.extend(
            Box::pin(self.write_reindex_group(
                tenant,
                &supplied_resources[head_len..],
                allow_replay,
                false,
                Some(permit),
            ))
            .await,
        );
        results
    }
}

// ============================================================================
// ReindexTarget Implementation — PostgreSQL keeps search entries in its own
// `search_index` table, so it is also a writer and can reindex itself.
// ============================================================================

#[async_trait]
impl ReindexTarget for PostgresBackend {
    async fn delete_search_entries(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource_id: &str,
    ) -> StorageResult<u64> {
        let mut client = self.guarded_client().await?;
        let transaction = client
            .transaction()
            .await
            .or_query_error("Failed to begin index clear")?;
        acquire_shared_write_locks(
            &transaction,
            tenant.tenant_id().as_str(),
            &[(resource_type, resource_id)],
        )
        .await?;
        let deleted = self
            .delete_search_index(
                &transaction,
                tenant.tenant_id().as_str(),
                resource_type,
                resource_id,
            )
            .await;
        match deleted {
            Ok(count) => {
                transaction
                    .commit()
                    .await
                    .or_query_error("Failed to commit index clear")?;
                client.mark_settled();
                Ok(count)
            }
            Err(error) => {
                if transaction.rollback().await.is_ok() {
                    client.mark_settled();
                }
                Err(error)
            }
        }
    }

    /// Lists the ids this index holds entries for: `search_index` (contained
    /// rows are keyed by their container's id) and `resource_fts`. The cursor
    /// is the last id returned, ordered `COLLATE "C"` like the id ranges.
    async fn list_indexed_resource_ids_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<(Vec<String>, Option<String>)> {
        if limit == 0 {
            return Ok((Vec::new(), None));
        }
        let mut client = self.guarded_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let limit = i64::from(limit);
        let rows = client
            .query(
                "SELECT resource_id FROM ( \
                     SELECT resource_id FROM search_index \
                      WHERE tenant_id = $1 AND resource_type = $2 \
                        AND ($3::text IS NULL OR resource_id COLLATE \"C\" > $3::text COLLATE \"C\") \
                     UNION \
                     SELECT resource_id FROM resource_fts \
                      WHERE tenant_id = $1 AND resource_type = $2 \
                        AND ($3::text IS NULL OR resource_id COLLATE \"C\" > $3::text COLLATE \"C\") \
                 ) ids \
                 ORDER BY resource_id COLLATE \"C\" LIMIT $4",
                &[&tenant_id, &resource_type, &cursor, &limit],
            )
            .await
            .or_query_error("Failed to list indexed resource ids")?;
        client.mark_settled();
        let ids: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        let next = if ids.len() as i64 >= limit {
            ids.last().cloned()
        } else {
            None
        };
        Ok((ids, next))
    }

    /// Rebuilds one identity from this backend's current resource row. The
    /// supplied copy is indexed only when its `version_id` and `last_updated`
    /// are the stored row's — the copy this backend's own page fetch hands
    /// the reindex driver — and is otherwise ignored for a re-read of the
    /// row (`current_reindex_resources`); a missing or deleted row clears
    /// stale index entries and returns zero.
    async fn write_search_entries(
        &self,
        tenant: &TenantContext,
        resource: &StoredResource,
    ) -> StorageResult<usize> {
        if resource.tenant_id() != tenant.tenant_id() {
            return Err(internal_error(format!(
                "Reindex resource {}/{} belongs to another tenant",
                resource.resource_type(),
                resource.id()
            )));
        }
        self.write_reindex_group(tenant, &[resource], false, false, None)
            .await
            .into_iter()
            .next()
            .expect("one reindex input has one result")
    }

    /// As many streams as the admission width: every group of every page
    /// still takes one of `reindex_width` permits, so more streams only
    /// keep the permits busy across page boundaries and overlap the fetches.
    /// When search is offloaded this writer is not wired at all; if it were,
    /// it must not cap the one that works.
    fn max_streams(&self) -> usize {
        if self.is_search_offloaded() {
            usize::MAX
        } else {
            self.reindex_width.max(1)
        }
    }

    /// Groups run in their own transactions under per-identity advisory
    /// locks; a foreground writer never waits on a process-wide lock here.
    fn wants_page_yield(&self) -> bool {
        false
    }

    async fn write_search_entries_page(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
    ) -> Vec<StorageResult<usize>> {
        use futures::{FutureExt, StreamExt};
        let mut slots: Vec<Option<StorageResult<usize>>> = std::iter::repeat_with(|| None)
            .take(resources.len())
            .collect();
        let mut unique: Vec<&StoredResource> = Vec::new();
        let mut positions: Vec<Vec<usize>> = Vec::new();
        let mut seen: HashMap<(&str, &str), usize> = HashMap::new();
        for (slot, resource) in resources.iter().enumerate() {
            if resource.tenant_id() != tenant.tenant_id() {
                slots[slot] = Some(Err(internal_error(format!(
                    "Reindex resource {}/{} belongs to another tenant",
                    resource.resource_type(),
                    resource.id()
                ))));
                continue;
            }
            let key = (resource.resource_type(), resource.id());
            if let Some(&index) = seen.get(&key) {
                positions[index].push(slot);
            } else {
                seen.insert(key, unique.len());
                unique.push(resource);
                positions.push(vec![slot]);
            }
        }
        let mut groups = unique.chunks(128).enumerate();
        let mut active = futures::stream::FuturesUnordered::new();
        let mut panic_payload = None;
        loop {
            while panic_payload.is_none() && active.len() < self.reindex_width {
                let Some((group_index, group)) = groups.next() else {
                    break;
                };
                active.push(
                    std::panic::AssertUnwindSafe(async move {
                        (
                            group_index * 128,
                            self.write_reindex_group(tenant, group, true, false, None)
                                .await,
                        )
                    })
                    .catch_unwind(),
                );
            }
            let Some(completed) = active.next().await else {
                break;
            };
            let (start, outcomes) = match completed {
                Ok(completed) => completed,
                Err(payload) => {
                    panic_payload.get_or_insert(payload);
                    continue;
                }
            };
            for (offset, outcome) in outcomes.into_iter().enumerate() {
                let input_slots = &positions[start + offset];
                match outcome {
                    Ok(count) => {
                        for &slot in input_slots {
                            slots[slot] = Some(Ok(count));
                        }
                    }
                    Err(error) => {
                        let message = error.to_string();
                        let mut input_slots = input_slots.iter().copied();
                        if let Some(first) = input_slots.next() {
                            slots[first] = Some(Err(error));
                        }
                        for slot in input_slots {
                            slots[slot] = Some(Err(internal_error(message.clone())));
                        }
                    }
                }
            }
        }
        if let Some(payload) = panic_payload {
            // A panicking group drops its connection guard. Its rollback or
            // discard remains tracked after the future exits. Drain siblings
            // first, then wait for those guards before unwinding the page.
            self.cleanup_tracker.wait().await;
            std::panic::resume_unwind(payload);
        }
        slots
            .into_iter()
            .map(|slot| slot.expect("every input slot has one outcome"))
            .collect()
    }

    /// Drops the `search_index` value indexes for the run (and, with
    /// `HFS_PG_BULK_INDEX_REBUILD_FTS`, the two `resource_fts` GIN indexes)
    /// and builds them sorted at its end; see `bulk_index_rebuild.rs` for
    /// what is kept, the bookkeeping that survives a crash, and the
    /// cross-process protocol.
    async fn begin_bulk_index_rebuild(&self) -> StorageResult<()> {
        self.begin_bulk_index_rebuild_pg().await
    }

    async fn end_bulk_index_rebuild(&self) -> StorageResult<()> {
        self.end_bulk_index_rebuild_pg().await
    }

    async fn restore_bulk_indexes(&self) -> StorageResult<()> {
        self.restore_bulk_indexes_pg().await
    }

    async fn clear_search_index(&self, tenant: &TenantContext) -> StorageResult<u64> {
        self.clear_search_index_for_types(tenant, None).await
    }

    async fn clear_search_index_for_types(
        &self,
        tenant: &TenantContext,
        resource_types: Option<&[String]>,
    ) -> StorageResult<u64> {
        if resource_types.is_some_and(|types| types.is_empty()) {
            return Ok(0);
        }
        let mut client = self.guarded_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let types = resource_types.map(<[String]>::to_vec);
        let transaction = client
            .transaction()
            .await
            .or_query_error("Failed to begin clearing search index")?;
        acquire_exclusive_write_gate(&transaction, tenant_id).await?;
        let deleted = transaction
            .execute(
                "DELETE FROM search_index WHERE tenant_id = $1 \
                 AND ($2::text[] IS NULL OR resource_type = ANY($2))",
                &[&tenant_id, &types],
            )
            .await
            .or_query_error("Failed to clear search index")?;
        transaction
            .execute(
                "DELETE FROM resource_fts WHERE tenant_id = $1 \
                 AND ($2::text[] IS NULL OR resource_type = ANY($2))",
                &[&tenant_id, &types],
            )
            .await
            .or_query_error("Failed to clear FTS index")?;
        delete_reindex_checkpoint_pg(&transaction, tenant_id).await?;
        match resource_types {
            Some(types) => {
                for rt in types {
                    mark_search_index_dirty_pg(&transaction, tenant_id, rt, None).await?;
                }
            }
            None => {
                mark_search_index_dirty_pg(&transaction, tenant_id, "*", None).await?;
            }
        }
        transaction
            .commit()
            .await
            .or_query_error("Failed to commit clearing search index")?;
        client.mark_settled();
        Ok(deleted)
    }

    async fn capture_dirty_index_snapshot(
        &self,
        tenant: &TenantContext,
        coverage: crate::search::ReindexCoverage<'_>,
        updated_since: Option<DateTime<Utc>>,
    ) -> Vec<i64> {
        if self.is_search_offloaded() {
            return Vec::new();
        }
        let Ok(client) = self.get_client().await else {
            return Vec::new();
        };
        let tenant_id = tenant.tenant_id().as_str();
        // A `'*'` row marks the whole tenant: only tenant coverage reaches
        // it, whatever the type list holds.
        let rows = match (coverage, updated_since) {
            (crate::search::ReindexCoverage::Tenant, None) => {
                client
                    .query(
                        "SELECT id FROM search_index_dirty WHERE tenant_id = $1",
                        &[&tenant_id],
                    )
                    .await
            }
            (crate::search::ReindexCoverage::Tenant, Some(since)) => {
                client
                    .query(
                        "SELECT id FROM search_index_dirty \
                         WHERE tenant_id = $1 AND min_affected_at IS NOT NULL \
                           AND min_affected_at >= $2",
                        &[&tenant_id, &since],
                    )
                    .await
            }
            (crate::search::ReindexCoverage::Types(types), None) => {
                if types.is_empty() {
                    return Vec::new();
                }
                let types_vec = types.to_vec();
                client
                    .query(
                        "SELECT id FROM search_index_dirty \
                         WHERE tenant_id = $1 AND resource_type = ANY($2) \
                           AND resource_type <> '*'",
                        &[&tenant_id, &types_vec],
                    )
                    .await
            }
            (crate::search::ReindexCoverage::Types(types), Some(since)) => {
                if types.is_empty() {
                    return Vec::new();
                }
                let types_vec = types.to_vec();
                client
                    .query(
                        "SELECT id FROM search_index_dirty \
                         WHERE tenant_id = $1 AND resource_type = ANY($2) \
                           AND resource_type <> '*' \
                           AND min_affected_at IS NOT NULL AND min_affected_at >= $3",
                        &[&tenant_id, &types_vec, &since],
                    )
                    .await
            }
        };
        match rows {
            Ok(rows) => rows.into_iter().map(|r| r.get::<_, i64>(0)).collect(),
            Err(error) => {
                tracing::warn!(
                    tenant = %tenant_id,
                    "Failed to capture search_index_dirty snapshot before reindex: {error}"
                );
                Vec::new()
            }
        }
    }

    async fn clear_dirty_index_snapshot(&self, tenant: &TenantContext, ids: &[i64]) {
        if ids.is_empty() || self.is_search_offloaded() {
            return;
        }
        let Ok(client) = self.get_client().await else {
            return;
        };
        let tenant_id = tenant.tenant_id().as_str();
        let ids_vec = ids.to_vec();
        if let Err(error) = client
            .execute(
                "DELETE FROM search_index_dirty WHERE tenant_id = $1 AND id = ANY($2)",
                &[&tenant_id, &ids_vec],
            )
            .await
        {
            tracing::warn!(
                tenant = %tenant_id,
                "Failed to clear search_index_dirty snapshot after clean reindex: {error}"
            );
        }
    }
}

/// Deletes the tenant's rebuild checkpoint inside the caller's transaction,
/// because that transaction removes index rows the checkpoint counts as
/// written. A rebuild that skipped them would leave them missing (#4342).
async fn delete_reindex_checkpoint_pg(
    tx: &deadpool_postgres::Transaction<'_>,
    tenant_id: &str,
) -> StorageResult<()> {
    tx.execute(
        "DELETE FROM search_reindex_checkpoints WHERE tenant_id = $1",
        &[&tenant_id],
    )
    .await
    .or_query_error("Failed to delete the search index rebuild checkpoint")?;
    Ok(())
}

/// Appends a dirty marker to `search_index_dirty` inside the caller's active
/// transaction. Always performs an unconditional `INSERT` so the new marker ID
/// cannot be aliased to a snapshot captured by a concurrent `$reindex`.
pub(super) async fn mark_search_index_dirty_pg<C>(
    client: &C,
    tenant_id: &str,
    resource_type: &str,
    min_affected_at: Option<DateTime<Utc>>,
) -> StorageResult<()>
where
    C: GenericClient + Sync + ?Sized,
{
    execute_cached(
        client,
        "INSERT INTO search_index_dirty (tenant_id, resource_type, min_affected_at) \
         VALUES ($1, $2, $3)",
        &[&tenant_id, &resource_type, &min_affected_at],
    )
    .await
    .map_err(|e| internal_error(format!("Failed to record search_index_dirty marker: {e}")))?;
    Ok(())
}

/// Records an unbounded dirty marker for an offloaded write without bloating
/// `search_index_dirty` across bulk offloaded loads. While `search_offloaded`
/// is enabled, local `$reindex` never clears `search_index_dirty`.
pub(super) async fn mark_search_index_dirty_offloaded_pg<C>(
    client: &C,
    tenant_id: &str,
    resource_type: &str,
) -> StorageResult<()>
where
    C: GenericClient + Sync + ?Sized,
{
    execute_cached(
        client,
        "INSERT INTO search_index_dirty (tenant_id, resource_type, min_affected_at) \
         SELECT $1, $2, NULL \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM search_index_dirty \
             WHERE tenant_id = $1 AND resource_type = $2 AND min_affected_at IS NULL \
         )",
        &[&tenant_id, &resource_type],
    )
    .await
    .map_err(|e| {
        internal_error(format!(
            "Failed to record offloaded search_index_dirty marker: {e}"
        ))
    })?;
    Ok(())
}

/// Marks every `base` resource type affected by one or more `SearchParameter`
/// definitions (before and/or after a mutation) as dirty until a full `$reindex`.
pub(super) async fn mark_search_parameter_dirty_pg<C>(
    client: &C,
    tenant_id: &str,
    resources: &[&Value],
) -> StorageResult<()>
where
    C: GenericClient + Sync + ?Sized,
{
    let mut dirty_types: Vec<String> = Vec::new();
    for resource in resources {
        for base in crate::search::search_parameter_dirty_types(resource) {
            if base == "*" {
                return mark_search_index_dirty_pg(client, tenant_id, "*", None).await;
            }
            if !dirty_types.iter().any(|existing| existing == &base) {
                dirty_types.push(base);
            }
        }
    }
    for rt in dirty_types {
        mark_search_index_dirty_pg(client, tenant_id, &rt, None).await?;
    }
    Ok(())
}

// ============================================================================
// Helper Functions
// ============================================================================

// ============================================================================
// FTS Content Extraction (local copy to avoid cross-feature dependency on sqlite)
// ============================================================================

async fn reindex_fts_savepoint_command(
    transaction: &deadpool_postgres::Transaction<'_>,
    sql: &'static str,
) -> Result<(), tokio_postgres::Error> {
    #[cfg(test)]
    let sql = reindex_fts_group_test_hooks::SAVEPOINT_HOOKS
        .try_with(|hooks| {
            let mut hooks = hooks.borrow_mut();
            let command = if hooks.fault == Some(sql) {
                hooks.fault = None;
                "SELECT 1 / 0"
            } else {
                sql
            };
            hooks.commands.push(command);
            command
        })
        .unwrap_or(sql);
    transaction.batch_execute(sql).await
}

#[cfg(test)]
mod reindex_fts_group_test_hooks {
    use std::cell::RefCell;

    #[derive(Default, Clone)]
    pub(super) struct SavepointHooks {
        pub fault: Option<&'static str>,
        pub commands: Vec<&'static str>,
    }

    tokio::task_local! {
        pub(super) static SAVEPOINT_HOOKS: RefCell<SavepointHooks>;
    }
}

/// Outcome of one resource's FTS statement inside a reindex page transaction.
///
/// A `program_limit_exceeded` (the 1 MB `tsvector` cap) is surfaced with the
/// content that tripped it so the caller can roll back to its savepoint and
/// retry that one resource truncated; anything else is page-fatal.
enum PageFtsError {
    ProgramLimitExceeded {
        error: tokio_postgres::Error,
        content: SearchableContent,
    },
    Other(StorageError),
}

/// Outcome of a grouped FTS statement (`FTS_BATCH_UPSERT_SQL`) inside a
/// reindex page transaction.
///
/// A grouped statement cannot say which of its rows exceeded the `tsvector`
/// limit, so `ProgramLimitExceeded` carries only the error: the caller rolls
/// back to the group savepoint and replays that group per resource, where
/// [`PageFtsError`] identifies the oversized one.
enum BatchFtsError {
    ProgramLimitExceeded(tokio_postgres::Error),
    Other(StorageError),
}

/// Content extracted from a resource for full-text search.
struct SearchableContent {
    narrative: String,
    full_content: String,
}

impl SearchableContent {
    fn is_empty(&self) -> bool {
        self.narrative.is_empty() && self.full_content.is_empty()
    }
}

/// Extracts searchable text content from a FHIR resource.
///
/// `full_content` backs `_content`, which FHIR defines as a search over *the
/// entire content of the resource* — so it must be a superset of `_text`, the
/// narrative-only search. `collect_strings` skips the `div` key deliberately, to
/// keep raw XHTML markup (`div`, `p`, `xmlns`, attribute values) out of the
/// index; that left the narrative missing from `_content` altogether, so a term
/// that appeared only in `text.div` was findable through `_text` and invisible
/// to `_content`. Appending the already-stripped narrative restores the
/// superset relationship without indexing the markup, and matches SQLite, which
/// has always had the narrative in `_content`. `data` stays excluded — base64
/// attachment blobs are not text.
fn extract_searchable_content(resource: &Value) -> SearchableContent {
    let narrative = extract_narrative(resource);
    let mut full_content = extract_all_strings(resource);
    if !narrative.is_empty() {
        if !full_content.is_empty() {
            full_content.push(' ');
        }
        full_content.push_str(&narrative);
    }
    SearchableContent {
        narrative,
        full_content,
    }
}

/// Extracts narrative text from resource.text.div, stripping HTML tags.
fn extract_narrative(resource: &Value) -> String {
    resource
        .get("text")
        .and_then(|t| t.get("div"))
        .and_then(|d| d.as_str())
        .map(strip_html_tags)
        .unwrap_or_default()
}

/// Strips HTML tags from a string, returning plain text.
fn strip_html_tags(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut in_tag = false;

    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                result.push(' ');
            }
            _ if !in_tag => result.push(c),
            _ => {}
        }
    }

    result.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extracts all string values from a JSON value recursively.
fn extract_all_strings(value: &Value) -> String {
    let mut parts = Vec::new();
    collect_strings(value, None, &mut parts);
    parts.join(" ")
}

/// The keys whose value is a machine identifier or a link rather than text.
///
/// `id` is the resource's (or an element's) identity, `reference` a link to
/// another resource, `fullUrl` the same link in a Bundle entry, and
/// `versionId` the row's version. FHIR answers all four with dedicated,
/// exactly-matching search machinery — `_id`, reference-typed parameters,
/// `_include` / `_revinclude`, chaining — none of which goes anywhere near
/// `resource_fts`.
const OPAQUE_ID_KEYS: [&str; 4] = ["id", "reference", "fullUrl", "versionId"];

/// Collects the strings that make up `_content`.
///
/// `key` is the JSON object key the value hangs off (inherited through arrays,
/// so `Provenance.target[].reference` is still seen as a `reference`).
///
/// A value at one of [`OPAQUE_ID_KEYS`] that contains a canonical UUID is left
/// out. That is a deliberate narrowing of `_content`, and it is what makes the
/// full-text write path cheap: a GIN index costs roughly what its *entry tree*
/// costs, and a UUID never seen before is a brand-new key inserted at a random
/// position in that tree — page split, WAL, cache miss — whereas an ordinary
/// word only appends to a posting list that already exists. Measured over
/// 45,000 crud-shaped resources (the benchmark's own nine seed resources with
/// server-assigned ids and cross-references), the vectors held **224,438**
/// distinct lexemes before this filter and **333** after: 99.85% of the entry
/// tree was ids and links. Over 177,603 resources of the Synthea corpus the
/// content GIN index falls from 88 MB to 30 MB, index buffer touches per
/// insert from 27.8 to 9.1, and WAL records per insert from 11.1 to 5.2.
///
/// What can no longer be found: `_content=<a uuid>` and
/// `_content=Patient/<a uuid>` — searching the free-text index for a resource
/// id or a literal reference. `_id`, `subject=Patient/<id>`, `_include` and
/// reverse chaining all still answer those, exactly rather than through a
/// stemming text query. What is still found: everything a person wrote or a
/// terminology defines — names, addresses, narrative, codes, display strings,
/// `text` elements, and `Identifier.value`, which is where an MRN, an NPI or an
/// accession number lives. Only the four keys above are touched, and only when
/// the value is UUID-shaped, so a server that assigns readable ids
/// (`Patient/patient-smith`) keeps indexing them.
///
/// The SQLite backend has always excluded `id`, `reference`, `meta`,
/// `extension`, `url` and every `http(s)://` string from `_content`
/// (`sqlite/search/fts.rs`). This narrows the *existing* divergence rather than
/// creating one: PostgreSQL's `_content` remains a strict superset of
/// SQLite's.
///
/// # An absolute `http(s)` URL is not text either
///
/// The UUID rule above removed the *entry tree* cost — the one-off keys that a
/// GIN index pays a page split for. It did not remove the **tokeniser** cost,
/// and that is where what is left of this write path lives: an earlier seat
/// decomposed `INSERT INTO resource_fts` on this corpus and found **63% of the
/// statement is `to_tsvector` running in the Postgres backend**, 24% GIN, 12%
/// heap and unique index. The tokeniser is linear in input *bytes*, so the only
/// lever on that 63% is fewer bytes.
///
/// A FHIR resource's bytes are not evenly split between prose and machinery. In
/// the benchmark's nine crud seed resources, `_content` is 6,114 bytes, of which
/// **2,899 (47%) are absolute `http(s)` URLs** — `system` values, profile
/// canonicals, `CodeSystem` URLs. They are terminology addresses, not words, and
/// Postgres's default parser is unusually expensive on them: it recognises
/// `protocol`, `url`, `host` and `url_path` tokens, so one 54-byte system URL
/// costs several tokens and several stemmer calls to produce lexemes nobody
/// types into a `_content` query.
///
/// Measured on PostgreSQL 18.6 over exactly those nine resources, 2,000
/// repetitions × 3 interleaved rounds, arms differing only in whether
/// `http(s)`-prefixed strings are collected:
///
/// ```text
/// arm                     us/resource   lexemes   tsvector bytes
/// with URLs (before)         209.45         416          9,594
/// without URLs (this)        119.07         307          4,972
///                            -43.1%       -26.2%         -48.2%
/// ```
///
/// All three columns matter and they hit different thirds of the statement:
/// −43% of the tokeniser's 63%, −26% of the GIN's 24% (GIN cost is per entry),
/// and −48% of the vector that the heap and the unique index have to carry.
///
/// The two right-hand columns are counts and are load-independent. The
/// microseconds are not: the box was carrying another seat's release build at
/// the time and every absolute figure on it is inflated by roughly 2-3x against
/// the ~0.11 us/byte an earlier seat measured on a quiet one. What transfers is
/// the **ratio**, which is what the arms were interleaved to isolate.
///
/// What can no longer be found: `_content=http://loinc.org`, i.e. asking the
/// free-text index for a code system's *address*. `system` is still indexed
/// exactly by every token parameter (`code=http://loinc.org|8302-2`,
/// `code:in=…`), which is the machinery FHIR provides for that question and
/// which answers it without stemming. The `Identifier.value`, the display, the
/// `text` and the narrative that sit next to the URL are all untouched.
///
/// This is the *same* rule SQLite has always applied, so it removes a
/// divergence: `_content` on the two backends now agrees about URLs. PostgreSQL
/// still indexes `meta`, `extension` and `url`-keyed non-URL strings that SQLite
/// drops, so it remains the superset.
///
/// # It needs no migration, and deliberately does not get one
///
/// `resource_fts` stores the vectors, not their input (`narrative_text` and
/// `full_content` have been write-only since v26 and are left unbound), so no
/// SQL migration can recompute a row: the extraction is Rust-side. Rows written
/// before this change keep their URL lexemes. That direction is safe — a wider
/// vector *over*-matches, so an old row answers `_content=http://loinc.org` and
/// a new one does not, and no query that used to return a resource stops
/// returning it for any other term. `$reindex` regenerates the rows for a
/// deployment that wants them uniform. Bumping the schema version would not
/// help, because there is nothing the migration could execute.
fn collect_strings(value: &Value, key: Option<&str>, parts: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            if s.is_empty() {
                return;
            }
            if key.is_some_and(|k| OPAQUE_ID_KEYS.contains(&k)) && contains_uuid(s) {
                return;
            }
            if is_absolute_http_url(s) {
                return;
            }
            parts.push(s.clone());
        }
        Value::Object(map) => {
            for (key, val) in map {
                if key == "div" || key == "data" {
                    continue;
                }
                collect_strings(val, Some(key.as_str()), parts);
            }
        }
        Value::Array(arr) => {
            for val in arr {
                collect_strings(val, key, parts);
            }
        }
        _ => {}
    }
}

/// Whether `s` *is* an absolute `http` or `https` URL.
///
/// Prefix-anchored, not "contains": a sentence that mentions a link — a
/// narrative, a `text` element, an `Identifier.value` that happens to embed one
/// — is prose and stays in `_content`. Only a value whose entire content is the
/// URL is dropped, which is the shape a `system`, a `profile` canonical or a
/// `CodeSystem.url` takes.
///
/// `urn:` is deliberately *not* included even though `urn:oid:` and `urn:uuid:`
/// systems are just as machine-shaped. It is only 80 bytes of the crud corpus's
/// 6,114 (1.3%), SQLite does not drop it, and adding it would re-open the
/// divergence this closes for no measurable gain.
fn is_absolute_http_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// Whether `s` contains a canonical UUID: 8-4-4-4-12 hexadecimal digits.
///
/// The match has to be delimited on both sides — the byte before and the byte
/// after may not be a hex digit or a hyphen — so a longer hexadecimal run is
/// never mistaken for a UUID it happens to contain.
fn contains_uuid(s: &str) -> bool {
    const UUID_LEN: usize = 36;
    let b = s.as_bytes();
    if b.len() < UUID_LEN {
        return false;
    }
    for i in 0..=(b.len() - UUID_LEN) {
        if i > 0 && (b[i - 1].is_ascii_hexdigit() || b[i - 1] == b'-') {
            continue;
        }
        let end = i + UUID_LEN;
        if end < b.len() && (b[end].is_ascii_hexdigit() || b[end] == b'-') {
            continue;
        }
        if is_uuid(&b[i..end]) {
            return true;
        }
    }
    false
}

/// Whether exactly these 36 bytes are `8-4-4-4-12` hexadecimal digits.
fn is_uuid(b: &[u8]) -> bool {
    debug_assert_eq!(b.len(), 36);
    for (i, byte) in b.iter().enumerate() {
        let expect_hyphen = matches!(i, 8 | 13 | 18 | 23);
        if expect_hyphen {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod fts_extraction_tests {
    use super::*;
    use serde_json::json;

    fn patient_with_narrative() -> Value {
        json!({
            "resourceType": "Patient",
            "name": [{"family": "Purgetest"}],
            "text": {
                "status": "generated",
                "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\"><p>Assessment: \
                        Zebracrossingdiagnosis.</p></div>"
            },
            "photo": [{"contentType": "image/png", "data": "iVBORw0KGgoAAAANSUhEUg=="}]
        })
    }

    #[test]
    fn content_includes_the_narrative() {
        // Regression: `_content` is "the entire content of the resource", so a
        // term that only appears in the narrative must be reachable through it.
        // `collect_strings` skips the `div` key, which used to drop the
        // narrative from `full_content` entirely — `_text` found the term,
        // `_content` did not.
        let content = extract_searchable_content(&patient_with_narrative());

        assert!(
            content.narrative.contains("Zebracrossingdiagnosis"),
            "narrative: {}",
            content.narrative
        );
        assert!(
            content.full_content.contains("Zebracrossingdiagnosis"),
            "_content must be a superset of _text: {}",
            content.full_content
        );
        assert!(
            content.full_content.contains("Purgetest"),
            "the non-narrative fields must still be there: {}",
            content.full_content
        );
    }

    #[test]
    fn content_excludes_markup_and_binary_payloads() {
        // The narrative goes in stripped, not raw: tag and attribute noise would
        // make every resource match `xmlns` or `div`. Base64 attachment data
        // stays out for the same reason plus index size.
        let content = extract_searchable_content(&patient_with_narrative());

        assert!(
            !content.full_content.contains("xmlns"),
            "{}",
            content.full_content
        );
        assert!(
            !content.full_content.contains("<p>"),
            "{}",
            content.full_content
        );
        assert!(
            !content.full_content.contains("iVBORw0KGgo"),
            "{}",
            content.full_content
        );
    }

    #[test]
    fn narrative_only_resource_is_not_empty() {
        // the guarded FTS writer returns early on `is_empty()`; a resource whose
        // only text is its narrative must still be indexed.
        let content = extract_searchable_content(&json!({
            "resourceType": "Binary",
            "text": {"div": "<div><p>Solitary</p></div>"}
        }));

        assert!(!content.is_empty());
        assert!(content.full_content.contains("Solitary"));
    }

    #[test]
    fn uuid_shapes_are_recognised_only_when_delimited() {
        let u = "a424cdce-e753-faae-a2c4-9fe945223809";
        assert!(contains_uuid(u));
        assert!(contains_uuid(&format!("Patient/{u}")));
        assert!(contains_uuid(&format!("urn:uuid:{u}")));
        assert!(contains_uuid(&format!("Patient/{u}/_history/3")));
        assert!(contains_uuid(&format!(
            "https://example.org/fhir/Patient/{u}"
        )));

        // Not a UUID: wrong group lengths, a non-hex digit, and a longer
        // hexadecimal run that merely contains 36 matching bytes.
        assert!(!contains_uuid("a424cdce-e753-faae-a2c4-9fe94522380"));
        assert!(!contains_uuid("a424cdce-e753-faae-a2c4-9fe9452238zz"));
        assert!(!contains_uuid(&format!("ff{u}")));
        assert!(!contains_uuid(&format!("{u}ff")));
        assert!(!contains_uuid(&format!("{u}-0000")));
        assert!(!contains_uuid("patient-smith-1"));
        assert!(!contains_uuid(""));
    }

    #[test]
    fn content_drops_ids_and_references_but_keeps_identifier_values() {
        // The narrowing this makes to `_content`: the resource's own id and the
        // links it holds are not text, and indexing them is what made the
        // full-text write path expensive. Everything a person wrote — including
        // an `Identifier.value`, which is where an MRN lives even when the MRN
        // happens to be a UUID — stays.
        let id = "a424cdce-e753-faae-a2c4-9fe945223809";
        let mrn = "7ec34f99-4ae7-bb4c-cc1c-4ab0bc19784f";
        let content = extract_searchable_content(&json!({
            "resourceType": "Observation",
            "id": id,
            "meta": {"versionId": "550e8400-e29b-41d4-a716-446655440000"},
            "subject": {"reference": format!("Patient/{id}"), "display": "Pok428 Metz686"},
            "identifier": [{"system": "http://hospital.example.org", "value": mrn}],
            "code": {"text": "Pain severity"}
        }));

        assert!(
            !content.full_content.contains(id),
            "{}",
            content.full_content
        );
        assert!(
            !content.full_content.contains("550e8400"),
            "{}",
            content.full_content
        );
        assert!(
            content.full_content.contains(mrn),
            "{}",
            content.full_content
        );
        assert!(
            content.full_content.contains("Pok428 Metz686"),
            "{}",
            content.full_content
        );
        assert!(
            content.full_content.contains("Pain severity"),
            "{}",
            content.full_content
        );
        // The `system` URL next to the MRN is now dropped as well — see
        // `is_absolute_http_url`. `identifier=http://hospital.example.org|<mrn>`
        // still answers exactly for it; the MRN itself, above, stays in
        // `_content`.
        assert!(
            !content.full_content.contains("http://hospital.example.org"),
            "{}",
            content.full_content
        );
    }

    #[test]
    fn content_drops_whole_urls_but_keeps_prose_that_mentions_one() {
        // The rule is prefix-anchored on purpose: a `system` or a profile
        // canonical is a machine address and goes, but a narrative or a `text`
        // that happens to quote a link is prose and stays. Dropping on
        // "contains" would silently take the sentence with it.
        let content = extract_searchable_content(&json!({
            "resourceType": "Observation",
            "meta": {"profile": ["http://hl7.org/fhir/StructureDefinition/vitalsigns"]},
            "code": {
                "coding": [{"system": "http://loinc.org", "code": "8302-2",
                            "display": "Body Height"}],
                "text": "Body Height"
            },
            "note": [{"text": "Method described at https://example.org/protocols/height"}]
        }));

        assert!(
            !content.full_content.contains("http://loinc.org"),
            "{}",
            content.full_content
        );
        assert!(
            !content
                .full_content
                .contains("StructureDefinition/vitalsigns"),
            "{}",
            content.full_content
        );
        assert!(
            content
                .full_content
                .contains("Method described at https://example.org/protocols/height"),
            "{}",
            content.full_content
        );
        assert!(content.full_content.contains("Body Height"));
        assert!(content.full_content.contains("8302-2"));
    }

    #[test]
    fn urn_systems_are_still_indexed() {
        // `urn:` is deliberately outside the rule; see `is_absolute_http_url`.
        let content = extract_searchable_content(&json!({
            "resourceType": "Patient",
            "identifier": [{"system": "urn:oid:2.16.840.1.113883.4.1", "value": "999-11-2222"}]
        }));

        assert!(
            content
                .full_content
                .contains("urn:oid:2.16.840.1.113883.4.1")
        );
        assert!(content.full_content.contains("999-11-2222"));
    }

    #[test]
    fn readable_ids_and_references_are_still_indexed() {
        // Only UUID-shaped values are dropped, so a server that assigns
        // human-readable ids keeps `_content` finding them.
        let content = extract_searchable_content(&json!({
            "resourceType": "Observation",
            "id": "obs-smith-2024",
            "subject": {"reference": "Patient/patient-smith"}
        }));

        assert!(content.full_content.contains("obs-smith-2024"));
        assert!(content.full_content.contains("Patient/patient-smith"));
    }

    #[test]
    fn references_inside_arrays_are_dropped_too() {
        // `collect_strings` inherits the key through arrays, which is what makes
        // `Provenance.target[].reference` — the single largest producer of
        // one-off GIN keys in the corpus — take the same path.
        let content = extract_searchable_content(&json!({
            "resourceType": "Provenance",
            "target": [
                {"reference": "Encounter/834823d5-da27-4685-ba3b-5bd316e92682"},
                {"reference": "Claim/9fe94522-e753-faae-a2c4-3809a424cdce"}
            ],
            "activity": {"text": "Record authoring"}
        }));

        assert!(
            !content.full_content.contains("834823d5"),
            "{}",
            content.full_content
        );
        assert!(
            !content.full_content.contains("9fe94522"),
            "{}",
            content.full_content
        );
        assert!(content.full_content.contains("Record authoring"));
    }

    #[test]
    fn truncation_never_splits_a_character() {
        let s = "ä".repeat(100);
        for max in 0..s.len() + 2 {
            let cut = truncate_on_char_boundary(&s, max);
            assert!(cut.len() <= max.min(s.len()));
            assert!(s.starts_with(cut));
        }
        assert_eq!(truncate_on_char_boundary("abc", 10), "abc");
    }
}

/// The reindex page preparer's scheduler: threshold, runtime eligibility,
/// ordering, admission and pool-build failure.
///
/// Every test injects its own pool and its own gate, so none of them depends
/// on the host's core count, and none of them resets or exhausts the
/// process-global `OnceLock` the production path initializes.
#[cfg(test)]
mod reindex_prepare_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    /// A private pool for a test: `workers` threads nothing else shares, so
    /// "how wide did this run" is a property of the test, not of the machine.
    fn test_pool(workers: usize) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("hfs-pg-reindex-test-{index}"))
            .build()
            .expect("build the test prepare pool")
    }

    /// Watches item closures: how many ran at once, and whether they ran on a
    /// pool thread or on the calling thread.
    #[derive(Default)]
    struct Probe {
        active: AtomicUsize,
        max_active: AtomicUsize,
        pool_items: AtomicUsize,
        caller_items: AtomicUsize,
    }

    impl Probe {
        fn enter(&self) {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
        }

        fn leave(&self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }

        /// Records the thread this item runs on. `current_thread_index` is
        /// `Some` only inside a rayon pool.
        fn thread(&self) {
            if rayon::current_thread_index().is_some() {
                self.pool_items.fetch_add(1, Ordering::SeqCst);
            } else {
                self.caller_items.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// A one-shot gate a pool closure can block on and the test can open.
    #[derive(Default)]
    struct BlockGate {
        open: std::sync::Mutex<bool>,
        cond: std::sync::Condvar,
    }

    impl BlockGate {
        fn wait(&self) {
            let mut open = self.open.lock().expect("block gate lock");
            while !*open {
                open = self.cond.wait(open).expect("block gate wait");
            }
        }

        fn open(&self) {
            *self.open.lock().expect("block gate lock") = true;
            self.cond.notify_all();
        }
    }

    /// A two-party rendezvous with a bounded wait.
    ///
    /// The first item closure to arrive parks until a second one arrives, so a
    /// successful meet *proves* two pool threads were inside their closures at
    /// the same time — a fact a `sleep` only made probable and a loaded
    /// machine could miss. Once the first pair has met, later arrivals pass
    /// straight through, so only the overlap this test is about ever parks.
    ///
    /// The wait is timed: a pool that never runs a second closure cannot hang
    /// the suite, it fails the assertions below instead.
    struct Rendezvous {
        state: std::sync::Mutex<RendezvousState>,
        cond: std::sync::Condvar,
        timeout: Duration,
    }

    /// A rendezvous' shared state: how many closures have arrived, and whether
    /// the pair has met.
    #[derive(Default)]
    struct RendezvousState {
        arrived: usize,
        met: bool,
    }

    impl Rendezvous {
        fn new(timeout: Duration) -> Self {
            Self {
                state: std::sync::Mutex::new(RendezvousState::default()),
                cond: std::sync::Condvar::new(),
                timeout,
            }
        }

        /// Arrives: `true` once two closures have arrived, `false` if the wait
        /// expired before a second one did.
        fn meet(&self) -> bool {
            let mut state = self.state.lock().expect("rendezvous lock");
            if state.met {
                return true;
            }
            state.arrived += 1;
            if state.arrived >= 2 {
                state.met = true;
                self.cond.notify_all();
                return true;
            }
            let (state, _) = self
                .cond
                .wait_timeout_while(state, self.timeout, |state| !state.met)
                .expect("rendezvous wait");
            state.met
        }
    }

    /// An environment that would use the injected pool for an eligible page:
    /// the same shape production builds, minus the process statics.
    fn eligible_env<'a>(
        pool: &'a Result<rayon::ThreadPool, String>,
        gate: &'a Semaphore,
    ) -> ReindexPrepareEnv<'a> {
        ReindexPrepareEnv {
            pool,
            gate,
            multi_thread_runtime: true,
        }
    }

    #[test]
    fn a_page_below_the_threshold_is_prepared_on_the_calling_thread() {
        let pool = Ok(test_pool(2));
        let gate = Semaphore::new(1);
        let env = eligible_env(&pool, &gate);
        let probe = Probe::default();
        let len = REINDEX_PREPARE_MIN_PAGE - 1;

        let (mode, results) = prepare_reindex_items(&env, len, |index| {
            probe.thread();
            index
        });

        assert_eq!(
            mode,
            ReindexPrepareMode::Sequential(ReindexPrepareFallback::SmallPage)
        );
        assert_eq!(results, (0..len).collect::<Vec<_>>());
        assert_eq!(probe.caller_items.load(Ordering::SeqCst), len);
        assert_eq!(
            gate.available_permits(),
            1,
            "an ineligible page must not touch the process-global permit"
        );
    }

    #[test]
    fn the_threshold_is_the_eligibility_boundary() {
        let pool = Ok(test_pool(2));
        let gate = Semaphore::new(1);
        let env = eligible_env(&pool, &gate);

        assert!(
            matches!(
                env.plan(REINDEX_PREPARE_MIN_PAGE),
                ReindexPreparePlan::Parallel { workers: 2, .. }
            ),
            "a page of exactly {REINDEX_PREPARE_MIN_PAGE} is eligible"
        );
        assert!(matches!(
            env.plan(REINDEX_PREPARE_MIN_PAGE + 1),
            ReindexPreparePlan::Parallel { .. }
        ));
        assert!(matches!(
            env.plan(REINDEX_PREPARE_MIN_PAGE - 1),
            ReindexPreparePlan::Sequential(ReindexPrepareFallback::SmallPage)
        ));
    }

    #[test]
    fn without_a_multi_thread_runtime_the_page_is_prepared_inline() {
        let pool = Ok(test_pool(2));
        let gate = Semaphore::new(1);
        let env = ReindexPrepareEnv {
            pool: &pool,
            gate: &gate,
            multi_thread_runtime: false,
        };
        let probe = Probe::default();

        let (mode, results) = prepare_reindex_items(&env, 32, |index| {
            probe.thread();
            index
        });

        assert_eq!(
            mode,
            ReindexPrepareMode::Sequential(ReindexPrepareFallback::NotMultiThreadRuntime)
        );
        assert_eq!(results, (0..32).collect::<Vec<_>>());
        assert_eq!(probe.caller_items.load(Ordering::SeqCst), 32);
        assert_eq!(gate.available_permits(), 1);
    }

    #[test]
    fn a_single_worker_pool_is_not_worth_handing_work_to() {
        let pool = Ok(test_pool(1));
        let gate = Semaphore::new(1);
        let env = eligible_env(&pool, &gate);

        let (mode, results) = prepare_reindex_items(&env, 32, |index| index);

        assert_eq!(
            mode,
            ReindexPrepareMode::Sequential(ReindexPrepareFallback::SingleWorker)
        );
        assert_eq!(results, (0..32).collect::<Vec<_>>());
        assert_eq!(gate.available_permits(), 1);
    }

    #[test]
    fn a_pool_that_failed_to_build_falls_back_to_the_calling_thread() {
        let pool: Result<rayon::ThreadPool, String> = Err("injected pool build failure".into());
        let gate = Semaphore::new(1);
        let env = eligible_env(&pool, &gate);
        let probe = Probe::default();

        let (mode, results) = prepare_reindex_items(&env, 32, |index| {
            probe.thread();
            index
        });

        assert_eq!(
            mode,
            ReindexPrepareMode::Sequential(ReindexPrepareFallback::PoolUnavailable)
        );
        assert_eq!(results, (0..32).collect::<Vec<_>>());
        assert_eq!(probe.caller_items.load(Ordering::SeqCst), 32);
        assert_eq!(gate.available_permits(), 1);
    }

    #[test]
    fn a_held_permit_sends_the_next_page_inline_without_waiting() {
        let pool = Ok(test_pool(2));
        let gate = Semaphore::new(1);
        let held = gate.try_acquire().expect("the test takes the only permit");
        let env = eligible_env(&pool, &gate);
        let probe = Probe::default();

        // Synchronous, and it cannot wait: the only permit is held, and
        // `prepare_reindex_items` returns instead of parking on it.
        let (mode, results) = prepare_reindex_items(&env, REINDEX_PREPARE_MIN_PAGE, |index| {
            probe.thread();
            index
        });

        assert_eq!(
            mode,
            ReindexPrepareMode::Sequential(ReindexPrepareFallback::GateBusy)
        );
        assert_eq!(results, (0..REINDEX_PREPARE_MIN_PAGE).collect::<Vec<_>>());
        assert_eq!(
            probe.caller_items.load(Ordering::SeqCst),
            REINDEX_PREPARE_MIN_PAGE
        );
        assert_eq!(
            gate.available_permits(),
            0,
            "the busy page neither took nor released the permit it could not get"
        );
        drop(held);
        assert_eq!(gate.available_permits(), 1);
    }

    #[test]
    fn no_runtime_is_not_a_multi_thread_runtime() {
        assert!(!tokio_multi_thread_runtime());
    }

    /// Under a current-thread runtime the decision itself must fall back: the
    /// eligibility here comes from the real runtime flavor, not from a flag the
    /// test chose, so this is the path a current-thread deployment takes.
    #[tokio::test]
    async fn a_current_thread_runtime_prepares_the_page_inline() {
        assert!(
            !tokio_multi_thread_runtime(),
            "a current-thread runtime must not be eligible"
        );

        let pool = Ok(test_pool(2));
        let gate = Semaphore::new(1);
        let env = ReindexPrepareEnv {
            pool: &pool,
            gate: &gate,
            multi_thread_runtime: tokio_multi_thread_runtime(),
        };
        let probe = Probe::default();
        let len = REINDEX_PREPARE_MIN_PAGE + 16;

        let (mode, results) = prepare_reindex_items(&env, len, |index| {
            probe.enter();
            probe.thread();
            probe.leave();
            index
        });

        assert_eq!(
            mode,
            ReindexPrepareMode::Sequential(ReindexPrepareFallback::NotMultiThreadRuntime)
        );
        assert_eq!(results, (0..len).collect::<Vec<_>>());
        assert_eq!(probe.caller_items.load(Ordering::SeqCst), len);
        assert_eq!(probe.active.load(Ordering::SeqCst), 0);
        assert_eq!(
            gate.available_permits(),
            1,
            "the fallback never claims the permit"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_multi_thread_runtime_is_eligible() {
        assert!(tokio_multi_thread_runtime());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_eligible_page_is_prepared_on_the_injected_pool_in_input_order() {
        let pool = Ok(test_pool(2));
        let gate = Semaphore::new(1);
        let env = eligible_env(&pool, &gate);
        let probe = Probe::default();
        // Two workers must be inside an item closure at the same time before
        // either of them returns; the rendezvous, not a sleep, is what makes
        // that overlap a fact rather than a hope.
        let meet = Rendezvous::new(Duration::from_secs(5));
        let missed = AtomicBool::new(false);

        let (mode, results) = prepare_reindex_items(&env, REINDEX_PREPARE_MIN_PAGE, |index| {
            probe.enter();
            probe.thread();
            if !meet.meet() {
                missed.store(true, Ordering::SeqCst);
            }
            probe.leave();
            index
        });

        assert_eq!(mode, ReindexPrepareMode::Parallel { workers: 2 });
        assert_eq!(
            results,
            (0..REINDEX_PREPARE_MIN_PAGE).collect::<Vec<_>>(),
            "pooled preparation preserves the page's input order"
        );
        assert_eq!(
            probe.pool_items.load(Ordering::SeqCst),
            REINDEX_PREPARE_MIN_PAGE
        );
        assert_eq!(
            probe.active.load(Ordering::SeqCst),
            0,
            "no item outlived the call"
        );
        assert!(
            !missed.load(Ordering::SeqCst),
            "both workers must have been inside an item closure at the same time"
        );
        assert_eq!(
            probe.max_active.load(Ordering::SeqCst),
            2,
            "the injected pool's two workers overlapped, and nothing wider did"
        );
        assert_eq!(
            gate.available_permits(),
            1,
            "the permit is back before the caller can touch the database"
        );
    }

    /// The single-permit contract, with a page that is still preparing when the
    /// second one asks: only one page is admitted to the pool, the next one
    /// falls back inline instead of waiting, and the admitted page releases its
    /// permit when — and only when — its preparation returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_page_is_admitted_and_the_next_falls_back_without_waiting() {
        use std::sync::Arc;

        let pool = Arc::new(Ok(test_pool(2)));
        let gate = Arc::new(Semaphore::new(1));
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(BlockGate::default());

        let first = tokio::spawn({
            let (pool, gate, entered, release) = (
                Arc::clone(&pool),
                Arc::clone(&gate),
                Arc::clone(&entered),
                Arc::clone(&release),
            );
            async move {
                let env = eligible_env(&pool, &gate);
                prepare_reindex_items(&env, REINDEX_PREPARE_MIN_PAGE, |index| {
                    if index == 0 {
                        entered.add_permits(1);
                        release.wait();
                    }
                    index
                })
            }
        });

        tokio::time::timeout(Duration::from_secs(5), entered.acquire())
            .await
            .expect("the admitted page entered its preparation within the watchdog window")
            .expect("first page entered")
            .forget();
        assert_eq!(
            gate.available_permits(),
            0,
            "the admitted page holds the permit for its whole preparation"
        );

        let probe = Probe::default();
        let env = eligible_env(&pool, &gate);
        let (mode, results) = prepare_reindex_items(&env, REINDEX_PREPARE_MIN_PAGE, |index| {
            probe.enter();
            probe.thread();
            probe.leave();
            index
        });

        assert_eq!(
            mode,
            ReindexPrepareMode::Sequential(ReindexPrepareFallback::GateBusy)
        );
        assert_eq!(results, (0..REINDEX_PREPARE_MIN_PAGE).collect::<Vec<_>>());
        assert_eq!(
            probe.caller_items.load(Ordering::SeqCst),
            REINDEX_PREPARE_MIN_PAGE,
            "the second page did not queue behind the first"
        );
        assert_eq!(probe.max_active.load(Ordering::SeqCst), 1);
        assert_eq!(
            gate.available_permits(),
            0,
            "the busy page neither took nor released the admitted page's permit"
        );

        release.open();
        let (first_mode, first_results) = tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("the admitted page finished once the block gate opened")
            .expect("first page task");
        assert_eq!(first_mode, ReindexPrepareMode::Parallel { workers: 2 });
        assert_eq!(
            first_results,
            (0..REINDEX_PREPARE_MIN_PAGE).collect::<Vec<_>>()
        );
        assert_eq!(
            gate.available_permits(),
            1,
            "admission is released when preparation returns, before any SQL"
        );
    }

    #[test]
    fn a_failed_pool_build_is_remembered_and_reported_once() {
        let slot: OnceLock<Result<rayon::ThreadPool, String>> = OnceLock::new();
        let builds = AtomicUsize::new(0);
        let warnings = AtomicUsize::new(0);

        // Three `get_or_init` calls model three pages reaching the pool getter:
        // the initializer runs once, so the failure is built — and warned
        // about — once, and every later page sees the remembered error.
        for _ in 0..3 {
            let result = slot.get_or_init(|| {
                builds.fetch_add(1, Ordering::SeqCst);
                init_reindex_prepare_pool(
                    || Err("injected pool build failure"),
                    |message| {
                        warnings.fetch_add(1, Ordering::SeqCst);
                        assert!(message.contains("injected pool build failure"), "{message}");
                    },
                )
            });
            match result {
                Ok(_) => panic!("the injected failure must be remembered"),
                Err(error) => assert!(error.contains("injected pool build failure"), "{error}"),
            }
        }

        assert_eq!(builds.load(Ordering::SeqCst), 1, "one build per process");
        assert_eq!(
            warnings.load(Ordering::SeqCst),
            1,
            "one warning per process, however many pages fall back"
        );
    }

    #[test]
    fn a_pool_build_that_succeeds_does_not_warn() {
        let warnings = AtomicUsize::new(0);
        let built = init_reindex_prepare_pool(
            || Ok::<_, String>(test_pool(2)),
            |_| {
                warnings.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(built.expect("pool").current_num_threads(), 2);
        assert_eq!(warnings.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_static_pool_is_created_once_at_the_documented_width() {
        let expected = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 4))
            .unwrap_or(1);
        assert_eq!(reindex_prepare_width(), expected);
        assert!((1..=4).contains(&expected));

        // The getter is a `OnceLock`: one slot for the process, so a build
        // failure can never be retried page by page.
        assert!(std::ptr::eq(reindex_prepare_pool(), reindex_prepare_pool()));
        if let Ok(pool) = reindex_prepare_pool() {
            assert_eq!(pool.current_num_threads(), expected);
        }
    }
}

#[cfg(test)]
mod reindex_fts_group_controls_tests {
    use super::*;
    use crate::backends::postgres::PostgresConfig;
    use crate::core::ResourceStorage;
    use crate::search::reindex::{ReindexSource, ReindexTarget};
    use crate::tenant::{TenantId, TenantPermissions};
    use reindex_fts_group_test_hooks::{SAVEPOINT_HOOKS, SavepointHooks};
    use serde_json::json;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::postgres::Postgres;
    use tokio_postgres::NoTls;

    async fn isolated_backend(host: &str, port: u16) -> PostgresBackend {
        let dbname = format!("reindex_1462_r1_{}", uuid::Uuid::new_v4().simple());
        let mut admin_config = tokio_postgres::Config::new();
        admin_config
            .host(host)
            .port(port)
            .user("postgres")
            .password("postgres")
            .dbname("postgres");
        let (admin, connection) = admin_config.connect(NoTls).await.unwrap();
        tokio::spawn(async move {
            let _ = connection.await;
        });
        admin
            .batch_execute(&format!("CREATE DATABASE {dbname}"))
            .await
            .unwrap();
        drop(admin);

        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|path| path.parent())
            .unwrap()
            .join("data");
        let config = PostgresConfig {
            host: host.to_string(),
            port,
            dbname,
            user: "postgres".to_string(),
            password: Some("postgres".to_string()),
            max_connections: 1,
            data_dir: Some(data_dir),
            ..Default::default()
        };
        let schema_backend = PostgresBackend::new(PostgresConfig {
            max_connections: 5,
            ..config.clone()
        })
        .await
        .unwrap();
        schema_backend.init_schema().await.unwrap();
        drop(schema_backend);
        PostgresBackend::new(config).await.unwrap()
    }

    fn tenant(name: &str) -> TenantContext {
        TenantContext::new(TenantId::new(name), TenantPermissions::full_access())
    }

    async fn index_snapshot(
        client: &deadpool_postgres::Client,
        tenant_id: &str,
        table: &str,
    ) -> Vec<String> {
        let sql = if table == "search_index" {
            "SELECT (to_jsonb(s) - 'id' - 'tenant_id' - 'last_updated')::text
             FROM search_index s WHERE tenant_id = $1"
        } else {
            "SELECT (to_jsonb(f) - 'tenant_id')::text
             FROM resource_fts f WHERE tenant_id = $1"
        };
        let mut rows: Vec<String> = client
            .query(sql, &[&tenant_id])
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        rows.sort();
        rows
    }

    #[tokio::test]
    async fn postgres_reindex_fts_group_controls() {
        let container = Postgres::default()
            .with_tag("16-alpine")
            .start()
            .await
            .unwrap();
        let host = container.get_host().await.unwrap().to_string();
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let oversized_text = (0..100_000)
            .map(|index| format!("lexeme{index:08x}"))
            .collect::<Vec<_>>()
            .join(" ");

        for (label, fault, oversized) in [
            ("group-create", "SAVEPOINT reindex_fts_group", false),
            (
                "group-rollback",
                "ROLLBACK TO SAVEPOINT reindex_fts_group",
                true,
            ),
            (
                "group-release",
                "RELEASE SAVEPOINT reindex_fts_group",
                false,
            ),
            (
                "resource-release",
                "RELEASE SAVEPOINT reindex_fts_resource",
                true,
            ),
        ] {
            let backend = isolated_backend(&host, port).await;
            let target = tenant("fault_target");
            let reference = tenant("fault_reference");
            let entries = if oversized {
                vec![
                    ("a-normal", false),
                    ("b-oversized", true),
                    ("c-normal", false),
                ]
            } else {
                vec![("a-normal", false), ("b-normal", false)]
            };
            for (id, is_oversized) in entries {
                let narrative = if is_oversized {
                    oversized_text.as_str()
                } else {
                    "ordinary narrative"
                };
                let patient = json!({
                    "resourceType": "Patient",
                    "id": id,
                    "name": [{"family": id}],
                    "text": {
                        "status": "generated",
                        "div": format!("<div>{narrative}</div>")
                    }
                });
                for scoped_tenant in [&target, &reference] {
                    backend
                        .create(
                            scoped_tenant,
                            "Patient",
                            patient.clone(),
                            FhirVersion::default(),
                        )
                        .await
                        .unwrap();
                }
            }
            let resources = backend
                .fetch_resources_page(&target, "Patient", None, 10)
                .await
                .unwrap()
                .resources;
            let reference_resources = backend
                .fetch_resources_page(&reference, "Patient", None, 10)
                .await
                .unwrap()
                .resources;
            let (results, hooks) = SAVEPOINT_HOOKS
                .scope(
                    RefCell::new(SavepointHooks {
                        fault: Some(fault),
                        commands: Vec::new(),
                    }),
                    async {
                        let results = backend.write_search_entries_page(&target, &resources).await;
                        let hooks = SAVEPOINT_HOOKS.with(|hooks| hooks.borrow().clone());
                        (results, hooks)
                    },
                )
                .await;
            assert!(
                hooks.fault.is_none(),
                "{label}: selected fault did not fire"
            );
            assert!(
                hooks.commands.contains(&"SELECT 1 / 0"),
                "{label}: fault command was not recorded"
            );
            assert_eq!(results.len(), resources.len(), "{label}: result slots");
            assert!(
                results.iter().all(Result::is_ok),
                "{label}: individual fallback failed"
            );
            let checkout =
                tokio::time::timeout(std::time::Duration::from_secs(5), backend.get_client())
                    .await
                    .expect("fallback must release the one-connection pool")
                    .unwrap();
            drop(checkout);

            let expected = backend
                .write_reindex_page_individually(&reference, &reference_resources)
                .await;
            let counts = |outcomes: &[StorageResult<usize>]| {
                outcomes
                    .iter()
                    .map(|outcome| {
                        outcome
                            .as_ref()
                            .map(|count| *count)
                            .map_err(ToString::to_string)
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                counts(&results),
                counts(&expected),
                "{label}: result counts"
            );
            let client = backend.get_client().await.unwrap();
            for table in ["search_index", "resource_fts"] {
                assert_eq!(
                    index_snapshot(&client, target.tenant_id().as_str(), table).await,
                    index_snapshot(&client, reference.tenant_id().as_str(), table).await,
                    "{label}: {table} differs from the individual writer"
                );
            }
        }

        for size in [0, 1, 100, 101, 301] {
            let backend = isolated_backend(&host, port).await;
            let target = tenant("count_target");
            // Reindex reloads current rows; missing identities never reach FTS.
            let mut resources = Vec::with_capacity(size);
            for index in 0..size {
                let id = format!("count-{index:03}");
                let stored = backend
                    .create(
                        &target,
                        "Patient",
                        json!({
                            "resourceType": "Patient",
                            "id": id,
                            "name": [{"family": format!("Family{index:03}")}]
                        }),
                        FhirVersion::default(),
                    )
                    .await
                    .unwrap();
                assert_eq!(stored.id(), id);
                resources.push(stored);
            }
            let (results, hooks) = SAVEPOINT_HOOKS
                .scope(RefCell::new(SavepointHooks::default()), async {
                    let results = backend.write_search_entries_page(&target, &resources).await;
                    let hooks = SAVEPOINT_HOOKS.with(|hooks| hooks.borrow().clone());
                    (results, hooks)
                })
                .await;
            assert_eq!(results.len(), size);
            assert!(results.iter().all(Result::is_ok), "size {size}");
            assert!(
                results
                    .iter()
                    .all(|result| matches!(result, Ok(count) if *count > 0)),
                "size {size}: live resources must produce index rows"
            );
            assert!(hooks.fault.is_none());
            let group_count: usize = resources
                .chunks(128)
                .map(|group| group.len().div_ceil(FTS_BATCH_SIZE))
                .sum();
            let expected: Vec<&'static str> = (0..group_count)
                .flat_map(|_| {
                    [
                        "SAVEPOINT reindex_fts_group",
                        "RELEASE SAVEPOINT reindex_fts_group",
                    ]
                })
                .collect();
            assert_eq!(hooks.commands, expected, "size {size}");
        }
        drop(container);
    }
}

#[cfg(test)]
mod standalone_reindex_classify_tests {
    use super::classify_standalone_reindex_error;
    use crate::error::{BackendError, StorageError};

    fn io_source(message: &str) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(std::io::Error::other(message.to_string()))
    }

    #[test]
    fn classify_standalone_reindex_error_internal_without_source_passes_through() {
        let error = StorageError::Backend(BackendError::Internal {
            backend_name: "postgres".to_string(),
            message: "Failed to insert FTS content: db error".to_string(),
            source: None,
        });
        let classified = classify_standalone_reindex_error(error);
        match classified {
            StorageError::Backend(BackendError::Internal {
                backend_name,
                message,
                source,
            }) => {
                assert_eq!(backend_name, "postgres");
                assert_eq!(message, "Failed to insert FTS content: db error");
                assert!(source.is_none());
            }
            other => panic!("Internal without source must pass through, got {other:?}"),
        }
    }

    #[test]
    fn classify_standalone_reindex_error_internal_with_non_driver_source_passes_through() {
        let error = StorageError::Backend(BackendError::Internal {
            backend_name: "postgres".to_string(),
            message: "Failed to delete search index: boom".to_string(),
            source: Some(io_source("boom")),
        });
        let classified = classify_standalone_reindex_error(error);
        match classified {
            StorageError::Backend(BackendError::Internal {
                backend_name,
                message,
                source,
            }) => {
                assert_eq!(backend_name, "postgres");
                assert_eq!(message, "Failed to delete search index: boom");
                let source = source.expect("non-driver source must survive");
                assert!(source.to_string().contains("boom"), "source: {}", source);
            }
            other => panic!("Internal with non-driver source must pass through, got {other:?}"),
        }
    }

    #[test]
    fn classify_standalone_reindex_error_other_backend_source_passes_through() {
        let error = StorageError::Backend(BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: "sqlite failure".to_string(),
            source: Some(io_source("sqlite io")),
        });
        let classified = classify_standalone_reindex_error(error);
        match classified {
            StorageError::Backend(BackendError::Internal {
                backend_name,
                message,
                source,
            }) => {
                assert_eq!(backend_name, "sqlite");
                assert_eq!(message, "sqlite failure");
                let source = source.expect("other-backend source must survive");
                assert!(
                    source.to_string().contains("sqlite io"),
                    "source: {}",
                    source
                );
            }
            other => panic!("other-backend Internal must pass through, got {other:?}"),
        }
    }

    #[test]
    fn classify_standalone_reindex_error_connection_failed_passes_through() {
        let error = StorageError::Backend(BackendError::ConnectionFailed {
            backend_name: "postgres".to_string(),
            message: "connection refused".to_string(),
        });
        let classified = classify_standalone_reindex_error(error);
        match classified {
            StorageError::Backend(BackendError::ConnectionFailed {
                backend_name,
                message,
            }) => {
                assert_eq!(backend_name, "postgres");
                assert_eq!(message, "connection refused");
            }
            other => panic!("ConnectionFailed must pass through, got {other:?}"),
        }
    }

    #[test]
    fn classify_standalone_reindex_error_pool_exhausted_passes_through() {
        let error = StorageError::Backend(BackendError::PoolExhausted {
            backend_name: "postgres".to_string(),
        });
        let classified = classify_standalone_reindex_error(error);
        assert!(
            matches!(
                classified,
                StorageError::Backend(BackendError::PoolExhausted { .. })
            ),
            "PoolExhausted must pass through, got {classified:?}"
        );
    }
}

/// Session ownership of the cross-tenant `count_by_tenant` aggregate (#1826).
///
/// Execution is held with a lock, not a sleep: a separate raw session runs
/// `LOCK TABLE resources IN ACCESS EXCLUSIVE MODE` inside an open transaction,
/// so the count's `SELECT` waits in PostgreSQL until that transaction ends or
/// `statement_timeout` fires. The fixture is a few rows in a per-test database
/// (the lock would stall every test sharing a database) and a one- or
/// two-session pool; these tests prove which session the pool hands out, not
/// how fast a count runs.
#[cfg(test)]
mod count_by_tenant_ownership_tests {
    use super::*;
    use crate::backends::postgres::PostgresConfig;
    use crate::tenant::{TenantId, TenantPermissions};
    use serde_json::json;
    use std::path::PathBuf;
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::postgres::Postgres;
    use tokio::sync::OnceCell;
    use tokio::time::{Duration, Instant, timeout};
    use tokio_postgres::NoTls;

    /// The count's text as PostgreSQL reports it in `pg_stat_activity.query`.
    const COUNT_SQL_PREFIX: &str = PostgresBackend::COUNT_BY_TENANT_SQL;

    /// How long a checkout is given to prove the pool is *not* handing out a
    /// session. Long enough for an idle session to be returned at once, short
    /// enough to keep the tests quick.
    const NOT_HANDED_OUT: Duration = Duration::from_millis(500);

    struct SharedPg {
        host: String,
        port: u16,
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    static SHARED_PG: OnceCell<SharedPg> = OnceCell::const_new();

    async fn shared_pg() -> &'static SharedPg {
        SHARED_PG
            .get_or_init(|| async {
                let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
                let container = crate::container_cleanup::with_cleanup_label(
                    Postgres::default()
                        .with_tag("16-alpine")
                        .with_label("github.run_id", &run_id),
                )
                .start()
                .await
                .expect("start PostgreSQL 16 testcontainer");
                SharedPg {
                    host: container.get_host().await.expect("host").to_string(),
                    port: container.get_host_port_ipv4(5432).await.expect("port"),
                    _container: container,
                }
            })
            .await
    }

    /// A raw session outside the backend's pool (blocker / observer).
    async fn raw(dbname: &str) -> tokio_postgres::Client {
        let pg = shared_pg().await;
        let mut config = tokio_postgres::Config::new();
        config
            .host(&pg.host)
            .port(pg.port)
            .user("postgres")
            .password("postgres")
            .dbname(dbname)
            .application_name("count_ownership_observer");
        let (client, connection) = config.connect(NoTls).await.expect("raw connection");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
    }

    /// A schema-initialized database of its own, served by a pool of
    /// `pool_size` sessions with the given `statement_timeout` and the default
    /// `count_by_tenant` budget.
    async fn isolated(pool_size: usize, statement_timeout_ms: u64) -> (PostgresBackend, String) {
        isolated_with_budget(
            pool_size,
            statement_timeout_ms,
            PostgresConfig::default().count_by_tenant_statement_timeout_ms,
        )
        .await
    }

    /// [`isolated`] with an explicit `count_by_tenant` budget (#1911).
    async fn isolated_with_budget(
        pool_size: usize,
        statement_timeout_ms: u64,
        count_by_tenant_statement_timeout_ms: u64,
    ) -> (PostgresBackend, String) {
        let pg = shared_pg().await;
        let dbname = format!("count_own_{}", uuid::Uuid::new_v4().simple());
        raw("postgres")
            .await
            .batch_execute(&format!("CREATE DATABASE {dbname}"))
            .await
            .expect("create isolated database");
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|path| path.parent())
            .expect("workspace root")
            .join("data");
        let config = PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: dbname.clone(),
            user: "postgres".to_string(),
            password: Some("postgres".to_string()),
            max_connections: pool_size,
            statement_timeout_ms,
            count_by_tenant_statement_timeout_ms,
            data_dir: Some(data_dir),
            ..Default::default()
        };
        // Migrate under the default statement timeout, not the short one
        // under test: on a loaded runner a migration statement (the v7->v8
        // backfill) can outlast 1.5 s and fail setup (#3003).
        let schema_backend = PostgresBackend::new(PostgresConfig {
            max_connections: 5,
            statement_timeout_ms: PostgresConfig::default().statement_timeout_ms,
            ..config.clone()
        })
        .await
        .expect("connect for schema");
        schema_backend.init_schema().await.expect("init schema");
        drop(schema_backend);
        let backend = PostgresBackend::new(config).await.expect("backend");
        // Two tenants with live rows, and one soft-deleted row that the
        // aggregate must not count.
        let alpha = TenantContext::new(TenantId::new("alpha"), TenantPermissions::full_access());
        let beta = TenantContext::new(TenantId::new("beta"), TenantPermissions::full_access());
        for _ in 0..3 {
            backend
                .create(
                    &alpha,
                    "Patient",
                    json!({"resourceType": "Patient"}),
                    FhirVersion::default(),
                )
                .await
                .expect("seed alpha");
        }
        let gone = backend
            .create(
                &beta,
                "Patient",
                json!({"resourceType": "Patient"}),
                FhirVersion::default(),
            )
            .await
            .expect("seed beta");
        backend
            .create(
                &beta,
                "Observation",
                json!({"resourceType": "Observation"}),
                FhirVersion::default(),
            )
            .await
            .expect("seed beta");
        backend
            .delete(&beta, "Patient", gone.id())
            .await
            .expect("soft delete");
        (backend, dbname)
    }

    fn expected_counts() -> Vec<(String, u64)> {
        vec![("alpha".to_string(), 3), ("beta".to_string(), 1)]
    }

    fn sorted(mut counts: Vec<(String, u64)>) -> Vec<(String, u64)> {
        counts.sort();
        counts
    }

    /// Opens a transaction holding an exclusive lock on `resources`; every
    /// count queues behind it until `ROLLBACK`. Returns the blocker's pid.
    async fn block_resources(blocker: &tokio_postgres::Client) -> i32 {
        blocker
            .batch_execute("BEGIN; LOCK TABLE resources IN ACCESS EXCLUSIVE MODE")
            .await
            .expect("lock resources");
        blocker
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("blocker pid")
            .get(0)
    }

    /// Waits until the backend's count is waiting on the blocker's lock and
    /// returns the pid of the pooled session running it.
    async fn blocked_count_pid(observer: &tokio_postgres::Client, blocker_pid: i32) -> i32 {
        timeout(Duration::from_secs(10), async {
            loop {
                let row = observer
                    .query_opt(
                        "SELECT pid FROM pg_stat_activity \
                         WHERE $1 = ANY(pg_blocking_pids(pid)) \
                           AND application_name = 'hfs' AND starts_with(query, $2)",
                        &[&blocker_pid, &COUNT_SQL_PREFIX],
                    )
                    .await
                    .expect("inspect pg_stat_activity");
                if let Some(row) = row {
                    return row.get::<_, i32>(0);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("count reached the lock")
    }

    /// `(state, wait_event_type, query)` of `pid`, or `None` once it is gone.
    async fn activity(
        observer: &tokio_postgres::Client,
        pid: i32,
    ) -> Option<(String, Option<String>, String)> {
        observer
            .query_opt(
                "SELECT state, wait_event_type, query FROM pg_stat_activity WHERE pid = $1",
                &[&pid],
            )
            .await
            .expect("inspect pg_stat_activity")
            .map(|row| (row.get(0), row.get(1), row.get(2)))
    }

    /// `(pid, state, wait_event_type)` of every backend session in the database.
    async fn hfs_sessions(observer: &tokio_postgres::Client) -> Vec<(i32, String, Option<String>)> {
        observer
            .query(
                "SELECT pid, state, wait_event_type FROM pg_stat_activity \
                 WHERE application_name = 'hfs' AND datname = current_database() ORDER BY pid",
                &[],
            )
            .await
            .expect("inspect pg_stat_activity")
            .into_iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    }

    async fn checkout_pid(client: &deadpool_postgres::Client) -> i32 {
        client
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("checkout pid")
            .get(0)
    }

    /// A caller abandons a count that is still running in PostgreSQL. The
    /// session stays owned until the statement settles: the pool never lists
    /// it as available or hands it to the next checkout, and once the count
    /// finishes the same session is reused, idle, by a later query that is
    /// not disturbed by any late cleanup.
    async fn abandoned_count_is_not_handed_out(pool_size: usize) {
        let (backend, dbname) = isolated(pool_size, 30_000).await;
        let observer = raw(&dbname).await;
        let blocker = raw(&dbname).await;
        let blocker_pid = block_resources(&blocker).await;

        let counting = backend.clone();
        let caller = tokio::spawn(async move { counting.count_by_tenant().await });
        let count_pid = blocked_count_pid(&observer, blocker_pid).await;
        caller.abort();
        assert!(
            caller.await.expect_err("caller aborted").is_cancelled(),
            "the caller was dropped before the count settled"
        );

        // Observe first, assert after, so a failing run still prints what the
        // pool did (the before/after evidence for #1826).
        let status = backend.pool().status();
        let count_activity = activity(&observer, count_pid).await;
        let started = Instant::now();
        let next = match timeout(NOT_HANDED_OUT, backend.get_client()).await {
            Err(_) => None,
            Ok(client) => {
                let client = client.expect("checkout");
                let waited = started.elapsed();
                // A session still busy with the count would queue this query.
                let pid = timeout(NOT_HANDED_OUT, checkout_pid(&client)).await.ok();
                Some((waited, pid, client))
            }
        };
        println!(
            "pool_size={pool_size} after abandonment: pool {status:?}; count pid {count_pid} \
             {count_activity:?}; next checkout {:?}; hfs sessions {:?}",
            next.as_ref().map(|(waited, pid, _)| (waited, pid)),
            hfs_sessions(&observer).await
        );
        assert_eq!(
            status.available, 0,
            "the busy session must not be listed as available: {status:?}"
        );
        let (state, wait_event_type, query) = count_activity.expect("count session connected");
        assert_eq!(state, "active");
        assert_eq!(wait_event_type.as_deref(), Some("Lock"));
        assert!(query.starts_with(COUNT_SQL_PREFIX), "{query}");
        // Only a checkout that cannot be the busy session may succeed.
        let mut other_sessions = Vec::new();
        match next {
            None => assert_eq!(pool_size, 1, "a free slot should have been usable"),
            Some((_, pid, client)) => {
                let pid = pid.expect("next checkout answered at once");
                assert_ne!(pid, count_pid, "busy session handed out");
                other_sessions.push(client);
            }
        }

        blocker.batch_execute("ROLLBACK").await.expect("release");
        let started = Instant::now();
        let reused = loop {
            let client = timeout(Duration::from_secs(10), backend.get_client())
                .await
                .expect("settled session returned to the pool")
                .expect("checkout");
            if checkout_pid(&client).await == count_pid {
                break client;
            }
            // A pool of two may hand out the other session first; keep it
            // checked out so the next checkout must yield the settled one.
            other_sessions.push(client);
        };
        println!(
            "pool_size={pool_size}: settled session {count_pid} reused after {:?}; \
             pool status {:?}",
            started.elapsed(),
            backend.pool().status()
        );
        // The reused session runs a later statement to completion: nothing
        // late cancels it.
        reused
            .batch_execute("SELECT pg_sleep(0.2)")
            .await
            .expect("later statement on the reused session is not cancelled");
        drop(reused);
        drop(other_sessions);
        assert_eq!(
            sorted(backend.count_by_tenant().await.expect("count")),
            expected_counts()
        );
    }

    #[tokio::test]
    async fn abandoned_count_is_not_handed_out_single_session_pool() {
        abandoned_count_is_not_handed_out(1).await;
    }

    #[tokio::test]
    async fn abandoned_count_is_not_handed_out_two_session_pool() {
        abandoned_count_is_not_handed_out(2).await;
    }

    /// A count that completes returns its session to the pool idle and
    /// reusable, with no cleanup pending.
    #[tokio::test]
    async fn completed_count_returns_settled_session() {
        let (backend, dbname) = isolated(1, 30_000).await;
        let observer = raw(&dbname).await;
        let pid = checkout_pid(&backend.get_client().await.expect("checkout")).await;

        assert_eq!(
            sorted(backend.count_by_tenant().await.expect("count")),
            expected_counts()
        );
        let status = backend.pool().status();
        assert_eq!((status.size, status.available), (1, 1), "{status:?}");
        let (state, _, query) = activity(&observer, pid).await.expect("session kept");
        assert_eq!(state, "idle");
        // The count runs in its own budgeted transaction (#1911), closed
        // before the session is returned.
        assert_eq!(query, "COMMIT");
        timeout(Duration::from_secs(1), backend.wait_postgres_cleanup())
            .await
            .expect("no cleanup pending");
        let client = timeout(NOT_HANDED_OUT, backend.get_client())
            .await
            .expect("idle session handed out at once")
            .expect("checkout");
        assert_eq!(checkout_pid(&client).await, pid);
        assert_eq!(session_statement_timeout(&client).await, "30s");
    }

    /// `statement_timeout` ends a blocked count. With its caller waiting, the
    /// count reports a timeout; with its caller gone, the session is still
    /// held until the timeout settles it, then reused while the blocker
    /// still holds its lock.
    #[tokio::test]
    async fn statement_timeout_settles_count_session() {
        let (backend, dbname) = isolated(1, 1_500).await;
        let observer = raw(&dbname).await;
        let blocker = raw(&dbname).await;
        let blocker_pid = block_resources(&blocker).await;

        let error = backend
            .count_by_tenant()
            .await
            .expect_err("count must hit statement_timeout");
        assert!(
            matches!(error, StorageError::Backend(BackendError::Timeout { .. })),
            "statement_timeout is a Timeout, got {error:?}"
        );
        let client = timeout(NOT_HANDED_OUT, backend.get_client())
            .await
            .expect("timed-out session is idle again")
            .expect("checkout");
        let pid = checkout_pid(&client).await;
        drop(client);

        let counting = backend.clone();
        let caller = tokio::spawn(async move { counting.count_by_tenant().await });
        assert_eq!(blocked_count_pid(&observer, blocker_pid).await, pid);
        caller.abort();
        let _ = caller.await;
        assert!(
            timeout(NOT_HANDED_OUT, backend.get_client()).await.is_err(),
            "busy session handed out before statement_timeout"
        );
        let client = timeout(Duration::from_secs(10), backend.get_client())
            .await
            .expect("statement_timeout settles the abandoned count")
            .expect("checkout");
        assert_eq!(checkout_pid(&client).await, pid);
        let (state, _, _) = activity(&observer, blocker_pid).await.expect("blocker");
        assert_eq!(state, "idle in transaction", "the lock was never released");
        client
            .batch_execute("SELECT 1")
            .await
            .expect("session usable after timeout");
        blocker.batch_execute("ROLLBACK").await.expect("release");
    }

    /// A count whose server session is terminated fails (caller waiting) or
    /// is discarded (caller gone); the closed session is never recycled and
    /// the pool recovers with a new one.
    #[tokio::test]
    async fn terminated_count_session_is_discarded() {
        let (backend, dbname) = isolated(1, 30_000).await;
        let observer = raw(&dbname).await;
        let blocker = raw(&dbname).await;
        let blocker_pid = block_resources(&blocker).await;

        for abandon in [false, true] {
            let counting = backend.clone();
            let caller = tokio::spawn(async move { counting.count_by_tenant().await });
            let count_pid = blocked_count_pid(&observer, blocker_pid).await;
            if abandon {
                caller.abort();
            }
            let terminated: bool = observer
                .query_one("SELECT pg_terminate_backend($1)", &[&count_pid])
                .await
                .expect("terminate count session")
                .get(0);
            assert!(terminated);
            let joined = caller.await;
            if !abandon {
                joined
                    .expect("caller joined")
                    .expect_err("terminated count fails");
            }
            let client = timeout(Duration::from_secs(10), backend.get_client())
                .await
                .expect("pool recovers")
                .expect("checkout");
            assert_ne!(
                checkout_pid(&client).await,
                count_pid,
                "closed session recycled (abandon={abandon})"
            );
            timeout(Duration::from_secs(10), backend.wait_postgres_cleanup())
                .await
                .expect("closed session discarded");
        }
        blocker.batch_execute("ROLLBACK").await.expect("release");
        assert_eq!(
            sorted(backend.count_by_tenant().await.expect("count")),
            expected_counts()
        );
    }

    /// The general `statement_timeout` of the count-budget tests below. It is
    /// far above [`BUDGET_CEILING`], so a count that ended inside the ceiling
    /// was ended by its budget and not by this timeout, however slow the
    /// runner is. A shared CI runner has taken 10.5 s to finish a count with
    /// a 1 s budget.
    const GENERAL_TIMEOUT_MS: u64 = 120_000;
    /// `GENERAL_TIMEOUT_MS` as `SHOW statement_timeout` reports it.
    const GENERAL_TIMEOUT_SHOWN: &str = "2min";
    /// The most a budgeted count may take, or an abandoned one may hold its
    /// session, before the test decides the budget did not end it.
    const BUDGET_CEILING: Duration = Duration::from_secs(60);

    /// The session's own `statement_timeout`, as `SHOW` reports it.
    async fn session_statement_timeout(client: &deadpool_postgres::Client) -> String {
        client
            .query_one("SHOW statement_timeout", &[])
            .await
            .expect("SHOW statement_timeout")
            .get(0)
    }

    /// The count-specific budget (#1911) ends a blocked count well inside the
    /// general `statement_timeout`, reports `Timeout`, and stays inside the
    /// count's transaction: the same pooled session comes back idle, with its
    /// general timeout, and runs a statement longer than the budget.
    #[tokio::test]
    async fn count_budget_ends_a_blocked_count_without_leaking_to_the_session() {
        let (backend, dbname) = isolated_with_budget(1, GENERAL_TIMEOUT_MS, 1_000).await;
        let observer = raw(&dbname).await;
        let blocker = raw(&dbname).await;
        let blocker_pid = block_resources(&blocker).await;
        let pid = checkout_pid(&backend.get_client().await.expect("checkout")).await;

        let started = Instant::now();
        let error = backend
            .count_by_tenant()
            .await
            .expect_err("count must hit its budget");
        let elapsed = started.elapsed();
        println!(
            "count budget 1000 ms (general {GENERAL_TIMEOUT_MS} ms) ended the count after {elapsed:?}"
        );
        match &error {
            StorageError::Backend(BackendError::Timeout {
                backend_name,
                message,
            }) => {
                assert_eq!(backend_name, "postgres");
                assert!(
                    message.starts_with("Failed to count by tenant"),
                    "the error names the operation: {message}"
                );
            }
            other => panic!("the budget is a Timeout, got {other:?}"),
        }
        assert!(
            elapsed >= Duration::from_millis(900) && elapsed < BUDGET_CEILING,
            "the count budget, not the general session timeout, ended it: {elapsed:?}"
        );

        let client = timeout(NOT_HANDED_OUT, backend.get_client())
            .await
            .expect("timed-out session is idle again")
            .expect("checkout");
        assert_eq!(checkout_pid(&client).await, pid);
        let (state, _, _) = activity(&observer, pid).await.expect("session kept");
        assert_eq!(state, "idle", "the count's transaction was closed");
        assert_eq!(
            session_statement_timeout(&client).await,
            GENERAL_TIMEOUT_SHOWN
        );
        client
            .batch_execute("SELECT pg_sleep(1.5)")
            .await
            .expect("a statement longer than the count budget runs on the reused session");
        drop(client);
        let (state, _, _) = activity(&observer, blocker_pid).await.expect("blocker");
        assert_eq!(state, "idle in transaction", "the lock was never released");

        blocker.batch_execute("ROLLBACK").await.expect("release");
        assert_eq!(
            sorted(backend.count_by_tenant().await.expect("count")),
            expected_counts()
        );
    }

    /// With its caller gone, a budgeted count still owns its session until
    /// the budget settles it (#1826 + #1911): the pool does not hand it out
    /// early, and afterwards the same session is reused idle, outside any
    /// transaction and with its general timeout, while the lock is still held.
    #[tokio::test]
    async fn count_budget_settles_an_abandoned_count_before_reuse() {
        let (backend, dbname) = isolated_with_budget(1, GENERAL_TIMEOUT_MS, 2_000).await;
        let observer = raw(&dbname).await;
        let blocker = raw(&dbname).await;
        let blocker_pid = block_resources(&blocker).await;

        let counting = backend.clone();
        let caller = tokio::spawn(async move { counting.count_by_tenant().await });
        let count_pid = blocked_count_pid(&observer, blocker_pid).await;
        caller.abort();
        assert!(caller.await.expect_err("caller aborted").is_cancelled());

        let status = backend.pool().status();
        assert_eq!(status.available, 0, "busy session listed: {status:?}");
        assert!(
            timeout(NOT_HANDED_OUT, backend.get_client()).await.is_err(),
            "busy session handed out before its budget expired"
        );
        let client = timeout(BUDGET_CEILING, backend.get_client())
            .await
            .expect("the budget settles the abandoned count")
            .expect("checkout");
        assert_eq!(checkout_pid(&client).await, count_pid);
        let (state, _, _) = activity(&observer, count_pid).await.expect("session kept");
        assert_eq!(state, "idle");
        assert_eq!(
            session_statement_timeout(&client).await,
            GENERAL_TIMEOUT_SHOWN
        );
        let (state, _, _) = activity(&observer, blocker_pid).await.expect("blocker");
        assert_eq!(state, "idle in transaction", "the lock was never released");
        drop(client);
        timeout(Duration::from_secs(1), backend.wait_postgres_cleanup())
            .await
            .expect("no exceptional cleanup pending");

        blocker.batch_execute("ROLLBACK").await.expect("release");
        assert_eq!(
            sorted(backend.count_by_tenant().await.expect("count")),
            expected_counts()
        );
    }
}
