//! Plan tests pinning the PostgreSQL narrow-projection barrier
//! (`generate_series(1, 1)` in `native_query::compose`) on PostgreSQL 16 and
//! PostgreSQL 18.
//!
//! If a future PostgreSQL release changes how targetlist SRFs interact with
//! subquery pull-up, distinct-value estimation, parallelism, or predicate
//! pushdown, these tests fail loudly against both major versions.

use std::time::Duration;

use helios_fhir::FhirVersion;
use serde_json::{Value, json};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio_postgres::NoTls;

use crate::core::sof_runner::{
    NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder, ViewFilters,
};

use super::super::compiler::SqlDialect;
use super::super::native_query::compose;
use super::{bind, wrap_peek_order};

async fn start_pg(
    tag: &str,
) -> (
    testcontainers::ContainerAsync<Postgres>,
    tokio_postgres::Client,
) {
    let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
    let container = crate::container_cleanup::with_cleanup_label(
        Postgres::default()
            .with_tag(tag)
            .with_label("github.run_id", &run_id),
    )
    .start()
    .await
    .unwrap_or_else(|e| panic!("start PostgreSQL {tag}: {e}"));
    let host = container.get_host().await.expect("host").to_string();
    let port = container.get_host_port_ipv4(5432).await.expect("port");
    let (client, connection) = tokio_postgres::connect(
        &format!("host={host} port={port} dbname=postgres user=postgres password=postgres"),
        NoTls,
    )
    .await
    .expect("connect to PostgreSQL");
    tokio::spawn(connection);
    (container, client)
}

async fn seed_resources(client: &tokio_postgres::Client) {
    client
        .batch_execute(
            "CREATE TABLE resources (
                 tenant_id TEXT NOT NULL,
                 resource_type TEXT NOT NULL,
                 id TEXT NOT NULL,
                 version_id TEXT NOT NULL,
                 data JSONB NOT NULL,
                 last_updated TIMESTAMPTZ NOT NULL DEFAULT now(),
                 is_deleted BOOLEAN NOT NULL DEFAULT FALSE,
                 fhir_version TEXT NOT NULL DEFAULT '4.0',
                 PRIMARY KEY (tenant_id, resource_type, id)
             );
             INSERT INTO resources (tenant_id, resource_type, id, version_id, data)
             SELECT 't', 'Observation', 'obs-' || i, '1',
                    jsonb_build_object(
                        'resourceType', 'Observation',
                        'id', 'obs-' || i,
                        'status', 'final',
                        'subject', jsonb_build_object('reference', 'Patient/p-' || (i % 4000)),
                        'category', jsonb_build_array(jsonb_build_object(
                            'coding', jsonb_build_array(jsonb_build_object('code', 'cat-' || (i % 10)))
                        )),
                        'note', repeat('x', 1200)
                    )
             FROM generate_series(1, 50000) AS i;
             INSERT INTO resources (tenant_id, resource_type, id, version_id, data)
             SELECT 't', 'Condition', 'cond-' || i, '1',
                    jsonb_build_object(
                        'resourceType', 'Condition',
                        'id', 'cond-' || i,
                        'subject', jsonb_build_object('reference', 'Patient/p-' || (i % 4000)),
                        'code', jsonb_build_object('text', 'cond-' || (i % 20)),
                        'note', repeat('y', 1200)
                    )
             FROM generate_series(1, 30000) AS i;
             ANALYZE resources;",
        )
        .await
        .expect("seed resources table");
}

fn obs_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{
            "column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "subject_ref", "path": "subject.reference", "type": "string"},
                {"name": "category_code", "path": "category.first().coding.first().code", "type": "code"}
            ]
        }]
    })
}

fn cond_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Condition",
        "status": "active",
        "select": [{
            "column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "subject_ref", "path": "subject.reference", "type": "string"},
                {"name": "code_text", "path": "code.text", "type": "string"}
            ]
        }]
    })
}

