//! ViewDefinition compiler (SQLite/PostgreSQL SQL and MongoDB pipelines).
//!
//! Thin façade over the IR-based pipeline:
//!
//! 1. [`build_plan`] walks the ViewDefinition JSON and produces a
//!    [`PlanNode`](super::ir::PlanNode) tree plus the resolved
//!    `ViewDefinition.constant[]` values. The [`CompileTarget`] tunes
//!    target-specific lowering (e.g. trailing-`[N]` forEach).
//! 2. The emitter lowers the plan to the target form: [`emit_plan`] for SQL via
//!    the [`Dialect`] trait, or [`emit_mongo`](super::emit_mongo::emit_mongo)
//!    for a MongoDB aggregation pipeline.
//!
//! Returns [`SofError::Uncompilable`] for FHIRPath constructs the in-DB
//! pipeline doesn't yet handle (e.g. `where(crit)` chains, the boundary
//! functions without a column type hint, deeper unionAll/repeat nesting).
//! There is no in-process fallback — the REST handler maps these errors
//! to `422 Unprocessable Entity`.

use helios_fhir::FhirVersion;
use serde_json::Value;

use crate::core::sof_runner::SofError;

use super::compile_view::build_plan;
#[cfg(test)]
use super::compile_view::{PlanOptions, build_plan_with_options};
use super::dialect::{Dialect, PgDialect, SqliteDialect};
use super::emit::emit_plan;
use super::ir::PlanNode;

/// Whether the final SELECT has the complete resource/occurrence order needed
/// for a SQL cap. Unions and recursion retain their existing runtime cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputLimitStrategy {
    Direct,
    RuntimeOnly,
}

impl OutputLimitStrategy {
    pub(super) fn for_plan(plan: &PlanNode) -> Self {
        match plan {
            PlanNode::Scan { .. } => Self::Direct,
            PlanNode::Project { parent, .. }
            | PlanNode::Filter { parent, .. }
            | PlanNode::LateralUnnest { parent, .. } => Self::for_plan(parent),
            PlanNode::Union(_) | PlanNode::Recurse { .. } => Self::RuntimeOnly,
        }
    }
}

/// SQL dialect to target during compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDialect {
    /// SQLite: `json_extract`, `json_each`, positional `?1`/`?2` params.
    Sqlite,
    /// PostgreSQL: JSONB operators (`->>`/ `#>>`), `jsonb_array_elements`, `$1`/`$2` params.
    Postgres,
}

/// Backend a ViewDefinition is being compiled for. Drives target-specific
/// lowering decisions in [`build_plan`] (e.g. whether trailing-`[N]` forEach
/// paths may use a correlated subquery) and selects the emitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileTarget {
    /// SQLite SQL emitter.
    Sqlite,
    /// PostgreSQL SQL emitter.
    Postgres,
    /// MongoDB aggregation-pipeline emitter.
    #[cfg(feature = "mongodb")]
    Mongo,
}

impl CompileTarget {
    /// Whether the target can index a flattened collection via a correlated
    /// subquery in `FROM`. SQL backends can (`ScalarFromChain`); the MongoDB
    /// emitter instead carries `flat_index` on the unnest and lowers it to
    /// `$arrayElemAt`, so `build_plan` must NOT produce `ScalarFromChain` nodes
    /// for it.
    pub(super) fn supports_correlated_from_subqueries(self) -> bool {
        match self {
            CompileTarget::Sqlite | CompileTarget::Postgres => true,
            #[cfg(feature = "mongodb")]
            CompileTarget::Mongo => false,
        }
    }
}

/// Output of a successful ViewDefinition compilation.
#[derive(Debug, Clone)]
pub struct CompiledQuery {
    /// Parameterised SQL.
    ///
    /// - SQLite: `?1 = tenant_id`, `?2 = resource_type`, `?3..N = constants`
    /// - PostgreSQL: `$1 = tenant_id`, `$2 = resource_type`, `$3..N = constants`
    pub sql: String,
    /// Column names in the order they appear in the SELECT list.
    pub columns: Vec<String>,
    /// How each column's text value is turned into JSON by the runners,
    /// parallel to `columns`.
    pub column_decodes: Vec<super::decode::ColumnDecode>,
    /// Resolved `ViewDefinition.constant[]` values, in allocation order.
    /// Bound by the runners as `$3..` / `?3..` after `tenant_id` and
    /// `resource_type`.
    pub constants: Vec<super::ir::LitValue>,
    /// Whether the emitted SQL reads `resources.data` at all.
    pub reads_resource_data: bool,
}

/// Compiled SQL-on-FHIR view, in the form the target backend executes:
/// parameterised SQL, or a MongoDB aggregation pipeline.
#[derive(Debug, Clone)]
pub enum CompiledView {
    /// SQL text + bind constants for the SQLite / PostgreSQL runners.
    Sql(CompiledQuery),
    /// Aggregation pipeline for the MongoDB runner.
    #[cfg(feature = "mongodb")]
    Mongo(CompiledPipeline),
}

/// Output of compiling a ViewDefinition to a MongoDB aggregation pipeline.
#[cfg(feature = "mongodb")]
#[derive(Debug, Clone)]
pub struct CompiledPipeline {
    /// Aggregation stages, ready to pass to `Collection::aggregate`. The leading
    /// `$match` already constrains `tenant_id`/`resource_type`/`is_deleted`.
    pub pipeline: Vec<mongodb::bson::Document>,
    /// Column names in `select` order (the keys of the final `$project`).
    pub columns: Vec<String>,
    /// Resolved `ViewDefinition.constant[]` values, in allocation order.
    ///
    /// MongoDB has no out-of-band bind parameters, so the emitter inlines these
    /// as BSON literals; they are surfaced here for parity/diagnostics only.
    pub constants: Vec<super::ir::LitValue>,
}

/// Picks the dialect implementation for a given [`SqlDialect`].
pub(super) fn dialect_for(d: SqlDialect) -> Box<dyn Dialect> {
    match d {
        SqlDialect::Sqlite => Box::new(SqliteDialect),
        SqlDialect::Postgres => Box::new(PgDialect),
    }
}

/// Compiles a raw ViewDefinition JSON value into a [`CompiledQuery`] for SQLite.
///
/// Shorthand for `compile_view_definition_dialect(view_json, SqlDialect::Sqlite,
/// FhirVersion::default_enabled())`.
pub fn compile_view_definition(view_json: &Value) -> Result<CompiledQuery, SofError> {
    compile_view_definition_dialect(
        view_json,
        SqlDialect::Sqlite,
        FhirVersion::default_enabled(),
    )
}

/// Compiles a raw ViewDefinition JSON value into a [`CompiledQuery`] for the given dialect.
///
/// `fhir_version` controls which generated `get_field_type` lookup table the
/// compile-time cardinality validator consults. Pass the configured server
/// default when calling from a runner.
///
/// # Errors
///
/// Returns [`SofError::Uncompilable`] for any unsupported construct.
/// Returns [`SofError::InvalidViewDefinition`] if required fields are missing.
pub fn compile_view_definition_dialect(
    view_json: &Value,
    dialect: SqlDialect,
    fhir_version: FhirVersion,
) -> Result<CompiledQuery, SofError> {
    compile_view_definition_with_limit_strategy(view_json, dialect, fhir_version)
        .map(|(query, _)| query)
}

/// Compile once and retain the IR's row shape for the final output cap.
/// Scalar expressions keep their intrinsic LIMIT 1 inside projections;
/// unnests inherit their parent's strategy, including a recursive parent.
pub(super) fn compile_view_definition_with_limit_strategy(
    view_json: &Value,
    dialect: SqlDialect,
    fhir_version: FhirVersion,
) -> Result<(CompiledQuery, OutputLimitStrategy), SofError> {
    let target = match dialect {
        SqlDialect::Sqlite => CompileTarget::Sqlite,
        SqlDialect::Postgres => CompileTarget::Postgres,
    };
    let dial = dialect_for(dialect);
    let (plan, constants) = build_plan(view_json, dial.as_ref(), target, fhir_version)?;
    let strategy = OutputLimitStrategy::for_plan(&plan);
    let emitted = emit_plan(&plan, dial.as_ref())?;
    Ok((
        CompiledQuery {
            sql: emitted.sql,
            columns: emitted.columns,
            column_decodes: emitted.column_decodes,
            constants,
            reads_resource_data: emitted.reads_resource_data,
        },
        strategy,
    ))
}

#[cfg(test)]
pub(super) fn compile_view_definition_with_fusion(
    view_json: &Value,
    dialect: SqlDialect,
    fhir_version: FhirVersion,
    version_pinned: bool,
    scalar_foreach_fusion: bool,
) -> Result<CompiledQuery, SofError> {
    let target = match dialect {
        SqlDialect::Sqlite => CompileTarget::Sqlite,
        SqlDialect::Postgres => CompileTarget::Postgres,
    };
    let dial = dialect_for(dialect);
    let (plan, constants) = build_plan_with_options(
        view_json,
        dial.as_ref(),
        target,
        fhir_version,
        PlanOptions {
            version_pinned,
            scalar_foreach_fusion,
        },
    )?;
    let emitted = emit_plan(&plan, dial.as_ref())?;
    Ok(CompiledQuery {
        sql: emitted.sql,
        columns: emitted.columns,
        column_decodes: emitted.column_decodes,
        constants,
        reads_resource_data: emitted.reads_resource_data,
    })
}

/// Compiles a ViewDefinition for an arbitrary [`CompileTarget`], returning the
/// target-appropriate [`CompiledView`]. Single funnel through [`build_plan`]
/// so every target shares the JSON→IR lowering.
#[cfg(feature = "mongodb")]
fn compile_view_target(
    view_json: &Value,
    target: CompileTarget,
    fhir_version: FhirVersion,
) -> Result<CompiledView, SofError> {
    match target {
        CompileTarget::Sqlite | CompileTarget::Postgres => {
            let dialect = if target == CompileTarget::Postgres {
                SqlDialect::Postgres
            } else {
                SqlDialect::Sqlite
            };
            compile_view_definition_with_limit_strategy(view_json, dialect, fhir_version)
                .map(|(query, _)| CompiledView::Sql(query))
        }
        #[cfg(feature = "mongodb")]
        CompileTarget::Mongo => {
            // The dialect is unused on the Mongo path (build_plan only consults
            // it inside the correlated-subquery lowering, which Mongo skips), so
            // a SQLite dialect serves purely as a never-called placeholder.
            let dial = dialect_for(SqlDialect::Sqlite);
            let (plan, constants) = build_plan(view_json, dial.as_ref(), target, fhir_version)?;
            let emitted = super::emit_mongo::emit_mongo(&plan, &constants)?;
            Ok(CompiledView::Mongo(CompiledPipeline {
                pipeline: emitted.pipeline,
                columns: emitted.columns,
                constants,
            }))
        }
    }
}

