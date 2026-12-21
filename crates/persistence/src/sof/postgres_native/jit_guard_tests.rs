//! Transaction-scoped JIT threshold, PostgreSQL 18+ join nestloop guard, and
//! peek settings against real PostgreSQL:
//! - `jit_above_cost`, `jit_inline_above_cost`, and `jit_optimize_above_cost`
//!   are raised to `50_000_000` across PostgreSQL 16 and 18 and end with the
//!   statement's transaction;
//! - `enable_nestloop` stays `on` for non-join, peek, export, sliced, and
//!   compartment-filtered statements on all versions, stays `on` on PostgreSQL
//!   16 even for join statements, and turns `off` transaction-locally on
//!   PostgreSQL 18+ for full unfiltered join statements (keeping `Hash Join` /
//!   `Merge Join`, parallel plans, and root cost below the 50M JIT threshold);
//! - peek statements keep `max_parallel_workers_per_gather = 0`;
//! - pooled connections retain default settings after both clean completion
//!   and runtime errors.

use std::sync::atomic::{AtomicI64, Ordering};

use super::super::{DEFAULT_SOF_PG_DECORRELATE, DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION};
use super::*;
use crate::core::sof_runner::NativeRelationSource;
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio_postgres::NoTls;

async fn start_pg(
    tag: &str,
) -> (
    testcontainers::ContainerAsync<Postgres>,
    tokio_postgres::Client,
    Pool,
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
    let mut cfg = deadpool_postgres::Config::new();
    cfg.host = Some(host);
    cfg.port = Some(port);
    cfg.dbname = Some("postgres".to_string());
    cfg.user = Some("postgres".to_string());
    cfg.password = Some("postgres".to_string());
    // Single pooled connection so post-test SHOW checks prove zero GUC leakage
    // on the exact session used by `explain_sql_query` and `run_sql_query`.
    cfg.pool = Some(deadpool_postgres::PoolConfig::new(1));
    let pool = cfg.create_pool(None, NoTls).expect("create pool");
    (container, client, pool)
}

async fn show(client: &tokio_postgres::Client, setting: &str) -> String {
    client
        .query_one(&format!("SHOW {setting}"), &[])
        .await
        .expect("SHOW")
        .get(0)
}

/// The `statement_timeout` in force on `tx`, in milliseconds, or `-1` when it
/// cannot be read. PostgreSQL prints the setting with its unit (`1500ms`,
/// `1s`), and a bare number is milliseconds.
async fn statement_timeout_ms(tx: &tokio_postgres::Transaction<'_>) -> i64 {
    let Ok(row) = tx
        .query_one(
            "SELECT pg_catalog.current_setting('statement_timeout', false)",
            &[],
        )
        .await
    else {
        return -1;
    };
    let shown: String = row.get(0);
    let millis = if let Some(ms) = shown.strip_suffix("ms") {
        ms.trim().parse::<i64>().ok()
    } else if let Some(secs) = shown.strip_suffix('s') {
        secs.trim().parse::<i64>().ok().map(|v| v * 1_000)
    } else {
        shown.trim().parse::<i64>().ok()
    };
    millis.unwrap_or(-1)
}

/// `enable_nestloop`, `jit`, `jit_*_above_cost`, and
/// `max_parallel_workers_per_gather` as the statement sees them, through
/// `execute`.
async fn settings_seen_by_the_statement(
    client: &mut tokio_postgres::Client,
    with_deadline: bool,
    disable_parallel: bool,
    disable_nestloop: bool,
) -> Vec<Option<Value>> {
    let tx = client
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .expect("begin");
    apply_planner_guards_raw(&tx, disable_nestloop)
        .await
        .expect("planner guards");
    let timeout = Duration::from_secs(30);
    let deadline = with_deadline.then(|| Instant::now() + timeout);
    let result = match execute(
        &tx,
        "SELECT current_setting('enable_nestloop') AS nestloop, \
         current_setting('jit') AS jit, \
         current_setting('jit_above_cost')::double precision::bigint::text AS jit_above, \
         current_setting('jit_inline_above_cost')::double precision::bigint::text AS jit_inline, \
         current_setting('jit_optimize_above_cost')::double precision::bigint::text AS jit_optimize, \
         current_setting('max_parallel_workers_per_gather') AS parallel",
        Vec::new(),
        10,
        timeout,
        deadline,
        disable_parallel,
        30,
        PeekOrder::Preserve,
    )
    .await
    {
        Ok(result) => result,
        Err(Failure::Postgres(e)) => panic!("the statement fails: {e}"),
        Err(Failure::Query(e)) => panic!("the statement fails: {e}"),
    };
    tx.rollback().await.expect("rollback");
    result.rows.into_iter().next().expect("one row")
}

