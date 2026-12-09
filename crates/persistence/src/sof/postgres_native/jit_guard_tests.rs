//! Transaction-scoped JIT threshold, PostgreSQL 18+ join nestloop guard, and
//! peek settings against real PostgreSQL:
//! - `jit_above_cost`, `jit_inline_above_cost`, and `jit_optimize_above_cost`
//!   are raised to `50_000_000` across PostgreSQL 16 and 18 and end with the
//!   statement's transaction;
//! - `enable_nestloop` stays `on` for non-join and peek statements on all
//!   versions, stays `on` on PostgreSQL 16 even for join statements, and turns
//!   `off` transaction-locally on PostgreSQL 18+ for full unfiltered join
//!   statements;
//! - peek statements keep `max_parallel_workers_per_gather = 0`.

use super::*;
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
    apply_planner_guards(&tx, disable_nestloop)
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

    // Non-peek join with monotonic deadline (prefilter path): same PG 18+ gating
    // and parallel workers stay at defaults.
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

    // End-to-end `explain_sql_query` gating check against real `resources`:
    // on PG 18, `enable_nestloop = off` emits `"Disabled": true` on the
    // mandatory `LATERAL jsonb_extract_path` view fence iff the guard fired;
    // on PG 16, `enable_nestloop` stays `on` so `Total Cost` stays well below
    // `disable_cost` (`1e10`).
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
                        'class', jsonb_build_object('code', 'IMP')
                    )
             FROM generate_series(1, 200) AS i;
             INSERT INTO resources (tenant_id, resource_type, id, version_id, data)
             SELECT 't', 'Observation', 'o-' || i, '1',
                    jsonb_build_object(
                        'resourceType', 'Observation',
                        'id', 'o-' || i,
                        'status', 'final',
                        'encounter', jsonb_build_object('reference', 'Encounter/e-' || ((i % 200) + 1))
                    )
             FROM generate_series(1, 400) AS i;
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
            {"name": "class_code", "path": "class.code", "type": "code"}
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
    let relations = vec![
        crate::core::sof_runner::NativeRelation {
            name: "__sof_node_0".into(),
            display: "enc".into(),
            labels: vec!["enc".into()],
            source: NativeRelationSource::View(enc_view),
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

    let join_sql = "SELECT e.id, o.id AS obs_id FROM enc e \
                    JOIN obs o ON o.enc_ref = 'Encounter/' || e.id \
                    WHERE e.status = 'finished' AND e.class_code = 'IMP' AND o.status = 'final'";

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

    // 1. Full unfiltered join: disabled_nodes active on PG 18 only; PG 16 cost < 1e9.
    let full_plan = explain_sql_query(
        &pool,
        fhir_version,
        &tenant,
        base_join.clone(),
        prefilter.clone(),
    )
    .await
    .expect("explain full join");
    assert_eq!(
        explain_has_disabled_node(&full_plan),
        expect_nestloop_off_for_joins,
        "PG {tag}: full unfiltered join disabled_node mismatch:\n{full_plan}"
    );
    assert!(
        plan_root_cost(&full_plan) < 1e9,
        "PG {tag}: full join root cost must never include disable_cost 1e10: {}",
        plan_root_cost(&full_plan)
    );

    // 2. Single-table non-join, peek join, export join, sliced join, and
    //    patient-filtered join must NEVER disable nested loops.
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

    for (label, q) in [
        ("non-join", non_join),
        ("peek", peek_join),
        ("export", export_join),
        ("sliced", sliced_join),
        ("patient-filtered", patient_join),
    ] {
        let plan = explain_sql_query(&pool, fhir_version, &tenant, q, prefilter.clone())
            .await
            .unwrap_or_else(|e| panic!("PG {tag} explain {label}: {e}"));
        assert!(
            !explain_has_disabled_node(&plan),
            "PG {tag}: {label} query must leave enable_nestloop=on:\n{plan}"
        );
    }

    // The connection keeps its own settings after the transaction ends.
    assert_eq!(show(&client, "enable_nestloop").await, "on");
    assert_eq!(show(&client, "jit").await, "on");
    assert_eq!(show(&client, "jit_above_cost").await, default_jit_above);
    assert_eq!(
        show(&client, "jit_inline_above_cost").await,
        default_jit_inline
    );
    assert_eq!(
        show(&client, "jit_optimize_above_cost").await,
        default_jit_optimize
    );
    assert_eq!(
        show(&client, "max_parallel_workers_per_gather").await,
        default_parallel
    );
}

#[tokio::test]
async fn jit_guard_holds_for_statement_and_leaves_nestloop_on_pg16() {
    assert_jit_guard_behavior("16-alpine", false).await;
}

#[tokio::test]
async fn jit_guard_holds_for_statement_and_disables_join_nestloop_on_pg18() {
    assert_jit_guard_behavior("18-alpine", true).await;
}
