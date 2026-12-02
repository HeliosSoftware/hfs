//! Stored copies of ViewDefinitions ("materialized views") on PostgreSQL.
//!
//! Every test asserts the one property the feature must keep: a SQL Query
//! that reads stored views returns what the same query returns when every
//! view is compiled live, after any sequence of writes.
//!
//! To prove a result came from a stored table and not the live path, tests
//! plant a row in the table by hand (a "marker") and look for it in the
//! result. Whatever rebuilds or maintains the table for that resource id
//! removes the marker again.
//!
//! Run with:
//!   cargo test -p helios-persistence --features postgres --test sof_pg_stored_views
//!
//! Requires Docker for testcontainers. The triggers and the reconciler are
//! database-wide, so the tests share one container and run one at a time.

#![cfg(all(feature = "postgres", feature = "R4"))]

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use helios_fhir::FhirVersion;
use helios_persistence::backends::postgres::{PostgresBackend, PostgresConfig};
use helios_persistence::core::sof_runner::{
    NativeRelation, NativeRelationSource, NativeSqlQuery, ViewFilters, view_definition_key,
};
use helios_persistence::core::{
    ResourceStorage, Transaction, TransactionOptions, TransactionProvider,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_sof::sqlquery::{QueryResult, SqlQueryError};
use serde_json::{Value, json};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio::sync::{Mutex, MutexGuard, OnceCell};

struct Shared {
    config: PostgresConfig,
    _container: testcontainers::ContainerAsync<Postgres>,
}

static SHARED: OnceCell<Shared> = OnceCell::const_new();
static SERIAL: Mutex<()> = Mutex::const_new(());

/// A backend on the shared database with stored views enabled, and the guard
/// that keeps the tests of this binary from overlapping. The backend is new
/// for each test: a pool's connections live on the runtime that opened them,
/// and every test has its own.
async fn setup() -> (Arc<PostgresBackend>, MutexGuard<'static, ()>) {
    let guard = SERIAL.lock().await;
    let shared = SHARED
        .get_or_init(|| async {
            let container = container_cleanup::with_cleanup_label(
                Postgres::default().with_tag("16-alpine").with_label(
                    "github.run_id",
                    std::env::var("GITHUB_RUN_ID").unwrap_or_default(),
                ),
            )
            .start()
            .await
            .expect("start PostgreSQL");
            let config = PostgresConfig {
                host: container.get_host().await.unwrap().to_string(),
                port: container.get_host_port_ipv4(5432).await.unwrap(),
                dbname: "postgres".into(),
                user: "postgres".into(),
                password: Some("postgres".into()),
                max_connections: 8,
                data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
                ..Default::default()
            };
            PostgresBackend::new(config.clone())
                .await
                .expect("backend")
                .init_schema()
                .await
                .expect("schema");
            Shared {
                config,
                _container: container,
            }
        })
        .await;
    let backend = Arc::new(
        PostgresBackend::new(shared.config.clone())
            .await
            .expect("backend"),
    );
    backend
        .enable_stored_views()
        .await
        .expect("enable stored views");
    // Tests count what a pass builds, and they run in no fixed order: build
    // whatever an earlier one stored and left unbuilt.
    backend
        .reconcile_stored_views()
        .await
        .expect("settle earlier tests");
    (backend, guard)
}

fn new_tenant() -> TenantContext {
    let id = format!("mv_{}", uuid::Uuid::new_v4().simple());
    TenantContext::new(TenantId::new(&id), TenantPermissions::full_access())
}

fn observations_view() -> Value {
    json!({
        "resourceType": "ViewDefinition", "id": "observations", "name": "observations",
        "resource": "Observation", "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "status", "path": "status", "type": "code"},
            {"name": "patient_id", "path": "subject.getReferenceKey(Patient)", "type": "string"},
            {"name": "value", "path": "value.ofType(Quantity).value", "type": "decimal"},
            {"name": "final", "path": "status = 'final'", "type": "boolean"}
        ]}]
    })
}

/// One row per category coding: several rows per resource, or none.
fn categories_view() -> Value {
    json!({
        "resourceType": "ViewDefinition", "id": "categories", "name": "categories",
        "resource": "Observation", "status": "active",
        "select": [{
            "column": [{"name": "observation_id", "path": "id", "type": "id"}],
            "select": [{"forEach": "category.coding", "column": [
                {"name": "code", "path": "code", "type": "code"}
            ]}]
        }]
    })
}

fn observation(id: &str, status: &str, patient: &str, value: f64, categories: &[&str]) -> Value {
    json!({
        "resourceType": "Observation", "id": id, "status": status,
        "subject": {"reference": format!("Patient/{patient}")},
        "code": {"coding": [{"system": "http://loinc.org", "code": "718-7"}]},
        "valueQuantity": {"value": value, "unit": "g/dL"},
        "category": [{"coding": categories.iter().map(|code| json!({"code": code})).collect::<Vec<_>>()}]
    })
}

async fn put(backend: &PostgresBackend, tenant: &TenantContext, resource: Value) {
    let resource_type = resource["resourceType"].as_str().unwrap().to_string();
    let id = resource["id"].as_str().unwrap().to_string();
    backend
        .create_or_update(tenant, &resource_type, &id, resource, FhirVersion::R4)
        .await
        .expect("write resource");
}

