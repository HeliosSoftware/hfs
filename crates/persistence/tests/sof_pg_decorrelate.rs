//! Differential and randomized PostgreSQL integration tests for
//! SELECT-projection subquery decorrelation (`helios_sof::sqlquery::decorrelate`).
//!
//! Decorrelation is opt-in (`HFS_SOF_PG_DECORRELATE`, off by default), so every
//! backend here states the setting it runs with. Every case runs the same
//! full-mode SQL Query twice against real PostgreSQL: once with
//! `PostgresConfig { sof_decorrelate: true }` (opted in, decorrelated) and once
//! with `PostgresConfig { sof_decorrelate: false }` (original SQL as written).
//! The two must agree on column names, column types, and row multisets.
//!
//! The suite covers:
//! - correlated `EXISTS` / `NOT EXISTS`, ungrouped scalar aggregates, and
//!   grouped scalar aggregates over NULL keys, duplicates, empty tables, and
//!   mixed types (`text`, `integer`, `decimal`, `boolean`);
//! - regression cases for every correctness finding (parenthesized `OR`,
//!   cross-type `numeric` vs `float8` keys, multi-table inner `JOIN` correlated
//!   on table 2+, unaliased PG derived column names, `GROUP BY` on output
//!   alias, partial alias column lists, duplicate column names under wildcards,
//!   non-allowlisted fallible functions such as `mod()`, `CASE`-guarded
//!   expressions in grouped lifts, and user aliases colliding with helper
//!   names);
//! - the `HFS_SOF_PG_DECORRELATE` switch (`EXPLAIN` shows no `SubPlan` when
//!   enabled and retains `SubPlan`, with no helper CTE, when disabled or left
//!   unset);
//! - a deterministic randomized differential generator exercising 480 queries
//!   (five fixed seeds of 96), half in accepted shapes and half in refused
//!   ones (including float aggregates, `numeric` `min`/`max`, unordered
//!   `LIMIT`/`OFFSET`, and `COLLATE` wrappers).

#![cfg(all(feature = "postgres", feature = "R4"))]

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use helios_fhir::FhirVersion;
use helios_persistence::backends::postgres::{PostgresBackend, PostgresConfig};
use helios_persistence::core::ResourceStorage;
use helios_persistence::core::sof_runner::{
    NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder, ViewFilters,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_sof::sqlquery::{
    NativeDialect, NativeSql, NativeSqlOptions, QueryResult, TableSchema,
    prepare_native_sql_with_options,
};
use serde_json::{Value, json};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio::sync::OnceCell;

struct SharedPg {
    host: String,
    port: u16,
    _container: testcontainers::ContainerAsync<Postgres>,
}

static SHARED_PG16: OnceCell<SharedPg> = OnceCell::const_new();
static SHARED_PG14: OnceCell<SharedPg> = OnceCell::const_new();

/// Tracing subscriber installed once for this integration test binary that
/// counts every savepoint fallback warning emitted by
/// `postgres_native::log_decorrelate_fallback`, keyed by tenant ID.
///
/// The differential and randomized harnesses assert zero fallbacks on every
/// case so invalid rewritten SQL can never pass silently behind the fallback.
struct FallbackCounter {
    by_tenant: Mutex<HashMap<String, usize>>,
}

/// How the fallback warning of `postgres_native::log_decorrelate_fallback`
/// starts.
const FALLBACK_WARNING: &str = "decorrelated SQL query failed";

struct FallbackEventVisitor {
    is_fallback: bool,
    tenant: Option<String>,
}

impl FallbackEventVisitor {
    fn record(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" && value.contains(FALLBACK_WARNING) {
            self.is_fallback = true;
        } else if field.name() == "tenant" {
            self.tenant = Some(value.to_string());
        }
    }
}

impl tracing::field::Visit for FallbackEventVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.record(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        // A string recorded through `Debug` arrives quoted.
        self.record(field, format!("{value:?}").trim_matches('"'));
    }
}

impl tracing::Subscriber for FallbackCounter {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.level() <= &tracing::Level::WARN
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().level() != &tracing::Level::WARN {
            return;
        }
        let mut visitor = FallbackEventVisitor {
            is_fallback: false,
            tenant: None,
        };
        event.record(&mut visitor);
        if visitor.is_fallback {
            let tenant = visitor.tenant.unwrap_or_default();
            let mut map = self.by_tenant.lock().unwrap_or_else(|e| e.into_inner());
            *map.entry(tenant).or_insert(0) += 1;
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

static FALLBACK_COUNTER: OnceLock<Arc<FallbackCounter>> = OnceLock::new();

fn fallback_counter() -> &'static Arc<FallbackCounter> {
    FALLBACK_COUNTER.get_or_init(|| {
        let counter = Arc::new(FallbackCounter {
            by_tenant: Mutex::new(HashMap::new()),
        });
        tracing::subscriber::set_global_default(Arc::clone(&counter))
            .expect("install FallbackCounter tracing subscriber");
        counter
    })
}

fn fallback_count_for(tenant_id: &str) -> usize {
    let counter = fallback_counter();
    counter
        .by_tenant
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(tenant_id)
        .copied()
        .unwrap_or(0)
}

#[test]
fn fallback_counter_detects_decorrelation_fallback_warning() {
    let t = "decorr-counter-self-test";
    let before = fallback_count_for(t);
    tracing::warn!(
        runner = "postgres-indb",
        tenant = %t,
        sqlstate = "42P01",
        error = "missing FROM-clause entry for table \"e\"",
        "decorrelated SQL query failed; retrying original SQL without decorrelation"
    );
    assert_eq!(
        fallback_count_for(t),
        before + 1,
        "FallbackCounter must observe the decorrelation fallback warning"
    );
}

#[test]
fn all_cases_and_randomized_queries_match_expected_rewrite_state() {
    let schemas = leaf_schemas();
    for Case {
        name,
        sql,
        rewritten,
        ..
    } in CASES
    {
        let prep = prepare_decorrelated(sql, &schemas)
            .unwrap_or_else(|e| panic!("case {name}: prepare failed: {e}"));
        assert_eq!(
            prep.decorrelated, *rewritten,
            "case {name}: unexpected rewrite state:\n{}",
            prep.statement
        );
    }

    let mut rewritten = 0usize;
    let mut refused = 0usize;
    for (seed_idx, &seed) in RANDOMIZED_SEEDS.iter().enumerate() {
        let mut rng = Rng(seed);
        for idx in 0..RANDOMIZED_QUERIES_PER_SEED {
            let (sql, expect_rewritten) = generate_random_query(&mut rng, idx);
            let prep = prepare_decorrelated(&sql, &schemas).unwrap_or_else(|e| {
                panic!("seed#{seed_idx} ({seed:#x}) q#{idx}: prepare failed: {e}\nsql: {sql}")
            });
            assert_eq!(
                prep.decorrelated, expect_rewritten,
                "seed#{seed_idx} ({seed:#x}) q#{idx}: unexpected rewrite state\norig: {sql}\nrewritten:\n{}",
                prep.statement
            );
            if prep.decorrelated {
                rewritten += 1;
            } else {
                refused += 1;
            }
        }
    }
    let total = RANDOMIZED_SEEDS.len() * RANDOMIZED_QUERIES_PER_SEED;
    assert_eq!(rewritten, total / 2);
    assert_eq!(refused, total / 2);
}

async fn start_pg(tag: &'static str) -> SharedPg {
    let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
    let container = container_cleanup::with_cleanup_label(
        Postgres::default()
            .with_tag(tag)
            .with_label("github.run_id", &run_id),
    )
    .start()
    .await
    .unwrap_or_else(|e| panic!("Failed to start PostgreSQL {tag} container: {e}"));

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
}

async fn shared_pg16() -> &'static SharedPg {
    SHARED_PG16.get_or_init(|| start_pg("16-alpine")).await
}

async fn shared_pg14() -> &'static SharedPg {
    SHARED_PG14.get_or_init(|| start_pg("14-alpine")).await
}

/// A backend on PostgreSQL 16 whose decorrelation setting is stated:
/// `true` opts in, `false` runs every statement as written.
async fn new_backend(sof_decorrelate: bool) -> PostgresBackend {
    new_backend_on(shared_pg16().await, sof_decorrelate).await
}

/// A backend on the given PostgreSQL instance with `sof_decorrelate` stated.
async fn new_backend_on(pg: &SharedPg, sof_decorrelate: bool) -> PostgresBackend {
    new_backend_on_with(pg, |config| config.sof_decorrelate = sof_decorrelate).await
}

/// A backend that leaves `sof_decorrelate` at the `PostgresConfig` default:
/// a server started without `HFS_SOF_PG_DECORRELATE`.
#[cfg(feature = "test-utils")]
async fn new_backend_with_setting_unset() -> PostgresBackend {
    new_backend_on_with(shared_pg16().await, |_| {}).await
}

async fn new_backend_on_with(
    pg: &SharedPg,
    configure: impl FnOnce(&mut PostgresConfig),
) -> PostgresBackend {
    let mut config = PostgresConfig {
        host: pg.host.clone(),
        port: pg.port,
        dbname: "postgres".to_string(),
        user: "postgres".to_string(),
        password: Some("postgres".to_string()),
        max_connections: 4,
        ..Default::default()
    };
    configure(&mut config);
    let backend = PostgresBackend::new(config)
        .await
        .expect("create PostgresBackend");
    backend.init_schema().await.expect("init_schema");
    backend
}

fn tenant(id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
}

fn encounters_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Encounter",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "class_code", "path": "class.code", "type": "code"},
            {"name": "subject_reference", "path": "subject.reference", "type": "string"},
            {"name": "period_start", "path": "period.start", "type": "dateTime"},
            {"name": "period_end", "path": "period.end", "type": "dateTime"},
            {"name": "reason_display", "path": "reasonCode.first().coding.first().display", "type": "string"}
        ]}]
    })
}

fn observations_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "code", "path": "code.coding.first().code", "type": "code"},
            {"name": "encounter_reference", "path": "encounter.reference", "type": "string"},
            {"name": "issued", "path": "issued", "type": "instant"},
            {"name": "value_integer", "path": "valueInteger", "type": "integer"},
            {"name": "value_decimal", "path": "valueQuantity.value", "type": "decimal"},
            {"name": "value_boolean", "path": "valueBoolean", "type": "boolean"}
        ]}]
    })
}

fn conditions_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Condition",
        "status": "active",
        "select": [{"column": [
            {"name": "id", "path": "id", "type": "id"},
            {"name": "encounter_reference", "path": "encounter.reference", "type": "string"},
            {"name": "code_display", "path": "code.coding.first().display", "type": "string"}
        ]}]
    })
}

/// The dependency ViewDefinitions of every case, by label.
fn views() -> [(&'static str, Value); 3] {
    [
        ("encounters", encounters_view()),
        ("observations", observations_view()),
        ("conditions", conditions_view()),
    ]
}

async fn create_all(
    backend: &PostgresBackend,
    t: &TenantContext,
    resource_type: &str,
    resources: impl IntoIterator<Item = Value>,
) {
    for resource in resources {
        backend
            .create(t, resource_type, resource, FhirVersion::R4)
            .await
            .unwrap();
    }
}

async fn seed_dataset(backend: &PostgresBackend, t: &TenantContext) {
    let encounters = [
        // Patient 1: index IMP discharge + 10-day IMP readmission
        json!({
            "resourceType": "Encounter", "id": "e1", "status": "finished",
            "class": {"code": "IMP"},
            "subject": {"reference": "Patient/p1"},
            "period": {"start": "2026-01-01T08:00:00Z", "end": "2026-01-05T12:00:00Z"},
            "reasonCode": [{"coding": [{"display": "Pneumonia"}]}]
        }),
        json!({
            "resourceType": "Encounter", "id": "e2", "status": "finished",
            "class": {"code": "IMP"},
            "subject": {"reference": "Patient/p1"},
            "period": {"start": "2026-01-15T10:00:00Z", "end": "2026-01-18T14:00:00Z"},
            "reasonCode": [{"coding": [{"display": "Sepsis"}]}]
        }),
        // Patient 2: index IMP discharge, NO readmission within 30 days (readm at day 45)
        json!({
            "resourceType": "Encounter", "id": "e3", "status": "finished",
            "class": {"code": "IMP"},
            "subject": {"reference": "Patient/p2"},
            "period": {"start": "2026-01-02T08:00:00Z", "end": "2026-01-04T12:00:00Z"},
            "reasonCode": [{"coding": [{"display": "Asthma"}]}]
        }),
        json!({
            "resourceType": "Encounter", "id": "e4", "status": "finished",
            "class": {"code": "IMP"},
            "subject": {"reference": "Patient/p2"},
            "period": {"start": "2026-02-20T08:00:00Z", "end": "2026-02-22T12:00:00Z"}
        }),
        // Patient 3: index IMP discharge with NULL subject & NULL reasonCode
        json!({
            "resourceType": "Encounter", "id": "e5", "status": "finished",
            "class": {"code": "IMP"},
            "period": {"start": "2026-01-03T08:00:00Z", "end": "2026-01-06T12:00:00Z"}
        }),
        // Patient 4: outpatient encounter (non-IMP)
        json!({
            "resourceType": "Encounter", "id": "e6", "status": "finished",
            "class": {"code": "AMB"},
            "subject": {"reference": "Patient/p4"},
            "period": {"start": "2026-01-03T08:00:00Z", "end": "2026-01-03T09:00:00Z"}
        }),
    ];
    create_all(backend, t, "Encounter", encounters).await;

    let observations = [
        // Pending result after e1 discharge (2026-01-06 > 2026-01-05)
        json!({
            "resourceType": "Observation", "id": "o1", "status": "final",
            "code": {"coding": [{"code": "718-7"}]},
            "encounter": {"reference": "Encounter/e1"},
            "issued": "2026-01-06T09:00:00Z",
            "valueInteger": 12
        }),
        // Non-pending result before e1 discharge
        json!({
            "resourceType": "Observation", "id": "o2", "status": "final",
            "code": {"coding": [{"code": "718-7"}]},
            "encounter": {"reference": "Encounter/e1"},
            "issued": "2026-01-02T09:00:00Z",
            "valueInteger": 8
        }),
        // Pending result after e3 discharge, value <= 5 for OR-precedence tests
        json!({
            "resourceType": "Observation", "id": "o3", "status": "final",
            "code": {"coding": [{"code": "718-7"}]},
            "encounter": {"reference": "Encounter/e3"},
            "issued": "2026-01-05T15:00:00Z",
            "valueInteger": 5
        }),
        // Observation with NULL encounter reference and valueInteger = 0
        // (unmatched zero divisor for fallible-function / guarded-division tests)
        json!({
            "resourceType": "Observation", "id": "o4", "status": "final",
            "code": {"coding": [{"code": "718-7"}]},
            "issued": "2026-01-10T15:00:00Z",
            "valueInteger": 0
        }),
        // Second observation for e1 with different code & low value (catches lost OR parens!)
        json!({
            "resourceType": "Observation", "id": "o5", "status": "final",
            "code": {"coding": [{"code": "8867-4"}]},
            "encounter": {"reference": "Encounter/e1"},
            "issued": "2026-01-06T11:00:00Z",
            "valueInteger": 3
        }),
        // Two distinct high-precision decimals that BOTH equal 1.0::float8 in PG!
        json!({
            "resourceType": "Observation", "id": "o6", "status": "final",
            "code": {"coding": [{"code": "dec-test"}]},
            "encounter": {"reference": "Encounter/e2"},
            "valueQuantity": {"value": 1.00000000000000001}
        }),
        json!({
            "resourceType": "Observation", "id": "o7", "status": "final",
            "code": {"coding": [{"code": "dec-test"}]},
            "encounter": {"reference": "Encounter/e2"},
            "valueQuantity": {"value": 1.00000000000000002}
        }),
        // Boolean observations for boolean-key tests
        json!({
            "resourceType": "Observation", "id": "o8", "status": "final",
            "code": {"coding": [{"code": "bool-test"}]},
            "encounter": {"reference": "Encounter/e1"},
            "valueBoolean": true
        }),
        json!({
            "resourceType": "Observation", "id": "o9", "status": "final",
            "code": {"coding": [{"code": "bool-test"}]},
            "encounter": {"reference": "Encounter/e3"},
            "valueBoolean": false
        }),
        // Zero value on e6 (unmatched by conditions) for grouped CASE-guard test
        json!({
            "resourceType": "Observation", "id": "o10", "status": "final",
            "code": {"coding": [{"code": "zero-test"}]},
            "encounter": {"reference": "Encounter/e6"},
            "valueInteger": 0
        }),
    ];
    create_all(backend, t, "Observation", observations).await;

    let conditions = [
        // Duplicate display for e2 to test STRING_AGG(DISTINCT ...)
        json!({
            "resourceType": "Condition", "id": "c1",
            "subject": {"reference": "Patient/p1"},
            "encounter": {"reference": "Encounter/e2"},
            "code": {"coding": [{"display": "Acute sepsis"}]}
        }),
        json!({
            "resourceType": "Condition", "id": "c2",
            "subject": {"reference": "Patient/p1"},
            "encounter": {"reference": "Encounter/e2"},
            "code": {"coding": [{"display": "Acute sepsis"}]}
        }),
        json!({
            "resourceType": "Condition", "id": "c3",
            "subject": {"reference": "Patient/p1"},
            "encounter": {"reference": "Encounter/e2"},
            "code": {"coding": [{"display": "Hypoxia"}]}
        }),
        // Condition with NULL encounter reference
        json!({
            "resourceType": "Condition", "id": "c4",
            "subject": {"reference": "Patient/p1"},
            "code": {"coding": [{"display": "Unlinked"}]}
        }),
        // Condition on e1 for multi-table join & grouped tests
        json!({
            "resourceType": "Condition", "id": "c5",
            "subject": {"reference": "Patient/p1"},
            "encounter": {"reference": "Encounter/e1"},
            "code": {"coding": [{"display": "Pneumonia"}]}
        }),
    ];
    create_all(backend, t, "Condition", conditions).await;
}

fn make_native_query(sql: &str) -> NativeSqlQuery {
    let relations = views()
        .into_iter()
        .enumerate()
        .map(|(index, (label, view))| NativeRelation {
            name: format!("__sof_node_{index}"),
            display: label.to_string(),
            labels: vec![label.to_string()],
            source: NativeRelationSource::View(view),
            slice: None,
        })
        .collect();
    NativeSqlQuery {
        relations,
        sql: sql.to_string(),
        bindings: Vec::new(),
        filters: ViewFilters::default(),
        max_rows: 1000,
        timeout: Duration::from_secs(30),
        peek: false,
        peek_order: PeekOrder::Preserve,
        export: false,
    }
}

/// The schema of every dependency ViewDefinition by label, as the composer
/// hands them to the decorrelator.
fn leaf_schemas() -> HashMap<String, TableSchema> {
    views()
        .into_iter()
        .map(|(label, view)| {
            let schema = TableSchema::try_from_view_definition(&view).unwrap();
            (label.to_string(), schema)
        })
        .collect()
}

/// Prepares `sql` with decorrelation requested, the way the composer does for
/// a full-mode query on an opted-in backend. `decorrelated` on the result says
/// whether the pass rewrote the statement, and `statement` is what then runs.
fn prepare_decorrelated(
    sql: &str,
    leaf_schemas: &HashMap<String, TableSchema>,
) -> Result<NativeSql, helios_sof::sqlquery::SqlQueryError> {
    let labels: HashSet<String> = views()
        .into_iter()
        .map(|(label, _)| label.to_string())
        .collect();
    prepare_native_sql_with_options(
        sql,
        NativeDialect::Postgres,
        &labels,
        &[],
        1,
        NativeSqlOptions {
            materialize_expensive_join_ctes: true,
            decorrelate_select_subqueries: true,
            eager_agg_schemas: Some(leaf_schemas),
            declared_labels: None,
        },
    )
}

/// Runs `sql` for `tenant` on a backend that decorrelates and on one that runs
/// it as written, and asserts both agree on column names and column types.
/// Returns `(decorrelated, as written)` for the caller to compare the rows.
///
/// `context` names the case in a failure; `rewritten_sql` is printed with it.
async fn run_with_and_without_decorrelation(
    backend_on: &PostgresBackend,
    backend_off: &PostgresBackend,
    tenant: &TenantContext,
    sql: &str,
    context: &str,
    rewritten_sql: &str,
) -> (QueryResult, QueryResult) {
    let tenant_key = tenant.tenant_id().as_str();
    let fallbacks_before = fallback_count_for(tenant_key);
    let runner_on = backend_on.sof_runner().expect("runner on");
    let runner_off = backend_off.sof_runner().expect("runner off");
    let rew = runner_on
        .run_sql_query(tenant, make_native_query(sql))
        .await
        .unwrap_or_else(|e| {
            panic!("{context} decorrelated failed: {e}\norig: {sql}\nrewritten:\n{rewritten_sql}")
        });
    let fallbacks_after = fallback_count_for(tenant_key);
    assert_eq!(
        fallbacks_after,
        fallbacks_before,
        "{context}: decorrelation fallback fired {} time(s) — rewritten SQL must not error\norig: {sql}\nrewritten:\n{rewritten_sql}",
        fallbacks_after - fallbacks_before
    );
    let orig = runner_off
        .run_sql_query(tenant, make_native_query(sql))
        .await
        .unwrap_or_else(|e| panic!("{context} original failed: {e}\norig: {sql}"));

    assert_eq!(
        rew.columns, orig.columns,
        "{context}: columns diverged\norig: {sql}\nrewritten:\n{rewritten_sql}"
    );
    assert_eq!(
        rew.column_types, orig.column_types,
        "{context}: column_types diverged\norig: {sql}\nrewritten:\n{rewritten_sql}"
    );
    (rew, orig)
}

/// Canonical multiset of rows (sorted JSON strings) so order-insensitive
/// queries compare identically while preserving exact row multiplicities.
fn multiset_rows(rows: &[Vec<Option<Value>>]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| serde_json::to_string(r).unwrap())
        .collect();
    out.sort();
    out
}

