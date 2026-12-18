//! PostgreSQL integration tests for multi-table / CTE / `IN (...)` selective
//! `search_index` token prefiltering (pushdown + prefilter soundness).
//!
//! Verifies:
//! 1. Multi-code `IN (...)` and `=` filters inside CTE `UNION ALL` and
//!    `INNER JOIN` queries engage `search_index` prefiltering during both
//!    `explain_sql_query` (`id = ANY(...)` in `EXPLAIN`) and `run_sql_query`
//!    (`sof_prefilter_path="search_index_prefilter"` logs, exact FHIRPath
//!    recheck on multi-coding resources) without mutating ViewDefinition `where`.
//! 2. `LEFT JOIN` nullable sides, multi-reference labels, and non-code queries
//!    do NOT enter the prefilter path (zero prefilter probes) and keep exact
//!    SQL semantics.
//! 3. `index_pending` forces fallback to a full scan even on multi-code `IN`
//!    candidates so unindexed rows are never missed.

#![cfg(all(feature = "postgres", feature = "R4"))]

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

use std::time::Duration;

use helios_fhir::FhirVersion;
use helios_persistence::backends::postgres::{PostgresBackend, PostgresConfig};
use helios_persistence::core::bulk_submit::{BulkSubmitProvider, SubmissionId};
use helios_persistence::core::sof_runner::{
    NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder, ViewFilters,
};
use helios_persistence::core::{
    ResourceStorage, SubmitClaimStrategy, SubmitWorkerStorage, WorkerId,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_sof::sqlquery::{NativeDialect, selective_code_filter_from_sql};
use serde_json::json;
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio::sync::OnceCell;
use tokio_postgres::NoTls;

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
            let container = container_cleanup::with_cleanup_label(
                Postgres::default()
                    .with_tag("16-alpine")
                    .with_label("github.run_id", &run_id),
            )
            .start()
            .await
            .expect("Failed to start PostgreSQL container");

            let port = container
                .get_host_port_ipv4(5432)
                .await
                .expect("Failed to get host port");
            let host = container
                .get_host()
                .await
                .expect("Failed to get host")
                .to_string();

            SharedPg {
                host,
                port,
                _container: container,
            }
        })
        .await
}

static LOG_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn new_backend_with_flags(
    sof_decorrelate: bool,
    sof_multitable_prefilter: bool,
    sof_scalar_foreach_fusion: bool,
) -> PostgresBackend {
    let pg = shared_pg().await;
    let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let backend = PostgresBackend::new(PostgresConfig {
        host: pg.host.clone(),
        port: pg.port,
        dbname: "postgres".to_string(),
        user: "postgres".to_string(),
        password: Some("postgres".to_string()),
        max_connections: 4,
        data_dir: Some(data_dir),
        sof_multitable_prefilter,
        sof_decorrelate,
        sof_scalar_foreach_fusion,
        ..Default::default()
    })
    .await
    .expect("create PostgresBackend");
    backend.init_schema().await.expect("init_schema");
    backend
}

async fn new_backend_with_optin(multitable_prefilter: bool) -> PostgresBackend {
    new_backend_with_flags(false, multitable_prefilter, false).await
}

async fn new_backend() -> PostgresBackend {
    new_backend_with_optin(true).await
}

fn tenant(id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
}

fn capture_prefilter_logs() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let writer = tracing_test::internal::MockWriter::new(tracing_test::internal::global_buf());
        let dispatch = tracing_test::internal::get_subscriber(
            writer,
            "helios_persistence::sof::prefilter=debug",
        );
        tracing::dispatcher::set_global_default(dispatch)
            .expect("no other global tracing subscriber in this test binary");
    });
}

fn clear_prefilter_logs() {
    tracing_test::internal::global_buf().lock().unwrap().clear();
}

fn prefilter_log_lines(needles: &[&str]) -> Vec<String> {
    let buf = tracing_test::internal::global_buf().lock().unwrap();
    String::from_utf8_lossy(&buf)
        .lines()
        .filter(|line| needles.iter().all(|needle| line.contains(needle)))
        .map(str::to_string)
        .collect()
}

#[cfg(feature = "test-utils")]
fn plan_has_id_any(plan: &str) -> bool {
    plan.contains("id = ANY (") || plan.contains("(id)::text = ANY (")
}