async fn seed(backend: &PostgresBackend, tenant: &TenantContext, views: &[Value]) {
    for patient in ["p1", "p2"] {
        put(
            backend,
            tenant,
            json!({"resourceType": "Patient", "id": patient}),
        )
        .await;
    }
    put(
        backend,
        tenant,
        observation("o1", "final", "p1", 13.5, &["laboratory"]),
    )
    .await;
    put(
        backend,
        tenant,
        observation("o2", "final", "p2", 9.0, &["laboratory", "exam"]),
    )
    .await;
    put(
        backend,
        tenant,
        observation("o3", "preliminary", "p1", 11.25, &[]),
    )
    .await;
    for view in views {
        put(backend, tenant, view.clone()).await;
    }
}

const JOIN_SQL: &str = "SELECT o.id, o.status, o.patient_id, o.value, o.final, c.code \
     FROM obs o LEFT JOIN cat c ON c.observation_id = o.id ORDER BY o.id, c.code";

/// Runs `sql` over `obs` and `cat`. With `stored`, the relations carry their
/// definition keys, so a ready stored view is read; without, every view is
/// compiled.
async fn query(
    backend: &PostgresBackend,
    tenant: &TenantContext,
    views: (&Value, &Value),
    sql: &str,
    filters: ViewFilters,
    stored: bool,
) -> Result<QueryResult, SqlQueryError> {
    let relation = |name: &str, label: &str, view: &Value| NativeRelation {
        name: name.to_string(),
        display: label.to_string(),
        labels: vec![label.to_string()],
        source: NativeRelationSource::View(view.clone()),
        definition_key: stored.then(|| view_definition_key(view)),
    };
    backend
        .sof_runner()
        .expect("runner")
        .run_sql_query(
            tenant,
            NativeSqlQuery {
                relations: vec![
                    relation("__sof_node_0", "obs", views.0),
                    relation("__sof_node_1", "cat", views.1),
                ],
                sql: sql.to_string(),
                bindings: Vec::new(),
                filters,
                max_rows: 10_000,
                timeout: Duration::from_secs(30),
            },
        )
        .await
}

fn rows(result: &QueryResult) -> Vec<String> {
    result.rows.iter().map(|row| format!("{row:?}")).collect()
}

/// Asserts the stored and the live run of `sql` agree, and returns the rows.
async fn assert_stored_matches_live(
    backend: &PostgresBackend,
    tenant: &TenantContext,
    views: (&Value, &Value),
    sql: &str,
    filters: ViewFilters,
) -> Vec<String> {
    let live = query(backend, tenant, views, sql, filters.clone(), false)
        .await
        .expect("live query");
    let stored = query(backend, tenant, views, sql, filters, true)
        .await
        .expect("stored query");
    assert_eq!(stored.columns, live.columns);
    assert_eq!(stored.column_types, live.column_types);
    // The planted marker is in no resource, so the live run never has it.
    let stored_rows: Vec<String> = rows(&stored)
        .into_iter()
        .filter(|row| !row.contains("\"marker\""))
        .collect();
    assert_eq!(stored_rows, rows(&live));
    stored_rows
}

async fn reconcile(
    backend: &PostgresBackend,
) -> helios_persistence::backends::postgres::StoredViewsReport {
    backend.reconcile_stored_views().await.expect("reconcile")
}

async fn catalog(
    backend: &PostgresBackend,
    tenant: &TenantContext,
    view_id: &str,
) -> Option<(String, Option<String>, Option<String>)> {
    let client = backend.get_client().await.expect("client");
    client
        .query_opt(
            "SELECT status, table_name, error FROM sof_stored_views WHERE tenant_id = $1 AND view_id = $2",
            &[&tenant.tenant_id().as_str(), &view_id],
        )
        .await
        .expect("catalog")
        .map(|row| (row.get(0), row.get(1), row.get(2)))
}

async fn table_of(backend: &PostgresBackend, tenant: &TenantContext, view_id: &str) -> String {
    let (status, table, error) = catalog(backend, tenant, view_id)
        .await
        .expect("catalog row");
    assert_eq!(status, "ready", "view {view_id}: {error:?}");
    format!("hfs_sof_views.\"{}\"", table.expect("table"))
}

/// Plants a row for a resource id no resource has in the `observations`
/// table, visible only to a query that reads the table.
async fn plant_marker(backend: &PostgresBackend, tenant: &TenantContext) {
    let table = table_of(backend, tenant, "observations").await;
    backend
        .get_client()
        .await
        .expect("client")
        .execute(
            &format!("INSERT INTO {table} (rid, c0, c1) VALUES ('marker', 'marker', 'planted')"),
            &[],
        )
        .await
        .expect("plant marker");
}

async fn sees_marker(
    backend: &PostgresBackend,
    tenant: &TenantContext,
    views: (&Value, &Value),
) -> bool {
    let result = query(
        backend,
        tenant,
        views,
        "SELECT count(*) AS n FROM obs WHERE id = 'marker'",
        ViewFilters::default(),
        true,
    )
    .await
    .expect("marker query");
    format!("{:?}", result.rows[0][0]).contains('1')
}