/// Canonical ordered rows for queries with a deterministic `ORDER BY`.
fn ordered_rows(rows: &[Vec<Option<Value>>]) -> Vec<String> {
    rows.iter()
        .map(|r| serde_json::to_string(r).unwrap())
        .collect()
}

/// One differential case.
struct Case {
    name: &'static str,
    sql: &'static str,
    /// Whether the decorrelator must rewrite this query.
    rewritten: bool,
    /// Whether row order is deterministic (`ORDER BY` pins every tie).
    ordered: bool,
}

const CASES: &[Case] = &[
    // Two correlated EXISTS next to `i.*` over a CTE.
    Case {
        name: "exists_two_with_wildcard",
        sql: "WITH idx AS ( \
                SELECT e.id, e.subject_reference AS p, e.period_end::TIMESTAMPTZ AS de \
                FROM encounters AS e WHERE e.class_code = 'IMP' \
             ), \
             f AS ( \
                SELECT i.*, \
                  EXISTS (SELECT 1 FROM encounters AS n \
                          WHERE n.subject_reference = i.p AND n.class_code = 'IMP' \
                            AND n.id <> i.id AND n.period_start::TIMESTAMPTZ > i.de \
                            AND n.period_start::TIMESTAMPTZ <= i.de + INTERVAL '30 days') AS readm, \
                  EXISTS (SELECT 1 FROM observations AS o \
                          WHERE o.encounter_reference = 'Encounter/' || i.id \
                            AND o.issued::TIMESTAMPTZ > i.de) AS pend \
                FROM idx AS i \
             ) \
             SELECT CASE WHEN readm THEN 'Returned' ELSE 'Did not return' END AS grp, \
                    count(*) AS discharges, \
                    count(*) FILTER (WHERE pend) AS with_pending \
             FROM f GROUP BY readm ORDER BY readm DESC",
        rewritten: true,
        ordered: true,
    },
    // Duplicate outer rows, NOT EXISTS, and CASE WHEN EXISTS.
    Case {
        name: "exists_duplicate_outer_rows_and_not_exists",
        sql: "WITH dup AS ( \
                SELECT e.id, e.subject_reference AS pat FROM encounters AS e \
                UNION ALL \
                SELECT e.id, e.subject_reference AS pat FROM encounters AS e WHERE e.id = 'e1' \
             ) \
             SELECT d.id, \
                    CASE WHEN EXISTS (SELECT 1 FROM observations AS o \
                                      WHERE o.encounter_reference = 'Encounter/' || d.id) \
                         THEN 'has_obs' ELSE 'none' END AS obs_state, \
                    NOT EXISTS (SELECT 1 FROM conditions AS c \
                                WHERE c.encounter_reference = 'Encounter/' || d.id) AS no_cond \
             FROM dup AS d \
             ORDER BY d.id, obs_state",
        rewritten: true,
        ordered: true,
    },
    // Ungrouped STRING_AGG(DISTINCT ...) inside concat_ws, keyed on the
    // nullable side of a LEFT JOIN (NULL `r.id`).
    Case {
        name: "ungrouped_string_agg_after_left_join",
        sql: "WITH pend AS ( \
                SELECT e.id AS idx_id, e.subject_reference AS p, e.period_end::TIMESTAMPTZ AS dc \
                FROM encounters AS e WHERE e.class_code = 'IMP' \
             ), \
             re AS ( \
                SELECT p.*, r.id AS re_id, \
                  concat_ws('; ', r.reason_display, \
                    (SELECT string_agg(DISTINCT c.code_display, '; ' ORDER BY c.code_display) \
                     FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || r.id)) AS re_reason \
                FROM pend AS p \
                LEFT JOIN encounters AS r \
                  ON r.subject_reference = p.p AND r.class_code = 'IMP' AND r.id <> p.idx_id \
                 AND r.period_start::TIMESTAMPTZ > p.dc \
                 AND r.period_start::TIMESTAMPTZ <= p.dc + INTERVAL '30 days' \
             ) \
             SELECT idx_id, re_id, re_reason FROM re ORDER BY idx_id, re_id NULLS FIRST",
        rewritten: true,
        ordered: true,
    },
    // Ungrouped COUNT(*), COUNT(col), SUM, MIN, MAX, AVG over zero matches and
    // NULL keys: the counts are 0, the others NULL.
    Case {
        name: "ungrouped_all_aggs_zero_and_null_semantics",
        sql: "SELECT e.id, \
                    (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS cnt_all, \
                    (SELECT count(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS cnt_col, \
                    (SELECT sum(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS sum_v, \
                    (SELECT min(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS min_v, \
                    (SELECT max(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS max_v, \
                    (SELECT avg(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS avg_v \
             FROM encounters AS e \
             ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // Grouped SELECT with VALUES CTE, safe GROUP BY 1 / ORDER BY 1 (item 1 is
    // plain qualified `i.grp`, no wildcards), COUNT(*) = 0 and NULL group key.
    Case {
        name: "grouped_count_with_values_cte_and_null_group",
        sql: "WITH pairs(code, grp) AS ( \
                VALUES ('IMP', 'inpatient'), ('AMB', 'outpatient'), ('EMER', 'emergency') \
             ), \
             idx AS ( \
                SELECT p.grp, e.id AS enc FROM encounters AS e LEFT JOIN pairs AS p ON p.code = e.class_code \
             ), \
             hits AS ( \
                SELECT p.grp, c.code_display \
                FROM encounters AS e \
                JOIN pairs AS p ON p.code = e.class_code \
                JOIN conditions AS c ON c.encounter_reference = 'Encounter/' || e.id \
             ) \
             SELECT i.grp AS bucket, \
                    count(DISTINCT i.enc) AS enc_count, \
                    (SELECT count(*) FROM hits WHERE hits.grp = i.grp) AS hit_count, \
                    (SELECT string_agg(DISTINCT hits.code_display, ',' ORDER BY hits.code_display) \
                     FROM hits WHERE hits.grp = i.grp) AS hit_names \
             FROM idx AS i \
             GROUP BY 1 \
             ORDER BY 1 NULLS LAST",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 1: parenthesised OR must preserve parentheses across all 3 rewrites ---
    Case {
        name: "bug1_parenthesized_or_in_ungrouped_count_and_sum",
        sql: "SELECT e.id, \
                    (SELECT count(*) FROM observations AS o \
                     WHERE o.encounter_reference = 'Encounter/' || e.id \
                       AND (o.code = '718-7' OR o.code = '8867-4') \
                       AND o.value_integer > 5) AS cnt, \
                    (SELECT sum(o.value_integer) FROM observations AS o \
                     WHERE o.encounter_reference = 'Encounter/' || e.id \
                       AND (o.code = '718-7' OR o.code = '8867-4') \
                       AND o.value_integer > 5) AS total \
             FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "bug1_parenthesized_or_in_exists_mixed_predicate",
        sql: "SELECT e.id, \
                    EXISTS (SELECT 1 FROM observations AS o \
                            WHERE o.encounter_reference = 'Encounter/' || e.id \
                              AND (o.code = '8867-4' OR o.encounter_reference = 'Encounter/' || e.class_code) \
                              AND o.value_integer > 5) AS hit \
             FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "bug1_parenthesized_or_in_grouped_scalar_agg",
        sql: "SELECT e.id, count(*) AS n, \
                    (SELECT sum(o.value_integer) FROM observations AS o \
                     WHERE o.encounter_reference = 'Encounter/' || e.id \
                       AND (o.code = '718-7' OR o.code = '8867-4') \
                       AND o.value_integer > 5) AS total \
             FROM encounters AS e GROUP BY e.id ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 2: cross-type correlation keys (numeric vs float8) must NOT duplicate rows ---
    Case {
        name: "bug2_cross_type_numeric_vs_float8_refused_and_exact",
        sql: "WITH outer_f AS (SELECT 'i1' AS id, 1.0::float8 AS f) \
             SELECT i.id, \
                    (SELECT count(*) FROM observations AS n WHERE n.value_decimal = i.f) AS c \
             FROM outer_f AS i ORDER BY i.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "bug2_same_type_integer_and_boolean_keys_rewritten",
        sql: "WITH ints(k) AS (VALUES (12), (8), (0), (999)), \
                  bools(b) AS (VALUES (true), (false)) \
             SELECT i.k, \
                    (SELECT count(*) FROM observations AS o WHERE o.value_integer = i.k) AS int_cnt, \
                    (SELECT count(*) FROM observations AS o WHERE o.value_boolean = b.b) AS bool_cnt \
             FROM ints AS i CROSS JOIN bools AS b ORDER BY i.k, b.b",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 3: EXISTS with multi-table inner JOIN correlated on table 2 ---
    Case {
        name: "bug3_exists_multi_table_inner_join_correlated_on_second_table",
        sql: "SELECT e.id, \
                    EXISTS (SELECT 1 FROM observations AS o \
                            JOIN conditions AS c ON c.encounter_reference = o.encounter_reference \
                            WHERE c.encounter_reference = 'Encounter/' || e.id \
                              AND o.value_integer > 5) AS has_combo \
             FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 4: unaliased items keep exact PostgreSQL derived output column names ---
    Case {
        name: "bug4_unaliased_output_names_ungrouped_scalar_agg",
        sql: "WITH q AS ( \
                SELECT e.id, \
                       (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id), \
                       (SELECT sum(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) \
                FROM encounters AS e \
             ) \
             SELECT id, \"count\", \"sum\" FROM q ORDER BY id",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "bug4_unaliased_output_names_exists_not_exists_cast_and_case",
        sql: "SELECT e.id::text, \
                    EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id), \
                    NOT EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id), \
                    CASE WHEN EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) \
                         THEN 'y' ELSE e.class_code END, \
                    CASE WHEN EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) \
                         THEN 'y' ELSE 'n' END \
             FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "bug4_unaliased_output_names_grouped_scalar_agg",
        sql: "SELECT e.subject_reference, e.class_code::text, count(*), \
                    (SELECT sum(o.value_integer) FROM observations AS o WHERE o.encounter_reference = e.subject_reference) \
             FROM encounters AS e GROUP BY e.subject_reference, e.class_code \
             ORDER BY e.subject_reference NULLS LAST, e.class_code",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 5: GROUP BY on an output alias ---
    Case {
        name: "bug5_group_by_output_alias",
        sql: "SELECT e.id AS lbl, count(*) AS n, \
                    (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS obs_cnt \
             FROM encounters AS e \
             GROUP BY lbl \
             ORDER BY lbl",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 6: partial alias column list must preserve trailing columns ---
    Case {
        name: "bug6_partial_alias_column_list_on_cte_and_derived",
        sql: "WITH c(i2, p) AS (SELECT id, subject_reference, class_code FROM encounters) \
             SELECT c.*, \
                    EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || c.i2) AS f \
             FROM c ORDER BY c.i2",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "bug6_partial_alias_column_list_on_derived_table",
        sql: "SELECT j.*, \
                    EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || j.i2) AS f \
             FROM (SELECT id, subject_reference, class_code FROM encounters) AS j(i2, p) \
             ORDER BY j.i2",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 7: correlated EXISTS next to wildcard with duplicate column names ---
    Case {
        name: "bug7_duplicate_column_names_under_wildcard_refused",
        sql: "WITH c AS ( \
                SELECT e.id, o.id, e.class_code AS k \
                FROM encounters AS e JOIN observations AS o ON o.encounter_reference = 'Encounter/' || e.id \
             ) \
             SELECT c.*, \
                    EXISTS (SELECT 1 FROM conditions AS x WHERE x.code_display = c.k) AS f \
             FROM c",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "bug7_disambiguated_column_names_under_wildcard_rewritten",
        sql: "WITH c AS ( \
                SELECT e.id, o.id AS oid, e.class_code AS k \
                FROM encounters AS e JOIN observations AS o ON o.encounter_reference = 'Encounter/' || e.id \
             ) \
             SELECT c.*, \
                    EXISTS (SELECT 1 FROM conditions AS x WHERE x.code_display = c.k) AS f \
             FROM c ORDER BY c.id, c.oid",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 8: non-allowlisted fallible function mod() on unmatched zero row ---
    Case {
        name: "bug8_fallible_mod_in_scalar_agg_refused_no_div_zero",
        sql: "SELECT e.id, \
                    (SELECT sum(mod(10, o.value_integer)) \
                     FROM observations AS o \
                     WHERE o.encounter_reference = 'Encounter/' || e.id) AS m \
             FROM encounters AS e \
             WHERE e.id = 'e1' \
             ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    // --- Regression Bug 9: grouped lift keeps CASE-guarded division guarded ---
    Case {
        name: "bug9_grouped_lift_case_guarded_division_no_div_zero",
        sql: "SELECT o.encounter_reference AS eref, \
                    CASE WHEN (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = o.encounter_reference) > 0 \
                         THEN 100 / min(o.value_integer) \
                         ELSE 0 END AS guarded_ratio, \
                    ((SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = o.encounter_reference) > 0 \
                     AND (100 / min(o.value_integer)) > 5) AS guarded_and \
             FROM observations AS o \
             WHERE o.encounter_reference IS NOT NULL \
             GROUP BY o.encounter_reference \
             ORDER BY o.encounter_reference",
        rewritten: true,
        ordered: true,
    },
    // --- Regression Bug 10: user alias colliding with reserved helper names ---
    Case {
        name: "bug10_user_alias_colliding_with_sof_helper_names",
        sql: "SELECT \"__sof_o\".id, \
                    EXISTS (SELECT 1 FROM observations AS \"__sof_val\" \
                            WHERE \"__sof_val\".encounter_reference = 'Encounter/' || \"__sof_o\".id) AS \"__sof_rn\" \
             FROM encounters AS \"__sof_o\" \
             ORDER BY \"__sof_o\".id",
        rewritten: true,
        ordered: true,
    },
    // --- Ineligible subqueries stay untouched ---
    Case {
        name: "untouched_exists_with_inner_count",
        sql: "SELECT e.id, \
                    EXISTS (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS always_true \
             FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "untouched_scalar_agg_non_equi",
        sql: "SELECT e.id, \
                    (SELECT count(*) FROM observations AS o \
                     WHERE o.encounter_reference = 'Encounter/' || e.id \
                       AND o.issued::TIMESTAMPTZ > e.period_end::TIMESTAMPTZ) AS pend_cnt \
             FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    // --- Second-round parity regressions (`fix2_*`): nested `WITH` shadowing,
    // cross-type keys, typed literals, wildcard and whole-row arguments ---
    // Nested WITH shadowing an outer CTE whose inner projection has an underivable column.
    Case {
        name: "fix2_nested_with_shadow_underivable_refused",
        sql: "WITH a AS (SELECT e.id, e.class_code FROM encounters AS e), \
                   b AS (SELECT d.* FROM ( \
                       WITH a AS (SELECT e.class_code, e.id, (1 + 1)::text FROM encounters AS e) \
                       SELECT a.* FROM a \
                   ) AS d) \
              SELECT b.*, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || b.id) AS hit \
              FROM b ORDER BY b.id",
        rewritten: false,
        ordered: true,
    },
    // Nested WITH shadowing an outer CTE whose inner projection IS derivable rewrites cleanly.
    Case {
        name: "fix2_nested_with_shadow_derivable_rewritten",
        sql: "WITH a AS (SELECT e.id, e.class_code FROM encounters AS e), \
                   b AS (SELECT d.* FROM ( \
                       WITH a AS (SELECT e.class_code, e.id, e.subject_reference FROM encounters AS e) \
                       SELECT a.* FROM a \
                   ) AS d) \
              SELECT b.*, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || b.id) AS hit \
              FROM b ORDER BY b.id",
        rewritten: true,
        ordered: true,
    },
    // nullif(int8, float8) promotes to float8 in PG; must be refused (1 row, count=2).
    Case {
        name: "fix2_nullif_int8_float8_key_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 9007199254740993 AS k, CAST(1 AS double precision) AS d) \
              SELECT o.k, (SELECT count(*) FROM big AS n WHERE n.k = nullif(o.k, o.d)) AS c \
              FROM o",
        rewritten: false,
        ordered: true,
    },
    // Same-type nullif(int8, int8) keeps exact integer equality and still rewrites.
    Case {
        name: "fix2_nullif_same_type_int8_key_rewritten",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 9007199254740993 AS k, 1 AS d) \
              SELECT o.k, (SELECT count(*) FROM big AS n WHERE n.k = nullif(o.k, o.d)) AS c \
              FROM o",
        rewritten: true,
        ordered: true,
    },
    // Mixed-type coalesce / greatest / least / CASE keys refused.
    Case {
        name: "fix2_mixed_type_coalesce_greatest_least_case_keys_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 9007199254740993 AS k, CAST(1 AS double precision) AS d) \
              SELECT o.k, \
                     (SELECT count(*) FROM big AS n WHERE n.k = coalesce(o.k, o.d)) AS c1, \
                     (SELECT count(*) FROM big AS n WHERE n.k = greatest(o.k, o.d)) AS c2, \
                     (SELECT count(*) FROM big AS n WHERE n.k = least(o.k, o.d)) AS c3, \
                     (SELECT count(*) FROM big AS n WHERE n.k = CASE WHEN o.k > 0 THEN o.k ELSE o.d END) AS c4 \
              FROM o",
        rewritten: false,
        ordered: true,
    },
    // Unaliased typed-string literals are refused under the strict allowlist so
    // PG 14 and PG 16 always keep their exact native column names.
    Case {
        name: "fix2_typed_string_literals_refused_preserving_pg_column_names",
        sql: "SELECT DATE '2020-01-01', TIMESTAMP '2020-01-01 00:00:00', TIME '12:30:00', \
                     CASE WHEN true THEN DATE '2020-01-01' ELSE DATE '2020-01-02' END, \
                     e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    // Unaliased `CASE ... ELSE (SELECT 2) END` contains an unaliased literal
    // subquery and is refused under the strict allowlist.
    Case {
        name: "fix2_case_else_literal_subquery_refused",
        sql: "SELECT e.id, \
                     CASE WHEN (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) > 0 \
                          THEN 1 ELSE (SELECT 2) END, \
                     CASE WHEN (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) > 0 \
                          THEN DATE '2020-01-02' ELSE (SELECT DATE '2020-01-01') END \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    // `concat_ws(',', e.*)` next to EXISTS must be refused (no invalid SQL, 0 fallbacks).
    Case {
        name: "fix2_concat_ws_qualified_wildcard_exists_refused",
        sql: "SELECT e.id, concat_ws(',', e.*) AS j, \
                     EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS f \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    // Whole-row alias reference (`to_jsonb(e)`) next to EXISTS must be refused (0 fallbacks).
    Case {
        name: "fix2_whole_row_alias_exists_refused",
        sql: "SELECT e.id, to_jsonb(e) AS row_json, \
                     EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS f \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    // Qualified-wildcard function args (`concat_ws(',', e.*)`) and whole-row
    // args (`count(g)`, `count(g.*)`) are refused uniformly under the strict allowlist.
    Case {
        name: "fix2_concat_ws_qualified_wildcard_ungrouped_scalar_agg_refused",
        sql: "SELECT e.id, concat_ws(',', e.*) AS j, \
                     (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS c \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix2_grouped_count_qualified_wildcard_and_whole_row_refused",
        sql: "WITH g AS (SELECT e.id FROM encounters AS e) \
              SELECT g.id, \
                     count(g.*) + count(g) + (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || g.id) AS j \
              FROM g GROUP BY g.id ORDER BY g.id",
        rewritten: false,
        ordered: true,
    },
    // --- Strict-allowlist regressions (`fix3_*`, PG 14 and PG 16) ---
    // A: USING and NATURAL joins (outer, CTE, derived, RIGHT JOIN USING).
    Case {
        name: "fix3_a_using_bare_star_exists_refused",
        sql: "SELECT *, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e JOIN (SELECT id, 1 AS z FROM encounters) AS e2 USING (id) ORDER BY 1",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_a_natural_join_bare_star_exists_refused",
        sql: "SELECT *, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e NATURAL JOIN (SELECT id, 1 AS z FROM encounters) AS e2 ORDER BY 1",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_a_using_cte_col_list_type_confusion_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   a AS (SELECT 1 AS j, 2 AS x), \
                   b AS (SELECT 1 AS j, CAST(9007199254740993 AS double precision) AS f), \
                   d(p, q, r) AS (SELECT * FROM a JOIN b USING (j)) \
              SELECT d.p, (SELECT count(*) FROM big AS n WHERE n.k = d.r) AS c FROM d",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_a_using_derived_col_list_type_confusion_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   a AS (SELECT 1 AS j, 2 AS x), \
                   b AS (SELECT 1 AS j, CAST(9007199254740993 AS double precision) AS f) \
              SELECT t.p, (SELECT count(*) FROM big AS n WHERE n.k = t.r) AS c \
              FROM (SELECT * FROM a JOIN b USING (j)) AS t(p, q, r)",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_a_using_col_list_phantom_col_refused",
        sql: "WITH d(p, q, r) AS ( \
                SELECT * FROM (SELECT e.id AS j, e.class_code AS x FROM encounters AS e) AS a \
                JOIN (SELECT e.id AS j, e.subject_reference AS f FROM encounters AS e) AS b USING (j) \
              ) \
              SELECT d.*, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || d.p) AS hit \
              FROM d ORDER BY d.p",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_a_right_join_using_star_refused",
        sql: "SELECT *, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e2.id) AS hit \
              FROM (SELECT x.id, x.class_code FROM encounters AS x WHERE x.class_code = 'AMB') AS e \
              RIGHT JOIN (SELECT id, 1 AS z FROM encounters) AS e2 USING (id) ORDER BY 1",
        rewritten: false,
        ordered: true,
    },
    // B: GROUP BY ordinals, literal aliases, parenthesized aliases, and ROLLUP.
    Case {
        name: "fix3_b_group_by_ordinal_literal_out_of_range_refused",
        sql: "SELECT e.class_code, 99 AS z, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY 1, 2 ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_ordinal_literal_hits_agg_refused",
        sql: "SELECT e.class_code, 3 AS z, count(*) AS n, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY 1, 2 ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_ordinal_literal_hits_volatile_refused",
        sql: "SELECT e.class_code, 3 AS z, random() < 2 AS r, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY 1, 2 ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_alias_of_int_literal_refused",
        sql: "SELECT e.class_code, 4 AS z, count(*) AS n, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY e.class_code, z ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_ordinal_string_literal_refused",
        sql: "SELECT e.class_code, 'all' AS scope, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY 1, 2 ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_alias_of_string_literal_refused",
        sql: "SELECT e.class_code, 'all' AS scope, count(*) AS n, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY e.class_code, scope ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_parenthesized_alias_refused",
        sql: "SELECT e.class_code AS k, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY (k) ORDER BY k",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_rollup_refused",
        sql: "SELECT e.class_code, e.id, count(*) AS n, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY e.class_code, ROLLUP (e.id) ORDER BY e.class_code NULLS LAST, e.id NULLS LAST",
        rewritten: false,
        ordered: true,
    },
    // C: Bare SQL value keywords colliding with same-named columns.
    Case {
        name: "fix3_c_current_role_collision_refused",
        sql: "WITH c AS (SELECT e.id, e.class_code AS current_role FROM encounters AS e) \
              SELECT current_role, c.current_role, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || c.id) AS hit \
              FROM c ORDER BY c.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_c_current_schema_collision_refused",
        sql: "WITH c AS (SELECT e.id, e.class_code AS current_schema FROM encounters AS e) \
              SELECT current_schema, c.current_schema, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || c.id) AS hit \
              FROM c ORDER BY c.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_c_current_date_collision_refused",
        sql: "WITH c AS (SELECT e.id, e.class_code AS \"current_date\" FROM encounters AS e) \
              SELECT current_date, c.\"current_date\", EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || c.id) AS hit \
              FROM c ORDER BY c.id",
        rewritten: false,
        ordered: true,
    },
    // D: Unaliased boolean literals (PG 14 names them `bool`, PG 16 `?column?`).
    Case {
        name: "fix3_d_unaliased_bool_literal_exists_refused",
        sql: "SELECT true, false, e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_d_unaliased_bool_literal_scalar_agg_refused",
        sql: "SELECT true, e.id, (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS c \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_d_unaliased_bool_literal_grouped_refused",
        sql: "SELECT true, e.class_code, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY e.class_code ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_d_aliased_bool_literal_still_rewrites",
        sql: "SELECT true AS b_true, false AS b_false, e.id, \
                     EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // E: ORDER BY parenthesized alias/ordinal, wildcard+ordinal, safe ordinals + strict allowlist refusals.
    Case {
        name: "fix3_e_order_by_parenthesized_alias_refused",
        sql: "SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY (hit) DESC, e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_e_order_by_parenthesized_ordinal_refused",
        sql: "SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY (1) DESC",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_e_order_by_ordinal_with_wildcard_refused",
        sql: "SELECT e.*, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY 1",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_e_order_by_safe_ordinal_on_rewritten_subquery_col",
        sql: "SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY 2 DESC, 1",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "fix3_e_order_by_safe_ordinal_on_scalar_agg_nulls_last",
        sql: "SELECT e.id, (SELECT max(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS m \
              FROM encounters AS e ORDER BY 2 DESC NULLS LAST, 1",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_parenthesized_ordinal_refused",
        sql: "SELECT e.class_code AS k, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY (1) ORDER BY k",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_ordinal_cast_refused",
        sql: "SELECT e.class_code, e.class_code::text AS k, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY 1, 2 ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_b_group_by_ordinal_func_refused",
        sql: "SELECT e.class_code, lower(e.class_code) AS k, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY 1, 2 ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_strict_order_by_window_refused",
        sql: "SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY row_number() OVER (ORDER BY e.id DESC)",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_strict_distinct_on_scalar_agg_refused",
        sql: "SELECT DISTINCT ON (e.class_code) e.class_code, e.id, \
                     (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS c \
              FROM encounters AS e ORDER BY e.class_code, e.id DESC",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_strict_exists_srf_jsonb_array_elements_refused",
        sql: "SELECT e.id, EXISTS (SELECT jsonb_array_elements('[]'::jsonb) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS f \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_strict_row_comparison_tuple_refused",
        sql: "SELECT e.id, EXISTS (SELECT 1 FROM encounters AS n WHERE (n.subject_reference, n.class_code) = (e.subject_reference, e.class_code) AND n.id <> e.id) AS f \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix3_strict_fetch_first_with_ties_refused",
        sql: "SELECT e.class_code, e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY e.class_code FETCH FIRST 1 ROWS WITH TIES",
        rewritten: false,
        ordered: false,
    },
    // F1: polymorphic function types whose PG result depends on argument types
    // (length(lseg)/length(path) -> float8; lower(tsrange)/lower(tstzrange) -> timestamp/timestamptz).
    Case {
        name: "fix4_f1_t1_length_lseg_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 1 AS id, length('((0,0),(9007199254740993,0))'::lseg) AS d) \
              SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_t1b_length_path_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 1 AS id, length(CAST('[(0,0),(9007199254740993,0)]' AS path)) AS d) \
              SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_t1c_max_length_lseg_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 1 AS id, max(length('((0,0),(9007199254740993,0))'::lseg)) AS d) \
              SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_t1d_greatest_length_lseg_sum_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 1 AS id, greatest(length('((0,0),(9007199254740993,0))'::lseg), 1) AS d) \
              SELECT o.id, (SELECT sum(n.k) FROM big AS n WHERE n.k = o.d) AS c FROM o",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_t16_case_length_lseg_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 1 AS id, CASE WHEN true THEN length('((0,0),(9007199254740993,0))'::lseg) ELSE 0 END AS d) \
              SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_t17b_length_lseg_over_view_cte_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT e.id, length(CAST('((0,0),(9007199254740993,0))' AS lseg)) AS d FROM encounters AS e) \
              SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c, \
                     (SELECT max(n.k) FROM big AS n WHERE n.k = o.d) AS m \
              FROM o ORDER BY o.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_t18_lower_tsrange_vs_tstzrange_refused",
        sql: "WITH a(k) AS (SELECT lower(CAST('[2021-03-14 02:30,2021-03-15 00:00)' AS tsrange)) \
                            UNION ALL \
                            SELECT lower(CAST('[2021-03-14 03:30,2021-03-15 00:00)' AS tsrange))), \
                   o AS (SELECT 1 AS id, lower(CAST('[2021-03-14 03:30-04,2021-03-15 00:00-04)' AS tstzrange)) AS d) \
              SELECT o.id, (SELECT count(*) FROM a AS n WHERE n.k = o.d) AS c FROM o",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_t19_grouped_scalar_agg_length_lseg_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT e.id, length(CAST('((0,0),(9007199254740993,0))' AS lseg)) AS d FROM encounters AS e) \
              SELECT o.d, count(*) AS n, (SELECT count(*) FROM big AS b WHERE b.k = o.d) AS c FROM o GROUP BY o.d",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_u22_scalar_subquery_length_lseg_refused",
        sql: "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                   o AS (SELECT 1 AS id, (SELECT length(CAST('((0,0),(9007199254740993,0))' AS lseg))) AS d) \
              SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o ORDER BY o.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f1_proven_text_length_and_lower_still_rewrite",
        sql: "SELECT e.id, \
                     (SELECT count(*) FROM encounters AS n WHERE length(n.id) = length(e.id) AND lower(n.class_code) = lower(e.class_code)) AS c \
              FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // F2: order-sensitive aggregates without provably order-invariant ordering.
    Case {
        name: "fix4_f2_o9_string_agg_without_order_by_refused",
        sql: "SELECT e.id, \
                     (SELECT string_agg(o.id, ',') FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f2_o10_string_agg_order_by_non_value_col_refused",
        sql: "SELECT e.id, \
                     (SELECT string_agg(o.id, ',' ORDER BY o.code) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f2_string_agg_non_literal_separator_refused",
        sql: "SELECT e.id, \
                     (SELECT string_agg(o.id, o.code ORDER BY o.id) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f2_array_agg_scalar_subquery_refused",
        sql: "SELECT e.id, \
                     (SELECT array_agg(o.id) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id)::text AS a \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f2_json_agg_and_jsonb_agg_refused",
        sql: "SELECT e.id, \
                     (SELECT json_agg(o.id) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id)::text AS j, \
                     (SELECT jsonb_agg(o.id) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id)::text AS jb \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f2_outer_grouped_string_agg_and_array_agg_refused",
        sql: "SELECT e.class_code, string_agg(e.id, ',') AS ids, \
                     (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
              FROM encounters AS e GROUP BY e.class_code ORDER BY e.class_code",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix4_f2_string_agg_distinct_text_literal_sep_still_rewrites",
        sql: "SELECT e.id, \
                     (SELECT string_agg(DISTINCT o.code, '; ') FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "fix4_f2_string_agg_order_by_value_still_rewrites",
        sql: "SELECT e.id, \
                     (SELECT string_agg(o.id, ',' ORDER BY o.code, o.id) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // F3: floating-point sum / avg depend on input arrival order; exact numeric still rewrites.
    Case {
        name: "fix5_f3_sum_double_precision_refused",
        sql: "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS double precision) AS v FROM observations AS o) \
              SELECT e.id, (SELECT sum(x.v) FROM x WHERE x.k = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f3_avg_double_precision_refused",
        sql: "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS double precision) AS v FROM observations AS o) \
              SELECT e.id, (SELECT avg(x.v) FROM x WHERE x.k = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f3_sum_and_avg_real_refused",
        sql: "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS real) AS r FROM observations AS o) \
              SELECT e.id, \
                     (SELECT sum(x.r) FROM x WHERE x.k = 'Encounter/' || e.id) AS s, \
                     (SELECT avg(x.r) FROM x WHERE x.k = 'Encounter/' || e.id) AS a \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f3_exact_numeric_sum_and_avg_still_rewrite",
        sql: "SELECT e.id, \
                     (SELECT sum(o.value_decimal) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS s, \
                     (SELECT avg(o.value_decimal) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS a \
              FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // F3b: min / max over numeric print equal values differently (5.0 vs 5.00); text/int still rewrite.
    Case {
        name: "fix5_f3b_min_and_max_numeric_refused",
        sql: "SELECT e.id, \
                     (SELECT min(o.value_decimal) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS mn, \
                     (SELECT max(o.value_decimal) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS mx \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f3b_min_and_max_cast_numeric_refused",
        sql: "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_integer AS numeric) AS v FROM observations AS o) \
              SELECT e.id, \
                     (SELECT min(x.v) FROM x WHERE x.k = 'Encounter/' || e.id) AS mn, \
                     (SELECT max(x.v) FROM x WHERE x.k = 'Encounter/' || e.id) AS mx \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f3b_min_and_max_text_still_rewrite",
        sql: "SELECT e.id, \
                     (SELECT min(o.code) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS mn, \
                     (SELECT max(o.code) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS mx \
              FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // F4: outer LIMIT / OFFSET / FETCH and CTEs with order-sensitive consumers.
    Case {
        name: "fix5_f4_outer_exists_limit_refused",
        sql: "SELECT e.id, \
                     EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e WHERE e.class_code = 'AMB' LIMIT 3",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f4_outer_scalar_count_limit_refused",
        sql: "SELECT e.id, \
                     (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS n \
              FROM encounters AS e LIMIT 5",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f4_outer_grouped_limit_refused",
        sql: "SELECT e.subject_reference, count(*) AS n, \
                     (SELECT count(*) FROM encounters AS x WHERE x.subject_reference = e.subject_reference) AS c \
              FROM encounters AS e GROUP BY e.subject_reference LIMIT 5",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix5_f4_outer_offset_refused",
        sql: "SELECT e.id, \
                     EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY e.id OFFSET 1",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f4_outer_fetch_first_refused",
        sql: "SELECT e.id, \
                     EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
              FROM encounters AS e ORDER BY e.class_code FETCH FIRST 3 ROWS ONLY",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix5_f4_cte_consumed_by_limit_refused",
        sql: "WITH f AS (SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit FROM encounters AS e) \
              SELECT f.id, f.hit FROM f LIMIT 3",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f4_cte_consumed_by_window_refused",
        sql: "WITH f AS (SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit FROM encounters AS e) \
              SELECT row_number() OVER () AS rn, f.id, f.hit FROM f",
        rewritten: false,
        ordered: true,
    },
    // F5: COLLATE inside casts, fixed-Text functions, and multi-hop CTEs.
    Case {
        name: "fix5_f5_n1_concat_collate_string_agg_distinct_refused",
        sql: "WITH v AS (SELECT c.encounter_reference AS er, concat(c.code_display COLLATE \"C\") AS cd FROM conditions AS c) \
              SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f5_n2_cast_collate_string_agg_distinct_refused",
        sql: "WITH v AS (SELECT c.encounter_reference AS er, CAST(c.code_display COLLATE \"C\" AS text) AS cd FROM conditions AS c) \
              SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f5_n5_split_part_collate_ordered_string_agg_refused",
        sql: "WITH v AS (SELECT c.encounter_reference AS er, split_part(c.code_display COLLATE \"C\", '|', 1) AS cd FROM conditions AS c) \
              SELECT e.id, (SELECT string_agg(v.cd, ',' ORDER BY v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f5_n4_n7_concat_collate_min_max_refused",
        sql: "WITH v AS (SELECT c.encounter_reference AS er, concat(c.code_display COLLATE \"C\") AS cd, concat_ws('', c.code_display COLLATE \"C\") AS cd2 FROM conditions AS c) \
              SELECT e.id, \
                     (SELECT max(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS mx, \
                     (SELECT min(v.cd2) FROM v WHERE v.er = 'Encounter/' || e.id) AS mn \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix5_f5_multihop_cte_cast_and_concat_after_collate_refused",
        sql: "WITH v1 AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"C\" AS cd FROM conditions AS c), \
                   v2 AS (SELECT v1.er, CAST(v1.cd AS text) AS cd2, concat(v1.cd) AS cd3 FROM v1) \
              SELECT e.id, \
                     (SELECT string_agg(DISTINCT v2.cd2, ',') FROM v2 WHERE v2.er = 'Encounter/' || e.id) AS s1, \
                     (SELECT string_agg(DISTINCT v2.cd3, ',') FROM v2 WHERE v2.er = 'Encounter/' || e.id) AS s2 \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    // --- Sixth-round parity regressions (`fix6_*`): F6 (DISTINCT numeric),
    // unrecognized/order-sensitive aggregates everywhere, DISTINCT ON in CTEs,
    // and multi-hop COLLATE laundering through unlisted functions (`left`) ---
    // F6: 7-row repro where sum(DISTINCT numeric) and avg(DISTINCT numeric) keep
    // an order-dependent scale (5.0 vs 5.000000000000000000).
    Case {
        name: "fix6_f6_sum_distinct_numeric_7row_refused",
        sql: "WITH a(k) AS (VALUES (1), (2), (3)), \
                   b(k, v) AS (VALUES (3, 5.0), (1, 5.0), (3, 5.0), (2, 5.000000000000000000), (3, 5.000000000000000000), (2, 5.000000000000000000), (2, 5.000000000000000000)) \
              SELECT a.k, CAST((SELECT sum(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s \
              FROM a ORDER BY a.k",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_f6_avg_distinct_numeric_7row_refused",
        sql: "WITH a(k) AS (VALUES (1), (2), (3)), \
                   b(k, v) AS (VALUES (3, 5.0), (1, 5.0), (3, 5.0), (2, 5.000000000000000000), (3, 5.000000000000000000), (2, 5.000000000000000000), (2, 5.000000000000000000)) \
              SELECT a.k, CAST((SELECT avg(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s \
              FROM a ORDER BY a.k",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_f6_count_distinct_numeric_refused",
        sql: "SELECT e.id, \
                     (SELECT count(DISTINCT o.value_decimal) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS d \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_f6_outer_grouped_sum_distinct_numeric_refused",
        sql: "SELECT o.encounter_reference AS eref, \
                     CAST(sum(DISTINCT o.value_decimal) AS text) AS s, \
                     (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = o.encounter_reference) AS n \
              FROM observations AS o WHERE o.encounter_reference IS NOT NULL \
              GROUP BY o.encounter_reference ORDER BY o.encounter_reference",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_f6_distinct_integer_and_text_rewritten",
        sql: "SELECT e.id, \
                     (SELECT sum(DISTINCT o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS si, \
                     (SELECT avg(DISTINCT o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS ai, \
                     (SELECT count(DISTINCT o.code) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS ct \
              FROM encounters AS e ORDER BY e.id",
        rewritten: true,
        ordered: true,
    },
    // Check 3b: unrecognized & order-sensitive aggregates in inner subqueries,
    // outer grouped queries, and downstream CTE consumers.
    Case {
        name: "fix6_3b_inner_percentile_cont_and_mode_refused",
        sql: "SELECT e.id, \
                     (SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS p, \
                     (SELECT mode() WITHIN GROUP (ORDER BY o.code) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS m \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3b_inner_json_object_agg_and_bit_aggs_refused",
        sql: "SELECT e.id, \
                     (SELECT json_object_agg(o.id, o.code) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id)::text AS j, \
                     (SELECT bit_and(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS ba, \
                     (SELECT bit_or(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS bo \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3b_inner_agg_order_by_o2_o5_refused",
        sql: "SELECT e.id, \
                     (SELECT sum(o.value_integer ORDER BY o.id) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS s, \
                     (SELECT min(o.id ORDER BY o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS m \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3b_outer_grouped_bit_and_and_float_sum_refused",
        sql: "SELECT o.encounter_reference AS eref, \
                     bit_and(o.value_integer) AS ba, \
                     sum(CAST(o.value_decimal AS double precision)) AS sf, \
                     (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = o.encounter_reference) AS n \
              FROM observations AS o WHERE o.encounter_reference IS NOT NULL \
              GROUP BY o.encounter_reference ORDER BY o.encounter_reference",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3b_downstream_float_sum_r0_refused",
        sql: "WITH a(k, v) AS (VALUES (3, -10000000000000000), (1, 10000000000000000), (2, 1)), \
                   b(k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   f AS (SELECT a.k, a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT sum(f.v::double precision) AS s, sum(f.n) AS rows_count FROM f",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3b_downstream_string_agg_order_by_r2_refused",
        sql: "WITH a(k, v) AS (VALUES (3, -10000000000000000), (1, 10000000000000000), (2, 1)), \
                   b(k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   f AS (SELECT a.k, a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT string_agg(f.k::text, ',' ORDER BY f.n) AS s FROM f",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3b_downstream_percentile_mode_json_bit_variance_refused",
        sql: "WITH a(k, v) AS (VALUES (3, 30), (1, 10), (2, 20)), \
                   b(k) AS (VALUES (1), (2), (3)), \
                   f AS (SELECT a.k, a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY f.v) AS p, \
                     mode() WITHIN GROUP (ORDER BY f.k) AS m, \
                     jsonb_object_agg(f.k::text, f.n)::text AS j, \
                     bit_and(f.k) AS ba, \
                     bit_or(f.k) AS bo, \
                     variance(f.v::double precision) AS vr, \
                     stddev(f.v::double precision) AS sd \
              FROM f",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3b_downstream_numeric_min_max_c18_c19_refused",
        sql: "WITH a(k) AS (VALUES (3), (1), (2)), \
                   b(k) AS (VALUES (1), (2), (3)), \
                   f AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT CAST(min(CASE WHEN f.k = 1 THEN 1.0 WHEN f.k = 2 THEN 1.00 ELSE 1.000 END) AS text) AS mn, \
                     CAST(max(CASE WHEN f.k = 1 THEN 1.0 WHEN f.k = 2 THEN 1.00 ELSE 1.000 END) AS text) AS mx \
              FROM f",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3b_downstream_float_avg_and_distinct_numeric_refused",
        sql: "WITH a(k, v) AS (VALUES (3, -10000000000000000), (1, 10000000000000000), (2, 1)), \
                   b(k) AS (VALUES (1), (2), (3)), \
                   f AS (SELECT a.k, a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT avg(f.v::double precision) AS a, \
                     CAST(sum(DISTINCT CASE WHEN f.k = 1 THEN 5.0 ELSE 5.000000000000000000 END) AS text) AS sd \
              FROM f",
        rewritten: false,
        ordered: true,
    },
    // Check 3c: DISTINCT ON anywhere in query (upstream CTE, downstream CTE,
    // main query consuming a CTE, or derived table).
    Case {
        name: "fix6_3c_distinct_on_in_upstream_cte_refused",
        sql: "WITH d AS (SELECT DISTINCT ON (e.class_code) e.class_code, e.id FROM encounters AS e ORDER BY e.class_code, e.id) \
              SELECT d.id, (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || d.id) AS c \
              FROM d ORDER BY d.id",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3c_distinct_on_in_downstream_cte_d01_refused",
        sql: "WITH a(k) AS (VALUES (3), (1), (2)), \
                   b(k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   f AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a), \
                   g AS (SELECT DISTINCT ON (n) n, k FROM f ORDER BY n) \
              SELECT n, k FROM g ORDER BY n",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3c_distinct_on_in_main_query_d00_refused",
        sql: "WITH a(k) AS (VALUES (3), (1), (2)), \
                   b(k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   f AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT DISTINCT ON (n) n, k FROM f ORDER BY n",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix6_3c_distinct_on_in_derived_table_refused",
        sql: "SELECT sub.id, (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || sub.id) AS c \
              FROM (SELECT DISTINCT ON (e.class_code) e.class_code, e.id FROM encounters AS e ORDER BY e.class_code, e.id) AS sub \
              ORDER BY sub.id",
        rewritten: false,
        ordered: true,
    },
    // Multi-hop COLLATE laundering through unlisted function (`left`) + CAST.
    Case {
        name: "fix6_h11_multihop_left_cast_after_collate_refused",
        sql: "WITH x AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"C\" AS cd FROM conditions AS c), \
                   y AS (SELECT x.er, left(x.cd, 1000) AS cd FROM x), \
                   v AS (SELECT y.er, CAST(y.cd AS text) AS cd FROM y) \
              SELECT e.id, (SELECT min(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
              FROM encounters AS e ORDER BY e.id",
        rewritten: false,
        ordered: true,
    },
    // --- Seventh-round parity regressions (`fix7_*`): downstream GROUP BY
    // same-named alias shadowing input column, GROUP BY (1) & wildcard ordinal,
    // ungrouped scalar outer SELECT DISTINCT, INTERSECT/EXCEPT ALL, and
    // unquoted non-ASCII identifiers ---
    Case {
        name: "fix7_f1_group_by_alias_shadowing_input_refused",
        sql: "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                   b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT CAST(v AS TEXT) AS v, n FROM x GROUP BY v, n HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix7_f2_group_by_parenthesized_ordinal_refused",
        sql: "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                   b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT v, n FROM x GROUP BY (1), n HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix7_f2_group_by_wildcard_ordinal_refused",
        sql: "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                   b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT x.*, 1 AS a FROM (SELECT n, v FROM x) AS x GROUP BY x.n, 2 HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix7_f3_ungrouped_scalar_outer_distinct_numeric_refused",
        sql: "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                   b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   y AS MATERIALIZED (SELECT DISTINCT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
              SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix7_f4_except_all_refused",
        sql: "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                   b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a), \
                   y AS MATERIALIZED (SELECT v, n FROM x EXCEPT ALL SELECT 5.0000, 1) \
              SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix7_f4_intersect_all_refused",
        sql: "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                   b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                   x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a), \
                   y AS MATERIALIZED (SELECT v, n FROM x INTERSECT ALL VALUES (5.0000, 1), (2.0, 1), (7.0, 1)) \
              SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix7_f5_non_ascii_unquoted_ident_refused",
        sql: "WITH a (k, Ä, ä) AS (VALUES (1, 10, 20)), b (k) AS (VALUES (20)) \
              SELECT a.Ä AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.ä) AS hit FROM a ORDER BY a.k",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix7_f5_non_ascii_unquoted_ident_mixed_types_refused",
        sql: "WITH a (k, Ä, ä) AS (VALUES (1, 10, 'abc')), b (k) AS (VALUES (1)) \
              SELECT a.Ä AS x, a.ä AS y, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit FROM a",
        rewritten: false,
        ordered: false,
    },
    Case {
        name: "fix7_f5_non_ascii_quoted_ident_still_rewritten",
        sql: "WITH a (k, \"Ä\", \"ä\") AS (VALUES (1, 10, 20)), b (k) AS (VALUES (20)) \
              SELECT a.\"Ä\" AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.\"ä\") AS hit FROM a ORDER BY a.k",
        rewritten: true,
        ordered: true,
    },
    // --- Eighth-round parity regressions (`fix8_*`): identifier truncation (> 63 UTF-8 bytes)
    // and volatile function calls anywhere in the statement ---
    Case {
        name: "fix8_item1_64byte_ascii_alias_truncation_refused",
        sql: "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
              SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k, \
                     (SELECT count(*) FROM b AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz \
                      WHERE zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k) AS n \
              FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx ORDER BY 1",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix8_item1_64byte_utf8_quoted_alias_truncation_refused",
        sql: "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
              SELECT \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\".k, \
                     EXISTS (SELECT 1 FROM b AS \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄö\" \
                             WHERE \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄö\".k = \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\".k) AS hit \
              FROM a AS \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\" ORDER BY 1",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix8_item1_63byte_ascii_alias_still_rewritten",
        sql: "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
              SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k, \
                     (SELECT count(*) FROM b WHERE b.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k) AS n \
              FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz ORDER BY 1",
        rewritten: true,
        ordered: true,
    },
    Case {
        name: "fix8_item2_volatile_random_in_where_refused",
        sql: "WITH a (k) AS (VALUES (2), (1)), b (k) AS (VALUES (1), (2)) \
              SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
              FROM a WHERE random() >= 0 ORDER BY 1",
        rewritten: false,
        ordered: true,
    },
    Case {
        name: "fix8_item2_volatile_random_in_opaque_subquery_refused",
        sql: "WITH a (k) AS (VALUES (2), (1)), b (k) AS (VALUES (1), (2)), \
                   x AS MATERIALIZED (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n, (SELECT random() >= 0 WHERE a.k IS NOT NULL) AS r FROM a) \
              SELECT k, n FROM x WHERE r ORDER BY k",
        rewritten: false,
        ordered: true,
    },
];

/// Verifies that an unaliased `INTERVAL '1 day'` projection next to a
/// correlated `EXISTS` is refused under the strict allowlist (so PostgreSQL
/// produces the exact native `'interval'` column name in the error text with
/// zero fallbacks on both PG 14 and PG 16).
async fn run_interval_literal_error_check(pg: &SharedPg, label: &str) {
    let backend_on = new_backend_on(pg, true).await;
    let backend_off = new_backend_on(pg, false).await;
    let t = tenant(&format!("decorr-interval-name-{label}"));
    seed_dataset(&backend_on, &t).await;

    let sql = "SELECT INTERVAL '1 day', e.id, \
                      EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
               FROM encounters AS e ORDER BY e.id";
    let prep = prepare_decorrelated(sql, &leaf_schemas()).expect("prepare interval query");
    assert!(
        !prep.decorrelated,
        "{label}: unaliased INTERVAL literal must be refused under strict allowlist:\n{}",
        prep.statement
    );

    let before = fallback_count_for(t.tenant_id().as_str());
    let err_on = match backend_on
        .sof_runner()
        .unwrap()
        .run_sql_query(&t, make_native_query(sql))
        .await
    {
        Err(e) => e,
        Ok(res) => panic!(
            "{label}: interval output (on) must fail with Unsupported, got {} rows",
            res.rows.len()
        ),
    };
    let err_off = match backend_off
        .sof_runner()
        .unwrap()
        .run_sql_query(&t, make_native_query(sql))
        .await
    {
        Err(e) => e,
        Ok(res) => panic!(
            "{label}: interval output (off) must fail with Unsupported, got {} rows",
            res.rows.len()
        ),
    };
    assert_eq!(
        fallback_count_for(t.tenant_id().as_str()),
        before,
        "{label}: interval error must not trigger decorrelation fallback"
    );
    assert_eq!(
        err_on.to_string(),
        err_off.to_string(),
        "{label}: interval error message must match original SQL"
    );
    assert!(
        err_on.to_string().contains("result column 'interval'"),
        "{label}: expected column name 'interval' in error: {err_on}"
    );
}

#[tokio::test]
async fn interval_literal_error_preserves_interval_column_name() {
    run_interval_literal_error_check(shared_pg16().await, "pg16").await;
    run_interval_literal_error_check(shared_pg14().await, "pg14").await;
}

/// Executes probe T18 (`lower(tsrange)` vs `lower(tstzrange)`) under a non-UTC
/// session `TimeZone` (`America/New_York`), where PG 14 diverges silently
/// (`[1,1],[1,1]` vs `[1,2]`) if `lower(...)` is typed as `text` by name.
async fn run_t18_non_utc_timezone_check(pg: &SharedPg, label: &str) {
    let sql = "WITH a(k) AS (SELECT lower(CAST('[2021-03-14 02:30,2021-03-15 00:00)' AS tsrange)) \
                             UNION ALL \
                             SELECT lower(CAST('[2021-03-14 03:30,2021-03-15 00:00)' AS tsrange))), \
                    o AS (SELECT 1 AS id, lower(CAST('[2021-03-14 03:30-04,2021-03-15 00:00-04)' AS tstzrange)) AS d) \
               SELECT o.id, (SELECT count(*) FROM a AS n WHERE n.k = o.d) AS c FROM o";
    let prep = prepare_decorrelated(sql, &leaf_schemas()).expect("prepare T18");
    assert!(
        !prep.decorrelated,
        "{label}: T18 lower(tsrange)/lower(tstzrange) must be refused:\n{}",
        prep.statement
    );

    let (client, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        tokio_postgres::NoTls,
    )
    .await
    .expect("connect direct pg session");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
        .batch_execute("SET TIME ZONE 'America/New_York'")
        .await
        .expect("set America/New_York timezone");

    let orig_rows: Vec<(i32, i64)> = client
        .query(sql, &[])
        .await
        .expect("run T18 original")
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let prep_rows: Vec<(i32, i64)> = client
        .query(&prep.statement, &[])
        .await
        .expect("run T18 prepared")
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(orig_rows, vec![(1, 2)], "{label}: unexpected T18 original");
    assert_eq!(
        prep_rows, orig_rows,
        "{label}: T18 diverged under America/New_York timezone"
    );
}

#[tokio::test]
async fn t18_tsrange_non_utc_timezone_refused_and_matches_on_pg14_and_pg16() {
    run_t18_non_utc_timezone_check(shared_pg16().await, "pg16").await;
    run_t18_non_utc_timezone_check(shared_pg14().await, "pg14").await;
}

/// Runs the standalone F3 (`sum`/`avg` over `double precision`/`real`), F3b
/// (`min`/`max` over `numeric` with equal-value scale ties `5.0` vs `5.00`),
/// and F4 (unordered `LIMIT`) counterexamples against indexed PostgreSQL
/// tables on both PG 14 and PG 16, asserting every shape is refused and
/// returns identical ordered output to the original statement.
async fn run_f3_f3b_f4_repros_on(pg: &SharedPg, label: &str) {
    let schemas = leaf_schemas();
    let f3_sum = "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS double precision) AS v FROM observations AS o) \
                  SELECT e.id, CAST((SELECT sum(x.v) FROM x WHERE x.k = 'Encounter/' || e.id) AS text) AS s \
                  FROM encounters AS e ORDER BY e.id";
    let f3_avg = "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS double precision) AS v FROM observations AS o) \
                  SELECT e.id, CAST((SELECT avg(x.v) FROM x WHERE x.k = 'Encounter/' || e.id) AS text) AS s \
                  FROM encounters AS e ORDER BY e.id";
    let f3_real = "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS real) AS r FROM observations AS o) \
                   SELECT e.id, CAST((SELECT sum(x.r) FROM x WHERE x.k = 'Encounter/' || e.id) AS text) AS s \
                   FROM encounters AS e ORDER BY e.id";
    let f3b_min = "SELECT e.id, CAST((SELECT min(o.value_decimal) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS text) AS s \
                   FROM encounters AS e ORDER BY e.id";
    let f3b_max = "SELECT e.id, CAST((SELECT max(o.value_decimal) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS text) AS s \
                   FROM encounters AS e ORDER BY e.id";
    let f4_limit = "SELECT e.id, CAST((SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS text) AS n \
                    FROM encounters AS e LIMIT 5";
    let f4_exists = "SELECT e.id, CAST(EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS text) AS hit \
                     FROM encounters AS e WHERE e.class_code = 'AMB' LIMIT 3";

    let mut prepared = Vec::new();
    for (name, sql) in [
        ("f3_sum_float8", f3_sum),
        ("f3_avg_float8", f3_avg),
        ("f3_sum_real", f3_real),
        ("f3b_min_numeric", f3b_min),
        ("f3b_max_numeric", f3b_max),
        ("f4_count_limit", f4_limit),
        ("f4_exists_limit", f4_exists),
    ] {
        let prep = prepare_decorrelated(sql, &schemas)
            .unwrap_or_else(|e| panic!("{label}/{name}: prepare failed: {e}"));
        assert!(
            !prep.decorrelated,
            "{label}/{name}: must be refused:\n{}",
            prep.statement
        );
        prepared.push((name, sql, prep.statement));
    }

    let (client, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        tokio_postgres::NoTls,
    )
    .await
    .expect("connect direct pg session");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    client
        .batch_execute(
            "CREATE TEMP TABLE encounters (id text, class_code text);
             CREATE TEMP TABLE observations (id text, encounter_reference text, value_decimal numeric);
             CREATE TEMP TABLE conditions (id text, encounter_reference text);
             INSERT INTO encounters
               SELECT 'e' || lpad(i::text, 4, '0'), (ARRAY['IMP','AMB','EMER'])[1 + i % 3]
               FROM generate_series(1, 200) AS g(i)
               ORDER BY md5(i::text);
             INSERT INTO observations
               SELECT 'o' || i || '-' || j, 'Encounter/e' || lpad(i::text, 4, '0'), (ARRAY[0.3, 0.2, 0.1])[j]
               FROM generate_series(1, 200) AS g(i), generate_series(1, 3) AS h(j)
               ORDER BY i, j;
             CREATE INDEX ON observations (encounter_reference, value_decimal);
             INSERT INTO conditions
               SELECT 'c' || i, 'Encounter/e' || lpad((i % 220)::text, 4, '0')
               FROM generate_series(1, 3000) AS g(i);
             CREATE INDEX ON conditions (encounter_reference);
             ANALYZE encounters; ANALYZE observations; ANALYZE conditions;",
        )
        .await
        .expect("seed F3/F4 temp tables");

    async fn run_pairs(
        c: &tokio_postgres::Client,
        label: &str,
        q: &str,
    ) -> Vec<(String, Option<String>)> {
        c.query(q, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}: query failed: {e}\n{q}"))
            .into_iter()
            .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
            .collect()
    }

    for &(name, orig_sql, ref prep_sql) in &prepared {
        if name.starts_with("f3b_") {
            continue;
        }
        let orig = run_pairs(&client, label, orig_sql).await;
        let prep = run_pairs(&client, label, prep_sql).await;
        assert_eq!(prep, orig, "{label}/{name}: rows diverged");
    }

    // Re-seed observations with equal-value scale ties (5.0 vs 5.00) for F3b.
    client
        .batch_execute(
            "TRUNCATE observations;
             INSERT INTO observations
               SELECT 'o' || i || '-' || j, 'Encounter/e' || lpad(i::text, 4, '0'), (ARRAY[5.0, 5.00, 7])[j]
               FROM generate_series(1, 200) AS g(i), generate_series(1, 3) AS h(j)
               ORDER BY i, j;
             ANALYZE observations;",
        )
        .await
        .expect("seed F3b scale-tie observations");

    for &(name, orig_sql, ref prep_sql) in &prepared {
        if !name.starts_with("f3b_") {
            continue;
        }
        let orig = run_pairs(&client, label, orig_sql).await;
        let prep = run_pairs(&client, label, prep_sql).await;
        assert_eq!(prep, orig, "{label}/{name}: scale-tie rows diverged");
    }
}

#[tokio::test]
async fn f3_f3b_f4_repros_refused_and_match_on_pg14_and_pg16() {
    run_f3_f3b_f4_repros_on(shared_pg16().await, "pg16").await;
    run_f3_f3b_f4_repros_on(shared_pg14().await, "pg14").await;
}

/// Verifies F5 (`COLLATE` inside casts, fixed-Text functions, and multi-hop
/// CTEs) is refused on both PG 14 and PG 16 while plain uncollated
/// `string_agg(DISTINCT ...)` continues to rewrite. When the PostgreSQL image
/// includes ICU support, also creates a nondeterministic ICU collation and
/// asserts identical ordered results between original and prepared statements.
async fn run_f5_collation_check_on(pg: &SharedPg, label: &str) {
    let schemas = leaf_schemas();
    let probes = [
        (
            "N1_concat_collate_distinct",
            "WITH v AS (SELECT c.encounter_reference AS er, concat(c.code_display COLLATE \"zz_ci\") AS cd FROM conditions AS c) \
             SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "N2_cast_collate_distinct",
            "WITH v AS (SELECT c.encounter_reference AS er, CAST(c.code_display COLLATE \"zz_ci\" AS text) AS cd FROM conditions AS c) \
             SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "N3_concat_op_collate_distinct",
            "WITH v AS (SELECT c.encounter_reference AS er, (c.code_display COLLATE \"zz_ci\") || '' AS cd FROM conditions AS c) \
             SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "N4_concat_collate_max",
            "WITH v AS (SELECT c.encounter_reference AS er, concat(c.code_display COLLATE \"zz_ci\") AS cd FROM conditions AS c) \
             SELECT e.id, (SELECT max(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "N5_split_part_collate_ordered",
            "WITH v AS (SELECT c.encounter_reference AS er, split_part(c.code_display COLLATE \"zz_ci\", '|', 1) AS cd FROM conditions AS c) \
             SELECT e.id, (SELECT string_agg(v.cd, ',' ORDER BY v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "N6_inner_concat_collate_distinct",
            "SELECT e.id, (SELECT string_agg(DISTINCT concat(c.code_display COLLATE \"zz_ci\"), ',') FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "N7_concat_ws_collate_min",
            "WITH v AS (SELECT c.encounter_reference AS er, concat_ws('', c.code_display COLLATE \"zz_ci\") AS cd FROM conditions AS c) \
             SELECT e.id, (SELECT min(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "N9_plain_collate_distinct",
            "WITH v AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"zz_ci\" AS cd FROM conditions AS c) \
             SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "N10_concat_collate_join_key",
            "WITH v AS (SELECT concat(c.code_display COLLATE \"zz_ci\") AS cd FROM conditions AS c) \
             SELECT e.id, CAST((SELECT count(*) FROM v WHERE v.cd = e.reason_display) AS text) AS n \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "multihop_cast_after_collate",
            "WITH v1 AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"zz_ci\" AS cd FROM conditions AS c), \
                  v2 AS (SELECT v1.er, CAST(v1.cd AS text) AS cd2 FROM v1) \
             SELECT e.id, (SELECT string_agg(DISTINCT v2.cd2, ',') FROM v2 WHERE v2.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "multihop_concat_after_collate",
            "WITH v1 AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"zz_ci\" AS cd FROM conditions AS c), \
                  v2 AS (SELECT v1.er, concat(v1.cd) AS cd2 FROM v1) \
             SELECT e.id, (SELECT string_agg(DISTINCT v2.cd2, ',') FROM v2 WHERE v2.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "H11_multihop_left_cast_min",
            "WITH x AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"zz_ci\" AS cd FROM conditions AS c), \
                  y AS (SELECT x.er, left(x.cd, 1000) AS cd FROM x), \
                  v AS (SELECT y.er, CAST(y.cd AS text) AS cd FROM y) \
             SELECT e.id, (SELECT min(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "H11_multihop_left_cast_max",
            "WITH x AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"zz_ci\" AS cd FROM conditions AS c), \
                  y AS (SELECT x.er, left(x.cd, 1000) AS cd FROM x), \
                  v AS (SELECT y.er, CAST(y.cd AS text) AS cd FROM y) \
             SELECT e.id, (SELECT max(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "H11_multihop_left_cast_string_agg_distinct",
            "WITH x AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"zz_ci\" AS cd FROM conditions AS c), \
                  y AS (SELECT x.er, left(x.cd, 1000) AS cd FROM x), \
                  v AS (SELECT y.er, CAST(y.cd AS text) AS cd FROM y) \
             SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
    ];

    let mut prepared = Vec::new();
    for (name, sql) in probes {
        let prep = prepare_decorrelated(sql, &schemas)
            .unwrap_or_else(|e| panic!("{label}/{name}: prepare failed: {e}"));
        assert!(
            !prep.decorrelated,
            "{label}/{name}: COLLATE expression must be refused:\n{}",
            prep.statement
        );
        prepared.push((name, sql, prep.statement));
    }

    // Positive control: plain uncollated `string_agg(DISTINCT ...)` still rewrites.
    let plain_distinct = "SELECT e.id, (SELECT string_agg(DISTINCT c.code_display, '; ') FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s \
                          FROM encounters AS e ORDER BY e.id";
    let plain_prep =
        prepare_decorrelated(plain_distinct, &schemas).expect("prepare plain DISTINCT");
    assert!(
        plain_prep.decorrelated,
        "{label}: plain uncollated string_agg(DISTINCT ...) must still rewrite:\n{}",
        plain_prep.statement
    );

    let (client, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        tokio_postgres::NoTls,
    )
    .await
    .expect("connect direct pg session");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    // Skip the live ICU execution if this PostgreSQL build lacks ICU support.
    let create_icu = client
        .batch_execute(
            "CREATE COLLATION IF NOT EXISTS \"zz_ci\" (provider = icu, locale = 'und-u-ks-level1', deterministic = false);",
        )
        .await;
    if let Err(err) = create_icu {
        eprintln!(
            "{label}: skipping live ICU nondeterministic collation execution (ICU unavailable): {err}"
        );
        return;
    }

    client
        .batch_execute(
            "CREATE TEMP TABLE encounters (id text, reason_display text);
             CREATE TEMP TABLE conditions (id text, encounter_reference text, code_display text);
             INSERT INTO encounters
               SELECT 'e' || lpad(i::text, 3, '0'), (ARRAY['Resume', 'resume', 'LJ', 'lj'])[1 + i % 4]
               FROM generate_series(1, 60) AS g(i);
             INSERT INTO conditions
               SELECT 'c' || i || '-' || j, 'Encounter/e' || lpad(i::text, 3, '0'),
                      (ARRAY['Resume', 'resume', 'RESUMÉ', 'lj', 'ǉ', 'LJ', 'Alpha', 'alpha'])[1 + ((i + j) % 8)]
               FROM generate_series(1, 60) AS g(i), generate_series(1, 8) AS h(j);
             CREATE INDEX ON conditions (encounter_reference);
             ANALYZE encounters; ANALYZE conditions;",
        )
        .await
        .expect("seed F5 temp tables");

    for (name, orig_sql, prep_sql) in prepared {
        // N5 (`split_part` on a nondeterministic collation) errors in PG 14/16
        // on both original and prepared SQL; skip execution for N5 only.
        if name == "N5_split_part_collate_ordered" {
            continue;
        }
        let orig: Vec<(String, Option<String>)> = client
            .query(orig_sql, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}/{name} original failed: {e}"))
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        let prep: Vec<(String, Option<String>)> = client
            .query(&prep_sql, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}/{name} prepared failed: {e}"))
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(prep, orig, "{label}/{name}: ICU collation rows diverged");
    }
}

#[tokio::test]
async fn f5_icu_nondeterministic_collation_refused_and_matches_on_pg14_and_pg16() {
    run_f5_collation_check_on(shared_pg16().await, "pg16").await;
    run_f5_collation_check_on(shared_pg14().await, "pg14").await;
}

/// Confirms F6 (`sum(DISTINCT numeric)` and `avg(DISTINCT numeric)` keeping an
/// order-dependent representative scale such as `5.0` vs `5.000000000000000000`
/// across seven input rows) on both PG 14 and PG 16: asserts live query output
/// parity FIRST (so reverting `decorrelate.rs` to `853be77e3` exposes the live
/// scale divergence on both PG 14 and PG 16) and asserts refusal, alongside
/// positive controls for `DISTINCT` over `Integer` and plain uncollated `Text`.
async fn run_f6_distinct_numeric_check_on(pg: &SharedPg, label: &str) {
    let schemas = leaf_schemas();
    let base_cte = "WITH a(k) AS (VALUES (1), (2), (3)), \
                         b(k, v) AS (VALUES (3, 5.0), (1, 5.0), (3, 5.0), (2, 5.000000000000000000), (3, 5.000000000000000000), (2, 5.000000000000000000), (2, 5.000000000000000000)) ";
    let f6_sum = format!(
        "{base_cte}SELECT a.k, CAST((SELECT sum(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k"
    );
    let f6_avg = format!(
        "{base_cte}SELECT a.k, CAST((SELECT avg(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k"
    );
    let f6_cnt = format!(
        "{base_cte}SELECT a.k, CAST((SELECT count(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k"
    );
    let f6_outer_sum = format!(
        "{base_cte}SELECT b.k, CAST(sum(DISTINCT b.v) AS text) AS s, (SELECT count(*) FROM a WHERE a.k = b.k) AS n FROM b GROUP BY b.k ORDER BY b.k"
    );

    let (client, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        tokio_postgres::NoTls,
    )
    .await
    .expect("connect direct pg session");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    for (name, sql) in [
        ("f6_sum_distinct_numeric_7row", f6_sum.as_str()),
        ("f6_avg_distinct_numeric_7row", f6_avg.as_str()),
        ("f6_count_distinct_numeric_7row", f6_cnt.as_str()),
    ] {
        let prep = prepare_decorrelated(sql, &schemas)
            .unwrap_or_else(|e| panic!("{label}/{name}: prepare failed: {e}"));
        let orig: Vec<(i32, Option<String>)> = client
            .query(sql, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}/{name} original failed: {e}"))
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        let rew: Vec<(i32, Option<String>)> = client
            .query(&prep.statement, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}/{name} prepared failed: {e}"))
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(
            rew, orig,
            "{label}/{name}: numeric DISTINCT scale diverged between original and prepared SQL\norig:\n{sql}\nprep:\n{}",
            prep.statement
        );
        assert!(
            !prep.decorrelated,
            "{label}/{name}: DISTINCT over numeric must be refused:\n{}",
            prep.statement
        );
    }

    let prep_outer = prepare_decorrelated(&f6_outer_sum, &schemas).expect("prepare outer F6");
    assert!(
        !prep_outer.decorrelated,
        "{label}/f6_outer_sum: outer grouped sum(DISTINCT numeric) must be refused:\n{}",
        prep_outer.statement
    );

    // Positive controls: DISTINCT over exact Integer and plain uncollated Text
    // (including string_agg(DISTINCT text)), plus non-DISTINCT numeric sum/avg.
    let positive_controls = [
        (
            "sum_distinct_int",
            "WITH a(k) AS (VALUES (1), (2), (3)), b(k, v) AS (VALUES (1, 5), (1, 5), (2, 7)) \
             SELECT a.k, CAST((SELECT sum(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k",
        ),
        (
            "avg_distinct_int",
            "WITH a(k) AS (VALUES (1), (2), (3)), b(k, v) AS (VALUES (1, 5), (1, 5), (2, 7)) \
             SELECT a.k, CAST((SELECT avg(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k",
        ),
        (
            "sum_non_distinct_numeric",
            "WITH a(k) AS (VALUES (1), (2), (3)), \
                  b(k, v) AS (VALUES (3, 5.0), (1, 5.0), (3, 5.000000000000000000)) \
             SELECT a.k, CAST((SELECT sum(b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k",
        ),
        (
            "avg_non_distinct_numeric",
            "WITH a(k) AS (VALUES (1), (2), (3)), \
                  b(k, v) AS (VALUES (3, 5.0), (1, 5.0), (3, 5.000000000000000000)) \
             SELECT a.k, CAST((SELECT avg(b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k",
        ),
    ];
    for (name, sql) in positive_controls {
        let prep = prepare_decorrelated(sql, &schemas)
            .unwrap_or_else(|e| panic!("{label}/{name}: prepare failed: {e}"));
        assert!(
            prep.decorrelated,
            "{label}/{name}: expected positive control to rewrite:\n{}",
            prep.statement
        );
        let orig: Vec<(i32, Option<String>)> = client
            .query(sql, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}/{name} original failed: {e}"))
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        let rew: Vec<(i32, Option<String>)> = client
            .query(&prep.statement, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}/{name} prepared failed: {e}"))
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(rew, orig, "{label}/{name}: positive control diverged");
    }
}

#[tokio::test]
async fn f6_distinct_numeric_sum_avg_refused_and_matches_on_pg14_and_pg16() {
    run_f6_distinct_numeric_check_on(shared_pg16().await, "pg16").await;
    run_f6_distinct_numeric_check_on(shared_pg14().await, "pg14").await;
}

/// Runs `sql` over PostgreSQL's simple query protocol (returning exact wire
/// text representations such as `5.0` vs `5.000`) alongside prepared statement
/// column names and PostgreSQL type OIDs.
async fn exec_simple_with_meta(
    client: &tokio_postgres::Client,
    sql: &str,
    ctx: &str,
) -> (Vec<(String, u32)>, Vec<Vec<Option<String>>>) {
    let stmt = client
        .prepare(sql)
        .await
        .unwrap_or_else(|e| panic!("{ctx}: prepare failed: {e}\nsql:\n{sql}"));
    let meta: Vec<(String, u32)> = stmt
        .columns()
        .iter()
        .map(|c| (c.name().to_string(), c.type_().oid()))
        .collect();
    let msgs = client
        .simple_query(sql)
        .await
        .unwrap_or_else(|e| panic!("{ctx}: simple_query failed: {e}\nsql:\n{sql}"));
    let mut rows = Vec::new();
    for msg in msgs {
        if let tokio_postgres::SimpleQueryMessage::Row(row) = msg {
            let vals = (0..row.len())
                .map(|i| row.get(i).map(str::to_string))
                .collect();
            rows.push(vals);
        }
    }
    (meta, rows)
}

async fn connect_direct_pg(pg: &SharedPg) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        tokio_postgres::NoTls,
    )
    .await
    .expect("connect direct pg session");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

/// Asserts live PostgreSQL column-name, column-type-OID, and wire-text row
/// parity FIRST (so reverting `decorrelate.rs` to `2c43cfbdb` exposes the live
/// PG 14/16 divergence), then asserts `prep.decorrelated == expect_rewritten`.
async fn assert_live_pg_parity_and_rewrite_state(
    client: &tokio_postgres::Client,
    schemas: &HashMap<String, TableSchema>,
    label: &str,
    name: &str,
    sql: &str,
    expect_rewritten: bool,
    ordered: bool,
) {
    let prep = prepare_decorrelated(sql, schemas)
        .unwrap_or_else(|e| panic!("{label}/{name}: prepare_decorrelated failed: {e}"));
    let (orig_meta, mut orig_rows) =
        exec_simple_with_meta(client, sql, &format!("{label}/{name} original")).await;
    let (rew_meta, mut rew_rows) =
        exec_simple_with_meta(client, &prep.statement, &format!("{label}/{name} prepared")).await;
    if !ordered {
        orig_rows.sort();
        rew_rows.sort();
    }
    assert_eq!(
        rew_meta, orig_meta,
        "{label}/{name}: column names or PostgreSQL type OIDs diverged\norig:\n{sql}\nprep:\n{}",
        prep.statement
    );
    assert_eq!(
        rew_rows, orig_rows,
        "{label}/{name}: live PostgreSQL rows diverged\norig:\n{sql}\nprep:\n{}",
        prep.statement
    );
    assert_eq!(
        prep.decorrelated, expect_rewritten,
        "{label}/{name}: unexpected decorrelation state (expected {expect_rewritten})\norig:\n{sql}\nprep:\n{}",
        prep.statement
    );
}

/// Fix7 Finding 1: same-named output alias shadowing an unsafe input column in
/// downstream `GROUP BY` (`CAST(v AS TEXT) AS v ... GROUP BY v`) must resolve
/// the input column first and refuse.
#[tokio::test]
async fn fix7_f1_group_by_alias_shadowing_input_refused_and_matches_on_pg14_and_pg16() {
    let schemas = leaf_schemas();
    let sql = "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                    b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                    x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
               SELECT CAST(v AS TEXT) AS v, n FROM x GROUP BY v, n HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10";
    for (pg, label) in [(shared_pg16().await, "pg16"), (shared_pg14().await, "pg14")] {
        let client = connect_direct_pg(pg).await;
        assert_live_pg_parity_and_rewrite_state(
            &client,
            &schemas,
            label,
            "f1_group_name_pair1",
            sql,
            false,
            false,
        )
        .await;
    }
}

/// Fix7 Finding 2: parenthesized `GROUP BY (1)` and `GROUP BY` ordinals with a
/// wildcard projection (`SELECT x.*, 1 AS a ... GROUP BY x.n, 2`) must be
/// refused in downstream consumers.
#[tokio::test]
async fn fix7_f2_group_by_paren_and_wildcard_ordinal_refused_and_matches_on_pg14_and_pg16() {
    let schemas = leaf_schemas();
    let cases = [
        (
            "f2_group_position_pair1_paren_ordinal",
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT v, n FROM x GROUP BY (1), n HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10",
        ),
        (
            "f2_group_position_pair2_wildcard_ordinal",
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT x.*, 1 AS a FROM (SELECT n, v FROM x) AS x GROUP BY x.n, 2 HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10",
        ),
    ];
    for (pg, label) in [(shared_pg16().await, "pg16"), (shared_pg14().await, "pg14")] {
        let client = connect_direct_pg(pg).await;
        for (name, sql) in cases {
            assert_live_pg_parity_and_rewrite_state(
                &client, &schemas, label, name, sql, false, false,
            )
            .await;
        }
    }
}

/// Fix7 Finding 3: ungrouped scalar aggregate decorrelation must enforce the
/// outer `SELECT DISTINCT` hash-safe projection check (matching `EXISTS`).
#[tokio::test]
async fn fix7_f3_ungrouped_scalar_outer_distinct_refused_and_matches_on_pg14_and_pg16() {
    let schemas = leaf_schemas();
    let cases = [
        (
            "f3_select_distinct_pair1_numeric",
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)) \
             SELECT DISTINCT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a",
            false,
        ),
        (
            "f3_select_distinct_pair2_materialized_filter",
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  y AS MATERIALIZED (SELECT DISTINCT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'",
            false,
        ),
        (
            "f3_select_distinct_safe_int_control",
            "WITH a (k, label) AS (VALUES (1, 'x'), (2, 'y'), (1, 'x')), \
                  b (k) AS (VALUES (1), (2)) \
             SELECT DISTINCT a.k, a.label, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a",
            true,
        ),
    ];
    for (pg, label) in [(shared_pg16().await, "pg16"), (shared_pg14().await, "pg14")] {
        let client = connect_direct_pg(pg).await;
        for (name, sql, expect_rewritten) in cases {
            assert_live_pg_parity_and_rewrite_state(
                &client,
                &schemas,
                label,
                name,
                sql,
                expect_rewritten,
                false,
            )
            .await;
        }
    }
}

/// Fix7 Finding 4: `INTERSECT` and `EXCEPT` in any form (`ALL` or `DISTINCT`)
/// must be refused in downstream consumers.
#[tokio::test]
async fn fix7_f4_intersect_except_all_refused_and_matches_on_pg14_and_pg16() {
    let schemas = leaf_schemas();
    let cases = [
        (
            "f4_set_all_pair1_except_all",
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT v, n FROM x EXCEPT ALL SELECT 5.0000, 1",
        ),
        (
            "f4_set_all_pair2_intersect_all",
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT v, n FROM x INTERSECT ALL VALUES (5.0000, 1), (2.0, 1), (7.0, 1)",
        ),
        (
            "f4_set_all_pair3_except_all_materialized",
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a), \
                  y AS MATERIALIZED (SELECT v, n FROM x EXCEPT ALL SELECT 5.0000, 1) \
             SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'",
        ),
        (
            "f4_set_all_pair4_intersect_all_materialized",
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a), \
                  y AS MATERIALIZED (SELECT v, n FROM x INTERSECT ALL VALUES (5.0000, 1), (2.0, 1), (7.0, 1)) \
             SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'",
        ),
        (
            "f4_except_distinct_int_refused",
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1), (2)), \
                  x AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT k, n FROM x EXCEPT SELECT 1, 1",
        ),
        (
            "f4_intersect_distinct_int_refused",
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1), (2)), \
                  x AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT k, n FROM x INTERSECT SELECT 1, 1",
        ),
    ];
    for (pg, label) in [(shared_pg16().await, "pg16"), (shared_pg14().await, "pg14")] {
        let client = connect_direct_pg(pg).await;
        for (name, sql) in cases {
            assert_live_pg_parity_and_rewrite_state(
                &client, &schemas, label, name, sql, false, false,
            )
            .await;
        }
    }
}

/// Fix7 Finding 5: unquoted non-ASCII identifiers (`Ä` vs `ä`, Kelvin sign `K`
/// vs `k`) fold differently in PostgreSQL (ASCII-only) vs `pg_key` (Unicode
/// lowercasing) and must be refused, while quoted non-ASCII identifiers and
/// Unicode string literals continue to rewrite cleanly.
#[tokio::test]
async fn fix7_f5_non_ascii_unquoted_ident_refused_and_matches_on_pg14_and_pg16() {
    let schemas = leaf_schemas();
    let cases = [
        (
            "f5_ident_pair1_exists_where",
            "WITH a (k, Ä, ä) AS (VALUES (1, 10, 20)), b (k) AS (VALUES (20)) \
             SELECT a.Ä AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.ä) AS hit FROM a ORDER BY a.k",
            false,
            true,
        ),
        (
            "f5_ident_pair2_two_projections",
            "WITH a (k, Ä, ä) AS (VALUES (1, 10, 20)), b (k) AS (VALUES (1)) \
             SELECT a.Ä AS x, a.ä AS y, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit FROM a",
            false,
            false,
        ),
        (
            "f5_ident_pair3_mixed_types",
            "WITH a (k, Ä, ä) AS (VALUES (1, 10, 'abc')), b (k) AS (VALUES (1)) \
             SELECT a.Ä AS x, a.ä AS y, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit FROM a",
            false,
            false,
        ),
        (
            "f5_ident_pair4_order_by",
            "WITH a (k, Ä, ä) AS (VALUES (1, 10, 20), (2, 20, 10)), b (k) AS (VALUES (1)) \
             SELECT a.Ä AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit FROM a ORDER BY a.ä",
            false,
            true,
        ),
        (
            "f5_ident_kelvin_sign_vs_k",
            "WITH a (k, \u{212A}) AS (VALUES (1, 20)), b (k) AS (VALUES (20)) \
             SELECT a.k AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.\u{212A}) AS hit FROM a ORDER BY a.k",
            false,
            true,
        ),
        (
            "f5_ident_quoted_non_ascii_control",
            "WITH a (k, \"Ä\", \"ä\") AS (VALUES (1, 10, 20)), b (k) AS (VALUES (20)) \
             SELECT a.\"Ä\" AS x, 'Lower (0–9)' AS lbl, EXISTS (SELECT 1 FROM b WHERE b.k = a.\"ä\") AS hit FROM a ORDER BY a.k",
            true,
            true,
        ),
    ];
    for (pg, label) in [(shared_pg16().await, "pg16"), (shared_pg14().await, "pg14")] {
        let client = connect_direct_pg(pg).await;
        for (name, sql, expect_rewritten, ordered) in cases {
            assert_live_pg_parity_and_rewrite_state(
                &client,
                &schemas,
                label,
                name,
                sql,
                expect_rewritten,
                ordered,
            )
            .await;
        }
    }
}

/// Fix8 Item 1: PostgreSQL truncates identifiers at `NAMEDATALEN - 1` (63
/// UTF-8 bytes by default) on a character boundary, whereas `pg_key` keeps the
/// full length. All five truncation pairs (ASCII and multi-byte UTF-8 quoted
/// names) and schema-supplied >63-byte names must be refused, while 63-byte
/// identifiers continue to rewrite cleanly.
#[tokio::test]
async fn fix8_item1_identifier_truncation_refused_and_matches_on_pg14_and_pg16() {
    let schemas = leaf_schemas();
    let cases = [
        (
            "item1_pair1_scalar_alias_truncation",
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
             SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k, \
                    (SELECT count(*) FROM b AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz \
                     WHERE zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k) AS n \
             FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx ORDER BY 1",
            false,
            true,
        ),
        (
            "item1_pair2_exists_alias_truncation",
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
             SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k, \
                    EXISTS (SELECT 1 FROM b AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz \
                            WHERE zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k) AS hit \
             FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx ORDER BY 1",
            false,
            true,
        ),
        (
            "item1_pair3_order_by_alias_truncation",
            "WITH a (k, zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz) AS (VALUES (1, 20), (2, 10)), b (k) AS (VALUES (1)) \
             SELECT a.k AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx, \
                    EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit \
             FROM a ORDER BY zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            false,
            true,
        ),
        (
            "item1_pair4_group_by_alias_truncation",
            "WITH a (k, zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx) AS (VALUES (2, 5.0), (1, 5.000)), \
                  b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  x AS (SELECT a.zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT CAST(zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx AS TEXT) AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz, n \
             FROM x GROUP BY zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz, n \
             HAVING CAST(zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx AS TEXT) = '5.0' OR count(*) > 10",
            false,
            false,
        ),
        (
            "item1_pair5_utf8_quoted_alias_truncation",
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
             SELECT \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\".k, \
                    EXISTS (SELECT 1 FROM b AS \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄö\" \
                            WHERE \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄö\".k = \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\".k) AS hit \
             FROM a AS \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\" ORDER BY 1",
            false,
            true,
        ),
        (
            "item1_63byte_ascii_control",
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
             SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k, \
                    (SELECT count(*) FROM b WHERE b.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k) AS n \
             FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz ORDER BY 1",
            true,
            true,
        ),
    ];
    for (pg, label) in [(shared_pg16().await, "pg16"), (shared_pg14().await, "pg14")] {
        let client = connect_direct_pg(pg).await;
        for (name, sql, expect_rewritten, ordered) in cases {
            assert_live_pg_parity_and_rewrite_state(
                &client,
                &schemas,
                label,
                name,
                sql,
                expect_rewritten,
                ordered,
            )
            .await;
        }
    }
}

/// Fix8 Item 2: volatile functions anywhere in the statement (outer `WHERE`,
/// opaque sibling subqueries, CTEs) must be refused at entry. Uses
/// `SELECT setseed(0.03)` before each execution on the same PostgreSQL session
/// so reverting `decorrelate.rs` to `e616ee168` deterministically exposes the
/// live PG 14/16 row divergence (`[2, 1]` vs `[1, 1]`).
#[tokio::test]
async fn fix8_item2_volatile_calls_refused_and_matches_on_pg14_and_pg16() {
    let schemas = leaf_schemas();
    let seeded_pairs = [
        (
            "item2_pair1_random_in_where",
            "WITH a (k) AS (VALUES (2), (1)), b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)) \
             SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
             FROM a WHERE random() < 0.5 ORDER BY 1",
        ),
        (
            "item2_pair2_random_in_opaque_subquery",
            "WITH a (k) AS (VALUES (2), (1)), b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                  x AS MATERIALIZED (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n, (SELECT random() < 0.5 WHERE a.k IS NOT NULL) AS r FROM a) \
             SELECT k, n FROM x WHERE r ORDER BY k",
        ),
    ];
    let other_cases = [
        (
            "item2_clock_timestamp_in_where_refused",
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
             SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
             FROM a WHERE clock_timestamp() IS NOT NULL ORDER BY 1",
            false,
        ),
        (
            "item2_stable_now_current_date_control",
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
             SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
             FROM a WHERE now() IS NOT NULL AND current_date IS NOT NULL ORDER BY 1",
            true,
        ),
    ];

    for (pg, label) in [(shared_pg16().await, "pg16"), (shared_pg14().await, "pg14")] {
        let client = connect_direct_pg(pg).await;
        for (name, sql) in seeded_pairs {
            let prep = prepare_decorrelated(sql, &schemas)
                .unwrap_or_else(|e| panic!("{label}/{name}: prepare_decorrelated failed: {e}"));
            client
                .batch_execute("SELECT setseed(0.03)")
                .await
                .expect("setseed before original");
            let (orig_meta, orig_rows) =
                exec_simple_with_meta(&client, sql, &format!("{label}/{name} original")).await;
            client
                .batch_execute("SELECT setseed(0.03)")
                .await
                .expect("setseed before prepared");
            let (rew_meta, rew_rows) = exec_simple_with_meta(
                &client,
                &prep.statement,
                &format!("{label}/{name} prepared"),
            )
            .await;
            assert_eq!(
                rew_meta, orig_meta,
                "{label}/{name}: metadata diverged\norig:\n{sql}\nprep:\n{}",
                prep.statement
            );
            assert_eq!(
                rew_rows, orig_rows,
                "{label}/{name}: seeded random() rows diverged\norig:\n{sql}\nprep:\n{}",
                prep.statement
            );
            assert!(
                !prep.decorrelated,
                "{label}/{name}: volatile call must be refused:\n{}",
                prep.statement
            );
        }
        for (name, sql, expect_rewritten) in other_cases {
            assert_live_pg_parity_and_rewrite_state(
                &client,
                &schemas,
                label,
                name,
                sql,
                expect_rewritten,
                true,
            )
            .await;
        }
    }
}

/// Fix8 Item 3: extra evaluation in a rewritten query can raise a PostgreSQL
/// class-22 data error (`22P02` cast, `22025` LIKE escape) that the original
/// query did not evaluate. Exercises all four repros end-to-end through the
/// real opt-in PostgreSQL runner on PG 14 and PG 16, proving that the
/// savepoint fallback catches each error, increments the fallback counter, and
/// returns the exact rows, column names, and column types of the original.
#[tokio::test]
async fn fix8_item3_extra_evaluation_data_errors_recover_via_savepoint_fallback_on_pg14_and_pg16() {
    let schemas = leaf_schemas();
    let cases = [
        (
            "item3_pair1_exists_cast_22p02",
            "WITH a (k) AS (VALUES (1)), b (k, v) AS (VALUES (1, '1'), (1, 'x')) \
             SELECT a.k, EXISTS (SELECT 1 FROM b WHERE b.k = a.k AND CAST(b.v AS INT) > 0) AS hit FROM a",
        ),
        (
            "item3_pair2_cte_cast_unmatched_22p02",
            "WITH a (k) AS (VALUES (1), (3)), b (k, v) AS (VALUES (1, '2'), (2, 'x'), (3, '3')), \
                  c AS (SELECT k, CAST(v AS INT) AS v FROM b) \
             SELECT a.k, (SELECT count(c.v) FROM c WHERE c.k = a.k) AS n FROM a ORDER BY a.k",
        ),
        (
            "item3_pair3_inner_join_cast_unmatched_22p02",
            "WITH a (k) AS (VALUES (1)), b (k, v) AS (VALUES (1, '1'), (2, 'x'), (3, '1')) \
             SELECT a.k, (SELECT count(*) FROM b JOIN a AS aa ON CAST(b.v AS INT) = aa.k WHERE b.k = a.k) AS n FROM a",
        ),
        (
            "item3_pair4_like_escape_unmatched_22025",
            "WITH a (k) AS (VALUES (1), (3)), b (k, v) AS (VALUES (1, '2'), (2, 'ab\\'), (3, '3')) \
             SELECT a.k, (SELECT count(*) FILTER (WHERE 'abc' LIKE b.v) FROM b WHERE b.k = a.k) AS n FROM a ORDER BY a.k",
        ),
    ];

    for (pg, label) in [(shared_pg16().await, "pg16"), (shared_pg14().await, "pg14")] {
        let backend_on = new_backend_on(pg, true).await;
        let backend_off = new_backend_on(pg, false).await;
        let t = tenant(&format!("decorr-item3-fallback-{label}"));
        seed_dataset(&backend_on, &t).await;

        let runner_on = backend_on.sof_runner().expect("backend_on sof_runner");
        let runner_off = backend_off.sof_runner().expect("backend_off sof_runner");

        for (name, sql) in cases {
            let prep = prepare_decorrelated(sql, &schemas)
                .unwrap_or_else(|e| panic!("{label}/{name}: prepare_decorrelated failed: {e}"));
            assert!(
                prep.decorrelated,
                "{label}/{name}: expected rewrite so savepoint fallback is exercised:\n{}",
                prep.statement
            );

            let orig = runner_off
                .run_sql_query(&t, make_native_query(sql))
                .await
                .unwrap_or_else(|e| panic!("{label}/{name}: original execution failed: {e}"));

            let before = fallback_count_for(t.tenant_id().as_str());
            let recovered = runner_on
                .run_sql_query(&t, make_native_query(sql))
                .await
                .unwrap_or_else(|e| {
                    panic!("{label}/{name}: opt-in savepoint fallback failed instead of recovering: {e}")
                });
            let after = fallback_count_for(t.tenant_id().as_str());

            assert_eq!(
                after,
                before + 1,
                "{label}/{name}: expected savepoint fallback counter to increment by 1 (before={before}, after={after})"
            );
            assert_eq!(
                recovered.columns, orig.columns,
                "{label}/{name}: recovered column names differ from original"
            );
            assert_eq!(
                recovered.column_types, orig.column_types,
                "{label}/{name}: recovered column types differ from original"
            );
            assert_eq!(
                ordered_rows(&recovered.rows),
                ordered_rows(&orig.rows),
                "{label}/{name}: recovered rows differ from original"
            );
        }
    }
}

/// Empirically verifies Check 3a: `min`, `max`, and `string_agg(DISTINCT ...)`
/// over `text` columns carrying a **deterministic** ICU collation (including
/// primary-strength `und-u-ks-level1` with `deterministic = true`, where
/// `ucol_strcoll` ties `'Resume'`/`'resume'`, NFC `'é'`/NFD `'e\u{0301}'`,
/// `'lj'`/`'ǉ'`, and `'ss'`/`'ß'`) produce identical results under original and
/// decorrelated plans on both PG 14 and PG 16 because PostgreSQL's `varstr_cmp`
/// breaks deterministic collation ties with `memcmp`.
async fn run_icu_deterministic_collation_check_on(pg: &SharedPg, label: &str) {
    let schemas = leaf_schemas();
    let probes = [
        (
            "min_text_icu_det",
            "SELECT e.id, (SELECT min(c.code_display) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "max_text_icu_det",
            "SELECT e.id, (SELECT max(c.code_display) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
        (
            "string_agg_distinct_text_icu_det",
            "SELECT e.id, (SELECT string_agg(DISTINCT c.code_display, ',') FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s \
             FROM encounters AS e ORDER BY e.id",
        ),
    ];

    let mut prepared = Vec::new();
    for (name, sql) in probes {
        let prep = prepare_decorrelated(sql, &schemas)
            .unwrap_or_else(|e| panic!("{label}/{name}: prepare failed: {e}"));
        assert!(
            prep.decorrelated,
            "{label}/{name}: plain uncollated text aggregate must rewrite:\n{}",
            prep.statement
        );
        prepared.push((name, sql, prep.statement));
    }

    let (client, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        tokio_postgres::NoTls,
    )
    .await
    .expect("connect direct pg session");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let create_icu = client
        .batch_execute(
            "CREATE COLLATION IF NOT EXISTS \"zz_icu_det_en\" (provider = icu, locale = 'en-US', deterministic = true);
             CREATE COLLATION IF NOT EXISTS \"zz_icu_det_l1\" (provider = icu, locale = 'und-u-ks-level1', deterministic = true);",
        )
        .await;
    if let Err(err) = create_icu {
        eprintln!(
            "{label}: skipping live ICU deterministic collation parity check (ICU unavailable): {err}"
        );
        return;
    }

    for (coll_tag, coll_name) in [
        ("en_US_icu_det", "zz_icu_det_en"),
        ("und_l1_icu_det", "zz_icu_det_l1"),
    ] {
        // Test both forward and reversed physical insertion orders into a table
        // whose column default collation is the deterministic ICU collation.
        for reverse in [false, true] {
            let order_dir = if reverse { "DESC" } else { "ASC" };
            client
                .batch_execute(&format!(
                    "DROP TABLE IF EXISTS encounters, conditions;
                     CREATE TEMP TABLE encounters (id text);
                     CREATE TEMP TABLE conditions (id text, encounter_reference text, code_display text COLLATE \"{coll_name}\");
                     INSERT INTO encounters
                       SELECT 'e' || lpad(i::text, 3, '0')
                       FROM generate_series(1, 80) AS g(i);
                     INSERT INTO conditions
                       SELECT 'c' || i || '-' || j, 'Encounter/e' || lpad(i::text, 3, '0'),
                              (ARRAY['Resume', 'resume', 'é', E'e\\u0301', 'lj', 'ǉ', 'ss', 'ß'])[j]
                       FROM generate_series(1, 80) AS g(i), generate_series(1, 8) AS h(j)
                       ORDER BY i {order_dir}, j {order_dir};
                     CREATE INDEX ON conditions (encounter_reference, code_display);
                     ANALYZE encounters; ANALYZE conditions;"
                ))
                .await
                .unwrap_or_else(|e| panic!("{label}/{coll_tag}: seed failed: {e}"));

            for &(name, orig_sql, ref prep_sql) in &prepared {
                let orig: Vec<(String, Option<String>)> = client
                    .query(orig_sql, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{label}/{coll_tag}/{name} orig failed: {e}"))
                    .into_iter()
                    .map(|r| (r.get(0), r.get(1)))
                    .collect();
                let rew: Vec<(String, Option<String>)> = client
                    .query(prep_sql, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{label}/{coll_tag}/{name} prep failed: {e}"))
                    .into_iter()
                    .map(|r| (r.get(0), r.get(1)))
                    .collect();
                assert_eq!(
                    rew, orig,
                    "{label}/{coll_tag} (reverse={reverse})/{name}: deterministic ICU collation diverged"
                );
            }
        }
    }
}

#[tokio::test]
async fn icu_deterministic_collation_min_max_text_parity_on_pg14_and_pg16() {
    run_icu_deterministic_collation_check_on(shared_pg16().await, "pg16").await;
    run_icu_deterministic_collation_check_on(shared_pg14().await, "pg14").await;
}

/// Verifies Checks 3b and 3c live on PG 14 and PG 16: downstream order-sensitive
/// consumers (`sum(float8)`, `string_agg(... ORDER BY non_covering)`,
/// `DISTINCT ON` in main query / downstream CTE, and `any_value` on PG 16+)
/// are refused and return identical results to the original statement (whereas
/// at `853be77e3` they silently rewrite and diverge on PG 14/16), and
/// user-defined aggregates are rejected by the PostgreSQL SQL Query validator
/// (as well as the decorrelation allowlist).
async fn run_downstream_order_and_udf_check_on(pg: &SharedPg, label: &str) {
    let schemas = leaf_schemas();
    let base = "WITH a(k, v) AS (VALUES (3, -10000000000000000), (1, 10000000000000000), (2, 1)), \
                     b(k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                     f AS (SELECT a.k, a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) ";
    let r0_sum_float =
        format!("{base}SELECT CAST(sum(f.v::double precision) AS text) AS res FROM f");
    let r2_string_agg =
        format!("{base}SELECT string_agg(f.k::text, ',' ORDER BY f.n) AS res FROM f");
    let d00_distinct_on = format!("{base}SELECT DISTINCT ON (n) k::text AS res FROM f ORDER BY n");
    let d01_distinct_on_cte = format!(
        "{base}, g AS (SELECT DISTINCT ON (n) n, k FROM f ORDER BY n) SELECT k::text AS res FROM g ORDER BY n"
    );
    let r6_any_value = format!("{base}SELECT any_value(f.k)::text AS res FROM f");
    let r7_udf = format!("{base}SELECT zz_first(f.k) AS res FROM f");

    // User-defined aggregates are rejected by the SQL Query validator itself
    // (and by decorrelate's strict allowlist in unit tests).
    assert!(
        prepare_decorrelated(&r7_udf, &schemas).is_err(),
        "{label}: user-defined aggregate must be rejected by the SQL Query validator"
    );

    let mut checks: Vec<(&str, &str)> = vec![
        ("r0_downstream_sum_float8", &r0_sum_float),
        ("r2_downstream_string_agg_order_by", &r2_string_agg),
        ("d00_downstream_distinct_on_main", &d00_distinct_on),
        ("d01_downstream_distinct_on_cte", &d01_distinct_on_cte),
    ];
    // `any_value` was introduced in PostgreSQL 16.
    if label == "pg16" {
        checks.push(("r6_downstream_any_value_pg16", &r6_any_value));
    } else {
        let prep_any =
            prepare_decorrelated(&r6_any_value, &schemas).expect("prepare any_value on pg14");
        assert!(
            !prep_any.decorrelated,
            "{label}: downstream any_value must be refused:\n{}",
            prep_any.statement
        );
    }

    let (client, conn) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        tokio_postgres::NoTls,
    )
    .await
    .expect("connect direct pg session");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    for (name, sql) in checks {
        let prep = prepare_decorrelated(sql, &schemas)
            .unwrap_or_else(|e| panic!("{label}/{name}: prepare failed: {e}"));
        let orig: Vec<Option<String>> = client
            .query(sql, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}/{name} original failed: {e}"))
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        let rew: Vec<Option<String>> = client
            .query(&prep.statement, &[])
            .await
            .unwrap_or_else(|e| panic!("{label}/{name} prepared failed: {e}"))
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(
            rew, orig,
            "{label}/{name}: downstream consumer diverged\norig:\n{sql}\nprep:\n{}",
            prep.statement
        );
        assert!(
            !prep.decorrelated,
            "{label}/{name}: downstream order-sensitive consumer must be refused:\n{}",
            prep.statement
        );
    }
}

#[tokio::test]
async fn downstream_order_sensitive_aggregates_refused_and_match_on_pg14_and_pg16() {
    run_downstream_order_and_udf_check_on(shared_pg16().await, "pg16").await;
    run_downstream_order_and_udf_check_on(shared_pg14().await, "pg14").await;
}

async fn run_differential_cases_on(pg: &SharedPg, pg_label: &str) {
    let backend_on = new_backend_on(pg, true).await;
    let backend_off = new_backend_on(pg, false).await;

    let populated = tenant(&format!("decorr-populated-{pg_label}"));
    seed_dataset(&backend_on, &populated).await;
    let empty_tenant = tenant(&format!("decorr-empty-{pg_label}"));

    let leaf_schemas = leaf_schemas();

    for Case {
        name,
        sql,
        rewritten,
        ordered,
    } in CASES
    {
        let prep = prepare_decorrelated(sql, &leaf_schemas)
            .unwrap_or_else(|e| panic!("{pg_label}/{name}: prepare failed: {e}"));

        assert_eq!(
            prep.decorrelated, *rewritten,
            "{pg_label}/{name}: unexpected rewrite state:\n{}",
            prep.statement
        );

        for (tlabel, t) in [("populated", &populated), ("empty", &empty_tenant)] {
            let context = format!("{pg_label}/{name} ({tlabel})");
            let (rew, orig) = run_with_and_without_decorrelation(
                &backend_on,
                &backend_off,
                t,
                sql,
                &context,
                &prep.statement,
            )
            .await;
            if *ordered {
                assert_eq!(
                    ordered_rows(&rew.rows),
                    ordered_rows(&orig.rows),
                    "{context}: ordered rows diverged"
                );
            } else {
                assert_eq!(
                    multiset_rows(&rew.rows),
                    multiset_rows(&orig.rows),
                    "{context}: row multisets diverged"
                );
            }
        }

        #[cfg(feature = "test-utils")]
        if *rewritten {
            let plan_on = backend_on
                .explain_sql_query(FhirVersion::R4, &populated, make_native_query(sql))
                .await
                .unwrap_or_else(|e| panic!("{pg_label}/{name}: explain (on) failed: {e}"))
                .to_string();
            assert!(
                !plan_on.contains("SubPlan"),
                "{pg_label}/{name}: decorrelated EXPLAIN must not contain SubPlan:\n{plan_on}"
            );
        }
    }
}

#[tokio::test]
async fn decorrelation_differential_parity_and_no_subplan_on_postgres16() {
    run_differential_cases_on(shared_pg16().await, "pg16").await;
}

#[tokio::test]
async fn decorrelation_differential_parity_and_no_subplan_on_postgres14() {
    run_differential_cases_on(shared_pg14().await, "pg14").await;
}

/// A correlated `EXISTS` in the projection: PostgreSQL plans it as a `SubPlan`
/// when it runs as written, and decorrelation replaces it with helper CTEs.
#[cfg(feature = "test-utils")]
const CORRELATED_EXISTS_SQL: &str = "SELECT e.id, \
                      EXISTS (SELECT 1 FROM observations AS o \
                              WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
               FROM encounters AS e ORDER BY e.id";

/// The `EXPLAIN (FORMAT JSON)` plan of [`CORRELATED_EXISTS_SQL`] as `backend`
/// would run it for `tenant`.
#[cfg(feature = "test-utils")]
async fn explain_correlated_exists(backend: &PostgresBackend, tenant: &TenantContext) -> String {
    backend
        .explain_sql_query(
            FhirVersion::R4,
            tenant,
            make_native_query(CORRELATED_EXISTS_SQL),
        )
        .await
        .expect("explain")
        .to_string()
}

/// Verifies that the `HFS_SOF_PG_DECORRELATE` kill switch (`sof_decorrelate: false`)
/// disables decorrelation and leaves PostgreSQL's original `SubPlan` intact, while
/// `sof_decorrelate: true` eliminates it.
#[cfg(feature = "test-utils")]
#[tokio::test]
async fn decorrelate_kill_switch_controls_rewrite_and_subplan() {
    let backend_on = new_backend(true).await;
    let backend_off = new_backend(false).await;
    let t = tenant("decorr-kill-switch");
    seed_dataset(&backend_on, &t).await;

    let plan_on = explain_correlated_exists(&backend_on, &t).await;
    assert!(
        !plan_on.contains("SubPlan"),
        "decorrelate=true must eliminate SubPlan:\n{plan_on}"
    );

    let plan_off = explain_correlated_exists(&backend_off, &t).await;
    assert!(
        plan_off.contains("SubPlan"),
        "decorrelate=false must keep original SubPlan:\n{plan_off}"
    );
}

/// Decorrelation is opt-in: a backend configured without the setting plans the
/// statement as written (the correlated `EXISTS` stays a `SubPlan`, and no
/// `__sof_dc_` helper CTE appears), and returns what an explicit `false`
/// returns.
#[cfg(feature = "test-utils")]
#[tokio::test]
async fn decorrelation_stays_off_when_the_setting_is_unset() {
    assert!(
        !PostgresConfig::default().sof_decorrelate,
        "PostgresConfig must default to sof_decorrelate = false"
    );
    let from_empty: PostgresConfig =
        serde_json::from_str("{}").expect("every field has a serde default");
    assert!(
        !from_empty.sof_decorrelate,
        "a serialized config without the field must load as sof_decorrelate = false"
    );

    let backend_unset = new_backend_with_setting_unset().await;
    let backend_off = new_backend(false).await;
    let backend_on = new_backend(true).await;
    let t = tenant("decorr-setting-unset");
    seed_dataset(&backend_unset, &t).await;

    let plan_unset = explain_correlated_exists(&backend_unset, &t).await;
    assert!(
        plan_unset.contains("SubPlan") && !plan_unset.contains("__sof_dc_"),
        "an unset setting must leave the statement as written:\n{plan_unset}"
    );
    // The same statement does change once the setting opts in, so the
    // assertion above is about the setting and not about this query.
    let plan_on = explain_correlated_exists(&backend_on, &t).await;
    assert!(
        !plan_on.contains("SubPlan") && plan_on.contains("__sof_dc_"),
        "decorrelate=true must rewrite the statement:\n{plan_on}"
    );

    let run = |backend: &PostgresBackend| {
        let runner = backend
            .sof_runner()
            .expect("PostgresBackend has sof_runner");
        let t = t.clone();
        async move {
            runner
                .run_sql_query(&t, make_native_query(CORRELATED_EXISTS_SQL))
                .await
                .expect("run correlated EXISTS")
        }
    };
    let unset = run(&backend_unset).await;
    let off = run(&backend_off).await;
    assert_eq!(unset.columns, off.columns);
    assert_eq!(unset.column_types, off.column_types);
    assert_eq!(ordered_rows(&unset.rows), ordered_rows(&off.rows));
    assert_eq!(unset.rows.len(), 6, "one row per seeded encounter");
}

/// Deterministic xorshift64 PRNG for the randomized differential harness.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }

    fn coin(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

/// Returns `(sql, expected_rewritten)` covering both accepted shapes (0..=3,
/// including safe plain-column `GROUP BY` ordinals, wildcard-free `ORDER BY`
/// ordinals, exact `int8` / `text` keys, and order-invariant `string_agg`) and
/// refused adversarial shapes (4..=7, including `USING`/`NATURAL`, unsafe /
/// parenthesized ordinals, parenthesized aliases, bare SQL value keywords,
/// unaliased output literals, SRFs, `DISTINCT ON`, tuples, `numeric`/`float8`/
/// `int8 > 2^53`/range/polymorphic function keys, and order-sensitive
/// aggregates).
fn generate_random_query(rng: &mut Rng, idx: usize) -> (String, bool) {
    let shape = idx % 8;
    match shape {
        // Shape 0: accepted ungrouped EXISTS / NOT EXISTS (with safe ORDER BY ordinals when wildcard-free)
        0 => {
            let cte_mode = (rng.next_u64() % 4) as usize;
            let (cte, outer_from, outer_alias, id_col, pat_col) = match cte_mode {
                0 => (
                    "".to_string(),
                    "encounters AS e".to_string(),
                    "e",
                    "e.id",
                    "e.subject_reference",
                ),
                1 => (
                    "WITH dup AS (\
                        SELECT id, subject_reference, class_code FROM encounters \
                        UNION ALL \
                        SELECT id, subject_reference, class_code FROM encounters WHERE id = 'e1'\
                     ) "
                    .to_string(),
                    "dup AS d".to_string(),
                    "d",
                    "d.id",
                    "d.subject_reference",
                ),
                2 => (
                    "WITH c(i2, p) AS (SELECT id, subject_reference, class_code FROM encounters) "
                        .to_string(),
                    "c".to_string(),
                    "c",
                    "c.i2",
                    "c.p",
                ),
                _ => (
                    "".to_string(),
                    "encounters AS \"__sof_o\"".to_string(),
                    "\"__sof_o\"",
                    "\"__sof_o\".id",
                    "\"__sof_o\".subject_reference",
                ),
            };
            let neg = if rng.coin() { "NOT " } else { "" };
            let multi_inner = rng.coin();
            let or_pred = if rng.coin() {
                " AND (o.code = '718-7' OR o.code = '8867-4') AND o.value_integer > 4"
            } else if rng.coin() {
                " AND (o.value_integer > 5 OR o.value_integer = 0)"
            } else {
                ""
            };
            let subq = if multi_inner {
                format!(
                    "{neg}EXISTS (SELECT 1 FROM observations AS o \
                                  JOIN conditions AS cond ON cond.encounter_reference = o.encounter_reference \
                                  WHERE cond.encounter_reference = 'Encounter/' || {id_col}{or_pred})"
                )
            } else {
                format!(
                    "{neg}EXISTS (SELECT 1 FROM observations AS o \
                                  WHERE o.encounter_reference = 'Encounter/' || {id_col}{or_pred})"
                )
            };
            let wrapped = match rng.next_u64() % 3 {
                0 => subq,
                1 => format!("CASE WHEN {subq} THEN 'yes' ELSE 'no' END"),
                _ => format!("CASE WHEN {subq} THEN 'yes' ELSE {pat_col} END"),
            };
            let alias = if rng.coin() { " AS flag" } else { "" };
            let lead_mode = rng.next_u64() % 3;
            let lead = match lead_mode {
                0 => format!("{outer_alias}.*"),
                1 => format!("{id_col}::text, {pat_col}"),
                _ => format!("{id_col}, {pat_col} AS p_ref"),
            };
            let distinct = if rng.coin() { "DISTINCT " } else { "" };
            let order = if lead_mode != 0 && rng.coin() {
                // Safe ORDER BY ordinal on both the rewritten subquery column
                // (position 3) and the first column (no wildcards).
                " ORDER BY 3 DESC, 1".to_string()
            } else if distinct.is_empty() && rng.coin() {
                format!(" ORDER BY {id_col} DESC")
            } else {
                String::new()
            };
            (
                format!("{cte}SELECT {distinct}{lead}, {wrapped}{alias} FROM {outer_from}{order}"),
                true,
            )
        }
        // Shape 1: accepted ungrouped scalar aggregate (with safe ORDER BY ordinals)
        1 => {
            let agg = *rng.pick(&[
                "count(*)",
                "count(o.value_integer)",
                "sum(o.value_integer)",
                "sum(o.value_decimal)",
                "min(o.value_integer)",
                "min(o.code)",
                "max(o.value_integer)",
                "max(o.code)",
                "avg(o.value_integer)",
                "avg(o.value_decimal)",
            ]);
            let or_pred = match rng.next_u64() % 3 {
                0 => "",
                1 => " AND (o.code = '718-7' OR o.code = '8867-4') AND o.value_integer > 4",
                _ => " AND (o.value_integer = 12 OR o.value_integer = 5)",
            };
            let subq = format!(
                "(SELECT {agg} FROM observations AS o \
                  WHERE o.encounter_reference = 'Encounter/' || e.id{or_pred})"
            );
            let is_text_agg = agg.contains("o.code");
            let expr = if is_text_agg {
                subq
            } else {
                match rng.next_u64() % 3 {
                    0 => subq,
                    1 => format!("coalesce({subq}, -1)"),
                    _ => format!("{subq} + 1"),
                }
            };
            let alias = if rng.coin() { " AS agg_val" } else { "" };
            let order = match rng.next_u64() % 3 {
                0 => "",
                1 => " ORDER BY 3 DESC NULLS LAST, 1",
                _ => " ORDER BY e.id DESC",
            };
            let use_left_join = rng.coin();
            let sql = if use_left_join {
                format!(
                    "SELECT e.id, cond.id AS cid, {expr}{alias} \
                     FROM encounters AS e \
                     LEFT JOIN conditions AS cond ON cond.encounter_reference = 'Encounter/' || e.id{order}"
                )
            } else {
                format!("SELECT e.id, e.class_code, {expr}{alias} FROM encounters AS e{order}")
            };
            (sql, true)
        }
        // Shape 2: accepted grouped scalar aggregate (including safe GROUP BY 1 and ORDER BY 1 / 3)
        2 => {
            let agg = *rng.pick(&[
                "count(*)",
                "count(o.value_integer)",
                "sum(o.value_integer)",
                "min(o.value_integer)",
                "max(o.value_integer)",
            ]);
            let or_pred = if rng.coin() {
                " AND (o.code = '718-7' OR o.code = '8867-4') AND o.value_integer > 4"
            } else {
                ""
            };
            let group_mode = rng.next_u64() % 3;
            let (proj_key, group_by) = match group_mode {
                0 => ("e.id", "e.id"),
                1 => ("e.id AS lbl", "lbl"),
                // Safe GROUP BY ordinal targeting plain qualified column `e.id`.
                _ => ("e.id AS lbl", "1"),
            };
            let subq = format!(
                "(SELECT {agg} FROM observations AS o \
                  WHERE o.encounter_reference = 'Encounter/' || e.id{or_pred})"
            );
            let subq_proj = match rng.next_u64() % 3 {
                0 => subq,
                1 => format!("CASE WHEN {subq} > 0 THEN 100 / count(*) ELSE 0 END"),
                _ => format!("{subq} + count(*)"),
            };
            let alias = if rng.coin() { " AS sub_val" } else { "" };
            let order = match rng.next_u64() % 4 {
                0 => "",
                1 => " ORDER BY 1",
                2 => " ORDER BY 3 DESC NULLS LAST, 1",
                _ => {
                    if group_mode == 0 {
                        " ORDER BY e.id DESC"
                    } else {
                        " ORDER BY lbl DESC"
                    }
                }
            };
            (
                format!(
                    "SELECT {proj_key}, count(*), {subq_proj}{alias} \
                     FROM encounters AS e \
                     GROUP BY {group_by}{order}"
                ),
                true,
            )
        }
        // Shape 3: accepted exact int8 (>2^53), proven text functions, and order-invariant string_agg
        3 => {
            let sql = match rng.next_u64() % 4 {
                0 => "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                           o AS (SELECT 1 AS id, 9007199254740993 AS k UNION ALL SELECT 2 AS id, 9007199254740992 AS k) \
                      SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.k) AS c FROM o ORDER BY o.id"
                    .to_string(),
                1 => "SELECT e.id, \
                             (SELECT count(*) FROM encounters AS n \
                              WHERE length(n.id) = length(e.id) AND lower(n.class_code) = lower(e.class_code)) AS c \
                      FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                2 => "SELECT e.id, \
                             (SELECT string_agg(DISTINCT o.code, '; ') FROM observations AS o \
                              WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
                      FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                _ => "SELECT e.id, \
                             (SELECT string_agg(o.id, ',' ORDER BY o.code, o.id) FROM observations AS o \
                              WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
                      FROM encounters AS e ORDER BY e.id"
                    .to_string(),
            };
            (sql, true)
        }
        // Shape 4: refused USING / NATURAL joins (outer, CTE, derived, RIGHT JOIN USING)
        4 => {
            let sub = if rng.coin() {
                "EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e2.id) AS hit"
            } else {
                "(SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e2.id) AS cnt"
            };
            let sql = match rng.next_u64() % 5 {
                0 => format!(
                    "SELECT *, {sub} FROM encounters AS e \
                     JOIN (SELECT id, 1 AS z FROM encounters) AS e2 USING (id)"
                ),
                1 => format!(
                    "SELECT *, {sub} FROM encounters AS e \
                     NATURAL JOIN (SELECT id, 1 AS z FROM encounters) AS e2"
                ),
                2 => format!(
                    "SELECT *, {sub} \
                     FROM (SELECT x.id, x.class_code FROM encounters AS x WHERE x.class_code = 'AMB') AS e \
                     RIGHT JOIN (SELECT id, 1 AS z FROM encounters) AS e2 USING (id)"
                ),
                3 => "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                           a AS (SELECT 1 AS j, 2 AS x), \
                           b AS (SELECT 1 AS j, CAST(9007199254740993 AS double precision) AS f), \
                           d(p, q, r) AS (SELECT * FROM a JOIN b USING (j)) \
                      SELECT d.p, (SELECT count(*) FROM big AS n WHERE n.k = d.r) AS c FROM d"
                    .to_string(),
                _ => "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                           a AS (SELECT 1 AS j, 2 AS x), \
                           b AS (SELECT 1 AS j, CAST(9007199254740993 AS double precision) AS f) \
                      SELECT t.p, (SELECT count(*) FROM big AS n WHERE n.k = t.r) AS c \
                      FROM (SELECT * FROM a JOIN b USING (j)) AS t(p, q, r)"
                    .to_string(),
            };
            (sql, false)
        }
        // Shape 5: refused GROUP BY / ORDER BY ordinals (literals, casts, funcs, wildcards, parenthesized), aliases, windows
        5 => {
            let sql = match rng.next_u64() % 10 {
                0 => "SELECT e.class_code, 3 AS z, count(*) AS n, \
                             (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
                      FROM encounters AS e GROUP BY 1, 2"
                    .to_string(),
                1 => "SELECT e.class_code, 3 AS z, random() < 2 AS r, \
                             (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
                      FROM encounters AS e GROUP BY 1, 2"
                    .to_string(),
                2 => "SELECT e.class_code, 'all' AS scope, count(*) AS n, \
                             (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
                      FROM encounters AS e GROUP BY e.class_code, scope"
                    .to_string(),
                3 => "SELECT e.class_code AS k, \
                             (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
                      FROM encounters AS e GROUP BY (k)"
                    .to_string(),
                4 => "SELECT e.class_code AS k, \
                             (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
                      FROM encounters AS e GROUP BY (1)"
                    .to_string(),
                5 => "SELECT e.class_code, lower(e.class_code) AS k, \
                             (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
                      FROM encounters AS e GROUP BY 1, 2"
                    .to_string(),
                6 => "SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
                      FROM encounters AS e ORDER BY (hit) DESC, e.id"
                    .to_string(),
                7 => "SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
                      FROM encounters AS e ORDER BY (1) DESC"
                    .to_string(),
                8 => "SELECT e.*, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
                      FROM encounters AS e ORDER BY 1"
                    .to_string(),
                _ => "SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
                      FROM encounters AS e ORDER BY row_number() OVER (ORDER BY e.id DESC)"
                    .to_string(),
            };
            (sql, false)
        }
        // Shape 6: refused bare SQL value keywords, unaliased literals (PG14 vs PG16), SRFs, DISTINCT ON, tuples
        6 => {
            let sql = match rng.next_u64() % 8 {
                0 => {
                    let kw = *rng.pick(&["current_role", "current_schema"]);
                    format!(
                        "WITH c AS (SELECT e.id, e.class_code AS {kw} FROM encounters AS e) \
                         SELECT {kw}, c.{kw}, \
                                EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || c.id) AS hit \
                         FROM c"
                    )
                }
                1 => "WITH c AS (SELECT e.id, e.class_code AS \"current_date\" FROM encounters AS e) \
                      SELECT current_date, c.\"current_date\", \
                             EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || c.id) AS hit \
                      FROM c"
                    .to_string(),
                2 => {
                    let lit = *rng.pick(&["true", "false", "1", "'lit'", "DATE '2020-01-01'"]);
                    format!(
                        "SELECT {lit}, e.id, \
                                EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
                         FROM encounters AS e"
                    )
                }
                3 => {
                    let lit = *rng.pick(&["true", "false", "42", "DATE '2020-01-01'"]);
                    format!(
                        "SELECT {lit}, e.id, \
                                (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS c \
                         FROM encounters AS e"
                    )
                }
                4 => {
                    let lit = *rng.pick(&["true", "false", "0", "'k'"]);
                    format!(
                        "SELECT {lit}, e.class_code, \
                                (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
                         FROM encounters AS e GROUP BY e.class_code"
                    )
                }
                5 => "SELECT e.id, \
                             EXISTS (SELECT jsonb_array_elements('[]'::jsonb) FROM observations AS o \
                                     WHERE o.encounter_reference = 'Encounter/' || e.id) AS f \
                      FROM encounters AS e"
                    .to_string(),
                6 => "SELECT DISTINCT ON (e.class_code) e.class_code, e.id, \
                             (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS c \
                      FROM encounters AS e ORDER BY e.class_code, e.id DESC"
                    .to_string(),
                _ => "SELECT e.id, \
                             EXISTS (SELECT 1 FROM encounters AS n \
                                     WHERE (n.subject_reference, n.class_code) = (e.subject_reference, e.class_code) \
                                       AND n.id <> e.id) AS f \
                      FROM encounters AS e"
                    .to_string(),
            };
            (sql, false)
        }
        // Shape 7: refused F1 polymorphic/numeric/float8/int8/range keys, F2 order-sensitive aggregates,
        // F3 float aggregates & numeric min/max, F4 outer LIMIT/OFFSET/FETCH, F5 COLLATE wrappers,
        // F6 DISTINCT over numeric, unallowlisted/downstream aggregates, DISTINCT ON in CTEs,
        // fix7 downstream GROUP BY / scalar DISTINCT / INTERSECT-EXCEPT / non-ASCII identifiers,
        // and fix8 >63-byte identifier truncation & volatile calls
        _ => {
            let sql = match rng.next_u64() % 38 {
                0 => "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                           o AS (SELECT 1 AS id, length('((0,0),(9007199254740993,0))'::lseg) AS d) \
                      SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o"
                    .to_string(),
                1 => "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                           o AS (SELECT 1 AS id, length(CAST('[(0,0),(9007199254740993,0)]' AS path)) AS d) \
                      SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o"
                    .to_string(),
                2 => "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                           o AS (SELECT 1 AS id, greatest(length('((0,0),(9007199254740993,0))'::lseg), 1) AS d) \
                      SELECT o.id, (SELECT sum(n.k) FROM big AS n WHERE n.k = o.d) AS c FROM o"
                    .to_string(),
                3 => "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                           o AS (SELECT 1 AS id, CAST(9007199254740993 AS double precision) AS f) \
                      SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.f) AS c FROM o"
                    .to_string(),
                4 => "WITH nums(v) AS (VALUES (CAST(1.00 AS numeric)), (CAST(1.0 AS numeric))), \
                           o AS (SELECT 1 AS id, CAST(1.0 AS double precision) AS f) \
                      SELECT o.id, (SELECT count(*) FROM nums AS n WHERE n.v = o.f) AS c FROM o"
                    .to_string(),
                5 => "WITH a(k) AS (SELECT lower(CAST('[2021-03-14 02:30,2021-03-15 00:00)' AS tsrange)) \
                                    UNION ALL \
                                    SELECT lower(CAST('[2021-03-14 03:30,2021-03-15 00:00)' AS tsrange))), \
                           o AS (SELECT 1 AS id, lower(CAST('[2021-03-14 03:30-04,2021-03-15 00:00-04)' AS tstzrange)) AS d) \
                      SELECT o.id, (SELECT count(*) FROM a AS n WHERE n.k = o.d) AS c FROM o"
                    .to_string(),
                6 => "WITH r(k) AS (SELECT upper(CAST('[1,5)' AS int8range))), \
                           o AS (SELECT 1 AS id, 5 AS d) \
                      SELECT o.id, (SELECT count(*) FROM r AS n WHERE n.k = o.d) AS c FROM o"
                    .to_string(),
                7 => "SELECT e.id, \
                             (SELECT string_agg(o.id, ',') FROM observations AS o \
                              WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
                      FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                8 => "SELECT e.id, \
                             (SELECT string_agg(o.id, ',' ORDER BY o.code) FROM observations AS o \
                              WHERE o.encounter_reference = 'Encounter/' || e.id) AS s \
                      FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                9 => "SELECT e.id, \
                             (SELECT array_agg(o.id) FROM observations AS o \
                              WHERE o.encounter_reference = 'Encounter/' || e.id)::text AS a \
                      FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                10 => "SELECT e.class_code, string_agg(e.id, ',') AS ids, \
                              (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c \
                       FROM encounters AS e GROUP BY e.class_code"
                    .to_string(),
                11 => "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS double precision) AS v FROM observations AS o) \
                       SELECT e.id, (SELECT sum(x.v) FROM x WHERE x.k = 'Encounter/' || e.id) AS s \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                12 => "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS double precision) AS v FROM observations AS o) \
                       SELECT e.id, (SELECT avg(x.v) FROM x WHERE x.k = 'Encounter/' || e.id) AS s \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                13 => "WITH x AS (SELECT o.encounter_reference AS k, CAST(o.value_decimal AS real) AS r FROM observations AS o) \
                       SELECT e.id, (SELECT sum(x.r) FROM x WHERE x.k = 'Encounter/' || e.id) AS s \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                14 => "SELECT e.id, \
                              (SELECT min(o.value_decimal) FROM observations AS o \
                               WHERE o.encounter_reference = 'Encounter/' || e.id) AS mn \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                15 => "SELECT e.id, \
                              (SELECT max(o.value_decimal) FROM observations AS o \
                               WHERE o.encounter_reference = 'Encounter/' || e.id) AS mx \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                16 => "SELECT e.id, \
                              EXISTS (SELECT 1 FROM observations AS o \
                                      WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit \
                       FROM encounters AS e WHERE e.class_code = 'AMB' LIMIT 3"
                    .to_string(),
                17 => "SELECT e.id, \
                              (SELECT count(*) FROM conditions AS c \
                               WHERE c.encounter_reference = 'Encounter/' || e.id) AS n \
                       FROM encounters AS e LIMIT 5"
                    .to_string(),
                18 => "WITH f AS (SELECT e.id, EXISTS (SELECT 1 FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS hit FROM encounters AS e) \
                       SELECT f.id, f.hit FROM f LIMIT 3"
                    .to_string(),
                19 => "WITH v AS (SELECT c.encounter_reference AS er, CAST(c.code_display COLLATE \"C\" AS text) AS cd FROM conditions AS c) \
                       SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                20 => "WITH a(k) AS (VALUES (1), (2), (3)), \
                            b(k, v) AS (VALUES (3, 5.0), (1, 5.0), (3, 5.0), (2, 5.000000000000000000), (3, 5.000000000000000000), (2, 5.000000000000000000), (2, 5.000000000000000000)) \
                       SELECT a.k, CAST((SELECT sum(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k"
                    .to_string(),
                21 => "WITH a(k) AS (VALUES (1), (2), (3)), \
                            b(k, v) AS (VALUES (3, 5.0), (1, 5.0), (3, 5.0), (2, 5.000000000000000000), (3, 5.000000000000000000), (2, 5.000000000000000000), (2, 5.000000000000000000)) \
                       SELECT a.k, CAST((SELECT avg(DISTINCT b.v) FROM b WHERE b.k = a.k) AS text) AS s FROM a ORDER BY a.k"
                    .to_string(),
                22 => "SELECT e.id, (SELECT count(DISTINCT o.value_decimal) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS d \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                23 => "SELECT e.id, (SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS p \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                24 => "SELECT e.id, (SELECT bit_and(o.value_integer) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || e.id) AS b \
                       FROM encounters AS e ORDER BY e.id"
                    .to_string(),
                25 => "WITH a(k, v) AS (VALUES (3, -10000000000000000), (1, 10000000000000000), (2, 1)), \
                            b(k) AS (VALUES (1), (2), (3)), \
                            f AS (SELECT a.k, a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                       SELECT sum(f.v::double precision) AS s, sum(f.n) AS cnt FROM f"
                    .to_string(),
                26 => "WITH a(k) AS (VALUES (3), (1), (2)), \
                            b(k) AS (VALUES (1), (2), (3)), \
                            f AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a), \
                            g AS (SELECT DISTINCT ON (n) n, k FROM f ORDER BY n) \
                       SELECT n, k FROM g ORDER BY n"
                    .to_string(),
                27 => "WITH d AS (SELECT DISTINCT ON (e.class_code) e.class_code, e.id FROM encounters AS e ORDER BY e.class_code, e.id) \
                       SELECT d.id, (SELECT count(*) FROM observations AS o WHERE o.encounter_reference = 'Encounter/' || d.id) AS c \
                       FROM d ORDER BY d.id"
                    .to_string(),
                28 => "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                            b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                            x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                       SELECT CAST(v AS TEXT) AS v, n FROM x GROUP BY v, n HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10"
                    .to_string(),
                29 => "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                            b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                            x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                       SELECT v, n FROM x GROUP BY (1), n HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10"
                    .to_string(),
                30 => "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                            b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                            x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                       SELECT x.*, 1 AS a FROM (SELECT n, v FROM x) AS x GROUP BY x.n, 2 HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10"
                    .to_string(),
                31 => "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                            b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                            y AS MATERIALIZED (SELECT DISTINCT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                       SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'"
                    .to_string(),
                32 => "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                            b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                            x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a), \
                            y AS MATERIALIZED (SELECT v, n FROM x EXCEPT ALL SELECT 5.0000, 1) \
                       SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'"
                    .to_string(),
                33 => "WITH a (k, Ä, ä) AS (VALUES (1, 10, 20)), b (k) AS (VALUES (20)) \
                       SELECT a.Ä AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.ä) AS hit FROM a ORDER BY a.k"
                    .to_string(),
                34 => "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
                       SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k, \
                              (SELECT count(*) FROM b AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz \
                               WHERE zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k) AS n \
                       FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx ORDER BY 1"
                    .to_string(),
                35 => "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
                       SELECT \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\".k, \
                              EXISTS (SELECT 1 FROM b AS \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄö\" \
                                      WHERE \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄö\".k = \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\".k) AS hit \
                       FROM a AS \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\" ORDER BY 1"
                    .to_string(),
                36 => "WITH a (k) AS (VALUES (2), (1)), b (k) AS (VALUES (1), (2)) \
                       SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
                       FROM a WHERE random() >= 0 ORDER BY 1"
                    .to_string(),
                _ => "WITH a (k) AS (VALUES (2), (1)), b (k) AS (VALUES (1), (2)), \
                           x AS MATERIALIZED (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n, (SELECT random() >= 0 WHERE a.k IS NOT NULL) AS r FROM a) \
                      SELECT k, n FROM x WHERE r ORDER BY k"
                    .to_string(),
            };
            (sql, false)
        }
    }
}

/// Queries generated per entry of [`RANDOMIZED_SEEDS`].
const RANDOMIZED_QUERIES_PER_SEED: usize = 96;

const RANDOMIZED_SEEDS: &[u64] = &[
    0x5EED_11DC_CAFE_BABEu64,
    0xA110_C0DE_0001_2026u64,
    0xDEAD_BEEF_1416_F00Du64,
    0x0123_4567_89AB_CDEFu64,
    0xF00D_FACE_BADC_0FFEu64,
];

async fn run_randomized_differential_harness_on(pg: &SharedPg, pg_label: &str) {
    let backend_on = new_backend_on(pg, true).await;
    let backend_off = new_backend_on(pg, false).await;

    let populated = tenant(&format!("decorr-fuzz-populated-{pg_label}"));
    seed_dataset(&backend_on, &populated).await;
    let empty_tenant = tenant(&format!("decorr-fuzz-empty-{pg_label}"));

    let leaf_schemas = leaf_schemas();

    let mut rewritten_count = 0usize;
    let mut refused_count = 0usize;

    for (seed_idx, &seed) in RANDOMIZED_SEEDS.iter().enumerate() {
        let mut rng = Rng(seed);
        for idx in 0..RANDOMIZED_QUERIES_PER_SEED {
            let (sql, expect_rewritten) = generate_random_query(&mut rng, idx);
            let prep = prepare_decorrelated(&sql, &leaf_schemas).unwrap_or_else(|e| {
                panic!("{pg_label} seed#{seed_idx} ({seed:#x}) q#{idx}: prepare failed: {e}\nsql: {sql}")
            });

            assert_eq!(
                prep.decorrelated, expect_rewritten,
                "{pg_label} seed#{seed_idx} ({seed:#x}) q#{idx}: unexpected rewrite state\norig: {sql}\nrewritten:\n{}",
                prep.statement
            );
            if prep.decorrelated {
                rewritten_count += 1;
            } else {
                refused_count += 1;
            }

            for (tlabel, t) in [("populated", &populated), ("empty", &empty_tenant)] {
                let context = format!("{pg_label} seed#{seed_idx} ({seed:#x}) q#{idx} ({tlabel})");
                let (rew, orig) = run_with_and_without_decorrelation(
                    &backend_on,
                    &backend_off,
                    t,
                    &sql,
                    &context,
                    &prep.statement,
                )
                .await;
                assert_eq!(
                    multiset_rows(&rew.rows),
                    multiset_rows(&orig.rows),
                    "{context}: row multisets diverged\norig: {sql}\nrewritten:\n{}",
                    prep.statement
                );
            }
        }
    }

    let total = RANDOMIZED_SEEDS.len() * RANDOMIZED_QUERIES_PER_SEED;
    assert_eq!(
        rewritten_count,
        total / 2,
        "{pg_label}: expected half of randomized shapes rewritten"
    );
    assert_eq!(
        refused_count,
        total / 2,
        "{pg_label}: expected half of randomized shapes refused"
    );
}

#[tokio::test]
async fn decorrelation_randomized_differential_harness_on_postgres16() {
    run_randomized_differential_harness_on(shared_pg16().await, "pg16").await;
}

#[tokio::test]
async fn decorrelation_randomized_differential_harness_on_postgres14() {
    run_randomized_differential_harness_on(shared_pg14().await, "pg14").await;
}