#[tokio::test]
async fn multitable_cte_and_in_list_prefilter_soundness_on_postgres() {
    let _log_guard = LOG_TEST_LOCK.lock().await;
    capture_prefilter_logs();
    let backend = new_backend().await;
    let runner = backend
        .sof_runner()
        .expect("PostgresBackend has sof_runner");
    let t = tenant("prefilter-multitable");

    // Seed Encounters, DiagnosticReports, and Observations (including a
    // second-coding decoy that search_index matches but FHIRPath `first()` must drop).
    backend
        .create(
            &t,
            "Encounter",
            json!({
                "resourceType": "Encounter", "id": "enc-1", "status": "finished",
                "class": {"code": "IMP"}
            }),
            FhirVersion::R4,
        )
        .await
        .unwrap();
    backend
        .create(
            &t,
            "Encounter",
            json!({
                "resourceType": "Encounter", "id": "enc-2", "status": "finished",
                "class": {"code": "IMP"}
            }),
            FhirVersion::R4,
        )
        .await
        .unwrap();

    for (id, enc, codings, status) in [
        (
            "dr-blood",
            "Encounter/enc-1",
            json!([{"code": "600-7"}]),
            "final",
        ),
        (
            "dr-fungal",
            "Encounter/enc-2",
            json!([{"code": "580-1"}]),
            "amended",
        ),
        (
            "dr-second-coding",
            "Encounter/enc-1",
            json!([{"code": "999-9"}, {"code": "600-7"}]),
            "final",
        ),
        (
            "dr-other",
            "Encounter/enc-1",
            json!([{"code": "111-1"}]),
            "final",
        ),
    ] {
        backend
            .create(
                &t,
                "DiagnosticReport",
                json!({
                    "resourceType": "DiagnosticReport",
                    "id": id,
                    "status": status,
                    "encounter": {"reference": enc},
                    "code": {"coding": codings}
                }),
                FhirVersion::R4,
            )
            .await
            .unwrap();
    }

    for (id, enc, code) in [
        ("obs-trop", "Encounter/enc-1", "89579-7"),
        ("obs-other", "Encounter/enc-2", "718-7"),
    ] {
        backend
            .create(
                &t,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "encounter": {"reference": enc},
                    "code": {"coding": [{"code": code}]}
                }),
                FhirVersion::R4,
            )
            .await
            .unwrap();
    }

    let enc_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Encounter",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "class_code", "path": "class.code", "type": "code"}
        ]}]
    });
    let dr_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "DiagnosticReport",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "encounter_reference", "path": "encounter.reference", "type": "string"},
            {"name": "code_code", "path": "code.coding.first().code", "type": "code"},
            {"name": "status", "path": "status", "type": "code"}
        ]}]
    });
    // Intentionally omit `type` on `code_code` here to cover untyped native
    // ViewDefinition columns alongside the explicitly typed `dr_view` above.
    let obs_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "encounter_reference", "path": "encounter.reference", "type": "string"},
            {"name": "code_code", "path": "code.coding.first().code"}
        ]}]
    });

    // 1. CTE UNION ALL with IN (...) on DiagnosticReport and = on Observation,
    //    joined to Encounter.
    let cte_sql = "\
        WITH events AS ( \
            SELECT id, encounter_reference, code_code FROM diag_reports \
            WHERE code_code IN ('600-7', '580-1') AND status IN ('final', 'amended') \
            UNION ALL \
            SELECT id, encounter_reference, code_code FROM obs \
            WHERE code_code = '89579-7' \
        ) \
        SELECT e.id AS enc_id, ev.id AS ev_id, ev.code_code \
        FROM encounters AS e \
        JOIN events AS ev ON ev.encounter_reference = 'Encounter/' || e.id \
        ORDER BY ev.id";

    assert_eq!(
        selective_code_filter_from_sql(&dr_view, cte_sql, "diag_reports", NativeDialect::Postgres),
        Some(("code", "code", vec!["600-7".into(), "580-1".into()]))
    );
    assert_eq!(
        selective_code_filter_from_sql(&obs_view, cte_sql, "obs", NativeDialect::Postgres),
        Some(("code", "code", vec!["89579-7".into()]))
    );

    // Pass the raw unmodified ViewDefinitions directly: `native_query::compose_with_prefilter`
    // extracts the SQL-level prefilter candidates without mutating `view.where`.
    let make_cte_query = |export: bool| NativeSqlQuery {
        relations: vec![
            NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "encounters".to_string(),
                labels: vec!["encounters".to_string()],
                source: NativeRelationSource::View(enc_view.clone()),
                slice: None,
            },
            NativeRelation {
                name: "__sof_node_1".to_string(),
                display: "diag_reports".to_string(),
                labels: vec!["diag_reports".to_string()],
                source: NativeRelationSource::View(dr_view.clone()),
                slice: None,
            },
            NativeRelation {
                name: "__sof_node_2".to_string(),
                display: "obs".to_string(),
                labels: vec!["obs".to_string()],
                source: NativeRelationSource::View(obs_view.clone()),
                slice: None,
            },
        ],
        sql: cte_sql.to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 100,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export,
    };

    #[cfg(feature = "test-utils")]
    {
        let plan = backend
            .explain_sql_query(FhirVersion::R4, &t, make_cte_query(false))
            .await
            .expect("explain CTE query")
            .to_string();
        assert!(
            plan_has_id_any(&plan),
            "expected prefilter resources.id = ANY(...) in EXPLAIN plan:\n{plan}"
        );
    }

    clear_prefilter_logs();
    let prefiltered = runner
        .run_sql_query(&t, make_cte_query(false))
        .await
        .expect("prefiltered CTE run");
    let dr_applied = prefilter_log_lines(&[
        "search_index_prefilter",
        "DiagnosticReport",
        "candidate_ids=3",
    ]);
    assert_eq!(
        dr_applied.len(),
        1,
        "expected DiagnosticReport search_index prefilter to fire during run_sql_query; logs: {:?}",
        prefilter_log_lines(&[])
    );
    let obs_applied =
        prefilter_log_lines(&["search_index_prefilter", "Observation", "candidate_ids=1"]);
    assert_eq!(
        obs_applied.len(),
        1,
        "expected Observation search_index prefilter to fire during run_sql_query; logs: {:?}",
        prefilter_log_lines(&[])
    );

    clear_prefilter_logs();
    let reference = runner
        .run_sql_query(&t, make_cte_query(true))
        .await
        .expect("reference CTE run");
    assert!(
        prefilter_log_lines(&["sof_prefilter_path"]).is_empty(),
        "export=true must skip SQL-extracted prefiltering; logs: {:?}",
        prefilter_log_lines(&[])
    );
    assert_eq!(prefiltered.rows, reference.rows);
    // dr-second-coding MUST be dropped by exact FHIRPath `first()` recheck.
    assert_eq!(
        prefiltered.rows,
        vec![
            vec![
                Some(json!("enc-1")),
                Some(json!("dr-blood")),
                Some(json!("600-7"))
            ],
            vec![
                Some(json!("enc-2")),
                Some(json!("dr-fungal")),
                Some(json!("580-1"))
            ],
            vec![
                Some(json!("enc-1")),
                Some(json!("obs-trop")),
                Some(json!("89579-7"))
            ],
        ]
    );

    // 2. LEFT JOIN nullable side must NOT push down and preserves NULL-padded rows.
    let left_sql = "\
        SELECT e.id, o.id AS obs_id \
        FROM encounters AS e \
        LEFT JOIN obs AS o ON o.encounter_reference = 'Encounter/' || e.id AND o.code_code = '89579-7' \
        ORDER BY e.id";
    assert!(
        selective_code_filter_from_sql(&obs_view, left_sql, "obs", NativeDialect::Postgres)
            .is_none(),
        "LEFT JOIN nullable side must not prefilter"
    );
    let left_query = NativeSqlQuery {
        relations: vec![
            NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "encounters".to_string(),
                labels: vec!["encounters".to_string()],
                source: NativeRelationSource::View(enc_view.clone()),
                slice: None,
            },
            NativeRelation {
                name: "__sof_node_1".to_string(),
                display: "obs".to_string(),
                labels: vec!["obs".to_string()],
                source: NativeRelationSource::View(obs_view.clone()),
                slice: None,
            },
        ],
        sql: left_sql.to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 100,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };
    #[cfg(feature = "test-utils")]
    {
        let left_plan = backend
            .explain_sql_query(FhirVersion::R4, &t, left_query.clone())
            .await
            .expect("explain LEFT JOIN query")
            .to_string();
        assert!(
            !plan_has_id_any(&left_plan),
            "LEFT JOIN nullable side must not inject id = ANY(...):\n{left_plan}"
        );
    }
    clear_prefilter_logs();
    let left_res = runner
        .run_sql_query(&t, left_query)
        .await
        .expect("LEFT JOIN run");
    assert!(
        prefilter_log_lines(&["sof_prefilter_path"]).is_empty(),
        "LEFT JOIN nullable side must not trigger prefilter probes; logs: {:?}",
        prefilter_log_lines(&[])
    );
    assert_eq!(
        left_res.rows,
        vec![
            vec![Some(json!("enc-1")), Some(json!("obs-trop"))],
            vec![Some(json!("enc-2")), None],
        ]
    );

    // 3. Multi-reference label must NOT prefilter and keeps all rows.
    let multi_ref_sql = "\
        SELECT a.id FROM obs AS a JOIN obs AS b ON a.encounter_reference = b.encounter_reference \
        WHERE a.code_code = '89579-7'";
    assert!(
        selective_code_filter_from_sql(&obs_view, multi_ref_sql, "obs", NativeDialect::Postgres)
            .is_none(),
        "multi-reference label must not prefilter"
    );

    // 4. Multi-table query with NO selective clinical code predicate extracts
    //    no candidate (zero extra prefilter round trips on non-applicable queries).
    let non_code_sql = "\
        SELECT e.id, d.id FROM encounters AS e \
        JOIN diag_reports AS d ON d.encounter_reference = 'Encounter/' || e.id \
        WHERE d.status = 'final' ORDER BY d.id";
    assert!(
        selective_code_filter_from_sql(
            &dr_view,
            non_code_sql,
            "diag_reports",
            NativeDialect::Postgres
        )
        .is_none(),
        "non-code multi-table query must not trigger prefilter"
    );
    clear_prefilter_logs();
    let non_code_res = runner
        .run_sql_query(
            &t,
            NativeSqlQuery {
                relations: vec![
                    NativeRelation {
                        name: "__sof_node_0".to_string(),
                        display: "encounters".to_string(),
                        labels: vec!["encounters".to_string()],
                        source: NativeRelationSource::View(enc_view.clone()),
                        slice: None,
                    },
                    NativeRelation {
                        name: "__sof_node_1".to_string(),
                        display: "diag_reports".to_string(),
                        labels: vec!["diag_reports".to_string()],
                        source: NativeRelationSource::View(dr_view.clone()),
                        slice: None,
                    },
                ],
                sql: non_code_sql.to_string(),
                bindings: Vec::new(),
                filters: ViewFilters::default(),
                max_rows: 100,
                timeout: Duration::from_secs(30),
                peek: false,
                peek_order: PeekOrder::Preserve,
                export: false,
            },
        )
        .await
        .expect("non-code join run");
    assert_eq!(non_code_res.rows.len(), 3);
    assert!(
        prefilter_log_lines(&["sof_prefilter_path"]).is_empty(),
        "non-code join must not trigger prefilter probes; logs: {:?}",
        prefilter_log_lines(&[])
    );

    // 5. `index_pending` forces fallback to full scan even on multi-code `IN (...)`
    //    so an unindexed DiagnosticReport row is still returned.
    let pg = shared_pg().await;
    let (admin, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        NoTls,
    )
    .await
    .expect("admin pg connect");
    tokio::spawn(conn);
    admin
        .execute(
            "INSERT INTO resources (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version) \
             VALUES ($1, 'DiagnosticReport', 'dr-unindexed', '1', $2::text::jsonb, NOW(), false, '4.0')",
            &[
                &"prefilter-multitable",
                &json!({
                    "resourceType": "DiagnosticReport",
                    "id": "dr-unindexed",
                    "status": "final",
                    "encounter": {"reference": "Encounter/enc-2"},
                    "code": {"coding": [{"code": "580-1"}]}
                })
                .to_string(),
            ],
        )
        .await
        .expect("insert unindexed DiagnosticReport directly");
    let submission = SubmissionId::generate("prefilter-multitable-pending");
    backend
        .create_submission(&t, &submission, None)
        .await
        .expect("create submission");
    let manifest_id = backend
        .add_manifest(&t, &submission, Some("http://provider/m.json"), None)
        .await
        .expect("add manifest")
        .manifest_id;
    let worker = WorkerId::new("prefilter-multitable-worker");
    let lease = backend
        .claim_next_manifest(&worker, Duration::from_secs(60))
        .await
        .expect("claim manifest")
        .expect("manifest claimable");
    assert_eq!(lease.manifest_id, manifest_id);
    backend
        .finish_manifest(&lease)
        .await
        .expect("finish manifest");
    backend
        .mark_manifest_index_pending(&lease, &["DiagnosticReport".to_string()])
        .await
        .expect("mark index_pending");
    clear_prefilter_logs();
    let pending_res = runner
        .run_sql_query(&t, make_cte_query(false))
        .await
        .expect("index_pending fallback CTE run");
    assert_eq!(
        prefilter_log_lines(&["full_scan_fallback", "DiagnosticReport", "index_pending"]).len(),
        1,
        "expected DiagnosticReport index_pending fallback log; logs: {:?}",
        prefilter_log_lines(&[])
    );
    let pending_ref = runner
        .run_sql_query(&t, make_cte_query(true))
        .await
        .expect("index_pending reference CTE run");
    assert_eq!(pending_res.rows, pending_ref.rows);
    assert!(
        pending_res
            .rows
            .iter()
            .any(|row| row.get(1) == Some(&Some(json!("dr-unindexed")))),
        "index_pending fallback must return unindexed DiagnosticReport row: {:?}",
        pending_res.rows
    );

    // 6. The candidate is taken from the SQL as PostgreSQL reads it. PostgreSQL
    //    nests block comments, so the code filter below is commented out and
    //    both Observations are returned. Read without nesting, the text shows
    //    a live `o.code_code = '89579-7'`, and a prefilter on it would drop
    //    `obs-other`.
    let commented_sql = "\
        SELECT o.id FROM obs AS o \
        JOIN encounters AS e ON o.encounter_reference = 'Encounter/' || e.id \
        WHERE /* /* */ o.code_code = '89579-7' AND -- */\n true \
        ORDER BY o.id";
    assert!(
        selective_code_filter_from_sql(&obs_view, commented_sql, "obs", NativeDialect::Postgres)
            .is_none(),
        "a filter inside a nested PostgreSQL comment is not a candidate"
    );
    clear_prefilter_logs();
    let commented_res = runner
        .run_sql_query(
            &t,
            NativeSqlQuery {
                relations: vec![
                    NativeRelation {
                        name: "__sof_node_0".to_string(),
                        display: "encounters".to_string(),
                        labels: vec!["encounters".to_string()],
                        source: NativeRelationSource::View(enc_view.clone()),
                        slice: None,
                    },
                    NativeRelation {
                        name: "__sof_node_1".to_string(),
                        display: "obs".to_string(),
                        labels: vec!["obs".to_string()],
                        source: NativeRelationSource::View(obs_view.clone()),
                        slice: None,
                    },
                ],
                sql: commented_sql.to_string(),
                bindings: Vec::new(),
                filters: ViewFilters::default(),
                max_rows: 100,
                timeout: Duration::from_secs(30),
                peek: false,
                peek_order: PeekOrder::Preserve,
                export: false,
            },
        )
        .await
        .expect("nested-comment run");
    assert_eq!(
        commented_res.rows,
        vec![
            vec![Some(json!("obs-other"))],
            vec![Some(json!("obs-trop"))],
        ]
    );
    assert!(
        prefilter_log_lines(&["sof_prefilter_path"]).is_empty(),
        "a commented-out code filter must not trigger prefilter probes; logs: {:?}",
        prefilter_log_lines(&[])
    );

    // 10. Opt-in rejects statements refused by the SQL validator (e.g.
    //     `current_setting(...)`) BEFORE running any `search_index` probes.
    let forbidden_sql = "\
        SELECT current_setting('server_version') AS v \
        FROM obs AS o \
        JOIN encounters AS e ON o.encounter_reference = 'Encounter/' || e.id \
        WHERE o.code_code = '89579-7'";
    clear_prefilter_logs();
    let Err(forbidden_err) = runner
        .run_sql_query(
            &t,
            NativeSqlQuery {
                relations: vec![
                    NativeRelation {
                        name: "__sof_node_0".to_string(),
                        display: "encounters".to_string(),
                        labels: vec!["encounters".to_string()],
                        source: NativeRelationSource::View(enc_view.clone()),
                        slice: None,
                    },
                    NativeRelation {
                        name: "__sof_node_1".to_string(),
                        display: "obs".to_string(),
                        labels: vec!["obs".to_string()],
                        source: NativeRelationSource::View(obs_view.clone()),
                        slice: None,
                    },
                ],
                sql: forbidden_sql.to_string(),
                bindings: Vec::new(),
                filters: ViewFilters::default(),
                max_rows: 100,
                timeout: Duration::from_secs(30),
                peek: false,
                peek_order: PeekOrder::Preserve,
                export: false,
            },
        )
        .await
    else {
        panic!("forbidden function must fail validation");
    };
    assert!(
        matches!(
            forbidden_err,
            helios_sof::sqlquery::SqlQueryError::Unsupported(_)
        ),
        "expected Unsupported error, got {forbidden_err:?}"
    );
    assert!(
        prefilter_log_lines(&["sof_prefilter_path"]).is_empty(),
        "validator-refused statement must run zero prefilter probes; logs: {:?}",
        prefilter_log_lines(&[])
    );

    // 11. Default-off (`sof_multitable_prefilter = false`) never triggers the
    //     multi-table / IN prefilter path, and keeps the base 2,000-row cap
    //     whereas opt-in raises the cap to 20,000.
    assert!(!PostgresConfig::default().sof_multitable_prefilter);
    let default_backend = new_backend_with_optin(false).await;
    let default_runner = default_backend
        .sof_runner()
        .expect("default postgres SofRunner");
    let join_code_sql = "\
        SELECT o.id FROM obs AS o \
        JOIN encounters AS e ON o.encounter_reference = 'Encounter/' || e.id \
        WHERE o.code_code IN ('89579-7', '96574-9') \
        ORDER BY o.id";
    clear_prefilter_logs();
    let default_join_res = default_runner
        .run_sql_query(
            &t,
            NativeSqlQuery {
                relations: vec![
                    NativeRelation {
                        name: "__sof_node_0".to_string(),
                        display: "encounters".to_string(),
                        labels: vec!["encounters".to_string()],
                        source: NativeRelationSource::View(enc_view.clone()),
                        slice: None,
                    },
                    NativeRelation {
                        name: "__sof_node_1".to_string(),
                        display: "obs".to_string(),
                        labels: vec!["obs".to_string()],
                        source: NativeRelationSource::View(obs_view.clone()),
                        slice: None,
                    },
                ],
                sql: join_code_sql.to_string(),
                bindings: Vec::new(),
                filters: ViewFilters::default(),
                max_rows: 100,
                timeout: Duration::from_secs(30),
                peek: false,
                peek_order: PeekOrder::Preserve,
                export: false,
            },
        )
        .await
        .expect("default-off join query");
    assert_eq!(default_join_res.rows, vec![vec![Some(json!("obs-trop"))]]);
    assert!(
        prefilter_log_lines(&["sof_prefilter_path"]).is_empty(),
        "default-off must run zero probes on multi-table/IN SQL; logs: {:?}",
        prefilter_log_lines(&[])
    );

    // Seed 2,500 placeholder search_index rows for `cap-2500`: exceeds base
    // 2,000 cap under default-off (`exceeded_cap`), succeeds under opt-in
    // 20,000 cap (`search_index_prefilter`).
    let pg = shared_pg().await;
    let (admin, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        NoTls,
    )
    .await
    .expect("admin connect");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let t_cap = tenant("t-sof-cap-split");
    backend
        .create(
            &t_cap,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-cap-real",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "cap-2500"}]}
            }),
            FhirVersion::R4,
        )
        .await
        .expect("create cap obs");
    admin
        .execute(
            "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name, value_token_code) \
             SELECT $1, 'Observation', 'syn-' || g::text, 'code', 'cap-2500' \
             FROM generate_series(1, 2500) AS g",
            &[&t_cap.tenant_id().as_str()],
        )
        .await
        .expect("seed 2500 search_index rows");
    let cap_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "where": [{"path": "(code.coding.first().code) = 'cap-2500'"}],
        "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
    });
    let cap_q = NativeSqlQuery {
        relations: vec![NativeRelation {
            name: "__sof_node_0".to_string(),
            display: "obs".to_string(),
            labels: vec!["obs".to_string()],
            source: NativeRelationSource::View(cap_view),
            slice: None,
        }],
        sql: "SELECT id FROM obs".to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 100,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };
    clear_prefilter_logs();
    let default_cap_res = default_runner
        .run_sql_query(&t_cap, cap_q.clone())
        .await
        .expect("default cap query");
    assert_eq!(
        default_cap_res.rows,
        vec![vec![Some(json!("obs-cap-real"))]]
    );
    assert!(
        !prefilter_log_lines(&[t_cap.tenant_id().as_str(), "reason=\"exceeded_cap\""]).is_empty(),
        "default-off must enforce 2,000 cap; logs: {:?}",
        prefilter_log_lines(&[t_cap.tenant_id().as_str()])
    );

    clear_prefilter_logs();
    let optin_cap_res = runner
        .run_sql_query(&t_cap, cap_q)
        .await
        .expect("opt-in cap query");
    assert_eq!(optin_cap_res.rows, vec![vec![Some(json!("obs-cap-real"))]]);
    assert!(
        !prefilter_log_lines(&[
            t_cap.tenant_id().as_str(),
            "sof_prefilter_path=\"search_index_prefilter\""
        ])
        .is_empty(),
        "opt-in must apply 20,000 cap for 2,501 matches; logs: {:?}",
        prefilter_log_lines(&[t_cap.tenant_id().as_str()])
    );
}