#[tokio::test]
async fn a_stored_view_gives_the_live_answer_and_follows_every_write() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[obs.clone(), cat.clone()]).await;
    let views = (&obs, &cat);

    // Not built yet: the query still answers, from the live path.
    assert!(catalog(&backend, &tenant, "observations").await.is_none());
    let before =
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await;
    assert_eq!(before.len(), 4, "{before:?}");

    let report = reconcile(&backend).await;
    assert_eq!((report.built, report.failed), (2, 0), "{report:?}");
    assert_eq!(
        reconcile(&backend).await.built,
        0,
        "a second pass builds nothing"
    );

    // The query now reads the tables.
    plant_marker(&backend, &tenant).await;
    assert!(sees_marker(&backend, &tenant, views).await);
    assert_eq!(
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await,
        before
    );
    assert_stored_matches_live(
        &backend,
        &tenant,
        views,
        "SELECT * FROM obs ORDER BY id",
        ViewFilters::default(),
    )
    .await;

    // Create, update (rows per resource change from 1 to 3), soft delete.
    put(
        &backend,
        &tenant,
        observation("o4", "final", "p2", 7.5, &["laboratory"]),
    )
    .await;
    let after_create =
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await;
    assert_eq!(after_create.len(), 5);
    put(
        &backend,
        &tenant,
        observation("o1", "amended", "p2", 1.0, &["a", "b", "c"]),
    )
    .await;
    let after_update =
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await;
    assert_eq!(after_update.len(), 7);
    assert!(
        after_update.iter().any(|row| row.contains("amended")),
        "{after_update:?}"
    );
    backend
        .delete(&tenant, "Observation", "o2")
        .await
        .expect("delete");
    let after_delete =
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await;
    assert_eq!(after_delete.len(), 5);
    // A deleted resource written again.
    put(
        &backend,
        &tenant,
        observation("o2", "final", "p1", 2.0, &["exam"]),
    )
    .await;
    assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default()).await;

    // A transaction's writes, and nothing of one that rolls back.
    let mut tx = backend
        .begin_transaction(&tenant, TransactionOptions::default())
        .await
        .expect("begin");
    tx.create(
        "Observation",
        observation("t1", "final", "p1", 3.0, &["laboratory"]),
    )
    .await
    .expect("create in transaction");
    Box::new(tx).commit().await.expect("commit");
    let mut tx = backend
        .begin_transaction(&tenant, TransactionOptions::default())
        .await
        .expect("begin");
    tx.create(
        "Observation",
        observation("t2", "final", "p1", 4.0, &["laboratory"]),
    )
    .await
    .expect("create in transaction");
    Box::new(tx).rollback().await.expect("rollback");
    let after_tx =
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await;
    assert!(
        after_tx.iter().any(|row| row.contains("\"t1\"")),
        "{after_tx:?}"
    );
    assert!(
        !after_tx.iter().any(|row| row.contains("\"t2\"")),
        "{after_tx:?}"
    );

    // Still the tables, all along: the marker was never rebuilt away.
    assert!(sees_marker(&backend, &tenant, views).await);

    // Another tenant's identical view and data are untouched by all of it.
    let other = new_tenant();
    seed(&backend, &other, &[obs.clone(), cat.clone()]).await;
    assert_eq!(reconcile(&backend).await.built, 2);
    assert_eq!(
        assert_stored_matches_live(&backend, &other, views, JOIN_SQL, ViewFilters::default()).await,
        before
    );
}

#[tokio::test]
async fn request_filters_select_the_same_rows_from_a_stored_view() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[obs.clone(), cat.clone()]).await;
    let views = (&obs, &cat);
    assert_eq!(reconcile(&backend).await.built, 2);
    plant_marker(&backend, &tenant).await;
    put(
        &backend,
        &tenant,
        json!({
            "resourceType": "Group", "id": "g1", "type": "person", "actual": true,
            "member": [{"entity": {"reference": "Patient/p2"}}]
        }),
    )
    .await;

    let patient = ViewFilters {
        patient: vec!["Patient/p1".to_string()],
        ..Default::default()
    };
    let of_p1 = assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, patient).await;
    assert_eq!(of_p1.len(), 2, "{of_p1:?}");

    let group = ViewFilters {
        group: vec!["Group/g1".to_string()],
        ..Default::default()
    };
    let of_group = assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, group).await;
    assert_eq!(of_group.len(), 2, "{of_group:?}");

    let empty_group = ViewFilters {
        group: vec!["Group/none".to_string()],
        ..Default::default()
    };
    assert!(
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, empty_group)
            .await
            .is_empty()
    );

    let cutoff = chrono::Utc::now();
    tokio::time::sleep(Duration::from_millis(20)).await;
    put(
        &backend,
        &tenant,
        observation("late", "final", "p1", 5.0, &["laboratory"]),
    )
    .await;
    let since = ViewFilters {
        since: Some(cutoff),
        ..Default::default()
    };
    let recent = assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, since).await;
    assert_eq!(recent.len(), 1, "{recent:?}");

    let version = ViewFilters {
        fhir_version: Some(FhirVersion::R4),
        ..Default::default()
    };
    assert_eq!(
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, version)
            .await
            .len(),
        5
    );
    // The marker's resource id matches no filter, and no filter rebuilt it.
    assert!(sees_marker(&backend, &tenant, views).await);
}