/// Compiles a raw ViewDefinition JSON value into a MongoDB aggregation pipeline.
///
/// # Errors
///
/// Returns [`SofError::Uncompilable`] for constructs the Mongo emitter does not
/// yet support (e.g. `lowBoundary`/`highBoundary`, `repeat:`, collections).
#[cfg(feature = "mongodb")]
pub fn compile_view_definition_mongo(
    view_json: &Value,
    fhir_version: FhirVersion,
) -> Result<CompiledPipeline, SofError> {
    match compile_view_target(view_json, CompileTarget::Mongo, fhir_version)? {
        CompiledView::Mongo(p) => Ok(p),
        CompiledView::Sql(_) => unreachable!("Mongo target never compiles to SQL"),
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sof::decode::ColumnDecode;
    use serde_json::json;

    fn compile(view: serde_json::Value) -> Result<CompiledQuery, SofError> {
        compile_view_definition(&view)
    }

    #[test]
    fn test_output_limit_strategy_follows_row_producing_ir() {
        let cases = [
            (
                json!({"resource":"Observation","where":[{"path":"status = 'final'"}],
                "select":[{"column":[{"name":"id","path":"id"}]}]}),
                OutputLimitStrategy::Direct,
            ),
            (
                json!({"resource":"Patient","select":[{"column":[
                {"name":"family","path":"name.first().family"},
                {"name":"given","path":"name[0].given[0]"}]}]}),
                OutputLimitStrategy::Direct,
            ),
            (
                json!({"resource":"Patient","select":[{"forEach":"name.given[0]",
                "column":[{"name":"given","path":"$this"}]}]}),
                OutputLimitStrategy::Direct,
            ),
            (
                json!({"resource":"Patient","where":[{"path":"active"}],
                "select":[{"forEach":"name","column":[{"name":"family","path":"family"}]}]}),
                OutputLimitStrategy::Direct,
            ),
            (
                json!({"resource":"Patient","select":[{"forEachOrNull":"name",
                "column":[{"name":"family","path":"family"}]}]}),
                OutputLimitStrategy::Direct,
            ),
            (
                json!({"resource":"Patient","select":[{"unionAll":[
                {"column":[{"name":"id","path":"id"}]},
                {"column":[{"name":"id","path":"id"}]}]}]}),
                OutputLimitStrategy::RuntimeOnly,
            ),
            (
                json!({"resource":"Patient","select":[{"unionAll":[
                {"forEach":"name","column":[{"name":"family","path":"family"}]},
                {"forEach":"name","column":[{"name":"family","path":"family"}]}]}]}),
                OutputLimitStrategy::RuntimeOnly,
            ),
            (
                json!({"resource":"QuestionnaireResponse","select":[{"repeat":["item"],
                "column":[{"name":"link_id","path":"linkId"}]}]}),
                OutputLimitStrategy::RuntimeOnly,
            ),
            (
                json!({"resource":"QuestionnaireResponse","select":[{"repeat":["item","answer.item"],
                "column":[{"name":"link_id","path":"linkId"}]}]}),
                OutputLimitStrategy::RuntimeOnly,
            ),
        ];
        for dialect in [SqlDialect::Postgres, SqlDialect::Sqlite] {
            for (view, expected) in &cases {
                let (query, strategy) = compile_view_definition_with_limit_strategy(
                    view,
                    dialect,
                    FhirVersion::default_enabled(),
                )
                .unwrap_or_else(|error| panic!("{dialect:?} {view}: {error}"));
                assert_eq!(strategy, *expected, "{dialect:?} {view}");
                let public =
                    compile_view_definition_dialect(view, dialect, FhirVersion::default_enabled())
                        .unwrap();
                assert_eq!(public.sql, query.sql);
                assert_eq!(public.columns, query.columns);
                assert_eq!(public.constants.len(), query.constants.len());
            }
        }
    }

    #[test]
    fn test_indexed_lateral_under_project_and_filter_inherits_direct_limit() {
        use super::super::ir::{LitValue, SqlExpr};
        let scan = PlanNode::Scan {
            alias: "r".into(),
            resource_type: "Patient".into(),
            filter: Default::default(),
        };
        let plan = PlanNode::Project {
            columns: Vec::new(),
            parent: Box::new(PlanNode::Filter {
                predicate: SqlExpr::Lit(LitValue::Bool(true)),
                parent: Box::new(PlanNode::LateralUnnest {
                    parent: Box::new(scan),
                    source: SqlExpr::Lit(LitValue::Null),
                    out_alias: "fe".into(),
                    left_join: false,
                    on_filter: None,
                    flat_index: Some(0),
                    array_source: false,
                }),
            }),
        };
        assert_eq!(
            OutputLimitStrategy::for_plan(&plan),
            OutputLimitStrategy::Direct
        );
    }

    #[test]
    fn test_lateral_wrapping_recursion_keeps_runtime_only_limit() {
        use super::super::ir::{JsonPath, LitValue, PathStep, SqlExpr};
        let plan = PlanNode::LateralUnnest {
            parent: Box::new(PlanNode::Recurse {
                parent: Box::new(PlanNode::Scan {
                    alias: "r".into(),
                    resource_type: "QuestionnaireResponse".into(),
                    filter: Default::default(),
                }),
                seed_root: "r.data".to_string(),
                step_paths: vec![JsonPath(vec![PathStep::Field("item".into())])],
                out_alias: "rec_0".into(),
            }),
            source: SqlExpr::Lit(LitValue::Null),
            out_alias: "fe".into(),
            left_join: false,
            on_filter: None,
            flat_index: None,
            array_source: false,
        };
        assert_eq!(
            OutputLimitStrategy::for_plan(&plan),
            OutputLimitStrategy::RuntimeOnly
        );
    }

    #[test]
    fn test_indexed_foreach_scalar_from_chain_keeps_direct_limit() {
        let view = json!({"resource":"Patient", "constant":[{"name":"g","valueString":"male"}],
            "where":[{"path":"gender = %g"}],
            "select":[{"forEach":"name.given[0]", "column":[{"name":"given","path":"$this"}]}]});
        let dialect = PgDialect;
        let (plan, _) = build_plan(
            &view,
            &dialect,
            CompileTarget::Postgres,
            FhirVersion::default_enabled(),
        )
        .unwrap();
        let PlanNode::Project { columns, .. } = &plan else {
            panic!("expected projection")
        };
        assert!(columns.iter().any(|column| matches!(
            column.expr,
            super::super::ir::SqlExpr::ScalarFromChain { .. }
        )));
        assert_eq!(
            OutputLimitStrategy::for_plan(&plan),
            OutputLimitStrategy::Direct
        );
        let (query, strategy) = compile_view_definition_with_limit_strategy(
            &view,
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
        )
        .unwrap();
        assert_eq!(strategy, OutputLimitStrategy::Direct);
        assert!(query.sql.contains("LIMIT 1 OFFSET 0"));
        assert!(
            matches!(&query.constants[..], [super::super::ir::LitValue::Str(value)] if value == "male")
        );
        let public = compile_view_definition_dialect(
            &view,
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
        )
        .unwrap();
        assert_eq!(public.sql, query.sql);
        assert_eq!(public.columns, query.columns);
        assert!(
            matches!(&public.constants[..], [super::super::ir::LitValue::Str(value)] if value == "male")
        );
    }

    // --- Happy path ---

    #[test]
    fn test_flat_single_column() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id", "type": "string"}]}]
        });
        let q = compile(view).unwrap();
        assert_eq!(q.columns, vec!["id"]);
        assert!(q.sql.contains("r.id AS \"id\""), "{}", q.sql);
        assert!(q.sql.contains("r.tenant_id = ?1"), "{}", q.sql);
        assert!(q.sql.contains("r.resource_type = ?2"), "{}", q.sql);
        assert!(q.sql.contains("r.is_deleted = 0"), "{}", q.sql);
    }

    #[test]
    fn test_flat_multiple_columns() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "column": [
                    {"path": "id", "name": "id"},
                    {"path": "gender", "name": "gender"},
                    {"path": "birthDate", "name": "dob"}
                ]
            }]
        });
        let q = compile(view).unwrap();
        assert_eq!(q.columns, vec!["id", "gender", "dob"]);
        assert!(q.sql.contains("r.id AS \"id\""), "{}", q.sql);
        assert!(
            q.sql
                .contains("json_extract(CAST(r.data AS TEXT), '$.gender') AS \"gender\""),
            "{}",
            q.sql
        );
        assert!(
            q.sql
                .contains("json_extract(CAST(r.data AS TEXT), '$.birthDate') AS \"dob\""),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_multiple_flat_select_clauses() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"column": [{"path": "gender", "name": "gender"}]}
            ]
        });
        let q = compile(view).unwrap();
        assert_eq!(q.columns, vec!["id", "gender"]);
    }

    #[test]
    fn test_for_each_produces_join() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "forEach": "name",
                "column": [
                    {"path": "family", "name": "family"},
                    {"path": "use", "name": "use"}
                ]
            }]
        });
        let q = compile(view).unwrap();
        assert_eq!(q.columns, vec!["family", "use"]);
        // `Patient.name` repeats, so it is iterated in place.
        assert!(
            q.sql
                .contains("JOIN json_each(CAST(r.data AS TEXT), '$.name') fe ON 1=1"),
            "{}",
            q.sql
        );
        assert!(
            q.sql
                .contains("json_extract(fe.value, '$.family') AS \"family\""),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_for_each_or_null_produces_left_join() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "forEachOrNull": "name",
                "column": [{"path": "family", "name": "family"}]
            }]
        });
        let q = compile(view).unwrap();
        assert!(
            q.sql
                .contains("LEFT JOIN json_each(CAST(r.data AS TEXT), '$.name') fe ON 1=1"),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_mixed_root_and_foreach() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"forEach": "name", "column": [{"path": "family", "name": "family"}]}
            ]
        });
        let q = compile(view).unwrap();
        assert_eq!(q.columns, vec!["id", "family"]);
        assert!(q.sql.contains("r.id AS \"id\""), "{}", q.sql);
        assert!(
            q.sql
                .contains("json_extract(fe.value, '$.family') AS \"family\""),
            "{}",
            q.sql
        );
        // `Patient.name` repeats, so it is iterated in place.
        assert!(
            q.sql
                .contains("JOIN json_each(CAST(r.data AS TEXT), '$.name') fe ON 1=1"),
            "{}",
            q.sql
        );
    }

    // --- unionAll (G8: now compiles to SQL UNION ALL) ---

    #[test]
    fn test_union_all_compiles_to_sql_union_all() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"unionAll": [
                {"column": [{"path": "id", "name": "id"}]},
                {"column": [{"path": "id", "name": "id"}]}
            ]}]
        });
        let q = compile(view).unwrap();
        assert!(
            q.sql.contains("UNION ALL"),
            "expected UNION ALL in compiled SQL: {}",
            q.sql
        );
    }

    #[test]
    fn test_accepts_literal_string_path() {
        // A column whose path is a bare string literal compiles to a constant
        // projection — `'hello'` is a valid FHIRPath expression even if
        // unusual as a column.path.
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "'hello'", "name": "x"}]}]
        });
        let q = compile(view).unwrap();
        assert!(q.sql.contains("'hello' AS \"x\""), "{}", q.sql);
    }

    #[test]
    fn test_accepts_exists_function_call_path() {
        // `name.exists()` in a column path lowers to an existence predicate.
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "name.exists()", "name": "has_name"}]}]
        });
        let q = compile(view).unwrap();
        assert!(q.sql.contains("IS NOT NULL"), "{}", q.sql);
        assert!(q.sql.contains("AS \"has_name\""), "{}", q.sql);
    }

    #[test]
    fn test_sibling_foreach_emits_cross_join() {
        // Sibling forEach clauses produce a cartesian product via two
        // sequential lateral unnests off `r.data` — one per clause.
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {"forEach": "name", "column": [{"path": "family", "name": "family"}]},
                {"forEach": "address", "column": [{"path": "city", "name": "city"}]}
            ]
        });
        let q = compile(view).unwrap();
        assert_eq!(q.columns, vec!["family", "city"]);
        // First unnest keeps the `fe` alias (legacy), second uses `fe2`.
        assert!(
            q.sql
                .contains("JOIN json_each(CAST(r.data AS TEXT), '$.name') fe ON"),
            "{}",
            q.sql
        );
        assert!(
            q.sql
                .contains("JOIN json_each(CAST(r.data AS TEXT), '$.address') fe2 ON"),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_accepts_bare_boolean_where() {
        // Top-level `where: [{path: "active"}]` lowers to a boolean coercion
        // around the bare field — FHIRPath's three-valued logic boundary is
        // applied as `IS TRUE` so empty/NULL filter the row out.
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "where": [{"path": "active"}],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let q = compile(view).unwrap();
        // SQLite truthy boundary doesn't use `IS TRUE` (which is strict-typed
        // in some dialects) — it checks NOT IN (0, 'false'), which is NULL
        // (filtered out) for a missing value.
        assert!(q.sql.contains("NOT IN (0, 'false')"), "{}", q.sql);
        assert!(
            q.sql
                .contains("json_extract(CAST(r.data AS TEXT), '$.active')"),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_rejects_missing_resource() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let err = compile(view).unwrap_err();
        assert!(matches!(err, SofError::InvalidViewDefinition(_)), "{err:?}");
    }

    // -----------------------------------------------------------------------
    // PostgreSQL dialect golden tests
    // -----------------------------------------------------------------------

    /// A FHIRPath boolean path used as an `iif` criterion or under `not()`
    /// projects as PostgreSQL text, which PG refuses as a condition; it must
    /// be cast to `boolean`. Conditions that are SQL booleans stay uncast.
    #[test]
    fn test_pg_casts_boolean_path_conditions() {
        for (path, pg) in [
            (
                "iif(active, 'Y', 'N')",
                "CASE WHEN (r.data->>'active')::boolean THEN",
            ),
            ("active.not()", "NOT ((r.data->>'active')::boolean)"),
            (
                "iif(extension('http://x/e').valueBoolean, 'Y', 'N')",
                "LIMIT 1))::boolean THEN",
            ),
            (
                "iif(active = true, 'Y', 'N')",
                "CASE WHEN (r.data->>'active' = 'true') THEN",
            ),
            (
                "iif(name.exists(), 'Y', 'N')",
                "CASE WHEN (r.data->>'name') IS NOT NULL THEN",
            ),
        ] {
            let q = compile_pg(column_view(path)).unwrap();
            assert!(q.sql.contains(pg), "{path}: {}", q.sql);
            let q = compile(column_view(path)).unwrap();
            assert!(!q.sql.contains("::boolean"), "sqlite {path}: {}", q.sql);
        }
    }

    fn compile_pg(view: serde_json::Value) -> Result<CompiledQuery, SofError> {
        compile_view_definition_dialect(&view, SqlDialect::Postgres, FhirVersion::default())
    }

    fn compile_pg_fused(view: serde_json::Value) -> Result<CompiledQuery, SofError> {
        compile_view_definition_with_fusion(
            &view,
            SqlDialect::Postgres,
            FhirVersion::default(),
            false,
            true,
        )
    }

    #[test]
    fn test_pg_flat_single_column() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id", "type": "string"}]}]
        });
        let q = compile_pg(view).unwrap();
        assert_eq!(q.columns, vec!["id"]);
        assert!(q.sql.contains("r.id AS \"id\""), "{}", q.sql);
        // Single-read / id-only flat view scans `resources r` directly (no detoast copy).
        assert!(q.sql.contains("r.tenant_id = $1"), "{}", q.sql);
        assert!(q.sql.contains("r.resource_type = $2"), "{}", q.sql);
        assert!(q.sql.contains("r.is_deleted = false"), "{}", q.sql);
    }

    #[test]
    fn test_pg_flat_dotted_path() {
        // `Observation.subject` is a schema-known 0..1 singleton: single
        // traversal, no array-first `coalesce`, and single-read flat view
        // skips the lateral detoast copy.
        let singleton = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [{"path": "subject.reference", "name": "subject_ref"}]}]
        });
        let q = compile_pg(singleton).unwrap();
        assert!(
            q.sql
                .contains("r.data#>>'{subject,reference}' AS \"subject_ref\""),
            "{}",
            q.sql
        );
        assert!(!q.sql.contains("coalesce("), "{}", q.sql);
        assert!(!q.sql.contains("LATERAL"), "{}", q.sql);

        // `Patient.name` is repeating (0..*): keeps `coalesce(<array-first>, <plain>)`.
        let repeating = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "name.family", "name": "family"}]}]
        });
        let q = compile_pg(repeating).unwrap();
        assert!(
            q.sql.contains("coalesce(r.data#>>'{name,0,family}'"),
            "{}",
            q.sql
        );
        assert!(q.sql.contains("r.data#>>'{name,family}'"), "{}", q.sql);
    }

    /// The containment test over `value` for `patterns`, as the emitter
    /// writes it: one `@>` per storage shape.
    fn pg_contains(value: &str, patterns: &[String]) -> String {
        let tests: Vec<String> = patterns
            .iter()
            .map(|p| format!("({value}) @> '{p}'::jsonb"))
            .collect();
        format!("COALESCE({}, false)", tests.join(" OR "))
    }

    #[test]
    fn test_pg_where_exists_lowers_to_jsonb_containment_when_schema_proves_array() {
        // Nested array-of-array (ServiceRequest.category[].coding[]). Every
        // step is covered as an array and as a single value, the declared
        // shape first.
        let sr = json!({
            "resourceType": "ViewDefinition",
            "resource": "ServiceRequest",
            "status": "active",
            "where": [{
                "path": "category.where(coding.where(system = 'http://snomed.info/sct' and code = 'procedure').exists()).exists()"
            }],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let leaf = r#"{"system":"http://snomed.info/sct","code":"procedure"}"#;
        let category_patterns = [
            format!(r#"[{{"coding":[{leaf}]}}]"#),
            format!(r#"{{"coding":[{leaf}]}}"#),
            format!(r#"[{{"coding":{leaf}}}]"#),
            format!(r#"{{"coding":{leaf}}}"#),
        ];
        let q = compile_pg(sr.clone()).unwrap();
        assert!(
            q.sql
                .contains(&pg_contains("r.data->'category'", &category_patterns)),
            "{}",
            q.sql
        );
        assert!(!q.sql.contains("EXISTS"), "{}", q.sql);
        assert!(!q.sql.contains("@?"), "{}", q.sql);
        // SQLite keeps EXISTS.
        let sq = compile(sr).unwrap();
        assert!(sq.sql.contains("EXISTS"), "{}", sq.sql);

        // Non-array intermediate -> array leaf (Observation.code.coding[]):
        let obs = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{
                "path": "code.coding.where(system = 'http://loinc.org' and code = '2947-0').empty()"
            }],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let leaf = r#"{"system":"http://loinc.org","code":"2947-0"}"#;
        let q = compile_pg(obs).unwrap();
        let expected = format!(
            "NOT ({})",
            pg_contains(
                "r.data->'code'",
                &[
                    format!(r#"{{"coding":[{leaf}]}}"#),
                    format!(r#"[{{"coding":[{leaf}]}}]"#),
                    format!(r#"{{"coding":{leaf}}}"#),
                    format!(r#"[{{"coding":{leaf}}}]"#),
                ]
            )
        );
        assert!(q.sql.contains(&expected), "{}", q.sql);

        // Multi-step array-of-array (ServiceRequest.category.coding.where(...)):
        // the same shapes as the nested form above.
        let sr_flat = json!({
            "resourceType": "ViewDefinition",
            "resource": "ServiceRequest",
            "status": "active",
            "where": [{
                "path": "category.coding.where(system = 'http://snomed.info/sct' and code = 'procedure').exists()"
            }],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let q = compile_pg(sr_flat).unwrap();
        assert!(
            q.sql
                .contains(&pg_contains("r.data->'category'", &category_patterns)),
            "{}",
            q.sql
        );

        // Multi-step array -> singleton -> array (Observation.component.code.coding):
        let comp = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "component.code.coding.where(code = '8480-6').exists()"}],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let leaf = r#"{"code":"8480-6"}"#;
        let coding = [
            format!(r#"{{"coding":[{leaf}]}}"#),
            format!(r#"{{"coding":{leaf}}}"#),
        ];
        let mut component_patterns = Vec::new();
        for coding in &coding {
            for code in [
                format!(r#"{{"code":{coding}}}"#),
                format!(r#"{{"code":[{coding}]}}"#),
            ] {
                component_patterns.push(format!("[{code}]"));
                component_patterns.push(code);
            }
        }
        let q = compile_pg(comp).unwrap();
        assert!(
            q.sql
                .contains(&pg_contains("r.data->'component'", &component_patterns)),
            "{}",
            q.sql
        );

        // Non-conjunctive predicate (OR / !=) must keep EXISTS:
        let non_conj = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "where": [{"path": "contact.telecom.exists(system = 'phone' or value = '555')"}],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let q = compile_pg(non_conj).unwrap();
        assert!(q.sql.contains("EXISTS (SELECT 1"), "{}", q.sql);
        assert!(!q.sql.contains("@>"), "{}", q.sql);
    }

    /// A literal that is also the text of a JSON number or boolean matches a
    /// stored number or boolean under `->>`, which no `@>` pattern can
    /// express. The containment test then adds the `EXISTS` form for the rows
    /// that hold such a value.
    /// A guard is cast to `jsonb`, and PostgreSQL refuses a number it cannot
    /// hold. A number-like literal past the bound keeps the `EXISTS` form,
    /// which only compares text.
    #[test]
    fn test_pg_containment_is_not_used_for_number_literals_past_the_guard_bound() {
        let view = |code: &str| {
            json!({
                "resourceType": "ViewDefinition",
                "resource": "Observation",
                "status": "active",
                "where": [{"path": format!("code.coding.where(code = '{code}').exists()")}],
                "select": [{"column": [{"path": "id", "name": "id"}]}]
            })
        };
        let at_bound = "7".repeat(1_000);
        let q = compile_pg(view(&at_bound)).unwrap();
        assert!(
            q.sql.contains(&format!(
                r#"@> '{{"coding":[{{"code":{at_bound}}}]}}'::jsonb"#
            )),
            "{}",
            q.sql
        );
        for code in [
            "7".repeat(1_001),
            format!("-{}", "7".repeat(1_000)),
            format!("0.{}", "0".repeat(16_384)),
            "7".repeat(131_073),
        ] {
            let q = compile_pg(view(&code)).unwrap();
            assert!(!q.sql.contains("@>"), "{} digits", code.len());
            assert!(
                q.sql.contains("EXISTS (SELECT 1 FROM "),
                "{} digits",
                code.len()
            );
        }
        // A long literal no number prints like needs no guard and keeps the
        // containment form.
        let q = compile_pg(view(&format!("{}-4", "7".repeat(2_000)))).unwrap();
        assert!(q.sql.contains("@>") && !q.sql.contains("EXISTS (SELECT 1"));
    }

    #[test]
    fn test_pg_containment_keeps_exists_for_literals_that_read_as_json_numbers() {
        let view = |code: &str| {
            json!({
                "resourceType": "ViewDefinition",
                "resource": "Observation",
                "status": "active",
                "where": [{"path": format!("code.coding.where(code = '{code}').exists()")}],
                "select": [{"column": [{"path": "id", "name": "id"}]}]
            })
        };
        for code in ["38341003", "-1.50", "0", "true", "false"] {
            let q = compile_pg(view(code)).unwrap();
            let shapes = |leaf: &str| {
                pg_contains(
                    "r.data->'code'",
                    &[
                        format!(r#"{{"coding":[{leaf}]}}"#),
                        format!(r#"[{{"coding":[{leaf}]}}]"#),
                        format!(r#"{{"coding":{leaf}}}"#),
                        format!(r#"[{{"coding":{leaf}}}]"#),
                    ],
                )
            };
            // The string patterns, then the same shapes with the code as the
            // number or boolean itself (sorted as text) in front of `EXISTS`.
            let strings = shapes(&format!(r#"{{"code":"{code}"}}"#));
            let mut guards = [
                format!(r#"{{"coding":[{{"code":{code}}}]}}"#),
                format!(r#"[{{"coding":[{{"code":{code}}}]}}]"#),
                format!(r#"{{"coding":{{"code":{code}}}}}"#),
                format!(r#"[{{"coding":{{"code":{code}}}}}]"#),
            ];
            guards.sort();
            let guards = pg_contains("r.data->'code'", &guards);
            let expected = format!("({strings} OR ({guards} AND EXISTS (SELECT 1 FROM ");
            assert!(q.sql.contains(&expected), "{code}: {}", q.sql);
            assert!(
                q.sql.contains("WHERE (w0.value->>'code' = "),
                "{code}: {}",
                q.sql
            );
            assert!(!q.sql.contains("@?"), "{code}: {}", q.sql);
        }
        // Two such literals: each guard holds one of them as a number and
        // leaves the other out, because each may be stored either way.
        let q = compile_pg(json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "code.coding.where(system = '1' and code = '0').exists()"}],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        }))
        .unwrap();
        for guard in [r#"{"coding":[{"code":0}]}"#, r#"{"coding":[{"system":1}]}"#] {
            assert!(
                q.sql.contains(&format!("@> '{guard}'::jsonb")),
                "{guard}: {}",
                q.sql
            );
        }
        assert_eq!(q.sql.matches("@>").count(), 12, "{}", q.sql);
        // A literal no number prints like stays in the guard of the other.
        let q = compile_pg(json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path":
                "code.coding.where(system = 'http://snomed.info/sct' and code = '38341003').exists()"}],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        }))
        .unwrap();
        assert!(
            q.sql.contains(
                r#"@> '{"coding":[{"system":"http://snomed.info/sct","code":38341003}]}'::jsonb"#
            ),
            "{}",
            q.sql
        );
        assert_eq!(q.sql.matches("@>").count(), 8, "{}", q.sql);
        // No JSON number prints like these, so the patterns alone are exact.
        for code in ["007", "1e3", "1.", ".5", "+1", "8462-4", "NaN", "null"] {
            let q = compile_pg(view(code)).unwrap();
            assert!(q.sql.contains("@>"), "{code}: {}", q.sql);
            assert!(!q.sql.contains("@?"), "{code}: {}", q.sql);
            assert!(!q.sql.contains("EXISTS"), "{code}: {}", q.sql);
        }
        // `->>` prints a stored object or array as JSON text: no pattern.
        for code in ["{}", "[1]"] {
            let q = compile_pg(view(code)).unwrap();
            assert!(!q.sql.contains("@>"), "{code}: {}", q.sql);
            assert!(q.sql.contains("EXISTS (SELECT 1"), "{code}: {}", q.sql);
        }
    }

    /// Past sixteen storage shapes the `EXISTS` form is kept.
    #[test]
    fn test_pg_containment_is_not_used_past_the_shape_limit() {
        let view = |path: &str| {
            json!({
                "resourceType": "ViewDefinition",
                "resource": "Patient",
                "status": "active",
                "where": [{"path": path}],
                "select": [{"column": [{"path": "id", "name": "id"}]}]
            })
        };
        // Three steps: eight shapes.
        let q = compile_pg(view(
            "contact.relationship.coding.where(code = 'x').exists()",
        ))
        .unwrap();
        assert_eq!(q.sql.matches("@>").count(), 8, "{}", q.sql);
        assert!(!q.sql.contains("EXISTS"), "{}", q.sql);
        // Five steps would be thirty-two.
        let q = compile_pg(view(
            "contact.organization.identifier.type.coding.where(code = 'x').exists()",
        ))
        .unwrap();
        assert!(!q.sql.contains("@>"), "{}", q.sql);
        assert!(q.sql.contains("EXISTS (SELECT 1"), "{}", q.sql);
    }

    #[test]
    fn test_pg_foreach_produces_lateral_join() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "forEach": "name",
                "column": [
                    {"path": "family", "name": "family"},
                    {"path": "use", "name": "use_code"}
                ]
            }]
        });
        let q = compile_pg(view).unwrap();
        assert_eq!(q.columns, vec!["family", "use_code"]);
        assert!(
            q.sql
                .contains("JOIN LATERAL jsonb_array_elements((CASE WHEN res.id IS NOT DISTINCT FROM res.id AND jsonb_typeof(r.data->'name') = 'array' THEN r.data->'name' WHEN jsonb_typeof(r.data->'name') IS NOT NULL THEN jsonb_build_array(r.data->'name') ELSE '[]'::jsonb END)) WITH ORDINALITY AS fe(value, ordinality) ON TRUE"),
            "{}",
            q.sql
        );
        assert!(
            q.sql.contains("fe.value->>'family' AS \"family\""),
            "{}",
            q.sql
        );
        assert!(
            q.sql.contains("fe.value->>'use' AS \"use_code\""),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_pg_foreach_or_null_produces_left_lateral_join() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "forEachOrNull": "name",
                "column": [{"path": "family", "name": "family"}]
            }]
        });
        let q = compile_pg(view).unwrap();
        assert!(
            q.sql.contains(
                "LEFT JOIN LATERAL jsonb_array_elements((CASE WHEN res.id IS NOT DISTINCT FROM res.id AND jsonb_typeof(r.data->'name') = 'array' THEN r.data->'name' WHEN jsonb_typeof(r.data->'name') IS NOT NULL THEN jsonb_build_array(r.data->'name') ELSE '[]'::jsonb END)) WITH ORDINALITY AS fe(value, ordinality) ON TRUE"
            ),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_pg_mixed_root_and_foreach() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"forEach": "name", "column": [{"path": "family", "name": "family"}]}
            ]
        });
        let q = compile_pg(view).unwrap();
        assert_eq!(q.columns, vec!["id", "family"]);
        assert!(q.sql.contains("res.id AS \"id\""), "{}", q.sql);
        assert!(
            q.sql.contains("fe.value->>'family' AS \"family\""),
            "{}",
            q.sql
        );
        assert!(
            q.sql
                .contains("JOIN LATERAL jsonb_array_elements((CASE WHEN res.id IS NOT DISTINCT FROM res.id AND jsonb_typeof(r.data->'name') = 'array' THEN r.data->'name' WHEN jsonb_typeof(r.data->'name') IS NOT NULL THEN jsonb_build_array(r.data->'name') ELSE '[]'::jsonb END)) WITH ORDINALITY AS fe(value, ordinality) ON TRUE"),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_repeat_unionall_sql() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "QuestionnaireResponse",
            "select": [
                {"column": [{"name": "id", "path": "id"}]},
                {"unionAll": [
                    {"repeat": ["item"], "column": [
                        {"name": "type", "path": "'item'"},
                        {"name": "linkId", "path": "linkId"}
                    ]},
                    {"repeat": ["item", "answer.item"], "column": [
                        {"name": "type", "path": "'answer-item'"},
                        {"name": "linkId", "path": "linkId"}
                    ]}
                ]}
            ]
        });
        let q = compile(view).unwrap();
        eprintln!("REPEAT-UNION SQL:\n{}", q.sql);
    }

    #[test]
    fn test_union_nested_sql() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [{
                "column": [{"name": "id", "path": "id"}],
                "unionAll": [
                    {"forEach": "telecom[0]", "column": [{"name": "tel", "path": "value"}]},
                    {"unionAll": [
                        {"forEach": "telecom[0]", "column": [{"name": "tel", "path": "value"}]},
                        {"forEach": "contact.telecom[0]", "column": [{"name": "tel", "path": "value"}]}
                    ]}
                ]
            }]
        });
        let q = compile(view).unwrap();
        eprintln!("UNION NESTED SQL:\n{}", q.sql);
    }

    #[test]
    fn test_foreach_with_union_all_sql() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"forEach": "contact", "unionAll": [
                    {"column": [{"path": "name.family", "name": "name", "type": "string"}]},
                    {"forEach": "name.given", "column": [{"path": "$this", "name": "name", "type": "string"}]}
                ]}
            ]
        });
        let q = compile(view).unwrap();
        eprintln!("SQL:\n{}", q.sql);
    }

    #[test]
    fn test_collection_emits_full_query() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": "name.family", "name": "lf", "type": "string", "collection": true}
            ]}]
        });
        let q = compile(view).unwrap();
        eprintln!("FULL SQL:\n{}", q.sql);
    }

    #[test]
    fn test_collection_true_emits_json_agg() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": "name.family", "name": "lf", "type": "string", "collection": true}
            ]}]
        });
        let q = compile(view).unwrap();
        eprintln!("SQL:\n{}", q.sql);
        assert!(q.sql.contains("json_group_array"), "{}", q.sql);
    }

    #[test]
    fn test_two_segment_path_emits_coalesce() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": "name.family", "name": "family"}
            ]}]
        });
        let q = compile(view).unwrap();
        eprintln!("SQL:\n{}", q.sql);
        assert!(q.sql.contains("coalesce("), "{}", q.sql);
    }

    #[test]
    fn test_repeat_emits_recursive_cte() {
        // SoF `repeat:` directive lowers to a `WITH RECURSIVE … SELECT`
        // shape; the CTE projects (rid, node) and the outer SELECT joins
        // back to `resources r` to resolve sibling root columns.
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "QuestionnaireResponse",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"repeat": ["item"], "column": [
                    {"path": "linkId", "name": "linkId"},
                    {"path": "text", "name": "text"}
                ]}
            ]
        });
        let q = compile(view).unwrap();
        assert_eq!(q.columns, vec!["id", "linkId", "text"]);
        assert!(q.sql.contains("WITH RECURSIVE"), "{}", q.sql);
        assert!(q.sql.contains("UNION ALL"), "{}", q.sql);
    }

    /// A `Questionnaire` view whose select list is `select`.
    fn questionnaire_view(select: serde_json::Value) -> serde_json::Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Questionnaire",
            "status": "active",
            "select": select
        })
    }

    /// Compiles `view` for both SQL dialects and returns `(sqlite, postgres)`.
    fn compile_both(view: serde_json::Value) -> (CompiledQuery, CompiledQuery) {
        let sqlite = compile(view.clone()).expect("sqlite compiles");
        let postgres = compile_pg(view).expect("postgres compiles");
        (sqlite, postgres)
    }

    #[test]
    fn test_repeat_inside_foreach_compiles() {
        let view = questionnaire_view(json!([
            {"column": [{"path": "id", "name": "id"}]},
            {"forEach": "item", "select": [
                {"column": [{"path": "linkId", "name": "top"}]},
                {"repeat": ["item"], "column": [{"path": "linkId", "name": "child"}]}
            ]}
        ]));
        let (sqlite, postgres) = compile_both(view);
        for q in [&sqlite, &postgres] {
            assert_eq!(q.columns, vec!["id", "top", "child"]);
            assert!(q.sql.contains("WITH RECURSIVE"), "{}", q.sql);
        }
    }

    #[test]
    fn test_nested_and_sibling_repeats_compile() {
        let nested = questionnaire_view(json!([
            {"repeat": ["item"], "select": [
                {"column": [{"path": "linkId", "name": "parent"}]},
                {"repeat": ["item"], "column": [{"path": "linkId", "name": "child"}]}
            ]}
        ]));
        let siblings = questionnaire_view(json!([
            {"repeat": ["item"], "column": [{"path": "linkId", "name": "a"}]},
            {"repeat": ["item"], "column": [{"path": "linkId", "name": "b"}]}
        ]));
        for (what, view, columns) in [
            ("nested", nested, vec!["parent", "child"]),
            ("siblings", siblings, vec!["a", "b"]),
        ] {
            let (sqlite, postgres) = compile_both(view);
            for q in [&sqlite, &postgres] {
                assert_eq!(q.columns, columns, "{what}");
                assert!(q.sql.contains("WITH RECURSIVE"), "{what}: {}", q.sql);
                // One recursive CTE per `repeat`.
                assert!(q.sql.contains("rec_"), "{what}: {}", q.sql);
            }
        }
    }

    #[test]
    fn test_union_all_nested_in_select_becomes_root_union() {
        // `unionAll` inside a nested `select` of a `forEach` is distributed
        // to the root: one branch per alternative, joined by `UNION ALL`.
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"forEach": "contact", "select": [
                    {"unionAll": [
                        {"forEach": "telecom", "column": [{"path": "value", "name": "value"}]},
                        {"column": [{"path": "name.family", "name": "value"}]}
                    ]}
                ]}
            ]
        });
        let (sqlite, postgres) = compile_both(view);
        for q in [&sqlite, &postgres] {
            assert_eq!(q.columns, vec!["id", "value"]);
            assert!(q.sql.contains("UNION ALL"), "{}", q.sql);
        }
    }

    #[test]
    fn test_union_all_inside_repeat_keeps_the_descent() {
        // The recursion must survive in every branch (it used to be dropped,
        // yielding resource-level rows instead of one per visited node).
        let view = questionnaire_view(json!([
            {"repeat": ["item"], "unionAll": [
                {"column": [{"path": "'link'", "name": "kind"}, {"path": "linkId", "name": "value"}]},
                {"column": [{"path": "'text'", "name": "kind"}, {"path": "text", "name": "value"}]}
            ]}
        ]));
        let (sqlite, postgres) = compile_both(view);
        for q in [&sqlite, &postgres] {
            assert_eq!(q.columns, vec!["kind", "value"]);
            assert!(q.sql.contains("WITH RECURSIVE"), "{}", q.sql);
            assert!(q.sql.contains("UNION ALL"), "{}", q.sql);
        }
    }

    #[test]
    fn test_repeat_with_foreach_in_one_clause_is_still_rejected() {
        // The in-process lint rejects this combination too.
        let view = questionnaire_view(json!([
            {"forEach": "item", "repeat": ["item"], "column": [{"path": "linkId", "name": "l"}]}
        ]));
        assert!(compile(view).is_err());
    }

    #[test]
    fn test_indexed_foreach_combined_with_repeat_compiles() {
        // A trailing-`[N]` forEach next to / under a `repeat` lowers to a
        // filter the keyed-CTE emitter applies in the main query.
        let sibling = questionnaire_view(json!([
            {"forEach": "item[0]", "column": [{"path": "linkId", "name": "first"}]},
            {"repeat": ["item"], "column": [{"path": "linkId", "name": "l"}]}
        ]));
        let nested = questionnaire_view(json!([
            {"repeat": ["item"], "select": [
                {"forEach": "item[0]", "column": [{"path": "linkId", "name": "l"}]}
            ]}
        ]));
        for view in [sibling, nested] {
            let (sqlite, postgres) = compile_both(view);
            for q in [&sqlite, &postgres] {
                assert!(q.sql.contains("WITH RECURSIVE"), "{}", q.sql);
            }
        }
    }

    #[test]
    fn test_empty_for_each_or_null_keeps_the_null_row_below_a_repeat() {
        let view = questionnaire_view(json!([
            {"forEachOrNull": "item", "select": [
                {"column": [{"path": "linkId", "name": "top"}]},
                {"repeat": ["item"], "column": [{"path": "linkId", "name": "l"}]}
            ]}
        ]));
        let (sqlite, postgres) = compile_both(view);
        for q in [&sqlite, &postgres] {
            assert!(q.sql.contains("LEFT JOIN rec_1 ON"), "{}", q.sql);
            assert!(q.sql.contains("rec_1.rid IS NOT NULL OR"), "{}", q.sql);
        }
    }

    #[test]
    fn test_nested_select_under_indexed_foreach_compiles() {
        // A trailing-`[N]` forEach with a nested `select` unnests a one-element
        // array holding the N-th flattened element, so nested clauses iterate
        // relative to it.
        let view = questionnaire_view(json!([
            {"forEach": "item[0]", "select": [
                {"column": [{"path": "linkId", "name": "l"}]},
                {"forEach": "item", "column": [{"path": "linkId", "name": "c"}]}
            ]}
        ]));
        let (sqlite, postgres) = compile_both(view);
        assert!(sqlite.sql.contains("json_array("), "{}", sqlite.sql);
        assert!(sqlite.sql.contains("LIMIT 1 OFFSET 0"), "{}", sqlite.sql);
        assert!(
            postgres.sql.contains("jsonb_build_array("),
            "{}",
            postgres.sql
        );
        assert!(
            postgres.sql.contains("LIMIT 1 OFFSET 0"),
            "{}",
            postgres.sql
        );
    }

    #[test]
    fn test_pg_accepts_exists_function_call() {
        // PG version of test_accepts_exists_function_call_path — confirms
        // `.exists()` lowers to an `IS NOT NULL` predicate.
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "name.exists()", "name": "has_name"}]}]
        });
        let q = compile_pg(view).unwrap();
        assert!(q.sql.contains("IS NOT NULL"), "{}", q.sql);
        assert!(q.sql.contains("AS \"has_name\""), "{}", q.sql);
    }

    // -----------------------------------------------------------------------
    // Member-name validation: backtick-delimited identifiers may contain any
    // character, but only plain identifiers may reach the SQL text.
    // -----------------------------------------------------------------------

    /// A ViewDefinition whose single `select` clause is `clause` (a JSON
    /// object) over `Patient`, with top-level `where` predicates `wheres`.
    fn view_with(clause: serde_json::Value, wheres: &[&str]) -> serde_json::Value {
        let wheres: Vec<_> = wheres.iter().map(|p| json!({"path": p})).collect();
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "where": wheres,
            "select": [clause]
        })
    }

    fn column_view(path: &str) -> serde_json::Value {
        view_with(json!({"column": [{"path": path, "name": "c"}]}), &[])
    }

    /// Asserts the view is refused by both dialects with `Uncompilable` and a
    /// message that names the offending construct.
    fn assert_rejected(view: serde_json::Value, what: &str) {
        let results = [
            ("sqlite", compile(view.clone())),
            ("postgres", compile_pg(view)),
        ];
        for (dialect, result) in results {
            match result {
                Err(SofError::Uncompilable { reason }) => assert!(
                    reason.contains("not supported by the in-DB runner")
                        && reason.contains("plain identifiers"),
                    "{what} ({dialect}): unexpected reason: {reason}"
                ),
                Err(other) => panic!("{what} ({dialect}): wrong error: {other:?}"),
                Ok(q) => panic!("{what} ({dialect}): compiled to SQL: {}", q.sql),
            }
        }
    }

    /// Member names that are not plain identifiers; each is a valid
    /// backtick-delimited identifier for the FHIRPath parser.
    const HOSTILE_MEMBERS: &[&str] = &[
        "a'b",
        "x') OR 1=1 --",
        "a\"b",
        "a.b",
        "a b",
        "a,b",
        "a}b",
        "a[0]",
        "a\\\\b",
        "1a",
    ];

    #[test]
    fn test_non_plain_member_names_are_rejected_in_column_paths() {
        for m in HOSTILE_MEMBERS {
            assert_rejected(column_view(&format!("`{m}`")), &format!("root `{m}`"));
            assert_rejected(column_view(&format!("name.`{m}`")), &format!("name.`{m}`"));
            assert_rejected(
                column_view(&format!("name.family.`{m}`")),
                &format!("name.family.`{m}`"),
            );
            assert_rejected(
                column_view(&format!("name[0].`{m}`")),
                &format!("name[0].`{m}`"),
            );
            assert_rejected(
                column_view(&format!("name.first().`{m}`")),
                &format!("name.first().`{m}`"),
            );
        }
    }

    #[test]
    fn test_non_plain_member_names_are_rejected_in_where() {
        for m in HOSTILE_MEMBERS {
            assert_rejected(
                view_with(
                    json!({"column": [{"path": "id", "name": "c"}]}),
                    &[&format!("`{m}`.exists()")],
                ),
                &format!("where `{m}`.exists()"),
            );
            assert_rejected(
                view_with(
                    json!({"column": [{"path": "id", "name": "c"}]}),
                    &[&format!("name.where(`{m}` = 'x').exists()")],
                ),
                &format!("where name.where(`{m}` = 'x').exists()"),
            );
        }
    }

    #[test]
    fn test_non_plain_member_names_are_rejected_in_iteration_paths() {
        for m in HOSTILE_MEMBERS {
            for key in ["forEach", "forEachOrNull"] {
                for src in [format!("`{m}`"), format!("name.`{m}`")] {
                    assert_rejected(
                        view_with(
                            json!({key: src, "column": [{"path": "$this", "name": "c"}]}),
                            &[],
                        ),
                        &format!("{key} {src}"),
                    );
                }
            }
            assert_rejected(
                view_with(
                    json!({"repeat": [format!("`{m}`")], "column": [{"path": "id", "name": "c"}]}),
                    &[],
                ),
                &format!("repeat `{m}`"),
            );
        }
    }

    #[test]
    fn test_non_plain_member_names_are_rejected_in_chained_navigation() {
        for m in HOSTILE_MEMBERS {
            // `<base>.<field>.join()` lowers through its own path.
            assert_rejected(
                column_view(&format!("name.`{m}`.join(',')")),
                &format!("join over `{m}`"),
            );
            // `where(...)` / `extension(url)` followed by navigation.
            assert_rejected(
                column_view(&format!("name.where(use = 'official').`{m}`")),
                &format!("where().`{m}`"),
            );
            assert_rejected(
                column_view(&format!("extension('http://x').`{m}`")),
                &format!("extension().`{m}`"),
            );
        }
    }

    #[test]
    fn test_non_plain_type_names_are_rejected() {
        for m in HOSTILE_MEMBERS {
            assert_rejected(
                column_view(&format!("subject.getReferenceKey(`{m}`)")),
                &format!("getReferenceKey(`{m}`)"),
            );
            assert_rejected(
                column_view(&format!("value.ofType(`{m}`)")),
                &format!("ofType(`{m}`)"),
            );
        }
    }

    #[test]
    fn test_plain_backtick_identifiers_still_compile() {
        // Backticks are legitimate for plain names (e.g. keywords), and must
        // keep producing the same SQL as the bare identifier.
        let bare = compile(column_view("name.family")).unwrap();
        let ticked = compile(column_view("`name`.`family`")).unwrap();
        assert_eq!(bare.sql, ticked.sql);
        let bare = compile_pg(column_view("name.family")).unwrap();
        let ticked = compile_pg(column_view("`name`.`family`")).unwrap();
        assert_eq!(bare.sql, ticked.sql);
        // `_birthDate` (a primitive-extension sibling) is a plain identifier.
        let q = compile(column_view("_birthDate")).unwrap();
        assert!(q.sql.contains("'$._birthDate'"), "{}", q.sql);
    }

    // -----------------------------------------------------------------------
    // String literals are inlined through the dialect's string literal;
    // ViewDefinition constants stay bound parameters.
    // -----------------------------------------------------------------------

    use super::super::dialect::test_support::STRING_LITERAL_CASES;

    /// FHIRPath source for the string `value`: `\` and `'` are escaped with a
    /// backslash.
    fn fhirpath_string(value: &str) -> String {
        format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
    }

    fn where_view(path: &str) -> serde_json::Value {
        view_with(json!({"column": [{"path": "id", "name": "id"}]}), &[path])
    }

    #[test]
    fn test_where_string_literals_use_the_dialects_literal() {
        for (value, sqlite, pg) in STRING_LITERAL_CASES {
            let view = where_view(&format!("gender = {}", fhirpath_string(value)));
            let q = compile(view.clone()).unwrap();
            assert!(
                q.sql.contains(&format!("= {sqlite})")),
                "sqlite {value:?}: {}",
                q.sql
            );
            let q = compile_pg(view).unwrap();
            assert!(
                q.sql.contains(&format!("= {pg})")),
                "postgres {value:?}: {}",
                q.sql
            );
        }
    }

    #[test]
    fn test_plain_where_string_literal_sql_is_unchanged() {
        let view = where_view("gender = 'male'");
        let q = compile(view.clone()).unwrap();
        assert!(
            q.sql
                .contains("(json_extract(CAST(r.data AS TEXT), '$.gender') = 'male')"),
            "{}",
            q.sql
        );
        let q = compile_pg(view).unwrap();
        assert!(q.sql.contains("(r.data->>'gender' = 'male')"), "{}", q.sql);
    }

    #[test]
    fn test_other_string_literal_sites_use_the_dialects_literal() {
        for (value, sqlite, pg) in STRING_LITERAL_CASES {
            let lit = fhirpath_string(value);
            // `join(sep)` separator.
            let join = column_view(&format!("name.given.join({lit})"));
            // `extension(url)` predicate.
            let extension = column_view(&format!("extension({lit}).value.ofType(string)"));
            // `iif` branches.
            let iif = column_view(&format!("iif(active, {lit}, {lit})"));
            // A string inside a `where(...)` that stays EXISTS (`!=`).
            let nested_neq = where_view(&format!("name.where(use != {lit}).exists()"));
            for (label, view) in [
                ("join", join),
                ("extension", extension),
                ("iif", iif),
                ("where(!=)", nested_neq),
            ] {
                let q = compile(view.clone()).unwrap();
                assert!(
                    q.sql.contains(sqlite),
                    "sqlite {label} {value:?}: {}",
                    q.sql
                );
                let q = compile_pg(view).unwrap();
                assert!(q.sql.contains(pg), "postgres {label} {value:?}: {}", q.sql);
            }
            // Equality inside a schema-proven array `where(...)` lowers to
            // `@>` on PostgreSQL, with the serialized JSON pattern rendered
            // through the dialect's string literal.
            let nested_eq = where_view(&format!("name.where(use = {lit}).exists()"));
            let q = compile(nested_eq.clone()).unwrap();
            assert!(
                q.sql.contains(sqlite),
                "sqlite where(=) {value:?}: {}",
                q.sql
            );
            let q = compile_pg(nested_eq).unwrap();
            let expected_json = serde_json::json!([{"use": value}]).to_string();
            let expected_pg_lit = super::super::dialect::Dialect::string_literal(
                &super::super::dialect::PgDialect,
                &expected_json,
            );
            assert!(
                q.sql.contains(&format!("@> {expected_pg_lit}::jsonb")),
                "postgres where(=) {value:?}: {}",
                q.sql
            );
        }
    }

    #[test]
    fn test_string_constants_are_bound_not_inlined() {
        for (value, _, _) in STRING_LITERAL_CASES {
            let view = json!({
                "resourceType": "ViewDefinition",
                "resource": "Patient",
                "status": "active",
                "constant": [{"name": "g", "valueString": value}],
                "where": [{"path": "gender = %g"}],
                "select": [{"column": [{"path": "id", "name": "id"}]}]
            });
            for (label, q, placeholder) in [
                ("sqlite", compile(view.clone()).unwrap(), "?3"),
                ("postgres", compile_pg(view.clone()).unwrap(), "$3"),
            ] {
                assert!(
                    q.sql.contains(&format!("= {placeholder})")),
                    "{label} {value:?}: {}",
                    q.sql
                );
                // The value travels as a bound parameter, untouched...
                assert!(
                    matches!(&q.constants[..], [super::super::ir::LitValue::Str(v)] if v == value),
                    "{label} {value:?}: {:?}",
                    q.constants
                );
                // ...and never appears in the SQL text, quoted or not.
                if value.chars().any(char::is_alphabetic) {
                    for form in [value.to_string(), value.replace('\'', "''")] {
                        assert!(!q.sql.contains(&form), "{label} {value:?}: {}", q.sql);
                    }
                }
            }
        }
    }

    #[test]
    fn test_nul_in_a_string_literal_is_rejected() {
        // `\u0000` is a valid FHIRPath string escape; SQL text cannot carry it,
        // and dropping it would change the comparison.
        let view = where_view("gender = 'a\\u0000b'");
        for (label, result) in [
            ("sqlite", compile(view.clone())),
            ("postgres", compile_pg(view)),
        ] {
            match result {
                Err(SofError::Uncompilable { reason }) => {
                    assert!(reason.contains("NUL"), "{label}: {reason}")
                }
                other => panic!("{label}: expected Uncompilable, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_nul_in_a_computed_unnest_focus_is_rejected() {
        // The second where iterates a computed extension() result. Its
        // focus used to suppress the first where's literal-lowering error.
        for path in [
            "extension('a\\u0000b').where(true).exists()",
            "extension('a\0b').where(true).exists()",
        ] {
            let view = where_view(path);
            for (label, result) in [
                ("sqlite", compile(view.clone())),
                ("postgres", compile_pg(view)),
            ] {
                let Err(SofError::Uncompilable { reason }) = result else {
                    panic!("{label}: expected NUL source to be refused")
                };
                assert!(reason.contains("NUL"), "{label}: {reason}");
            }
        }
    }

    // --- Per-column decode modes (#1769) ---

    fn decodes(view: Value) -> Vec<ColumnDecode> {
        compile(view).unwrap().column_decodes
    }

    fn condition_view(columns: Value) -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Condition",
            "status": "active",
            "select": [{"column": columns}]
        })
    }

    #[test]
    fn test_declared_types_set_decode() {
        let d = decodes(condition_view(json!([
            {"name": "a", "path": "id", "type": "string"},
            {"name": "b", "path": "code.coding.first().code", "type": "code"},
            {"name": "c", "path": "active", "type": "boolean"},
            {"name": "d", "path": "id", "type": "integer"},
            {"name": "e", "path": "id", "type": "decimal"},
            {"name": "f", "path": "code", "type": "CodeableConcept"}
        ])));
        assert_eq!(
            d,
            vec![
                ColumnDecode::Text,
                ColumnDecode::Text,
                ColumnDecode::Boolean,
                ColumnDecode::Integer,
                ColumnDecode::Decimal,
                ColumnDecode::Json
            ]
        );
    }

    #[test]
    fn test_integer64_decodes_as_integer() {
        let d = decodes(condition_view(json!([
            {"name": "a", "path": "id", "type": "integer64"},
            {"name": "b", "path": "id", "type": "instant"},
            {"name": "c", "path": "id", "type": "base64Binary"}
        ])));
        assert_eq!(
            d,
            vec![
                ColumnDecode::Integer,
                ColumnDecode::Text,
                ColumnDecode::Text
            ]
        );
    }

    #[test]
    fn test_ansi_type_tag_is_validated_for_every_target() {
        let view = |value: &str, ty: &str| {
            json!({"resource": "Patient", "select": [{"column": [
                {"name": "c", "path": "id", "type": ty,
                 "tag": [{"name": "ansi/type", "value": value}]}
            ]}]})
        };
        // Accepted tag: compiles for SQL and Mongo.
        assert!(compile(view("VARCHAR", "integer")).is_ok());
        #[cfg(feature = "mongodb")]
        assert!(
            compile_view_definition_mongo(&view("VARCHAR", "integer"), FhirVersion::R4).is_ok()
        );
        // Unknown and incompatible tags are rejected on both targets.
        for bad in [view("NOPE", "string"), view("INT", "decimal")] {
            assert!(matches!(
                compile(bad.clone()),
                Err(SofError::InvalidViewDefinition(_))
            ));
            #[cfg(feature = "mongodb")]
            assert!(matches!(
                compile_view_definition_mongo(&bad, FhirVersion::R4),
                Err(SofError::InvalidViewDefinition(_))
            ));
        }
    }

    #[test]
    fn test_collection_column_is_json() {
        let d = decodes(condition_view(json!([
            {"name": "codes", "path": "code.coding.code", "type": "code", "collection": true}
        ])));
        assert_eq!(d, vec![ColumnDecode::Json]);
    }

    #[test]
    fn test_untyped_root_path_is_inferred_from_fhir_schema() {
        let d = decodes(condition_view(json!([
            {"name": "id", "path": "id"},
            {"name": "code", "path": "code.coding.first().code"},
            {"name": "system", "path": "code.coding.first().system"},
            {"name": "cc", "path": "code"}
        ])));
        assert_eq!(
            d,
            vec![
                ColumnDecode::Text,
                ColumnDecode::Text,
                ColumnDecode::Text,
                ColumnDecode::Json
            ]
        );
    }

    #[test]
    fn test_untyped_unresolved_projects_json_representation() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "forEach": "name",
                "column": [{"name": "family", "path": "family"}]
            }, {
                "column": [
                    {"name": "has_name", "path": "name.exists()"},
                    {"name": "nope", "path": "notAField"}
                ]
            }]
        });
        // `family` resolves through the forEach focus type; `exists()` is
        // boolean by construction; `notAField` can't be typed, so it is
        // projected as its JSON representation and parsed as JSON.
        let q = compile(view).unwrap();
        assert_eq!(
            q.column_decodes,
            vec![
                ColumnDecode::Text,
                ColumnDecode::Boolean,
                ColumnDecode::Json
            ]
        );
        assert!(
            q.sql.contains("(CAST(r.data AS TEXT) -> '$.notAField')"),
            "{}",
            q.sql
        );
    }

    #[test]
    fn test_union_merges_decodes_by_position() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"unionAll": [
                {"column": [
                    {"name": "a", "path": "id", "type": "string"},
                    {"name": "b", "path": "id", "type": "string"}
                ]},
                {"column": [
                    {"name": "a", "path": "id", "type": "string"},
                    {"name": "b", "path": "id", "type": "integer"}
                ]}
            ]}]
        });
        let q = compile(view).unwrap();
        // #1947: `b` differs between branches, so it is decoded as JSON and
        // only the `string` branch needs wrapping to quote its value; the
        // integer branch's text is already JSON.
        assert_eq!(
            q.column_decodes,
            vec![ColumnDecode::Text, ColumnDecode::Json]
        );
        assert_eq!(
            q.sql.matches("json_quote(CAST(\"b\" AS TEXT))").count(),
            1,
            "{}",
            q.sql
        );
        assert_eq!(q.sql.matches(") AS _union_").count(), 1, "{}", q.sql);
    }

    #[test]
    fn test_decode_parallels_columns_and_survives_trailing_index() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "forEach": "name[0]",
                "column": [{"name": "family", "path": "family", "type": "string"}]
            }]
        });
        let q = compile(view).unwrap();
        assert_eq!(q.columns.len(), q.column_decodes.len());
        assert_eq!(q.column_decodes, vec![ColumnDecode::Text]);
    }

    #[test]
    fn test_repeat_columns_keep_declared_decode() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "QuestionnaireResponse",
            "status": "active",
            "select": [{"repeat": ["item"], "column": [
                {"name": "linkId", "path": "linkId", "type": "string"},
                {"name": "other", "path": "linkId"}
            ]}]
        });
        // The repeat focus type is resolved, so the untyped column is inferred too.
        assert_eq!(decodes(view), vec![ColumnDecode::Text, ColumnDecode::Text]);
    }

    #[test]
    fn test_untyped_repeating_last_field_projects_json_representation() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"name": "given", "path": "name.given"},
                {"name": "first_given", "path": "name.given.first()"},
                {"name": "id", "path": "id"}
            ]}]
        });
        assert_eq!(
            decodes(view),
            vec![ColumnDecode::Json, ColumnDecode::Json, ColumnDecode::Text]
        );
    }

    #[test]
    fn test_foreach_foreach_or_null_and_repeat_on_root_id_compile() {
        for key in ["forEach", "forEachOrNull"] {
            let view = json!({
                "resourceType": "ViewDefinition",
                "resource": "Patient",
                "status": "active",
                "select": [{
                    key: "id",
                    "column": [{"name": "key", "path": "$this", "type": "id"}]
                }]
            });
            let pg = compile_pg(view.clone()).expect("PG must compile forEach/forEachOrNull on id");
            assert!(pg.sql.contains("r.data->'id'"), "{}", pg.sql);
            let sq = compile(view).expect("SQLite must compile forEach/forEachOrNull on id");
            assert!(sq.sql.contains("'$.id'"), "{}", sq.sql);
        }

        let repeat_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "repeat": ["id"],
                "column": [{"name": "key", "path": "$this", "type": "id"}]
            }]
        });
        compile_pg(repeat_view.clone()).expect("PG must compile repeat on id");
        compile(repeat_view).expect("SQLite must compile repeat on id");
    }

    #[test]
    fn test_pg_detoast_fence_accounts_for_root_id_where_exists_and_containment() {
        // `id.where($this = 'p1').exists()` falls back to `r.data->'id'` inside
        // CASE WHEN jsonb_typeof(...) (4 reads) + 1 read for `gender` -> MUST fence.
        let fenced = compile_pg(json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "where": [{"path": "id.where($this = 'p1').exists()"}],
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "gender", "path": "gender", "type": "code"}
            ]}]
        }))
        .unwrap();
        assert!(
            fenced.sql.contains("jsonb_extract_path(res.data"),
            "expected detoast fence for id.where(...) + gender:\n{}",
            fenced.sql
        );

        // `id` (native r.id = 0 r.data reads) + a containment WhereExists,
        // which tests one `@>` pattern per storage shape (4 r.data reads)
        // -> MUST fence, as the `EXISTS` form it replaces does.
        let containment = compile_pg(json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "code.coding.where(code = '5905-5').exists()"}],
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        }))
        .unwrap();
        assert!(
            containment.sql.contains("jsonb_extract_path(res.data"),
            "expected detoast fence for id + @> containment:\n{}",
            containment.sql
        );
        assert!(containment.sql.contains("@>"), "{}", containment.sql);
    }

    #[cfg(all(feature = "R4", feature = "R5"))]
    #[test]
    fn test_cross_version_cardinality_disagreement_stays_generic_until_version_pinned() {
        use super::super::compile_view::build_plan_with_version_pin;
        use super::super::dialect::PgDialect;
        use super::super::emit::emit_plan;

        // List.subject is 0..1 in R4 and 0..* in R5; Encounter.class is 1..1 in R4 and 0..* in R5.
        let list_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "List",
            "status": "active",
            "select": [{"column": [{"name": "subj", "path": "subject.reference", "type": "string"}]}]
        });
        let (unpinned_plan, _) = build_plan_with_version_pin(
            &list_view,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R4,
            false,
        )
        .unwrap();
        let unpinned_sql = emit_plan(&unpinned_plan, &PgDialect).unwrap().sql;
        assert!(
            unpinned_sql.contains("coalesce("),
            "unpinned R4+R5 List.subject must keep coalesce fallback:\n{unpinned_sql}"
        );

        let (pinned_plan, _) = build_plan_with_version_pin(
            &list_view,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R4,
            true,
        )
        .unwrap();
        let pinned_sql = emit_plan(&pinned_plan, &PgDialect).unwrap().sql;
        assert!(
            !pinned_sql.contains("coalesce("),
            "pinned R4 List.subject may use single traversal:\n{pinned_sql}"
        );

        // Reverse direction: R5 default scanning R4 rows for `List.subject.where(...).exists()`.
        let list_where = json!({
            "resourceType": "ViewDefinition",
            "resource": "List",
            "status": "active",
            "where": [{"path": "subject.where(reference = 'Patient/p1').exists()"}],
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let (unpinned_r5, _) = build_plan_with_version_pin(
            &list_where,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R5,
            false,
        )
        .unwrap();
        let unpinned_r5_sql = emit_plan(&unpinned_r5, &PgDialect).unwrap().sql;
        assert!(
            !unpinned_r5_sql.contains("@>"),
            "unpinned R4+R5 List.subject.where(...) must keep EXISTS:\n{unpinned_r5_sql}"
        );

        let (pinned_r5, _) = build_plan_with_version_pin(
            &list_where,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R5,
            true,
        )
        .unwrap();
        let pinned_r5_sql = emit_plan(&pinned_r5, &PgDialect).unwrap().sql;
        assert!(
            pinned_r5_sql.contains("@>"),
            "pinned R5 List.subject.where(...) may use @>:\n{pinned_r5_sql}"
        );

        // Encounter.class (1..1 in R4 vs 0..* in R5).
        let enc_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Encounter",
            "status": "active",
            "select": [{"column": [{"name": "cls", "path": "class.code", "type": "code"}]}]
        });
        let (unpinned_enc, _) = build_plan_with_version_pin(
            &enc_view,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R4,
            false,
        )
        .unwrap();
        assert!(
            emit_plan(&unpinned_enc, &PgDialect)
                .unwrap()
                .sql
                .contains("coalesce(")
        );

        // Fields with identical cardinality across R4 and R5 still take fast paths unpinned.
        let obs_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "code.coding.where(code = '5905-5').exists()"}],
            "select": [{"column": [{"name": "subj", "path": "subject.reference", "type": "string"}]}]
        });
        let (obs_plan, _) = build_plan_with_version_pin(
            &obs_view,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R4,
            false,
        )
        .unwrap();
        let obs_sql = emit_plan(&obs_plan, &PgDialect).unwrap().sql;
        assert!(!obs_sql.contains("coalesce("), "{obs_sql}");
        assert!(obs_sql.contains("@>"), "{obs_sql}");

        // Cross-version nested focus element type change:
        // Organization.contact is OrganizationContact (name: 0..1) in R4 vs
        // ExtendedContactDetail (name: 0..*) in R5. When unpinned, `name.family`
        // inside `forEach: contact` must keep the generic coalesce fallback.
        let org_contact_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Organization",
            "status": "active",
            "select": [{
                "forEach": "contact",
                "column": [{"name": "fam", "path": "name.family", "type": "string"}]
            }]
        });
        let (org_unpinned, _) = build_plan_with_version_pin(
            &org_contact_view,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R4,
            false,
        )
        .unwrap();
        let org_unpinned_sql = emit_plan(&org_unpinned, &PgDialect).unwrap().sql;
        assert!(
            org_unpinned_sql.contains("coalesce("),
            "unpinned R4+R5 Organization.contact.name.family must keep coalesce fallback:\n{org_unpinned_sql}"
        );
        let (org_pinned, _) = build_plan_with_version_pin(
            &org_contact_view,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R4,
            true,
        )
        .unwrap();
        let org_pinned_sql = emit_plan(&org_pinned, &PgDialect).unwrap().sql;
        assert!(
            !org_pinned_sql.contains("coalesce("),
            "pinned R4 Organization.contact.name.family may use single traversal:\n{org_pinned_sql}"
        );

        // Nested WhereExists across a version-ambiguous focus element type
        // (Organization.contact.where(name.where(family = 'Smith').exists()).exists())
        // must not emit `@>` when unpinned.
        let org_nested_where = json!({
            "resourceType": "ViewDefinition",
            "resource": "Organization",
            "status": "active",
            "where": [{"path": "contact.where(name.where(family = 'Smith').exists()).exists()"}],
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let (org_where_unpinned, _) = build_plan_with_version_pin(
            &org_nested_where,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R5,
            false,
        )
        .unwrap();
        let org_where_unpinned_sql = emit_plan(&org_where_unpinned, &PgDialect).unwrap().sql;
        assert!(
            !org_where_unpinned_sql.contains("@>"),
            "unpinned R4+R5 Organization.contact nested WhereExists must keep EXISTS:\n{org_where_unpinned_sql}"
        );
        let (org_where_pinned, _) = build_plan_with_version_pin(
            &org_nested_where,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::R5,
            true,
        )
        .unwrap();
        let org_where_pinned_sql = emit_plan(&org_where_pinned, &PgDialect).unwrap().sql;
        assert!(
            org_where_pinned_sql.contains("@>"),
            "pinned R5 Organization.contact nested WhereExists may use @>:\n{org_where_pinned_sql}"
        );

        // SQLite `forEach` `array_source` shortcut must also stay generic when
        // unpinned across versions that disagree on array cardinality
        // (List.subject is 0..1 in R4 vs 0..* in R5).
        use super::super::dialect::SqliteDialect;
        let list_foreach = json!({
            "resourceType": "ViewDefinition",
            "resource": "List",
            "status": "active",
            "select": [{
                "forEach": "subject",
                "column": [{"name": "ref", "path": "reference", "type": "string"}]
            }]
        });
        let (sqlite_unpinned, _) = build_plan_with_version_pin(
            &list_foreach,
            &SqliteDialect,
            CompileTarget::Sqlite,
            FhirVersion::R5,
            false,
        )
        .unwrap();
        let sqlite_unpinned_sql = emit_plan(&sqlite_unpinned, &SqliteDialect).unwrap().sql;
        assert!(
            sqlite_unpinned_sql.contains("json_type("),
            "unpinned R5+R4 SQLite List forEach:subject must keep json_type wrapper:\n{sqlite_unpinned_sql}"
        );
        let (sqlite_pinned, _) = build_plan_with_version_pin(
            &list_foreach,
            &SqliteDialect,
            CompileTarget::Sqlite,
            FhirVersion::R5,
            true,
        )
        .unwrap();
        let sqlite_pinned_sql = emit_plan(&sqlite_pinned, &SqliteDialect).unwrap().sql;
        assert!(
            !sqlite_pinned_sql.contains("json_type("),
            "pinned R5 SQLite List forEach:subject may skip json_type wrapper:\n{sqlite_pinned_sql}"
        );
    }

    #[test]
    fn test_pg_inner_foreach_prefilters_null_and_empty_array_only() {
        let inner = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{
                "forEach": "component",
                "column": [{"name": "txt", "path": "code.text", "type": "string"}]
            }]
        });
        let inner_sql = compile_pg(inner).unwrap().sql;
        assert!(
            inner_sql
                .contains("r.data->'component' IS NOT NULL AND r.data->'component' <> '[]'::jsonb"),
            "inner PG forEach must pre-filter NULL and empty array:\n{inner_sql}"
        );
        // Must NOT filter out JSON `null` (`<> 'null'::jsonb`) or non-arrays,
        // so behavior stays identical to `emit_pg_unnest_source_with_id_pin`.
        assert!(
            !inner_sql.contains("'null'::jsonb"),
            "inner PG forEach pre-filter must keep JSON null consistent with unnest wrapper:\n{inner_sql}"
        );

        let outer = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{
                "forEachOrNull": "component",
                "column": [{"name": "txt", "path": "code.text", "type": "string"}]
            }]
        });
        let outer_sql = compile_pg(outer).unwrap().sql;
        assert!(
            !outer_sql.contains("r.data->'component' IS NOT NULL"),
            "forEachOrNull must not pre-filter missing/empty rows:\n{outer_sql}"
        );
    }

    /// A view over `resource` whose select list is `select`.
    fn view_over(resource: &str, select: serde_json::Value) -> serde_json::Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": resource,
            "status": "active",
            "select": select
        })
    }

    /// How many `jsonb_array_elements` unnests the PostgreSQL SQL runs.
    fn pg_unnest_count(sql: &str) -> usize {
        sql.matches("jsonb_array_elements").count()
    }

    /// `Condition.code` is `0..1`, so on PostgreSQL `forEach: "code.coding"`
    /// collapses into one type-guarded `jsonb_array_elements` unnest (direct
    /// `#>` navigation when `code` is a JSON object, `jsonb_path_query_array`
    /// fallback when non-conformant data stores an array in `code`). SQLite
    /// keeps its base per-segment unnests unchanged.
    #[test]
    fn test_scalar_prefix_of_foreach_path_fuses_into_one_guarded_unnest() {
        let view = view_over(
            "Condition",
            json!([
                {"column": [
                    {"name": "id", "path": "id"},
                    {"name": "code_text", "path": "code.text"}
                ]},
                {"forEach": "code.coding", "column": [
                    {"name": "coding_system", "path": "system"},
                    {"name": "coding_code", "path": "code"},
                    {"name": "coding_display", "path": "display"}
                ]}
            ]),
        );
        let (sqlite, pg_default) = compile_both(view.clone());
        // With fusion off by default, PostgreSQL emits two separate lateral unnests.
        assert_eq!(pg_unnest_count(&pg_default.sql), 2, "{}", pg_default.sql);
        assert!(
            !pg_default.sql.contains("jsonb_path_query_array("),
            "default path must not fuse:\n{}",
            pg_default.sql
        );
        // Opting in fuses `code.coding` into one type-guarded unnest.
        let pg = compile_pg_fused(view).unwrap();
        assert_eq!(pg_unnest_count(&pg.sql), 1, "{}", pg.sql);
        assert!(
            pg.sql.contains("jsonb_typeof(r.data->'code') = 'object'"),
            "conformant object fast path:\n{}",
            pg.sql
        );
        assert!(pg.sql.contains("r.data#>'{code,coding}'"), "{}", pg.sql);
        assert!(
            pg.sql.contains("jsonb_typeof(r.data->'code') = 'array'"),
            "non-conformant array fallback guard:\n{}",
            pg.sql
        );
        assert!(
            pg.sql.contains("jsonb_path_query_array("),
            "non-conformant array fallback:\n{}",
            pg.sql
        );
        assert!(
            pg.sql.contains("exists(@.\"coding\")"),
            "strict fallback must guard missing keys with exists():\n{}",
            pg.sql
        );
        // SQLite keeps base per-segment unnests unchanged even when fusion is enabled.
        let sqlite_fused = compile_view_definition_with_fusion(
            &view_over(
                "Condition",
                json!([
                    {"column": [
                        {"name": "id", "path": "id"},
                        {"name": "code_text", "path": "code.text"}
                    ]},
                    {"forEach": "code.coding", "column": [
                        {"name": "coding_system", "path": "system"},
                        {"name": "coding_code", "path": "code"},
                        {"name": "coding_display", "path": "display"}
                    ]}
                ]),
            ),
            SqlDialect::Sqlite,
            FhirVersion::default(),
            false,
            true,
        )
        .unwrap();
        assert_eq!(sqlite_fused.sql, sqlite.sql);
        assert_eq!(sqlite.sql.matches("json_each").count(), 2, "{}", sqlite.sql);
    }

    #[test]
    fn test_scalar_prefix_of_several_steps_fuses_into_one_guarded_unnest() {
        // Cross-version-uniform 4-step path fuses in both single-version and
        // multi-version unpinned builds when opted in.
        let uniform_view = view_over(
            "Condition",
            json!([{
                "forEach": "subject.identifier.type.coding",
                "column": [{"name": "code", "path": "code"}]
            }]),
        );
        let uniform_pg = compile_pg_fused(uniform_view).unwrap();
        assert_eq!(pg_unnest_count(&uniform_pg.sql), 1, "{}", uniform_pg.sql);
        assert!(
            uniform_pg
                .sql
                .contains("r.data#>'{subject,identifier,type,coding}'"),
            "{}",
            uniform_pg.sql
        );
        assert!(
            uniform_pg
                .sql
                .contains("jsonb_typeof(r.data->'subject') = 'object'"),
            "{}",
            uniform_pg.sql
        );
        assert!(
            uniform_pg
                .sql
                .contains("jsonb_typeof(r.data#>'{subject,identifier}') = 'object'"),
            "{}",
            uniform_pg.sql
        );
        assert!(
            uniform_pg.sql.contains("jsonb_path_query_array("),
            "{}",
            uniform_pg.sql
        );

        // `Encounter.hospitalization` is absent in R5/R6: it fuses when the
        // scan is version-pinned to R4 (or in an R4-only build), and stays
        // unfused on an unpinned multi-version scan that includes R5/R6.
        let enc_view = view_over(
            "Encounter",
            json!([{
                "forEach": "hospitalization.dischargeDisposition.coding",
                "column": [{"name": "code", "path": "code"}]
            }]),
        );
        let pinned_sql = compile_view_definition_with_fusion(
            &enc_view,
            SqlDialect::Postgres,
            FhirVersion::R4,
            true,
            true,
        )
        .unwrap()
        .sql;
        assert_eq!(pg_unnest_count(&pinned_sql), 1, "{pinned_sql}");
        assert!(
            pinned_sql.contains("r.data#>'{hospitalization,dischargeDisposition,coding}'"),
            "{pinned_sql}"
        );
        assert!(
            pinned_sql.contains("jsonb_typeof(r.data->'hospitalization') = 'object'"),
            "{pinned_sql}"
        );
        assert!(
            pinned_sql.contains(
                "jsonb_typeof(r.data#>'{hospitalization,dischargeDisposition}') = 'object'"
            ),
            "{pinned_sql}"
        );
        assert!(
            pinned_sql.contains("jsonb_path_query_array("),
            "{pinned_sql}"
        );

        let unpinned_pg = compile_pg_fused(enc_view).unwrap();
        let all_versions_have_hosp = crate::sof::enabled_fhir_versions()
            .iter()
            .all(|&v| crate::sof::lookup_field_type(v, "Encounter", "hospitalization").is_some());
        if all_versions_have_hosp {
            assert_eq!(pg_unnest_count(&unpinned_pg.sql), 1, "{}", unpinned_pg.sql);
        } else {
            assert_eq!(pg_unnest_count(&unpinned_pg.sql), 3, "{}", unpinned_pg.sql);
        }
    }

    /// With the scalar prefix fused on PostgreSQL, `forEachOrNull: "code.coding"`
    /// is a single-step path: one LEFT JOIN with the type-guarded fast/fallback
    /// expression, and no flattened `ChainArray` (`jsonb_agg`).
    #[test]
    fn test_for_each_or_null_over_scalar_prefix_is_one_left_join() {
        let view = view_over(
            "Condition",
            json!([{
                "forEachOrNull": "code.coding",
                "column": [{"name": "coding_code", "path": "code"}]
            }]),
        );
        let (sqlite, pg_default) = compile_both(view.clone());
        assert!(pg_default.sql.contains("jsonb_agg"), "{}", pg_default.sql);
        let pg = compile_pg_fused(view).unwrap();
        assert_eq!(pg_unnest_count(&pg.sql), 1, "{}", pg.sql);
        assert!(
            pg.sql.contains("LEFT JOIN LATERAL jsonb_array_elements("),
            "{}",
            pg.sql
        );
        assert!(!pg.sql.contains("jsonb_agg"), "{}", pg.sql);
        assert!(pg.sql.contains("jsonb_path_query_array("), "{}", pg.sql);
        // SQLite keeps base ChainArray lowering (no unguarded two-arg json_each).
        assert!(
            !sqlite
                .sql
                .contains("json_each(CAST(r.data AS TEXT), '$.code.coding')"),
            "{}",
            sqlite.sql
        );
    }

    /// Standalone `0..1` `forEach` / `forEachOrNull` steps and trailing scalar
    /// steps after a repeating step keep their lateral unnest so non-conformant
    /// arrays and JSON `null` values preserve base row counts on every dialect.
    #[test]
    fn test_standalone_and_trailing_scalar_foreach_keep_base_unnest() {
        let foreach_code = compile_pg_fused(view_over(
            "Condition",
            json!([{
                "forEach": "code",
                "column": [
                    {"name": "text", "path": "text"},
                    {"name": "idx", "path": "%rowIndex"}
                ]
            }]),
        ))
        .unwrap();
        assert_eq!(
            pg_unnest_count(&foreach_code.sql),
            1,
            "{}",
            foreach_code.sql
        );
        assert!(
            !foreach_code.sql.contains("'null'::jsonb"),
            "must preserve JSON null rows like base:\n{}",
            foreach_code.sql
        );

        let foreach_or_null_code = compile_pg_fused(view_over(
            "Condition",
            json!([{
                "forEachOrNull": "code",
                "column": [{"name": "text", "path": "text"}]
            }]),
        ))
        .unwrap();
        assert_eq!(
            pg_unnest_count(&foreach_or_null_code.sql),
            1,
            "{}",
            foreach_or_null_code.sql
        );

        let contact_name = compile_pg_fused(view_over(
            "Patient",
            json!([{
                "forEach": "contact.name",
                "column": [{"name": "family", "path": "family"}]
            }]),
        ))
        .unwrap();
        assert_eq!(
            pg_unnest_count(&contact_name.sql),
            2,
            "{}",
            contact_name.sql
        );
    }

    /// A first step that repeats, or that the schema does not know, keeps its
    /// unnest.
    #[test]
    fn test_repeating_or_unknown_prefix_of_foreach_path_stays_unnested() {
        for (resource, path) in [
            ("Observation", "category.coding"),
            ("Encounter", "type.coding"),
            ("Patient", "name.given"),
            ("Condition", "customUnknownObj.coding"),
        ] {
            let view = view_over(
                resource,
                json!([{
                    "forEach": path,
                    "column": [{"name": "val", "path": "code"}]
                }]),
            );
            let pg = compile_pg_fused(view).unwrap();
            assert_eq!(
                pg_unnest_count(&pg.sql),
                2,
                "{resource}.{path}:\n{}",
                pg.sql
            );
        }
    }

    /// `List.subject` is `0..1` in R4 and `0..*` in R5: a scan that reads both
    /// versions keeps separate unnests for `subject.reference`, while a scan
    /// pinned to R4 fuses `subject` into one type-guarded unnest when opted in.
    #[cfg(all(feature = "R4", feature = "R5"))]
    #[test]
    fn test_scalar_foreach_stays_unnested_until_version_pinned() {
        let view = view_over(
            "List",
            json!([{
                "forEach": "subject.reference",
                "column": [{"name": "ref", "path": "$this"}]
            }]),
        );
        let unnests_when = |version_pinned: bool, fusion: bool| {
            let compiled = compile_view_definition_with_fusion(
                &view,
                SqlDialect::Postgres,
                FhirVersion::R4,
                version_pinned,
                fusion,
            )
            .unwrap();
            pg_unnest_count(&compiled.sql)
        };
        assert_eq!(unnests_when(false, false), 2, "default off unpinned");
        assert_eq!(unnests_when(true, false), 2, "default off pinned");
        assert_eq!(unnests_when(false, true), 2, "unpinned R4+R5 scan");
        assert_eq!(unnests_when(true, true), 1, "scan pinned to R4");
    }

    #[test]
    fn test_pg_fused_unnest_escapes_hostile_field_names() {
        let hostile = "x'\"\\) OR 1=1 --";
        let sql =
            super::super::emit::emit_pg_plain_path_unnest_expr("r.data", &[hostile, "coding"], "");
        assert!(
            !sql.contains("x'\"\\) OR"),
            "hostile quote escaped SQL string literal:\n{sql}"
        );
        assert!(
            sql.contains("jsonb_path_query_array("),
            "expected jsonb_path_query_array fallback:\n{sql}"
        );
        assert!(
            sql.contains("exists(@.\"coding\")"),
            "expected exists() key guard in fallback:\n{sql}"
        );
    }

    /// Any `forEach` / `forEachOrNull` whose clause or nested subtree reads
    /// `%rowIndex` keeps separate per-segment unnests so `WITH ORDINALITY`
    /// still restarts per intermediate element on non-conformant arrays,
    /// including nested zero-step `$this` clauses (CE-5).
    #[test]
    fn test_foreach_reading_row_index_skips_scalar_fusion() {
        // Direct `%rowIndex` column.
        let direct = compile_pg_fused(view_over(
            "Condition",
            json!([{
                "forEach": "code.coding",
                "column": [
                    {"name": "c", "path": "code"},
                    {"name": "idx", "path": "%rowIndex"}
                ]
            }]),
        ))
        .unwrap();
        assert_eq!(pg_unnest_count(&direct.sql), 2, "{}", direct.sql);

        // Compound expression and delimited identifier `%`rowIndex``.
        for expr in ["%rowIndex + 1", "%`rowIndex`"] {
            let compiled = compile_pg_fused(view_over(
                "Condition",
                json!([{
                    "forEach": "code.coding",
                    "column": [{"name": "idx", "path": expr}]
                }]),
            ))
            .unwrap();
            assert_eq!(
                pg_unnest_count(&compiled.sql),
                2,
                "{expr}:\n{}",
                compiled.sql
            );
        }

        // Trailing `where(...)` referencing `%rowIndex`.
        let in_where = compile_pg_fused(view_over(
            "Condition",
            json!([{
                "forEach": "code.coding.where(%rowIndex = 0)",
                "column": [{"name": "c", "path": "code"}]
            }]),
        ))
        .unwrap();
        assert_eq!(pg_unnest_count(&in_where.sql), 2, "{}", in_where.sql);

        // Non-iterating nested `select` inherits the `forEach` focus and `%rowIndex`.
        let in_nested_select = compile_pg_fused(view_over(
            "Condition",
            json!([{
                "forEach": "code.coding",
                "select": [{"column": [
                    {"name": "c", "path": "code"},
                    {"name": "idx", "path": "%rowIndex"}
                ]}]
            }]),
        ))
        .unwrap();
        assert_eq!(
            pg_unnest_count(&in_nested_select.sql),
            2,
            "{}",
            in_nested_select.sql
        );

        // `forEachOrNull` reading `%rowIndex` also stays unfused (base `ChainArray`).
        let or_null = compile_pg_fused(view_over(
            "Condition",
            json!([{
                "forEachOrNull": "code.coding",
                "column": [
                    {"name": "c", "path": "code"},
                    {"name": "idx", "path": "%rowIndex"}
                ]
            }]),
        ))
        .unwrap();
        assert!(
            or_null.sql.contains("jsonb_agg"),
            "forEachOrNull with %rowIndex should keep base ChainArray:\n{}",
            or_null.sql
        );

        // Any `%rowIndex` anywhere in a nested clause (including zero-step
        // `forEach: "$this"`, `($this)`, `$this.where(...)`, or an inner
        // iterating clause) conservatively skips outer fusion so no zero-step
        // nested iteration can observe a flattened `%rowIndex` (CE-5).
        let nested_iter = compile_pg_fused(view_over(
            "Condition",
            json!([{
                "forEach": "code.coding",
                "column": [{"name": "c", "path": "code"}],
                "select": [{
                    "forEach": "extension",
                    "column": [
                        {"name": "u", "path": "url"},
                        {"name": "eidx", "path": "%rowIndex"}
                    ]
                }]
            }]),
        ))
        .unwrap();
        assert_eq!(pg_unnest_count(&nested_iter.sql), 3, "{}", nested_iter.sql);

        for nested_expr in ["$this", "($this)", "$this.where(true)"] {
            let nested_this = compile_pg_fused(view_over(
                "Condition",
                json!([{
                    "forEach": "code.coding",
                    "select": [{
                        "forEach": nested_expr,
                        "column": [
                            {"name": "i", "path": "%rowIndex"},
                            {"name": "c", "path": "code"}
                        ]
                    }]
                }]),
            ))
            .unwrap();
            assert_eq!(
                pg_unnest_count(&nested_this.sql),
                2,
                "{nested_expr}:\n{}",
                nested_this.sql
            );
        }

        // Choice-type `ofType(CodeableConcept).coding` fuses without `%rowIndex`
        // and stays unfused when `%rowIndex` is read.
        let of_type_fused = compile_pg_fused(view_over(
            "Observation",
            json!([{
                "forEach": "value.ofType(CodeableConcept).coding",
                "column": [{"name": "c", "path": "code"}]
            }]),
        ))
        .unwrap();
        assert_eq!(
            pg_unnest_count(&of_type_fused.sql),
            1,
            "{}",
            of_type_fused.sql
        );
        let of_type_row_index = compile_pg_fused(view_over(
            "Observation",
            json!([{
                "forEach": "value.ofType(CodeableConcept).coding",
                "column": [
                    {"name": "c", "path": "code"},
                    {"name": "idx", "path": "%rowIndex"}
                ]
            }]),
        ))
        .unwrap();
        assert_eq!(
            pg_unnest_count(&of_type_row_index.sql),
            2,
            "{}",
            of_type_row_index.sql
        );
    }

    fn boundary_view(path: &str, column_type: &str) -> serde_json::Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{ "column": [{ "name": "b", "path": path, "type": column_type }] }],
        })
    }

    const BOUNDARY_OF_A_BOUNDARY: [(&str, &str); 5] = [
        (
            "value.ofType(Quantity).value.lowBoundary().lowBoundary()",
            "decimal",
        ),
        (
            "value.ofType(Quantity).value.lowBoundary().highBoundary()",
            "decimal",
        ),
        (
            "effective.ofType(dateTime).highBoundary().highBoundary()",
            "dateTime",
        ),
        (
            "(value.ofType(Quantity).value.lowBoundary()).highBoundary()",
            "decimal",
        ),
        (
            "value.ofType(Quantity).value.lowBoundary().lowBoundary().lowBoundary().lowBoundary().lowBoundary().lowBoundary().lowBoundary().lowBoundary().lowBoundary().lowBoundary()",
            "decimal",
        ),
    ];

    fn assert_boundary_refusal<T: std::fmt::Debug>(path: &str, compiled: Result<T, SofError>) {
        match compiled {
            Err(SofError::Uncompilable { reason }) => {
                assert!(reason.contains("itself a boundary"), "{path}: {reason}")
            }
            other => panic!("{path}: expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_boundary_of_a_boundary_is_refused_in_sql() {
        for (path, column_type) in BOUNDARY_OF_A_BOUNDARY {
            for dialect in [SqlDialect::Sqlite, SqlDialect::Postgres] {
                assert_boundary_refusal(
                    path,
                    compile_view_definition_dialect(
                        &boundary_view(path, column_type),
                        dialect,
                        FhirVersion::R4,
                    )
                    .map(|query| query.sql.len()),
                );
            }
        }
    }

    #[cfg(feature = "mongodb")]
    #[test]
    fn a_boundary_of_a_boundary_is_refused_for_mongodb() {
        for (path, column_type) in BOUNDARY_OF_A_BOUNDARY {
            assert_boundary_refusal(
                path,
                compile_view_definition_mongo(&boundary_view(path, column_type), FhirVersion::R4)
                    .map(|_| ()),
            );
        }
    }

    #[test]
    fn one_boundary_per_value_still_compiles() {
        for (path, column_type) in [
            ("value.ofType(Quantity).value.lowBoundary()", "decimal"),
            ("value.ofType(Quantity).value.highBoundary()", "decimal"),
            ("effective.ofType(dateTime).lowBoundary()", "dateTime"),
        ] {
            for dialect in [SqlDialect::Sqlite, SqlDialect::Postgres] {
                let compiled = compile_view_definition_dialect(
                    &boundary_view(path, column_type),
                    dialect,
                    FhirVersion::R4,
                );
                assert!(compiled.is_ok(), "{path}: {compiled:?}");
            }
        }
    }
}