#[tokio::test]
async fn combined_all_three_sof_flags_differential_parity_on_postgres() {
    let _log_guard = LOG_TEST_LOCK.lock().await;
    capture_prefilter_logs();

    let defaults = PostgresConfig::default();
    assert!(!defaults.sof_decorrelate);
    assert!(!defaults.sof_multitable_prefilter);
    assert!(!defaults.sof_scalar_foreach_fusion);

    let backend_on = new_backend_with_flags(true, true, true).await;
    let backend_off = new_backend_with_flags(false, false, false).await;
    let runner_on = backend_on.sof_runner().expect("all-on postgres SofRunner");
    let runner_off = backend_off
        .sof_runner()
        .expect("all-off postgres SofRunner");
    let t = tenant("t-sof-all-three-flags");

    for (id, class_code) in [("enc-1", "IMP"), ("enc-2", "AMB"), ("enc-3", "EMER")] {
        backend_on
            .create(
                &t,
                "Encounter",
                json!({
                    "resourceType": "Encounter",
                    "id": id,
                    "status": "finished",
                    "class": {"code": class_code}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed encounter");
    }
    for (id, enc_ref, code_obj) in [
        (
            "obs-match-1",
            "Encounter/enc-1",
            json!({"coding": [{"system": "http://loinc.org", "code": "89579-7"}]}),
        ),
        (
            "obs-match-2",
            "Encounter/enc-2",
            json!({"coding": [{"system": "http://loinc.org", "code": "96574-9"}]}),
        ),
        (
            "obs-decoy-second",
            "Encounter/enc-1",
            json!({"coding": [
                {"system": "http://loinc.org", "code": "0000-0"},
                {"system": "http://loinc.org", "code": "89579-7"}
            ]}),
        ),
        (
            "obs-other",
            "Encounter/enc-3",
            json!({"coding": [{"system": "http://loinc.org", "code": "1111-1"}]}),
        ),
    ] {
        backend_on
            .create(
                &t,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "encounter": {"reference": enc_ref},
                    "code": code_obj
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed observation");
    }
    for condition in [
        json!({
            "resourceType": "Condition",
            "id": "cond-1",
            "encounter": {"reference": "Encounter/enc-1"},
            "code": {"coding": [
                {"system": "http://hl7.org/fhir/sid/icd-10-cm", "code": "E11.9"},
                {"system": "http://snomed.info/sct", "code": "44054006"}
            ]}
        }),
        json!({
            "resourceType": "Condition",
            "id": "cond-2",
            "encounter": {"reference": "Encounter/enc-2"},
            "code": {"coding": [
                {"system": "http://hl7.org/fhir/sid/icd-10-cm", "code": "I10"}
            ]}
        }),
        json!({
            "resourceType": "Condition",
            "id": "cond-3-empty",
            "encounter": {"reference": "Encounter/enc-2"},
            "code": {"coding": []}
        }),
        json!({
            "resourceType": "Condition",
            "id": "cond-4-missing",
            "encounter": {"reference": "Encounter/enc-1"}
        }),
    ] {
        backend_on
            .create(&t, "Condition", condition, FhirVersion::R4)
            .await
            .expect("seed condition");
    }

    let enc_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Encounter",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "class_code", "path": "class.code", "type": "code"}
        ]}]
    });
    let obs_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "encounter_reference", "path": "encounter.reference", "type": "string"},
            {"name": "code_code", "path": "code.coding.first().code", "type": "code"}
        ]}]
    });
    let make_cond_view = |mode: &str| {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Condition",
            "status": "active",
            "select": [
                {
                    "column": [
                        {"name": "id", "path": "id", "type": "id"},
                        {"name": "encounter_reference", "path": "encounter.reference", "type": "string"}
                    ]
                },
                {
                    mode: "code.coding",
                    "column": [
                        {"name": "cond_code", "path": "code", "type": "code"}
                    ]
                }
            ]
        })
    };

    let build_query = |cond_mode: &str, sql: &str| NativeSqlQuery {
        relations: vec![
            NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "encounters".to_string(),
                labels: vec!["encounters".to_string()],
                source: NativeRelationSource::View(enc_view.clone()),
                slice: None,
            },
            NativeRelation {
                name: "__sof_node_1".to_string(),
                display: "observations".to_string(),
                labels: vec!["observations".to_string()],
                source: NativeRelationSource::View(obs_view.clone()),
                slice: None,
            },
            NativeRelation {
                name: "__sof_node_2".to_string(),
                display: "conditions".to_string(),
                labels: vec!["conditions".to_string()],
                source: NativeRelationSource::View(make_cond_view(cond_mode)),
                slice: None,
            },
        ],
        sql: sql.to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 100,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };

    // Query exercises ALL THREE optimizations simultaneously:
    // 1. multitable IN-list code prefiltering on `observations`
    // 2. scalar-prefix `forEach` fusion on `conditions` (`code.coding`)
    // 3. SELECT-subquery decorrelation on correlated `EXISTS` and scalar `count(*)`
    let combined_sql = "\
        WITH matched_obs AS ( \
            SELECT o.id AS obs_id, o.encounter_reference, o.code_code \
            FROM observations AS o \
            WHERE o.code_code IN ('89579-7', '96574-9') \
        ) \
        SELECT e.id AS enc_id, \
               m.obs_id, \
               m.code_code, \
               EXISTS ( \
                   SELECT 1 FROM conditions AS c \
                   WHERE c.encounter_reference = 'Encounter/' || e.id \
                     AND c.cond_code = 'E11.9' \
               ) AS has_dm, \
               ( \
                   SELECT count(*) FROM conditions AS c \
                   WHERE c.encounter_reference = 'Encounter/' || e.id \
               ) AS cond_rows \
        FROM encounters AS e \
        INNER JOIN matched_obs AS m ON m.encounter_reference = 'Encounter/' || e.id \
        ORDER BY e.id, m.obs_id";

    for (label, mode) in [("forEach", "forEach"), ("forEachOrNull", "forEachOrNull")] {
        let q = build_query(mode, combined_sql);
        clear_prefilter_logs();
        let on_res = runner_on
            .run_sql_query(&t, q.clone())
            .await
            .unwrap_or_else(|e| panic!("all-on {label} query failed: {e}"));
        assert!(
            !prefilter_log_lines(&[
                t.tenant_id().as_str(),
                "resource_type=Observation",
                "sof_prefilter_path=\"search_index_prefilter\""
            ])
            .is_empty(),
            "all-on {label} must engage Observation multitable prefilter; logs: {:?}",
            prefilter_log_lines(&[t.tenant_id().as_str()])
        );

        let off_res = runner_off
            .run_sql_query(&t, q.clone())
            .await
            .unwrap_or_else(|e| panic!("all-off {label} query failed: {e}"));
        assert_eq!(on_res.columns, off_res.columns, "{label}: columns differ");
        assert_eq!(on_res.rows, off_res.rows, "{label}: rows differ");
        assert_eq!(
            on_res.rows.len(),
            2,
            "{label}: expected 2 matched encounter-observation rows"
        );

        #[cfg(feature = "test-utils")]
        {
            let plan = backend_on
                .explain_sql_query(FhirVersion::R4, &t, q)
                .await
                .unwrap_or_else(|e| panic!("explain all-on {label} failed: {e}"))
                .to_string();
            assert!(
                plan_has_id_any(&plan),
                "all-on {label} EXPLAIN must show Observation id = ANY(...): {plan}"
            );
            assert!(
                !plan.contains("SubPlan"),
                "all-on {label} EXPLAIN must decorrelate SELECT subqueries without SubPlan: {plan}"
            );
        }
    }
}