/// The `id` column of every row, sorted.
#[cfg(all(feature = "R4", feature = "R5"))]
fn ids(rows: &[String]) -> Vec<String> {
    let mut ids: Vec<String> = rows
        .iter()
        .map(|row| {
            row.split('"')
                .nth(1)
                .unwrap_or_else(|| panic!("no id in {row}"))
                .to_string()
        })
        .collect();
    ids.sort();
    ids
}

/// A stored table holds the rows of every FHIR version of its type; a run
/// restricted to one version reads that version's rows from the table
/// (#3409: the restriction is a plain scan of `resources`, not a fenced one).
#[cfg(all(feature = "R4", feature = "R5"))]
#[tokio::test]
async fn a_fhir_version_filter_reads_only_that_versions_rows_from_a_stored_view() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    // o1, o2 and o3 are R4.
    seed(&backend, &tenant, &[obs.clone(), cat.clone()]).await;
    for resource in [
        observation("r5a", "final", "p1", 4.0, &["laboratory"]),
        observation("r5b", "registered", "p2", 6.5, &[]),
    ] {
        let id = resource["id"].as_str().unwrap().to_string();
        backend
            .create_or_update(&tenant, "Observation", &id, resource, FhirVersion::R5)
            .await
            .expect("write R5 resource");
    }
    let views = (&obs, &cat);
    assert_eq!(reconcile(&backend).await.built, 2);
    let sql = "SELECT id, status FROM obs ORDER BY id";

    // Unrestricted: the stored table holds both versions.
    let every =
        assert_stored_matches_live(&backend, &tenant, views, sql, ViewFilters::default()).await;
    assert_eq!(ids(&every), ["o1", "o2", "o3", "r5a", "r5b"], "{every:?}");

    // Restricted to R4: exactly the R4 rows, from the stored table and live.
    let r4 = ViewFilters {
        fhir_version: Some(FhirVersion::R4),
        ..Default::default()
    };
    let of_r4 = assert_stored_matches_live(&backend, &tenant, views, sql, r4.clone()).await;
    assert_eq!(ids(&of_r4), ["o1", "o2", "o3"], "{of_r4:?}");
    assert_eq!(
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, r4.clone())
            .await
            .len(),
        4
    );

    // Change o3's status in the stored table only: the restricted run must
    // return it, so it read the table, not the live views.
    let table = table_of(&backend, &tenant, "observations").await;
    let changed = backend
        .get_client()
        .await
        .expect("client")
        .execute(
            &format!("UPDATE {table} SET c1 = 'stored-only' WHERE rid = 'o3'"),
            &[],
        )
        .await
        .expect("change a stored row");
    assert_eq!(changed, 1);
    let stored = query(&backend, &tenant, views, sql, r4, true)
        .await
        .expect("restricted stored query");
    let stored_rows = rows(&stored);
    assert_eq!(ids(&stored_rows), ["o1", "o2", "o3"], "{stored_rows:?}");
    assert!(
        stored_rows
            .iter()
            .any(|row| row.contains("\"o3\"") && row.contains("stored-only")),
        "{stored_rows:?}"
    );
}

#[tokio::test]
async fn a_changed_or_deleted_definition_replaces_or_drops_its_table() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[obs.clone(), cat.clone()]).await;
    assert_eq!(reconcile(&backend).await.built, 2);
    let first_table = table_of(&backend, &tenant, "observations").await;
    plant_marker(&backend, &tenant).await;

    // The edited view is not the one the table holds: live until rebuilt.
    let mut edited = obs.clone();
    edited["select"][0]["column"][1]["path"] = json!("subject.reference");
    put(&backend, &tenant, edited.clone()).await;
    let views = (&edited, &cat);
    assert!(!sees_marker(&backend, &tenant, views).await);
    let live =
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await;
    assert!(
        live.iter().any(|row| row.contains("Patient/p1")),
        "{live:?}"
    );

    let report = reconcile(&backend).await;
    assert_eq!((report.built, report.dropped), (1, 0), "{report:?}");
    let second_table = table_of(&backend, &tenant, "observations").await;
    assert_ne!(first_table, second_table);
    plant_marker(&backend, &tenant).await;
    assert!(sees_marker(&backend, &tenant, views).await);
    assert_eq!(
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await,
        live
    );

    backend
        .delete(&tenant, "ViewDefinition", "observations")
        .await
        .expect("delete view");
    let report = reconcile(&backend).await;
    assert_eq!((report.built, report.dropped), (0, 1), "{report:?}");
    assert!(catalog(&backend, &tenant, "observations").await.is_none());
    let client = backend.get_client().await.expect("client");
    let left: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_tables WHERE schemaname = 'hfs_sof_views'
              AND 'hfs_sof_views.\"' || tablename || '\"' = ANY($1)",
            &[&vec![first_table, second_table]],
        )
        .await
        .expect("tables")
        .get(0);
    assert_eq!(left, 0);
    // A query that still names the view runs it live.
    assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default()).await;
}