fn text(value: &str) -> Option<Value> {
    Some(Value::String(value.to_string()))
}

fn plan_has_disabled_node(plan: &Value) -> bool {
    if plan.get("Disabled").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(children) = plan.get("Plans").and_then(Value::as_array) {
        return children.iter().any(plan_has_disabled_node);
    }
    false
}

fn plan_root_cost(explain: &Value) -> f64 {
    explain
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|top| top.get("Plan"))
        .and_then(|p| p.get("Total Cost"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

fn explain_has_disabled_node(explain: &Value) -> bool {
    explain
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|top| top.get("Plan"))
        .is_some_and(plan_has_disabled_node)
}

/// Topmost join node in the plan, skipping mandatory `Nested Loop` ->
/// `Function Scan` (`jsonb_extract_path`) detoast fences.
fn topmost_user_join(node: &Value) -> Option<String> {
    let nt = node.get("Node Type").and_then(Value::as_str)?;
    if matches!(nt, "Hash Join" | "Merge Join") {
        return Some(nt.to_string());
    }
    if nt == "Nested Loop" {
        let is_detoast_fence =
            node.get("Plans")
                .and_then(Value::as_array)
                .is_some_and(|children| {
                    children.iter().any(|c| {
                        c.get("Node Type").and_then(Value::as_str) == Some("Function Scan")
                            && c.get("Function Name").and_then(Value::as_str)
                                == Some("jsonb_extract_path")
                    })
                });
        if !is_detoast_fence {
            return Some(nt.to_string());
        }
    }
    if let Some(children) = node.get("Plans").and_then(Value::as_array) {
        for child in children {
            if let Some(found) = topmost_user_join(child) {
                return Some(found);
            }
        }
    }
    None
}

fn max_workers_planned(node: &Value) -> u64 {
    let own = node
        .get("Workers Planned")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let children_max = node
        .get("Plans")
        .and_then(Value::as_array)
        .map(|cs| cs.iter().map(max_workers_planned).max().unwrap_or(0))
        .unwrap_or(0);
    own.max(children_max)
}

async fn assert_jit_guard_behavior(tag: &str, expect_nestloop_off_for_joins: bool) {
    let (_container, mut client, pool) = start_pg(tag).await;
    assert_eq!(show(&client, "enable_nestloop").await, "on");
    assert_eq!(show(&client, "jit").await, "on");
    let default_jit_above = show(&client, "jit_above_cost").await;
    let default_jit_inline = show(&client, "jit_inline_above_cost").await;
    let default_jit_optimize = show(&client, "jit_optimize_above_cost").await;
    let default_parallel = show(&client, "max_parallel_workers_per_gather").await;

    // Non-peek non-join without explicit deadline: JIT thresholds rise to 50M;
    // jit, enable_nestloop, and parallel workers stay at defaults.
    let seen = settings_seen_by_the_statement(&mut client, false, false, false).await;
    assert_eq!(
        seen,
        vec![
            text("on"),
            text("on"),
            text("50000000"),
            text("50000000"),
            text("50000000"),
            text(&default_parallel),
        ],
        "PG {tag}: non-peek non-join settings"
    );

    // Non-peek join: enable_nestloop flips to `off` on PG 18+ only and stays
    // `on` on PG 16 (where disable_cost=1e10 distorts LATERAL cost comparisons).
    let expected_join_nestloop = if expect_nestloop_off_for_joins {
        "off"
    } else {
        "on"
    };
    let seen_join = settings_seen_by_the_statement(&mut client, false, false, true).await;
    assert_eq!(
        seen_join,
        vec![
            text(expected_join_nestloop),
            text("on"),
            text("50000000"),
            text("50000000"),
            text("50000000"),
            text(&default_parallel),
        ],
        "PG {tag}: non-peek join settings"
    );

    // Non-peek join with a monotonic execution deadline passed to `execute`:
    // same PG 18+ gating and parallel workers stay at defaults.
    let seen_deadline = settings_seen_by_the_statement(&mut client, true, false, true).await;
    assert_eq!(
        seen_deadline,
        vec![
            text(expected_join_nestloop),
            text("on"),
            text("50000000"),
            text("50000000"),
            text("50000000"),
            text(&default_parallel),
        ],
        "PG {tag}: non-peek join monotonic-deadline settings"
    );

    // Peek: JIT thresholds rise to 50M, max_parallel_workers_per_gather goes to 0,
    // enable_nestloop stays on.
    let seen_peek = settings_seen_by_the_statement(&mut client, true, true, false).await;
    assert_eq!(
        seen_peek,
        vec![
            text("on"),
            text("on"),
            text("50000000"),
            text("50000000"),
            text("50000000"),
            text("0"),
        ],
        "PG {tag}: peek settings"
    );

    // Seed enough wide JSONB rows to exercise both:
    // - multi-predicate selectivity collapse (nested loop -> hash/merge join on PG 18),
    // - parallel execution (`Workers Planned > 0`), and
    // - the `RepeatableRead` + `compose_with_prefilter` branch (`where` on a view).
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
             CREATE TABLE search_index (
                 tenant_id TEXT NOT NULL,
                 resource_type TEXT NOT NULL,
                 resource_id TEXT NOT NULL,
                 param_name TEXT NOT NULL,
                 value_reference TEXT,
                 value_string TEXT
             );
             INSERT INTO resources (tenant_id, resource_type, id, version_id, data)
             SELECT 't', 'Encounter', 'e-' || i, '1',
                    jsonb_build_object(
                        'resourceType', 'Encounter',
                        'id', 'e-' || i,
                        'status', 'finished',
                        'class', jsonb_build_object('code', 'IMP'),
                        'type', jsonb_build_array(jsonb_build_object('text', 'T1')),
                        'priority', jsonb_build_object('text', 'P1'),
                        'note', repeat('e', 800)
                    )
             FROM generate_series(1, 5000) AS i;
             INSERT INTO resources (tenant_id, resource_type, id, version_id, data)
             SELECT 't', 'Observation', 'o-' || i, '1',
                    jsonb_build_object(
                        'resourceType', 'Observation',
                        'id', 'o-' || i,
                        'status', 'final',
                        'encounter', jsonb_build_object('reference', 'Encounter/e-' || ((i % 5000) + 1)),
                        'note', repeat('o', 800)
                    )
             FROM generate_series(1, 20000) AS i;
             INSERT INTO resources (tenant_id, resource_type, id, version_id, data)
             VALUES (
                 't', 'Group', 'g-1', '1',
                 jsonb_build_object(
                     'resourceType', 'Group',
                     'id', 'g-1',
                     'member', jsonb_build_array(
                         jsonb_build_object('entity', jsonb_build_object('reference', 'Patient/p-1'))
                     )
                 )
             );
             ANALYZE resources;",
        )
        .await
        .expect("seed resources for explain_sql_query");

    let enc_view = serde_json::json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Encounter",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "status", "path": "status", "type": "code"},
            {"name": "class_code", "path": "class.code", "type": "code"},
            {"name": "type_text", "path": "type.text", "type": "string"},
            {"name": "priority_text", "path": "priority.text", "type": "string"}
        ]}]
    });
    let obs_view = serde_json::json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Observation",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "status", "path": "status", "type": "code"},
            {"name": "enc_ref", "path": "encounter.reference", "type": "string"}
        ]}]
    });
    let obs_view_with_where = serde_json::json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Observation",
        "where": [{"path": "status = 'final'"}],
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "status", "path": "status", "type": "code"},
            {"name": "enc_ref", "path": "encounter.reference", "type": "string"}
        ]}]
    });
    let relations = vec![
        crate::core::sof_runner::NativeRelation {
            name: "__sof_node_0".into(),
            display: "enc".into(),
            labels: vec!["enc".into()],
            source: NativeRelationSource::View(enc_view.clone()),
            slice: None,
        },
        crate::core::sof_runner::NativeRelation {
            name: "__sof_node_1".into(),
            display: "obs".into(),
            labels: vec!["obs".into()],
            source: NativeRelationSource::View(obs_view),
            slice: None,
        },
    ];
    let tenant = TenantContext::new(
        crate::tenant::TenantId::new("t"),
        crate::tenant::TenantPermissions::full_access(),
    );
    let fhir_version = FhirVersion::default_enabled();
    let prefilter = PrefilterContext::disabled(fhir_version);

    // Multi-predicate JSONB filter over enc + obs: PostgreSQL multiplies
    // default selectivities on the 4 JSONB text predicates and collapses `enc`
    // to ~1 row, tempting a Nested Loop when `enable_nestloop = on`.
    let join_sql = "SELECT e.id, o.id AS obs_id FROM enc e \
                    JOIN obs o ON o.enc_ref = 'Encounter/' || e.id \
                    WHERE e.status = 'finished' \
                      AND e.class_code = 'IMP' \
                      AND e.type_text = 'T1' \
                      AND e.priority_text = 'P1' \
                      AND o.status = 'final'";

    let base_join = NativeSqlQuery {
        relations: relations.clone(),
        sql: join_sql.to_string(),
        bindings: Vec::new(),
        filters: crate::core::sof_runner::ViewFilters::default(),
        max_rows: 100,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };

    // 1. Full unfiltered join (non-prefilter branch):
    //    - PG 18: disabled_nodes active, user join is Hash/Merge Join (not Nested Loop),
    //      root cost stays strictly below the 50M JIT threshold.
    //    - PG 16: enable_nestloop stays `on`, root cost stays well below disable_cost (1e10).
    let full_plan = explain_sql_query(
        &pool,
        fhir_version,
        &tenant,
        base_join.clone(),
        prefilter.clone(),
        DEFAULT_SOF_PG_DECORRELATE,
        DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION,
    )
    .await
    .expect("explain full join");
    assert_eq!(
        explain_has_disabled_node(&full_plan),
        expect_nestloop_off_for_joins,
        "PG {tag}: full unfiltered join disabled_node mismatch:\n{full_plan}"
    );
    assert!(
        plan_root_cost(&full_plan) < 50_000_000.0,
        "PG {tag}: full join root cost crossed 50M JIT threshold: {}",
        plan_root_cost(&full_plan)
    );
    if expect_nestloop_off_for_joins {
        let top_plan = &full_plan[0]["Plan"];
        let user_join = topmost_user_join(top_plan).expect("user join in PG 18 full plan");
        assert!(
            user_join == "Hash Join" || user_join == "Merge Join",
            "PG {tag}: expected Hash/Merge Join under PG 18 guard, got {user_join}\n{full_plan}"
        );
    }

    // 2. Parallelizable full unfiltered join on PG 18 preserves parallel workers
    //    (unlike PG 16 where disable_cost=1e10 breaks STD_FUZZ_FACTOR parallelism).
    let mut parallel_join = base_join.clone();
    parallel_join.sql = "SELECT e.class_code, COUNT(*) AS n FROM enc e \
                         JOIN obs o ON o.enc_ref = 'Encounter/' || e.id \
                         GROUP BY e.class_code"
        .to_string();
    let parallel_plan = explain_sql_query(
        &pool,
        fhir_version,
        &tenant,
        parallel_join,
        prefilter.clone(),
        DEFAULT_SOF_PG_DECORRELATE,
        DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION,
    )
    .await
    .expect("explain parallel join");
    assert!(
        plan_root_cost(&parallel_plan) < 50_000_000.0,
        "PG {tag}: parallel join root cost crossed 50M: {}",
        plan_root_cost(&parallel_plan)
    );
    if expect_nestloop_off_for_joins {
        let top_plan = &parallel_plan[0]["Plan"];
        let user_join = topmost_user_join(top_plan).expect("user join in PG 18 parallel plan");
        assert!(
            user_join == "Hash Join" || user_join == "Merge Join",
            "PG {tag}: expected Hash/Merge Join on parallel join, got {user_join}\n{parallel_plan}"
        );
        assert!(
            max_workers_planned(top_plan) > 0,
            "PG {tag}: PG 18 nestloop guard must preserve parallel workers:\n{parallel_plan}"
        );
    }

    // 3. `RepeatableRead` + `compose_with_prefilter` branch (`query_may_prefilter == true`):
    //    both `explain_sql_query` and `run_sql_query` apply the exact same PG 18+ guard.
    let mut prefilter_branch_join = base_join.clone();
    prefilter_branch_join.relations[1].source = NativeRelationSource::View(obs_view_with_where);
    assert!(
        query_may_prefilter(SqlDialect::Postgres, &prefilter_branch_join, false),
        "prefilter branch test must satisfy query_may_prefilter"
    );
    let prefilter_plan = explain_sql_query(
        &pool,
        fhir_version,
        &tenant,
        prefilter_branch_join.clone(),
        prefilter.clone(),
        DEFAULT_SOF_PG_DECORRELATE,
        DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION,
    )
    .await
    .expect("explain prefilter-branch join");
    assert_eq!(
        explain_has_disabled_node(&prefilter_plan),
        expect_nestloop_off_for_joins,
        "PG {tag}: prefilter-branch join disabled_node mismatch:\n{prefilter_plan}"
    );
    assert!(
        plan_root_cost(&prefilter_plan) < 50_000_000.0,
        "PG {tag}: prefilter-branch root cost crossed 50M: {}",
        plan_root_cost(&prefilter_plan)
    );
    if expect_nestloop_off_for_joins {
        let user_join = topmost_user_join(&prefilter_plan[0]["Plan"])
            .expect("user join in prefilter-branch plan");
        assert!(
            user_join == "Hash Join" || user_join == "Merge Join",
            "PG {tag}: prefilter-branch expected Hash/Merge Join, got {user_join}\n{prefilter_plan}"
        );
    }
    let prefilter_res = run_sql_query(
        &pool,
        None,
        fhir_version,
        &tenant,
        prefilter_branch_join,
        prefilter.clone(),
        DEFAULT_SOF_PG_DECORRELATE,
        DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION,
    )
    .await
    .expect("run prefilter-branch join");
    assert_eq!(prefilter_res.rows.len(), 100);

    // 4. Dependency `SqlView` containing a join propagates `has_join = true`
    //    even when the subject SQL is a plain single-table SELECT.
    let mut sql_view_join = base_join.clone();
    sql_view_join
        .relations
        .push(crate::core::sof_runner::NativeRelation {
        name: "__sof_node_2".into(),
        display: "joined_sv".into(),
        labels: vec!["joined_sv".into()],
        source: NativeRelationSource::Sql(
            "SELECT e.id, o.id AS obs_id FROM enc e JOIN obs o ON o.enc_ref = 'Encounter/' || e.id"
                .into(),
        ),
        slice: None,
    });
    sql_view_join.sql = "SELECT COUNT(*) AS n FROM joined_sv".into();
    let sv_plan = explain_sql_query(
        &pool,
        fhir_version,
        &tenant,
        sql_view_join,
        prefilter.clone(),
        DEFAULT_SOF_PG_DECORRELATE,
        DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION,
    )
    .await
    .expect("explain sql-view join");
    assert_eq!(
        explain_has_disabled_node(&sv_plan),
        expect_nestloop_off_for_joins,
        "PG {tag}: dependency SqlView join disabled_node mismatch:\n{sv_plan}"
    );

    // 5. Single-table non-join, peek join, export join, sliced join, patient-filtered
    //    join, and group-filtered join must NEVER disable nested loops.
    let mut non_join = base_join.clone();
    non_join.relations.truncate(1);
    non_join.sql = "SELECT COUNT(*) FROM enc WHERE status = 'finished'".into();

    let mut peek_join = base_join.clone();
    peek_join.peek = true;

    let mut export_join = base_join.clone();
    export_join.export = true;

    let mut sliced_join = base_join.clone();
    sliced_join.relations[0].slice = Some(crate::core::sof_runner::ViewSlice::Ids(
        vec!["e-1".into()].into(),
    ));

    let mut patient_join = base_join.clone();
    patient_join.filters.patient = vec!["Patient/p-1".into()];

    let mut group_join = base_join.clone();
    group_join.filters.group = vec!["Group/g-1".into()];

    for (label, q) in [
        ("non-join", non_join),
        ("peek", peek_join),
        ("export", export_join),
        ("sliced", sliced_join),
        ("patient-filtered", patient_join),
        ("group-filtered", group_join),
    ] {
        let plan = explain_sql_query(
            &pool,
            fhir_version,
            &tenant,
            q,
            prefilter.clone(),
            DEFAULT_SOF_PG_DECORRELATE,
            DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION,
        )
        .await
        .unwrap_or_else(|e| panic!("PG {tag} explain {label}: {e}"));
        assert!(
            !explain_has_disabled_node(&plan),
            "PG {tag}: {label} query must leave enable_nestloop=on:\n{plan}"
        );
    }

    // 6. Error/rollback path on the sole pooled connection: a failing full join
    //    must roll back cleanly and leave zero GUC leakage in the pool.
    let mut failing_join = base_join;
    failing_join.sql =
        "SELECT 1 / 0 AS boom FROM enc e JOIN obs o ON o.enc_ref = 'Encounter/' || e.id".into();
    let Err(err) = run_sql_query(
        &pool,
        None,
        fhir_version,
        &tenant,
        failing_join,
        prefilter,
        DEFAULT_SOF_PG_DECORRELATE,
        DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION,
    )
    .await
    else {
        panic!("PG {tag}: division by zero must fail");
    };
    assert!(
        matches!(err, SqlQueryError::Database(_)),
        "PG {tag}: expected Database error, got {err:?}"
    );

    // Check BOTH the direct client and the exact single pooled connection used
    // by `explain_sql_query` and `run_sql_query`.
    let pooled = pool.get().await.expect("checkout sole pooled conn");
    for (label, conn) in [("direct", &client), ("pooled", &**pooled)] {
        assert_eq!(
            show(conn, "enable_nestloop").await,
            "on",
            "PG {tag} ({label}): enable_nestloop leaked after rollback"
        );
        assert_eq!(show(conn, "jit").await, "on");
        assert_eq!(show(conn, "jit_above_cost").await, default_jit_above);
        assert_eq!(
            show(conn, "jit_inline_above_cost").await,
            default_jit_inline
        );
        assert_eq!(
            show(conn, "jit_optimize_above_cost").await,
            default_jit_optimize
        );
        assert_eq!(
            show(conn, "max_parallel_workers_per_gather").await,
            default_parallel
        );
    }
}