#[tokio::test]
async fn multitable_prefilter_joined_malformed_numeric_code_falls_back_via_dirty_ledger() {
    let _log_guard = LOG_TEST_LOCK.lock().await;
    capture_prefilter_logs();

    let backend_optin = new_backend_with_optin(true).await;
    let backend_default = new_backend_with_optin(false).await;
    let runner_optin = backend_optin
        .sof_runner()
        .expect("opt-in postgres SofRunner");
    let runner_default = backend_default
        .sof_runner()
        .expect("default postgres SofRunner");
    let t = tenant("t-sof-joined-malformed-code");

    backend_optin
        .create(
            &t,
            "Encounter",
            json!({
                "resourceType": "Encounter",
                "id": "enc-1",
                "status": "finished",
                "class": {"code": "IMP"}
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed enc-1");
    backend_optin
        .create(
            &t,
            "Encounter",
            json!({
                "resourceType": "Encounter",
                "id": "enc-2",
                "status": "finished",
                "class": {"code": "AMB"}
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed enc-2");
    backend_optin
        .create(
            &t,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-str",
                "status": "final",
                "encounter": {"reference": "Encounter/enc-1"},
                "code": {"coding": [{"system": "http://loinc.org", "code": "123"}]}
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed obs-str");
    // Malformed numeric `code`: token indexing skips non-string codes and
    // records `Observation` in `search_index_dirty`, so multi-table
    // prefiltering MUST fall back to a full scan and return this row too.
    backend_optin
        .create(
            &t,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-num",
                "status": "final",
                "encounter": {"reference": "Encounter/enc-1"},
                "code": {"coding": [{"system": "http://loinc.org", "code": 123}]}
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed obs-num");
    backend_optin
        .create(
            &t,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-str-2",
                "status": "final",
                "encounter": {"reference": "Encounter/enc-2"},
                "code": {"coding": [{"system": "http://loinc.org", "code": "456"}]}
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed obs-str-2");
    backend_optin
        .create(
            &t,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-other",
                "status": "final",
                "encounter": {"reference": "Encounter/enc-1"},
                "code": {"coding": [{"system": "http://loinc.org", "code": "999"}]}
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed obs-other");

    let enc_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Encounter",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "class_code", "path": "class.code", "type": "code"}
        ]}]
    });
    let obs_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "encounter_reference", "path": "encounter.reference", "type": "string"},
            {"name": "code_code", "path": "code.coding.first().code", "type": "code"}
        ]}]
    });
    let join_sql = "\
        SELECT o.id, e.class_code \
        FROM obs AS o \
        INNER JOIN encounters AS e ON o.encounter_reference = 'Encounter/' || e.id \
        WHERE o.code_code IN ('123', '456') \
        ORDER BY o.id";
    assert_eq!(
        selective_code_filter_from_sql(&obs_view, join_sql, "obs", NativeDialect::Postgres),
        Some(("code", "code", vec!["123".to_string(), "456".to_string()])),
        "multitable extractor must produce a candidate for the joined Observation table"
    );

    let join_q = NativeSqlQuery {
        relations: vec![
            NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "encounters".to_string(),
                labels: vec!["encounters".to_string()],
                source: NativeRelationSource::View(enc_view),
                slice: None,
            },
            NativeRelation {
                name: "__sof_node_1".to_string(),
                display: "obs".to_string(),
                labels: vec!["obs".to_string()],
                source: NativeRelationSource::View(obs_view),
                slice: None,
            },
        ],
        sql: join_sql.to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 100,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    };

    clear_prefilter_logs();
    let optin_res = runner_optin
        .run_sql_query(&t, join_q.clone())
        .await
        .expect("opt-in joined malformed-code query");
    let default_res = runner_default
        .run_sql_query(&t, join_q.clone())
        .await
        .expect("default joined malformed-code query");

    let expected = vec![
        vec![Some(json!("obs-num")), Some(json!("IMP"))],
        vec![Some(json!("obs-str")), Some(json!("IMP"))],
        vec![Some(json!("obs-str-2")), Some(json!("AMB"))],
    ];
    assert_eq!(
        optin_res.rows, expected,
        "multitable prefilter must fall back on search_index_dirty and return malformed numeric code row"
    );
    assert_eq!(optin_res.rows, default_res.rows);
    assert!(
        !prefilter_log_lines(&[
            t.tenant_id().as_str(),
            "sof_prefilter_path=\"full_scan_fallback\"",
            "reason=\"index_incomplete\""
        ])
        .is_empty(),
        "expected index_incomplete full-scan fallback log for malformed joined code; logs: {:?}",
        prefilter_log_lines(&[t.tenant_id().as_str()])
    );

    #[cfg(feature = "test-utils")]
    {
        let plan = backend_optin
            .explain_sql_query(FhirVersion::R4, &t, join_q)
            .await
            .expect("explain joined malformed-code fallback")
            .to_string();
        assert!(
            !plan_has_id_any(&plan),
            "search_index_dirty fallback must not inject id = ANY(...): {plan}"
        );
    }
}