#[tokio::test]
async fn a_bulk_load_sends_queries_live_until_its_rebuild() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[obs.clone(), cat.clone()]).await;
    let views = (&obs, &cat);
    assert_eq!(reconcile(&backend).await.built, 2);
    plant_marker(&backend, &tenant).await;
    assert!(sees_marker(&backend, &tenant, views).await);

    // What a bulk-submit batch does: write with maintenance deferred.
    let mut tx = backend
        .begin_transaction(
            &tenant,
            TransactionOptions::default().defer_stored_views(true),
        )
        .await
        .expect("begin");
    tx.create(
        "Observation",
        observation("bulk1", "final", "p1", 6.0, &["laboratory"]),
    )
    .await
    .expect("bulk create");
    Box::new(tx).commit().await.expect("commit");

    // The tables miss `bulk1`, so no query reads them.
    assert!(!sees_marker(&backend, &tenant, views).await);
    let loaded =
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await;
    assert!(loaded.iter().any(|row| row.contains("bulk1")), "{loaded:?}");

    // Too soon after the last write: the load may still be running.
    let report = reconcile(&backend).await;
    assert_eq!(report.built, 0, "{report:?}");
    assert_eq!(report.waiting, 2, "{report:?}");

    // Once writes have been quiet, one rebuild per view.
    tokio::time::sleep(Duration::from_secs(11)).await;
    let report = reconcile(&backend).await;
    assert_eq!((report.built, report.waiting), (2, 0), "{report:?}");
    plant_marker(&backend, &tenant).await;
    assert!(sees_marker(&backend, &tenant, views).await);
    assert_eq!(
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await,
        loaded
    );
    // An ordinary write is maintained in place again.
    put(
        &backend,
        &tenant,
        observation("after", "final", "p2", 8.0, &[]),
    )
    .await;
    assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default()).await;
    assert!(sees_marker(&backend, &tenant, views).await);
}

#[tokio::test]
async fn a_view_that_fails_on_a_resource_fails_the_view_not_the_write() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    // Sound for the seeded data, a cast error for a non-numeric status.
    let brittle = json!({
        "resourceType": "ViewDefinition", "id": "brittle", "name": "brittle",
        "resource": "Observation", "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "n", "path": "status", "type": "integer"}
        ]}]
    });
    put(
        &backend,
        &tenant,
        json!({"resourceType": "Observation", "id": "n1", "status": "12"}),
    )
    .await;
    put(&backend, &tenant, brittle.clone()).await;
    assert_eq!(reconcile(&backend).await.built, 1);
    assert_eq!(
        catalog(&backend, &tenant, "brittle").await.unwrap().0,
        "ready"
    );

    // The write succeeds; the view is marked failed with the reason.
    put(
        &backend,
        &tenant,
        json!({"resourceType": "Observation", "id": "n2", "status": "final"}),
    )
    .await;
    assert!(
        backend
            .read(&tenant, "Observation", "n2")
            .await
            .expect("read")
            .is_some()
    );
    let (status, _, error) = catalog(&backend, &tenant, "brittle").await.unwrap();
    assert_eq!(status, "failed");
    let error = error.unwrap_or_default();
    assert!(error.contains("bigint"), "{error}");

    // Queries are back on the live path, where the same resource fails the
    // query, as it does without stored views.
    let relation = |stored: bool| NativeRelation {
        name: "__sof_node_0".to_string(),
        display: "brittle".to_string(),
        labels: vec!["b".to_string()],
        source: NativeRelationSource::View(brittle.clone()),
        definition_key: stored.then(|| view_definition_key(&brittle)),
    };
    for stored in [false, true] {
        let result = backend
            .sof_runner()
            .unwrap()
            .run_sql_query(
                &tenant,
                NativeSqlQuery {
                    relations: vec![relation(stored)],
                    sql: "SELECT id, n FROM b ORDER BY id".to_string(),
                    bindings: Vec::new(),
                    filters: ViewFilters::default(),
                    max_rows: 100,
                    timeout: Duration::from_secs(30),
                },
            )
            .await;
        assert!(
            matches!(result, Err(SqlQueryError::Database(_))),
            "stored={stored}: {:?}",
            result.err()
        );
    }
    // Not retried at once, and the failure is not counted as a build.
    let report = reconcile(&backend).await;
    assert_eq!((report.built, report.failed), (0, 0), "{report:?}");
}

#[tokio::test]
async fn a_view_the_compiler_cannot_store_is_recorded_and_runs_live() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let reserved = json!({
        "resourceType": "ViewDefinition", "id": "reserved", "name": "reserved",
        "resource": "Patient", "status": "active",
        "select": [{"column": [{"name": "hfs_stored_view_resource_key", "path": "id"}]}]
    });
    put(&backend, &tenant, reserved).await;
    let report = reconcile(&backend).await;
    assert_eq!((report.built, report.unsupported), (0, 1), "{report:?}");
    let (status, table, error) = catalog(&backend, &tenant, "reserved").await.unwrap();
    assert_eq!((status.as_str(), table), ("unsupported", None));
    assert!(error.unwrap_or_default().contains("reserved"));
    assert_eq!(reconcile(&backend).await.unsupported, 1);
}