#[tokio::test]
async fn jit_guard_holds_for_statement_and_leaves_nestloop_on_pg16() {
    assert_jit_guard_behavior("16-alpine", false).await;
}

#[tokio::test]
async fn jit_guard_holds_for_statement_and_disables_join_nestloop_on_pg18() {
    assert_jit_guard_behavior("18-alpine", true).await;
}

/// A statement the composer marked as decorrelated, as `run_sql_query` hands
/// it to [`execute_attempt_in_savepoint`].
fn decorrelated_statement(sql: &str) -> ComposedQuery {
    ComposedQuery {
        sql: sql.into(),
        params: Vec::new(),
        has_join: false,
        decorrelated: true,
    }
}

async fn start_read_only_tx(
    conn: &mut deadpool_postgres::Object,
) -> deadpool_postgres::Transaction<'_> {
    conn.build_transaction()
        .read_only(true)
        .start()
        .await
        .expect("start ro tx")
}

/// Runs `statement` as a decorrelated attempt with the full planner guards.
async fn attempt_in_savepoint(
    tx: &mut tokio_postgres::Transaction<'_>,
    statement: ComposedQuery,
    query: &NativeSqlQuery,
    deadline: Instant,
    timeout_secs: u64,
) -> Result<QueryResult, AttemptError> {
    execute_attempt_in_savepoint(
        tx,
        statement,
        query,
        Some(deadline),
        false,
        timeout_secs,
        GuardKind::Full,
    )
    .await
}