async fn explain_composed(
    client: &mut tokio_postgres::Client,
    relations: Vec<NativeRelation>,
    sql: &str,
) -> Value {
    let query = NativeSqlQuery {
        relations,
        sql: sql.to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 1000,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };
    let composed = compose(
        SqlDialect::Postgres,
        FhirVersion::default_enabled(),
        "t",
        &query,
        |_| async { Ok(Vec::new()) },
    )
    .await
    .expect("compose SQL query");
    let wrapped = wrap_peek_order(&composed.sql, query.peek_order, query.max_rows);
    let explain_sql = format!("EXPLAIN (FORMAT JSON)\n{wrapped}");
    let tx = client
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .expect("begin");
    // Pin planner behavior with enable_nestloop explicitly ON (PG default).
    let nestloop: String = tx
        .query_one("SHOW enable_nestloop", &[])
        .await
        .expect("SHOW enable_nestloop")
        .get(0);
    assert_eq!(nestloop, "on");
    let stmt = tx.prepare(&explain_sql).await.expect("prepare EXPLAIN");
    let boxed = bind(composed.params);
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = boxed
        .iter()
        .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let plan: Value = tx.query_one(&stmt, &refs).await.expect("EXPLAIN").get(0);
    tx.rollback().await.expect("rollback");
    plan[0]["Plan"].clone()
}

fn topmost_join(node: &Value) -> Option<String> {
    if node.get("Join Type").is_some() {
        return node
            .get("Node Type")
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    node.get("Plans")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(topmost_join)
}

fn max_workers_planned(node: &Value) -> u64 {
    let own = node
        .get("Workers Planned")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let children = node
        .get("Plans")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(max_workers_planned)
        .max()
        .unwrap_or(0);
    own.max(children)
}

fn find_node<'a>(node: &'a Value, pred: &dyn Fn(&Value) -> bool) -> Option<&'a Value> {
    if pred(node) {
        return Some(node);
    }
    node.get("Plans")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|child| find_node(child, pred))
}

fn two_relations() -> Vec<NativeRelation> {
    vec![
        NativeRelation {
            name: "__sof_node_0".to_string(),
            display: "obs".to_string(),
            labels: vec!["obs".to_string()],
            source: NativeRelationSource::View(obs_view()),
            slice: None,
        },
        NativeRelation {
            name: "__sof_node_1".to_string(),
            display: "cond".to_string(),
            labels: vec!["cond".to_string()],
            source: NativeRelationSource::View(cond_view()),
            slice: None,
        },
    ]
}