/// Writers create, update and delete resources while the view is rebuilt
/// again and again (each edit of the definition is a rebuild). Whatever the
/// interleaving, the table that ends up `ready` holds exactly the live rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn writes_during_a_build_are_neither_lost_nor_doubled() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[obs.clone(), cat.clone()]).await;
    for i in 0..300 {
        put(
            &backend,
            &tenant,
            observation(
                &format!("base{i}"),
                "final",
                "p1",
                i as f64,
                &["laboratory", "exam"],
            ),
        )
        .await;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let mut writers = Vec::new();
    for writer in 0..4 {
        let (backend, tenant, stop) = (backend.clone(), tenant.clone(), stop.clone());
        writers.push(tokio::spawn(async move {
            let mut round = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let id = format!("w{writer}_{}", round % 40);
                match round % 5 {
                    // Rows per resource vary, so a doubled or stale row shows.
                    0 | 1 => {
                        put(
                            &backend,
                            &tenant,
                            observation(&id, "final", "p1", round as f64, &["a", "b"]),
                        )
                        .await
                    }
                    2 => {
                        put(
                            &backend,
                            &tenant,
                            observation(&id, "amended", "p2", round as f64, &["c"]),
                        )
                        .await
                    }
                    3 => {
                        let base = format!("base{}", (round as usize * 7 + writer) % 300);
                        put(
                            &backend,
                            &tenant,
                            observation(&base, "amended", "p2", round as f64, &["x", "y", "z"]),
                        )
                        .await
                    }
                    _ => {
                        let _ = backend.delete(&tenant, "Observation", &id).await;
                    }
                }
                round += 1;
            }
        }));
    }

    let mut current = obs.clone();
    let mut builds = 0;
    for round in 0..12 {
        current["description"] = json!(format!("revision {round}"));
        put(&backend, &tenant, current.clone()).await;
        let report = reconcile(&backend).await;
        assert_eq!(report.failed, 0, "{report:?}");
        builds += report.built;
    }
    assert!(builds >= 12, "{builds} builds");
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        writer.await.expect("writer");
    }

    let views = (&current, &cat);
    plant_marker(&backend, &tenant).await;
    assert!(sees_marker(&backend, &tenant, views).await);
    backend
        .get_client()
        .await
        .unwrap()
        .execute(
            &format!(
                "DELETE FROM {} WHERE rid = 'marker'",
                table_of(&backend, &tenant, "observations").await
            ),
            &[],
        )
        .await
        .unwrap();
    let all =
        assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default())
            .await;
    assert!(all.len() > 600, "{} rows", all.len());
    assert_stored_matches_live(
        &backend,
        &tenant,
        views,
        "SELECT count(*) AS n, count(DISTINCT id) AS ids, sum(value) AS total FROM obs",
        ViewFilters::default(),
    )
    .await;
}

/// The row cap is a `LIMIT` around the statement (so PostgreSQL may plan it
/// in parallel). The statement's order, its own `LIMIT`, a top-level `WITH`
/// and repeated column names all survive the wrapper.
#[tokio::test]
async fn the_row_cap_keeps_order_columns_and_the_querys_own_limit() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[obs.clone(), cat.clone()]).await;
    let run = |sql: &'static str, max_rows: usize| {
        let (backend, tenant, obs) = (backend.clone(), tenant.clone(), obs.clone());
        async move {
            backend
                .sof_runner()
                .unwrap()
                .run_sql_query(
                    &tenant,
                    NativeSqlQuery {
                        relations: vec![NativeRelation {
                            name: "__sof_node_0".to_string(),
                            display: "obs".to_string(),
                            labels: vec!["obs".to_string()],
                            source: NativeRelationSource::View(obs.clone()),
                            definition_key: None,
                        }],
                        sql: sql.to_string(),
                        bindings: Vec::new(),
                        filters: ViewFilters::default(),
                        max_rows,
                        timeout: Duration::from_secs(30),
                    },
                )
                .await
                .expect("query")
        }
    };
    let capped = run("SELECT id FROM obs ORDER BY id DESC", 2).await;
    assert_eq!(
        rows(&capped),
        [r#"[Some(String("o3"))]"#, r#"[Some(String("o2"))]"#]
    );
    let own_limit = run("SELECT id FROM obs ORDER BY id LIMIT 1 OFFSET 1", 100).await;
    assert_eq!(rows(&own_limit), [r#"[Some(String("o2"))]"#]);
    let with = run(
        "WITH f AS (SELECT id, status FROM obs WHERE final) SELECT a.id, b.id, a.status \
         FROM f a JOIN f b ON a.id = b.id ORDER BY 1 DESC",
        100,
    )
    .await;
    assert_eq!(with.columns, ["id", "id", "status"]);
    assert_eq!(with.rows.len(), 2);
    assert!(rows(&with)[0].contains("o2"), "{:?}", rows(&with));
    assert!(run("SELECT id FROM obs", 0).await.rows.is_empty());
}

/// Last by name on purpose is not possible, so this test restores what it
/// removes: the other tests need the triggers.
#[tokio::test]
async fn disabling_removes_the_triggers_tables_and_catalog() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[obs.clone(), cat.clone()]).await;
    assert_eq!(reconcile(&backend).await.built, 2);

    assert!(backend.disable_stored_views().await.expect("disable"));
    assert!(!backend.disable_stored_views().await.expect("disable again"));
    let client = backend.get_client().await.expect("client");
    let left: i64 = client
        .query_one(
            "SELECT (SELECT count(*) FROM pg_trigger WHERE tgname LIKE 'hfs_sof_views%')
                  + (SELECT count(*) FROM pg_namespace WHERE nspname = 'hfs_sof_views')
                  + (SELECT count(*) FROM pg_class WHERE relname LIKE 'sof_stored_view%')
                  + (SELECT count(*) FROM pg_proc WHERE proname LIKE 'hfs_sof_views%')",
            &[],
        )
        .await
        .expect("leftovers")
        .get(0);
    assert_eq!(left, 0);
    drop(client);
    assert!(reconcile(&backend).await.skipped);

    // Writes and queries work as they did before the feature existed.
    put(
        &backend,
        &tenant,
        observation("plain", "final", "p1", 1.0, &["laboratory"]),
    )
    .await;
    assert_stored_matches_live(
        &backend,
        &tenant,
        (&obs, &cat),
        JOIN_SQL,
        ViewFilters::default(),
    )
    .await;

    // Everything was dropped, so this pass rebuilds every tenant's views.
    backend.enable_stored_views().await.expect("enable again");
    assert!(reconcile(&backend).await.built >= 2);
    table_of(&backend, &tenant, "observations").await;
    table_of(&backend, &tenant, "categories").await;
    assert_stored_matches_live(
        &backend,
        &tenant,
        (&obs, &cat),
        JOIN_SQL,
        ViewFilters::default(),
    )
    .await;
}