/// Asserts that `attempt` rolled back its savepoint and asked for the
/// fallback because of `expected`.
#[track_caller]
fn assert_fallback_eligible(attempt: Result<QueryResult, AttemptError>, expected: &SqlState) {
    match attempt {
        Err(AttemptError::FallbackEligible(pg_err)) => {
            assert_eq!(pg_err.as_db_error().map(|d| d.code()), Some(expected));
        }
        Ok(_) => panic!("statement must fail with {}", expected.code()),
        Err(AttemptError::Final(_)) => {
            panic!("{} must be FallbackEligible", expected.code())
        }
    }
}

/// Exercises the decorrelation savepoint fallback helper directly on a real
/// PostgreSQL `READ ONLY` transaction:
/// 1. A decorrelated attempt that fails with a SQL/data error (`42703` or
///    `22012`) rolls back its savepoint and returns `FallbackEligible`, leaving
///    the outer `READ ONLY` transaction healthy to execute the original SQL.
/// 2. A decorrelated attempt that hits `QUERY_CANCELED` (`statement_timeout`)
///    returns `Final` and is NEVER retried.
#[tokio::test]
async fn decorrelate_savepoint_fallback_recovers_on_sql_error_and_never_retries_timeout() {
    // One pooled connection, so every case and the final check use the
    // session the earlier cases left behind.
    let (_container, _client, pool) = start_pg("16-alpine").await;

    let dummy_query = NativeSqlQuery {
        relations: Vec::new(),
        sql: "SELECT 1 AS ok".into(),
        bindings: Vec::new(),
        filters: crate::core::sof_runner::ViewFilters::default(),
        max_rows: 10,
        timeout: Duration::from_secs(10),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };

    // Case 1: broken decorrelated SQL (SQLSTATE 42703 undefined_column) rolls
    // back its savepoint and lets the original SQL succeed in the SAME tx.
    {
        let mut conn = pool.get().await.expect("pool conn");
        let mut tx = start_read_only_tx(&mut conn).await;
        let deadline = Instant::now() + Duration::from_secs(10);
        let attempt = attempt_in_savepoint(
            &mut tx,
            decorrelated_statement("SELECT nonexistent_col FROM (SELECT 1 AS ok) AS t"),
            &dummy_query,
            deadline,
            10,
        )
        .await;
        assert_fallback_eligible(attempt, &SqlState::UNDEFINED_COLUMN);

        // Same READ ONLY transaction is still alive after savepoint rollback!
        apply_planner_guards(&tx, &dummy_query, false)
            .await
            .expect("apply guards on fallback");
        let qr = execute(
            &tx,
            "SELECT 42 AS answer",
            Vec::new(),
            10,
            Duration::from_secs(10),
            Some(deadline),
            false,
            10,
            PeekOrder::Preserve,
        )
        .await
        .expect("fallback original SQL must succeed on same tx");
        assert_eq!(qr.columns, vec!["answer"]);
        assert_eq!(qr.rows, vec![vec![Some(serde_json::json!(42))]]);
        tx.rollback().await.expect("rollback ro tx");
    }

    // Case 2: division by zero (SQLSTATE 22012) is also FallbackEligible.
    {
        let mut conn = pool.get().await.expect("pool conn");
        let mut tx = start_read_only_tx(&mut conn).await;
        let attempt = attempt_in_savepoint(
            &mut tx,
            decorrelated_statement("SELECT 1 / 0 AS boom"),
            &dummy_query,
            Instant::now() + Duration::from_secs(10),
            10,
        )
        .await;
        assert_fallback_eligible(attempt, &SqlState::DIVISION_BY_ZERO);
        tx.rollback().await.expect("rollback ro tx");
    }

    // Case 3: QUERY_CANCELED (statement_timeout) is Final, NEVER retried.
    {
        let mut conn = pool.get().await.expect("pool conn");
        let mut tx = start_read_only_tx(&mut conn).await;
        let mut short_query = dummy_query.clone();
        short_query.timeout = Duration::from_millis(100);
        let attempt = attempt_in_savepoint(
            &mut tx,
            decorrelated_statement("SELECT 1 AS z FROM pg_sleep(5)"),
            &short_query,
            Instant::now() + Duration::from_millis(100),
            1,
        )
        .await;
        match attempt {
            Err(AttemptError::Final(Failure::Postgres(pg_err))) => {
                assert_eq!(
                    pg_err.as_db_error().map(|d| d.code()),
                    Some(&SqlState::QUERY_CANCELED)
                );
            }
            Err(AttemptError::Final(Failure::Query(SqlQueryError::Timeout { .. }))) => {}
            Err(AttemptError::FallbackEligible(e)) => {
                panic!("timeout must NEVER be FallbackEligible: {e}");
            }
            other => panic!("unexpected result for timeout case: {}", other.is_ok()),
        }
        tx.rollback().await.expect("rollback ro tx");
    }

    // Case 4: `run_original_after_rollback` re-applies `SET LOCAL statement_timeout`
    // to the remaining request budget BEFORE re-composition runs group/prefilter
    // lookups on `tx` (since `ROLLBACK TO SAVEPOINT` reverted the attempt's timeout).
    {
        let mut conn = pool.get().await.expect("pool conn");
        // Verify session default is unbounded (`0`), so an unbudgeted lookup
        // after rollback would observe `0` instead of the remaining budget.
        assert_eq!(show(&conn, "statement_timeout").await, "0");

        let mut tx = start_read_only_tx(&mut conn).await;
        let budget = Duration::from_millis(1_500);
        let deadline = Instant::now() + budget;
        let attempt = attempt_in_savepoint(
            &mut tx,
            decorrelated_statement("SELECT nonexistent_col FROM (SELECT 1 AS ok) AS t"),
            &dummy_query,
            deadline,
            2,
        )
        .await;
        assert_fallback_eligible(attempt, &SqlState::UNDEFINED_COLUMN);
        // Immediately after savepoint rollback, `statement_timeout` reverted to `0`.
        let reverted: String = tx
            .query_one("SHOW statement_timeout", &[])
            .await
            .expect("show reverted timeout")
            .get(0);
        assert_eq!(reverted, "0", "savepoint rollback must revert timeout to 0");

        let mut group_query = dummy_query.clone();
        group_query.relations = vec![crate::core::sof_runner::NativeRelation {
            name: "__sof_node_0".into(),
            display: "obs".into(),
            labels: vec!["obs".into()],
            source: NativeRelationSource::View(serde_json::json!({
                "resourceType": "ViewDefinition",
                "status": "active",
                "resource": "Observation",
                "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
            })),
            slice: None,
        }];
        group_query.filters.group = vec!["Group/g-1".into()];
        group_query.sql = "SELECT 42 AS answer".into();

        // What the group lookup sees; `-1` until the lookup has run.
        let observed_timeout_ms = AtomicI64::new(-1);
        let fallback_res = run_original_after_rollback(
            &tx,
            FhirVersion::default_enabled(),
            "t",
            &group_query,
            ComposeOptions::default(),
            deadline,
            false,
            2,
            GuardKind::Full,
            |_refs| {
                let tx: &tokio_postgres::Transaction<'_> = &tx;
                let observed = &observed_timeout_ms;
                async move {
                    observed.store(statement_timeout_ms(tx).await, Ordering::SeqCst);
                    Ok(Vec::new())
                }
            },
            |_| async { Ok(None) },
        )
        .await
        .expect("fallback after savepoint rollback must succeed");
        assert_eq!(fallback_res.columns, vec!["answer"]);
        assert_eq!(fallback_res.rows, vec![vec![Some(serde_json::json!(42))]]);
        let seen_ms = observed_timeout_ms.load(Ordering::SeqCst);
        assert!(
            (1..=1_500).contains(&seen_ms),
            "fallback lookup must run under remaining budget (1..=1500 ms), saw {seen_ms} ms"
        );
        tx.rollback().await.expect("rollback ro tx");
    }

    // Verify sole pooled connection is completely clean and reusable.
    let conn = pool.get().await.expect("reuse pooled conn");
    let v: i32 = conn
        .query_one("SELECT 7", &[])
        .await
        .expect("pooled conn healthy")
        .get(0);
    assert_eq!(v, 7);
}