async fn assert_barrier_plan_guarantees(tag: &str) {
    let (_container, mut client) = start_pg(tag).await;
    seed_resources(&client).await;

    // 1. Grouped view join: must hash/merge join (never Nested Loop), use
    //    parallel workers > 0, and estimate > 1 group on the aggregated view.
    let grouped_plan = explain_composed(
        &mut client,
        two_relations(),
        "SELECT count(b.n) FROM obs a \
         JOIN (SELECT subject_ref, count(*) AS n FROM cond GROUP BY subject_ref) b \
           ON b.subject_ref = a.subject_ref",
    )
    .await;
    let grouped_join = topmost_join(&grouped_plan).expect("topmost join in grouped plan");
    assert!(
        grouped_join == "Hash Join" || grouped_join == "Merge Join",
        "PG {tag}: expected Hash/Merge Join with enable_nestloop=on, got {grouped_join}\n{grouped_plan}"
    );
    assert!(
        max_workers_planned(&grouped_plan) > 0,
        "PG {tag}: expected parallel workers > 0 on grouped join\n{grouped_plan}"
    );
    let agg_node = find_node(&grouped_plan, &|n| {
        n.get("Group Key").is_some()
            && matches!(
                n.get("Node Type").and_then(Value::as_str),
                Some("Aggregate" | "HashAggregate" | "GroupAggregate")
            )
    })
    .unwrap_or_else(|| panic!("PG {tag}: expected grouped aggregate node\n{grouped_plan}"));
    let est_groups = agg_node
        .get("Plan Rows")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    assert!(
        est_groups > 1.0,
        "PG {tag}: group estimate collapsed to {est_groups}\n{grouped_plan}"
    );

    // 2. Ungrouped two-view join: must hash/merge join, use parallel workers > 0,
    //    and keep the full ~1.3 KB `data` JSONB out of the Hash/Sort nodes.
    let ungrouped_plan = explain_composed(
        &mut client,
        two_relations(),
        "SELECT o.category_code, count(*) AS n \
         FROM obs o JOIN cond c ON c.subject_ref = o.subject_ref \
         GROUP BY 1",
    )
    .await;
    let ungrouped_join = topmost_join(&ungrouped_plan).expect("topmost join in ungrouped plan");
    assert!(
        ungrouped_join == "Hash Join" || ungrouped_join == "Merge Join",
        "PG {tag}: expected Hash/Merge Join on ungrouped join, got {ungrouped_join}\n{ungrouped_plan}"
    );
    assert!(
        max_workers_planned(&ungrouped_plan) > 0,
        "PG {tag}: expected parallel workers > 0 on ungrouped join\n{ungrouped_plan}"
    );
    if let Some(hash_node) = find_node(&ungrouped_plan, &|n| {
        matches!(
            n.get("Node Type").and_then(Value::as_str),
            Some("Hash" | "Parallel Hash")
        )
    }) {
        let width = hash_node
            .get("Plan Width")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        assert!(
            width < 256,
            "PG {tag}: Hash node carried wide tuples (width={width}), JSONB leaked past barrier\n{ungrouped_plan}"
        );
    }

    // 3. Outer WHERE predicate still pushes down past the barrier into the
    //    `jsonb_extract_path` Function Scan.
    let filter_plan = explain_composed(
        &mut client,
        vec![two_relations().remove(0)],
        "SELECT * FROM obs WHERE category_code = 'cat-0' LIMIT 50",
    )
    .await;
    let pushed_fn = find_node(&filter_plan, &|n| {
        n.get("Node Type").and_then(Value::as_str) == Some("Function Scan")
            && n.get("Function Name").and_then(Value::as_str) == Some("jsonb_extract_path")
            && n.get("Filter")
                .and_then(Value::as_str)
                .is_some_and(|f| f.contains("cat-0"))
    });
    assert!(
        pushed_fn.is_some(),
        "PG {tag}: outer WHERE predicate did not push down to jsonb_extract_path\n{filter_plan}"
    );

    // 4. `SELECT *` exposes only the view's declared columns (barrier is hidden).
    let query = NativeSqlQuery {
        relations: vec![two_relations().remove(0)],
        sql: "SELECT * FROM obs LIMIT 1".to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 1,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };
    let composed = compose(
        SqlDialect::Postgres,
        FhirVersion::default_enabled(),
        "t",
        &query,
        |_| async { Ok(Vec::new()) },
    )
    .await
    .expect("compose SELECT *");
    let wrapped = wrap_peek_order(&composed.sql, query.peek_order, query.max_rows);
    let stmt = client.prepare(&wrapped).await.expect("prepare SELECT *");
    let col_names: Vec<&str> = stmt.columns().iter().map(|c| c.name()).collect();
    assert_eq!(col_names, vec!["id", "subject_ref", "category_code"]);

    // 5. Top-level `forEach` over `r.data` must not wrap `jsonb_array_elements`
    //    in a 0%-hit-rate `Memoize` keyed on the detoasted resource JSONB.
    let foreach_view = json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Observation",
        "select": [{
            "column": [
                { "name": "id", "path": "id", "type": "string" },
                { "name": "subject_ref", "path": "subject.reference", "type": "string" }
            ],
            "select": [{
                "forEach": "category",
                "column": [
                    { "name": "cat_code", "path": "coding.first().code", "type": "code" }
                ]
            }]
        }]
    });
    let foreach_plan = explain_composed(
        &mut client,
        vec![NativeRelation {
            name: "__sof_node_0".to_string(),
            display: "obs_cats".to_string(),
            labels: vec!["obs_cats".to_string()],
            source: NativeRelationSource::View(foreach_view),
            slice: None,
        }],
        "SELECT count(*), count(cat_code) FROM obs_cats",
    )
    .await;
    let memoize = find_node(&foreach_plan, &|n| {
        n.get("Node Type").and_then(Value::as_str) == Some("Memoize")
    });
    assert!(
        memoize.is_none(),
        "PG {tag}: unexpected Memoize on root forEach over r.data\n{foreach_plan}"
    );
}

#[tokio::test]
async fn narrow_projection_barrier_pins_hash_join_and_parallelism_on_pg16() {
    assert_barrier_plan_guarantees("16-alpine").await;
}

#[tokio::test]
async fn narrow_projection_barrier_pins_hash_join_and_parallelism_on_pg18() {
    assert_barrier_plan_guarantees("18-alpine").await;
}