/// What the server runs beside the backend: the listener, and a reconcile
/// pass whenever it reports a written ViewDefinition. Returns once the
/// listener is listening.
async fn run_reconciler_on_writes(backend: &Arc<PostgresBackend>) {
    let listener = backend.clone();
    tokio::spawn(async move {
        let result = listener.listen_stored_views().await;
        panic!("listener ended: {result:?}");
    });
    // The listener asks for one pass when it starts listening.
    tokio::time::timeout(Duration::from_secs(10), backend.stored_views_changed())
        .await
        .expect("listener started");
    let reconciler = backend.clone();
    tokio::spawn(async move {
        loop {
            reconciler.stored_views_changed().await;
            let _ = reconciler.reconcile_stored_views().await;
        }
    });
}

#[tokio::test]
async fn a_written_view_definition_is_announced_and_other_writes_are_not() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let listener = backend.clone();
    tokio::spawn(async move {
        let result = listener.listen_stored_views().await;
        panic!("listener ended: {result:?}");
    });
    let changed = |limit: Duration| {
        let backend = backend.clone();
        async move {
            tokio::time::timeout(limit, backend.stored_views_changed())
                .await
                .is_ok()
        }
    };
    assert!(changed(Duration::from_secs(10)).await, "listening");

    put(
        &backend,
        &tenant,
        observation("o1", "final", "p1", 1.0, &[]),
    )
    .await;
    assert!(!changed(Duration::from_millis(500)).await, "an Observation");

    put(&backend, &tenant, observations_view()).await;
    assert!(changed(Duration::from_secs(5)).await, "a created view");
    backend
        .delete(&tenant, "ViewDefinition", "observations")
        .await
        .expect("delete");
    assert!(changed(Duration::from_secs(5)).await, "a deleted view");

    // A transaction that rolls back announces nothing.
    let mut tx = backend
        .begin_transaction(&tenant, TransactionOptions::default())
        .await
        .expect("begin");
    tx.create("ViewDefinition", categories_view())
        .await
        .expect("create in transaction");
    Box::new(tx).rollback().await.expect("rollback");
    assert!(!changed(Duration::from_millis(500)).await, "a rollback");
}

/// The case the wait exists for: a client stores a ViewDefinition and runs a
/// SQL Query over it at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_query_right_after_the_write_waits_for_the_table_and_reads_it() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[]).await;
    run_reconciler_on_writes(&backend).await;
    backend.set_stored_views_wait(Duration::from_secs(20));

    put(&backend, &tenant, obs.clone()).await;
    put(&backend, &tenant, cat.clone()).await;
    let views = (&obs, &cat);
    let stored = query(
        &backend,
        &tenant,
        views,
        JOIN_SQL,
        ViewFilters::default(),
        true,
    )
    .await
    .expect("stored query");
    // Both tables were ready when the query stopped waiting.
    table_of(&backend, &tenant, "observations").await;
    table_of(&backend, &tenant, "categories").await;
    assert_eq!(stored.rows.len(), 4);
    assert_stored_matches_live(&backend, &tenant, views, JOIN_SQL, ViewFilters::default()).await;

    // An edit is a new table: the query after it waits for that one.
    let before = table_of(&backend, &tenant, "observations").await;
    let mut edited = obs.clone();
    edited["select"][0]["column"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "code", "path": "code.coding.first().code", "type": "code"}));
    put(&backend, &tenant, edited.clone()).await;
    let views = (&edited, &cat);
    let result = query(
        &backend,
        &tenant,
        views,
        "SELECT id, code FROM obs ORDER BY id",
        ViewFilters::default(),
        true,
    )
    .await
    .expect("query of the edited view");
    assert_ne!(table_of(&backend, &tenant, "observations").await, before);
    assert!(rows(&result)[0].contains("718-7"), "{:?}", rows(&result));
    plant_marker(&backend, &tenant).await;
    assert!(sees_marker(&backend, &tenant, views).await);
}

/// Nothing builds tables in this test, so every wait runs to its end, and a
/// query that must not wait shows by returning at once.
#[tokio::test]
async fn a_query_waits_only_while_a_table_may_be_on_its_way() {
    let (backend, _guard) = setup().await;
    let tenant = new_tenant();
    let (obs, cat) = (observations_view(), categories_view());
    seed(&backend, &tenant, &[]).await;
    let timed = |views: (Value, Value), stored: bool| {
        let (backend, tenant) = (backend.clone(), tenant.clone());
        async move {
            let started = std::time::Instant::now();
            let result = query(
                &backend,
                &tenant,
                (&views.0, &views.1),
                JOIN_SQL,
                ViewFilters::default(),
                stored,
            )
            .await
            .expect("query");
            (started.elapsed(), rows(&result))
        }
    };
    let both = || (obs.clone(), cat.clone());
    let short = Duration::from_millis(1500);

    // Not stored: an inline view has no table coming.
    backend.set_stored_views_wait(Duration::from_secs(3));
    let (elapsed, _) = timed(both(), true).await;
    assert!(elapsed < short, "inline views: {elapsed:?}");

    // Stored a moment ago and never built: waits out the window, then
    // answers from the live path.
    put(&backend, &tenant, obs.clone()).await;
    put(&backend, &tenant, cat.clone()).await;
    let (_, live) = timed(both(), false).await;
    let (elapsed, waited) = timed(both(), true).await;
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(8),
        "new views: {elapsed:?}"
    );
    assert_eq!(waited, live);
    // The window is counted from the write, so it is over now.
    let (elapsed, _) = timed(both(), true).await;
    assert!(elapsed < short, "after the window: {elapsed:?}");

    // The same definition under an id that is stored with other content.
    let mut other = obs.clone();
    other["description"] = json!("not what is stored");
    put(&backend, &tenant, obs.clone()).await;
    let (elapsed, _) = timed((other, cat.clone()), true).await;
    assert!(elapsed < short, "other content: {elapsed:?}");

    // Zero never waits, even inside the window of that last write.
    backend.set_stored_views_wait(Duration::ZERO);
    let (elapsed, _) = timed(both(), true).await;
    assert!(elapsed < short, "wait of zero: {elapsed:?}");

    // A view that cannot be stored, a failed one and a type a bulk load is
    // writing have no table coming either.
    backend.set_stored_views_wait(Duration::from_secs(3));
    let reserved = json!({
        "resourceType": "ViewDefinition", "id": "observations", "name": "observations",
        "resource": "Observation", "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "hfs_stored_view_resource_key", "path": "status"}
        ]}]
    });
    put(&backend, &tenant, reserved.clone()).await;
    reconcile(&backend).await;
    let (status, _, _) = catalog(&backend, &tenant, "observations").await.unwrap();
    assert_eq!(status, "unsupported");
    let started = std::time::Instant::now();
    let _ = query(
        &backend,
        &tenant,
        (&reserved, &cat),
        "SELECT count(*) AS n FROM cat",
        ViewFilters::default(),
        true,
    )
    .await;
    assert!(
        started.elapsed() < short,
        "unsupported: {:?}",
        started.elapsed()
    );

    backend
        .get_client()
        .await
        .unwrap()
        .execute(
            "UPDATE sof_stored_views SET status = 'failed', table_name = NULL
              WHERE tenant_id = $1 AND view_id = 'categories'",
            &[&tenant.tenant_id().as_str()],
        )
        .await
        .unwrap();
    put(&backend, &tenant, obs.clone()).await;
    assert_eq!(reconcile(&backend).await.built, 1);
    put(&backend, &tenant, cat.clone()).await;
    let (elapsed, _) = timed(both(), true).await;
    assert!(elapsed < short, "failed view: {elapsed:?}");

    let mut tx = backend
        .begin_transaction(
            &tenant,
            TransactionOptions::default().defer_stored_views(true),
        )
        .await
        .expect("begin");
    tx.create(
        "Observation",
        observation("bulk1", "final", "p1", 6.0, &["laboratory"]),
    )
    .await
    .expect("bulk create");
    Box::new(tx).commit().await.expect("commit");
    let mut edited = obs.clone();
    edited["description"] = json!("edited during a load");
    put(&backend, &tenant, edited.clone()).await;
    let (elapsed, _) = timed((edited, cat.clone()), true).await;
    assert!(elapsed < short, "during a bulk load: {elapsed:?}");

    // The other tests count what a pass builds: leave it nothing of this one.
    for view in ["observations", "categories"] {
        backend
            .delete(&tenant, "ViewDefinition", view)
            .await
            .expect("delete view");
    }
    backend
        .get_client()
        .await
        .unwrap()
        .execute(
            "DELETE FROM sof_stored_view_stale WHERE tenant_id = $1",
            &[&tenant.tenant_id().as_str()],
        )
        .await
        .unwrap();
    assert_eq!(reconcile(&backend).await.dropped, 2);
}
