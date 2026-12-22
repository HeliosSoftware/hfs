//! Composing a SQL Query Library and its dependency graph into one statement
//! for the primary database (#2902).
//!
//! The statement has this shape, with every relation a common table
//! expression:
//!
//! ```sql
//! WITH
//!   "__sof_raw_0"("c0", "c1") AS (<the view's compiled SQL>),
//!   "__sof_node_0" AS (SELECT <typed c0> AS "id", <typed c1> AS "value" FROM "__sof_raw_0"),
//!   "obs" AS (SELECT * FROM "__sof_node_0"),      -- one per label
//!   "__sof_node_1" AS (<a SQL View's SQL>),
//!   <the Library's own CTEs>
//! <the Library's own query>
//! ```
//!
//! Nothing is read out of the database before the Library's SQL runs: the
//! database plans the views and the query together, so a filter, join or
//! aggregate of the query is applied while the resources are scanned.
//!
//! The compiled view SQL returns every column as text in a wire form the row
//! readers decode. A query needs values it can compare and add, so the
//! `__sof_node_N` projection turns each column into the SQL type its
//! ViewDefinition declares: `boolean`, an integer or `decimal` as such,
//! everything else (dates included: a FHIR date may be partial) as text.
//!
//! Caller-written SQL enters only through
//! [`helios_sof::sqlquery::prepare_native_sql_with_options`], which is the
//! check that keeps it from naming anything but these relations. The subject's
//! SQL may read every label; a dependency SQL View's, only the labels defined
//! before it.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use helios_fhir::FhirVersion;
use helios_sof::sqlquery::{
    ColumnFhirType, NativeDialect, NativeSqlOptions, RESERVED_RELATION_PREFIX, SqlQueryError,
    SqlValue, TableSchema, duplicate_label_message, is_single_unjoined_table_query,
    prepare_native_sql_with_options,
};
use serde_json::Value;

use crate::core::sof_runner::{
    NativeRelation, NativeRelationSource, NativeSqlQuery, SofError, ViewFilters,
};

use super::compiler::SqlDialect;
use super::decode::ColumnDecode;
use super::emit::strip_trailing_order_by;
use super::prefilter::TokenPrefilterCandidate;
use super::runtime::{RuntimeParam, prepare_sql_run_plan_with_fusion};

/// Stored tables the compiled view SQL reads. A label or a CTE of the same
/// name, defined beside the view in one `WITH` list, would be read in the
/// table's place (SQLite shows a view every sibling CTE; so does PostgreSQL
/// under `WITH RECURSIVE`).
const STORED_TABLES: &[&str] = &["resources", "search_index"];

/// One bound slot of the composed statement, in slot order.
#[derive(Debug, Clone)]
pub(super) enum NativeParam {
    /// A slot of a compiled view (tenant, resource type, constant, filter).
    Runtime(RuntimeParam),
    /// A `Library.parameter` value.
    User(SqlValue),
    /// The rows of a relation the caller supplied, as one JSON array.
    Json(String),
}

/// The statement and its bound slots.
#[derive(Debug)]
pub(super) struct ComposedQuery {
    pub sql: String,
    pub params: Vec<NativeParam>,
    /// True when the subject SQL or any dependency SQL View contains a join
    /// or subquery semi-/anti-join (`NativeSql::has_join`).
    pub has_join: bool,
    /// True when PostgreSQL SELECT-subquery decorrelation rewrote at least one
    /// subquery in the subject SQL.
    pub decorrelated: bool,
}

/// Opt-in rewrites for [`compose_with_options`]. The default enables none of
/// them, so [`compose`] and [`compose_with_prefilter`] compose the statement
/// exactly as written.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ComposeOptions {
    /// Whether full-mode PostgreSQL SELECT-subquery decorrelation is enabled
    /// (`HFS_SOF_PG_DECORRELATE`, default `false`).
    pub(super) decorrelate: bool,
    /// Whether extended multi-table / `IN` / `OR` clinical code `search_index`
    /// prefiltering is enabled (`HFS_SOF_MULTITABLE_PREFILTER`, default `false`).
    pub(super) multitable_prefilter: bool,
    /// Whether PostgreSQL scalar-prefix `forEach` / `forEachOrNull` unnest
    /// fusion is enabled (`HFS_SOF_PG_SCALAR_FOREACH_FUSION`, default `false`).
    pub(super) scalar_foreach_fusion: bool,
}

fn native_dialect(dialect: SqlDialect) -> NativeDialect {
    match dialect {
        SqlDialect::Sqlite => NativeDialect::Sqlite,
        SqlDialect::Postgres => NativeDialect::Postgres,
    }
}

/// A double-quoted identifier. Labels follow the `sql-name` invariant and
/// column names the SoF column-name rule, so a name with a quote in it is
/// malformed input, refused instead of escaped.
fn quoted(name: &str) -> Result<String, SqlQueryError> {
    if name.is_empty() || name.contains('"') || name.contains('\0') {
        return Err(SqlQueryError::InvalidIdentifier(name.to_string()));
    }
    Ok(format!("\"{name}\""))
}

/// How a failure to compile or prepare a dependency view is reported: a view
/// the backend cannot run is the Library's problem (`422`), not a server
/// fault.
fn view_error(display: &str, error: SofError, peek: bool, timeout_secs: u64) -> SqlQueryError {
    match error {
        SofError::Uncompilable { .. } | SofError::InvalidViewDefinition(_) => {
            SqlQueryError::MalformedLibrary(format!("dependency view '{display}': {error}"))
        }
        SofError::Unavailable(message) => SqlQueryError::SourceUnavailable(message),
        SofError::Timeout(_) if peek => SqlQueryError::Timeout { secs: timeout_secs },
        other => SqlQueryError::SourceStream(format!("dependency view '{display}': {other}")),
    }
}

/// Adds `offset` to every bound-slot reference (`?N` on SQLite, `$N` on
/// PostgreSQL) of compiled view SQL, so several views can share one statement.
///
/// The compiled SQL numbers its slots from 1. Text inside a string literal, a
/// quoted identifier or a comment is copied unchanged: a JSON path such as
/// `'$.name'` or `'$[0]'` is data, not a slot.
pub(super) fn shift_slots(sql: &str, dialect: SqlDialect, offset: usize) -> String {
    let marker = match dialect {
        SqlDialect::Sqlite => '?',
        SqlDialect::Postgres => '$',
    };
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len() + 16);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' | '"' => {
                // PostgreSQL `E'...'` strings escape with a backslash.
                let escapes = c == '\''
                    && dialect == SqlDialect::Postgres
                    && i > 0
                    && matches!(chars[i - 1], 'E' | 'e')
                    && (i < 2 || !(chars[i - 2].is_alphanumeric() || chars[i - 2] == '_'));
                out.push(c);
                i += 1;
                while i < chars.len() {
                    let d = chars[i];
                    out.push(d);
                    i += 1;
                    if escapes && d == '\\' && i < chars.len() {
                        out.push(chars[i]);
                        i += 1;
                    } else if d == c {
                        // A doubled quote stays inside the literal.
                        if i < chars.len() && chars[i] == c {
                            out.push(c);
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            '-' if chars.get(i + 1) == Some(&'-') => {
                while i < chars.len() && chars[i] != '\n' {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                while i < chars.len() {
                    if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                        out.push_str("*/");
                        i += 2;
                        break;
                    }
                    out.push(chars[i]);
                    i += 1;
                }
            }
            c if c == marker && chars.get(i + 1).is_some_and(char::is_ascii_digit) => {
                let mut j = i + 1;
                let mut n = 0usize;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    n = n * 10 + chars[j].to_digit(10).expect("ascii digit") as usize;
                    j += 1;
                }
                out.push(marker);
                out.push_str(&(n + offset).to_string());
                i = j;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    out
}

/// The SQL type a declared column has inside a query, or `None` for text.
fn sql_type(dialect: SqlDialect, fhir_type: &ColumnFhirType) -> Option<&'static str> {
    match (dialect, fhir_type) {
        (SqlDialect::Postgres, ColumnFhirType::Boolean) => Some("boolean"),
        (SqlDialect::Postgres, ColumnFhirType::Integer | ColumnFhirType::Integer64) => {
            Some("bigint")
        }
        (SqlDialect::Postgres, ColumnFhirType::Decimal) => Some("numeric"),
        (SqlDialect::Sqlite, ColumnFhirType::Boolean) => Some("INTEGER"),
        (SqlDialect::Sqlite, ColumnFhirType::Integer | ColumnFhirType::Integer64) => {
            Some("NUMERIC")
        }
        (SqlDialect::Sqlite, ColumnFhirType::Decimal) => Some("REAL"),
        _ => None,
    }
}

/// Turns raw column `raw` of a compiled view (see the module documentation)
/// into the value a query sees for a column declared as `fhir_type`.
fn typed_column(
    dialect: SqlDialect,
    raw: &str,
    fhir_type: &ColumnFhirType,
    decode: ColumnDecode,
) -> String {
    match dialect {
        SqlDialect::Postgres => match sql_type(dialect, fhir_type) {
            Some(ty) => format!("CAST({raw} AS {ty})"),
            // The JSON form of a value: a string loses its quotes, an array
            // or object stays JSON text.
            None if decode == ColumnDecode::Json => format!(
                "CASE jsonb_typeof(CAST({raw} AS jsonb)) \
                 WHEN 'string' THEN CAST({raw} AS jsonb) #>> '{{}}' \
                 WHEN 'null' THEN NULL ELSE {raw} END"
            ),
            None => raw.to_string(),
        },
        SqlDialect::Sqlite => match fhir_type {
            // `json_extract` yields 1/0 for a JSON boolean; a computed
            // boolean arrives as the text `true` / `false`.
            ColumnFhirType::Boolean => {
                format!("CASE {raw} WHEN 'true' THEN 1 WHEN 'false' THEN 0 ELSE {raw} END")
            }
            ColumnFhirType::Integer | ColumnFhirType::Integer64 => {
                format!("CASE typeof({raw}) WHEN 'text' THEN CAST({raw} AS NUMERIC) ELSE {raw} END")
            }
            ColumnFhirType::Decimal => format!("CAST({raw} AS REAL)"),
            _ if decode == ColumnDecode::Json => format!(
                "CASE WHEN typeof({raw}) = 'text' AND json_valid({raw}) THEN \
                 CASE json_type({raw}) WHEN 'text' THEN json_extract({raw}, '$') \
                 WHEN 'null' THEN NULL ELSE {raw} END \
                 ELSE CAST({raw} AS TEXT) END"
            ),
            _ => format!("CAST({raw} AS TEXT)"),
        },
    }
}

/// A relation with the view's columns and no rows: what a view restricted to
/// a `group` without members yields.
fn empty_view(dialect: SqlDialect, schema: &TableSchema) -> Result<String, SqlQueryError> {
    let mut columns = Vec::with_capacity(schema.columns.len());
    for column in &schema.columns {
        let name = quoted(&column.name)?;
        let ty = sql_type(dialect, &column.fhir_type).unwrap_or(match dialect {
            SqlDialect::Postgres => "text",
            SqlDialect::Sqlite => "TEXT",
        });
        columns.push(format!("CAST(NULL AS {ty}) AS {name}"));
    }
    Ok(format!("SELECT {} WHERE 1 = 0", columns.join(", ")))
}

/// The lookup keys ([`NativeDialect::relation_key`]) a label is defined
/// under. PostgreSQL folds an unquoted name to lower case, so a label with
/// upper-case letters is defined twice: as written (for `"Obs"`) and folded
/// (for `Obs`, `obs`, `OBS`).
fn label_keys(dialect: SqlDialect, label: &str) -> Vec<String> {
    match dialect {
        SqlDialect::Sqlite => vec![label.to_lowercase()],
        SqlDialect::Postgres => {
            let folded = label.to_lowercase();
            if folded == label {
                vec![folded]
            } else {
                vec![folded, label.to_string()]
            }
        }
    }
}

/// The [`label_keys`] of every label of `relation`, each once: labels that
/// differ only in case (`Obs` in one Library, `OBS` in another) share a key.
fn relation_label_keys(dialect: SqlDialect, relation: &NativeRelation) -> Vec<String> {
    let mut seen = HashSet::new();
    relation
        .labels
        .iter()
        .flat_map(|label| label_keys(dialect, label))
        .filter(|key| seen.insert(key.clone()))
        .collect()
}

/// The lookup keys of all labels of `relations`, refusing a reserved label and
/// one key for two relations (which would be one table name for two artifacts).
fn all_label_keys(
    dialect: SqlDialect,
    relations: &[NativeRelation],
) -> Result<HashSet<String>, SqlQueryError> {
    // Each key with the relation and the label that first declared it.
    let mut keys: HashMap<String, (usize, &str)> = HashMap::new();
    for (index, relation) in relations.iter().enumerate() {
        for label in &relation.labels {
            let lower = label.to_lowercase();
            if STORED_TABLES.contains(&lower.as_str())
                || lower.starts_with(RESERVED_RELATION_PREFIX)
            {
                return Err(SqlQueryError::MalformedLibrary(format!(
                    "relatedArtifact.label '{label}' is reserved on this server; use another \
                     label"
                )));
            }
            for key in label_keys(dialect, label) {
                let (owner, first) = *keys.entry(key).or_insert((index, label));
                if owner != index {
                    return Err(SqlQueryError::MalformedLibrary(duplicate_label_message(
                        first, label,
                    )));
                }
            }
        }
    }
    Ok(keys.into_keys().collect())
}

struct Composer<'a> {
    dialect: SqlDialect,
    fhir_version: FhirVersion,
    tenant_id: &'a str,
    subject_sql: &'a str,
    filters: ViewFilters,
    peek: bool,
    export: bool,
    has_sql_view: bool,
    multitable_prefilter: bool,
    timeout_secs: u64,
    ctes: Vec<String>,
    params: Vec<NativeParam>,
    /// Lookup keys of all labels of the query: what the subject SQL, which
    /// comes after every dependency, may name.
    labels: HashSet<String>,
    /// Lookup keys of the labels whose CTE is already in `ctes`: what a
    /// dependency SQL View may name. A label of the view itself or of a later
    /// relation has no CTE yet where the view's CTE stands, so PostgreSQL
    /// (in a `WITH` that is not `RECURSIVE`) would read a stored table of
    /// that name instead, past the tenant filter of the compiled views.
    defined: HashSet<String>,
    /// True when the query has only one dependency relation (no cross-view join
    /// whose join selectivity could be skewed by pulling up `resources.id`).
    single_relation: bool,
    /// True once any dependency SQL View contains a join or semi-/anti-join.
    has_join: bool,
    /// Declared schemas for leaf ViewDefinition relations only, keyed by
    /// `label_keys(dialect, label)`. Used by strictly-gated PostgreSQL planner
    /// rewrites that require exact column types.
    leaf_schemas: HashMap<String, TableSchema>,
    /// Opt-in PostgreSQL scalar-prefix `forEach` fusion flag (`false` by
    /// default).
    scalar_foreach_fusion: bool,
}

impl Composer<'_> {
    async fn add_view<F, Fut, P, PFut>(
        &mut self,
        index: usize,
        relation: &NativeRelation,
        view: &Value,
        load_groups: &F,
        resolve_prefilter: &P,
    ) -> Result<(), SqlQueryError>
    where
        F: Fn(Vec<String>) -> Fut,
        Fut: Future<Output = Result<Vec<Value>, SofError>>,
        P: Fn(TokenPrefilterCandidate) -> PFut,
        PFut: Future<Output = Result<Option<Vec<String>>, SqlQueryError>>,
    {
        let display = relation.display.as_str();
        let schema = TableSchema::try_from_view_definition(view).map_err(|e| {
            SqlQueryError::MalformedLibrary(format!("dependency view '{display}': {e}"))
        })?;
        for key in relation_label_keys(self.dialect, relation) {
            self.leaf_schemas.insert(key, schema.clone());
        }
        let node = quoted(&relation.name)?;
        let filters = ViewFilters {
            slice: relation.slice.clone(),
            ..self.filters.clone()
        };
        let allow_prefilter = !self.peek && relation.slice.is_none();
        let Some((plan, resolved_filters)) = prepare_sql_run_plan_with_fusion(
            view,
            self.dialect,
            self.fhir_version,
            filters,
            self.scalar_foreach_fusion,
            load_groups,
        )
        .await
        .map_err(|e| view_error(display, e, self.peek, self.timeout_secs))?
        else {
            self.ctes.push(format!(
                "{node} AS ({})",
                empty_view(self.dialect, &schema)?
            ));
            return Ok(());
        };
        let allow_sql_extract = !self.peek
            && !self.export
            && !self.has_sql_view
            && relation.slice.is_none()
            && relation.labels.len() == 1;
        let prefilter_ids = if allow_prefilter && resolved_filters.slice.is_none() {
            let candidate = plan
                .token_prefilter_candidate(self.multitable_prefilter)
                .or_else(|| {
                    if !allow_sql_extract {
                        return None;
                    }
                    if self.multitable_prefilter {
                        super::prefilter::extract_sql_code_prefilter(
                            view,
                            self.subject_sql,
                            &relation.labels[0],
                            native_dialect(self.dialect),
                        )
                    } else {
                        super::prefilter::extract_single_table_sql_code_prefilter(
                            view,
                            self.subject_sql,
                            &relation.labels[0],
                            native_dialect(self.dialect),
                        )
                    }
                });
            match candidate {
                Some(cand) => resolve_prefilter(cand).await?,
                None => None,
            }
        } else {
            None
        };
        let prepared = plan
            .finish_with_prefilter(self.tenant_id, &resolved_filters, prefilter_ids)
            .map_err(|e| view_error(display, e, self.peek, self.timeout_secs))?;
        let compiled = prepared.query;
        if compiled.columns.is_empty() {
            return Err(SqlQueryError::MalformedLibrary(format!(
                "dependency view '{display}' selects no columns"
            )));
        }
        // No query can observe the view's own row order, and sorting every
        // row of it before the query's filter would be the expensive part.
        let view_sql = shift_slots(
            strip_trailing_order_by(&compiled.sql),
            self.dialect,
            self.params.len(),
        );
        self.params
            .extend(prepared.params.into_iter().map(NativeParam::Runtime));

        let raw = format!("\"{RESERVED_RELATION_PREFIX}raw_{index}\"");
        let raw_columns: Vec<String> = (0..compiled.columns.len())
            .map(|i| format!("\"c{i}\""))
            .collect();
        // A name declared twice is one column, the first declaration, as in
        // the row runners' JSON objects.
        let mut seen = HashSet::new();
        let mut projection = Vec::with_capacity(compiled.columns.len());
        let mut output_names = Vec::with_capacity(compiled.columns.len());
        for (i, name) in compiled.columns.iter().enumerate() {
            if !seen.insert(name.as_str()) {
                continue;
            }
            let fhir_type = schema
                .columns
                .iter()
                .find(|c| &c.name == name)
                .map(|c| c.fhir_type.clone())
                .unwrap_or_else(|| ColumnFhirType::String("string".to_string()));
            let decode = compiled.column_decodes.get(i).copied().unwrap_or_default();
            let qname = quoted(name)?;
            projection.push(format!(
                "{} AS {qname}",
                typed_column(self.dialect, &raw_columns[i], &fhir_type, decode),
            ));
            output_names.push(qname);
        }
        self.ctes.push(format!(
            "{raw}({}) AS (\n{view_sql}\n)",
            raw_columns.join(", ")
        ));
        match self.dialect {
            SqlDialect::Postgres => {
                // Skip the barrier when:
                // 1. This is a single-relation query and the view never touches
                //    `resources.data` (e.g. an `id`-only or constant-only
                //    fallback for `SELECT COUNT(*)`): omitting
                //    `generate_series(1, 1)` lets PostgreSQL pull up the scan
                //    and run a direct Index-Only Scan without `ProjectSet`.
                //    Multi-relation queries keep the barrier even on `id`-only
                //    views: pulling `resources.id` into a join exposes its
                //    table-wide `ndistinct = -1` against default `ndistinct =
                //    200` on JSONB join keys, causing ~100x join-row
                //    underestimates and spilling `GroupAggregate` sorts to disk
                //    instead of choosing `Partial HashAggregate`.
                // 2. The view already occupies all `MaxTupleAttributeNumber`
                //    (1664) subquery targetlist entries, so an extra barrier
                //    column would exceed PostgreSQL's column limit.
                const PG_MAX_TARGET_COLUMNS: usize = 1664;
                if (self.single_relation && !compiled.reads_resource_data)
                    || output_names.len() >= PG_MAX_TARGET_COLUMNS
                {
                    self.ctes.push(format!(
                        "{node} AS (SELECT {} FROM {raw})",
                        projection.join(", "),
                    ));
                } else {
                    // Pick a barrier column alias that cannot collide with any
                    // projected column name of this view (case-insensitively).
                    let mut barrier = format!("{RESERVED_RELATION_PREFIX}barrier");
                    while seen.iter().any(|col| col.eq_ignore_ascii_case(&barrier)) {
                        barrier.push('_');
                    }
                    let qbarrier = quoted(&barrier)?;
                    let qsub = quoted(&format!("{RESERVED_RELATION_PREFIX}p_{index}"))?;
                    // PostgreSQL narrow-projection barrier: placing
                    // `pg_catalog.generate_series(1, 1)` in the inner
                    // targetlist sets `hasTargetSRFs = true` with an exact
                    // `rows = 1` planner support function, `IMMUTABLE`, and
                    // `PARALLEL SAFE`. This produces three measured planner
                    // effects (pinned by plan tests on PostgreSQL 16 and 18 in
                    // `postgres_native`):
                    //
                    // 1. Blocks `pull_up_simple_subquery`, keeping the full
                    //    `r.data` JSONB document out of Hash Joins, Sorts, and
                    //    HashAggregates so only the narrow projected columns
                    //    cross the view boundary.
                    // 2. Fixes the 1-group cardinality collapse caused by the
                    //    1-row lateral `jsonb_extract_path` scan:
                    //    `estimate_num_groups` sizes `GROUP BY` from the
                    //    subquery's row estimate instead of `rows = 1`,
                    //    yielding hash/merge joins without needing
                    //    `enable_nestloop = off`.
                    // 3. Stays `PARALLEL SAFE` (`Parallel Seq/Index Scan`,
                    //    `Parallel Hash Join`, `Parallel Partial
                    //    HashAggregate`) while PostgreSQL still pushes outer
                    //    `WHERE` predicates on non-SRF columns down past the
                    //    barrier into the view scan.
                    //
                    // The outer `SELECT` drops the barrier column so `SELECT *`
                    // on the view's label never exposes it.
                    self.ctes.push(format!(
                        "{node} AS (SELECT {} FROM (SELECT {}, pg_catalog.generate_series(1, 1) AS {qbarrier} FROM {raw}) AS {qsub})",
                        output_names.join(", "),
                        projection.join(", "),
                    ));
                }
            }
            SqlDialect::Sqlite => {
                self.ctes.push(format!(
                    "{node} AS (SELECT {} FROM {raw})",
                    projection.join(", ")
                ));
            }
        }
        Ok(())
    }

    fn add_sql_view(&mut self, relation: &NativeRelation, sql: &str) -> Result<(), SqlQueryError> {
        let prepared = prepare_native_sql_with_options(
            sql,
            native_dialect(self.dialect),
            &self.defined,
            &[],
            self.params.len() + 1,
            NativeSqlOptions {
                declared_labels: Some(&self.labels),
                ..NativeSqlOptions::default()
            },
        )
        .map_err(|e| in_sql_view(&relation.display, e))?;
        self.has_join |= prepared.has_join;
        self.ctes.push(format!(
            "{} AS (\n{}\n)",
            quoted(&relation.name)?,
            prepared.statement
        ));
        Ok(())
    }

    fn add_rows(
        &mut self,
        relation: &NativeRelation,
        columns: &[(String, String)],
        rows: &[Value],
    ) -> Result<(), SqlQueryError> {
        for (name, _) in columns {
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(SqlQueryError::InvalidIdentifier(name.clone()));
            }
        }
        let json = serde_json::to_string(rows)
            .map_err(|e| SqlQueryError::Internal(format!("relation rows: {e}")))?;
        self.params.push(NativeParam::Json(json));
        let slot = self.params.len();
        let node = quoted(&relation.name)?;
        let body = match self.dialect {
            SqlDialect::Sqlite => {
                let projection: Vec<String> = columns
                    .iter()
                    .map(|(name, _)| format!("json_extract(j.value, '$.{name}') AS \"{name}\""))
                    .collect();
                format!(
                    "SELECT {} FROM json_each(?{slot}) AS j",
                    projection.join(", ")
                )
            }
            SqlDialect::Postgres => {
                let definition: Vec<String> = columns
                    .iter()
                    .map(|(name, fhir_type)| {
                        let ty = sql_type(self.dialect, &ColumnFhirType::from_code(fhir_type))
                            .unwrap_or("text");
                        format!("\"{name}\" {ty}")
                    })
                    .collect();
                format!(
                    "SELECT * FROM jsonb_to_recordset(CAST(CAST(${slot} AS text) AS jsonb)) AS t({})",
                    definition.join(", ")
                )
            }
        };
        self.ctes.push(format!("{node} AS ({body})"));
        Ok(())
    }

    fn add_labels(&mut self, relation: &NativeRelation) -> Result<(), SqlQueryError> {
        let node = quoted(&relation.name)?;
        for key in relation_label_keys(self.dialect, relation) {
            self.ctes
                .push(format!("{} AS (SELECT * FROM {node})", quoted(&key)?));
            self.defined.insert(key);
        }
        Ok(())
    }
}

fn in_sql_view(display: &str, error: SqlQueryError) -> SqlQueryError {
    match error {
        SqlQueryError::Unsupported(message) => {
            SqlQueryError::Unsupported(format!("SQL View '{display}': {message}"))
        }
        SqlQueryError::NotSelect(message) => {
            SqlQueryError::NotSelect(format!("SQL View '{display}': {message}"))
        }
        SqlQueryError::BindParameter(message) => {
            SqlQueryError::BindParameter(format!("SQL View '{display}': {message}"))
        }
        other => other,
    }
}

/// Builds the one statement that runs `query` in a `dialect` database for
/// `tenant_id`. `load_groups` fetches the Group documents a `group` filter
/// names.
#[cfg(any(feature = "sqlite", test))]
pub(super) async fn compose<F, Fut>(
    dialect: SqlDialect,
    fhir_version: FhirVersion,
    tenant_id: &str,
    query: &NativeSqlQuery,
    load_groups: F,
) -> Result<ComposedQuery, SqlQueryError>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: Future<Output = Result<Vec<Value>, SofError>>,
{
    compose_with_prefilter(
        dialect,
        fhir_version,
        tenant_id,
        query,
        load_groups,
        |_| async { Ok(None) },
    )
    .await
}

/// Returns `true` when `query` is a full, non-peek, non-export, non-sliced SQL
/// Query (eligible for full-mode PostgreSQL planner rewrites and guards).
pub(super) fn is_full_sql_query(query: &NativeSqlQuery) -> bool {
    !query.peek && !query.export && query.relations.iter().all(|r| r.slice.is_none())
}

/// Validates `query`'s SQL statements (subject SQL and any dependency SQL
/// Views, plus reserved label and CTE-name rules) without touching the
/// database.
///
/// Used under opt-in `HFS_SOF_MULTITABLE_PREFILTER` so a statement that the
/// SQL validator will refuse with `400` never opens a prefilter transaction or
/// runs any `search_index` probes.
#[cfg(any(feature = "postgres", feature = "sqlite"))]
fn query_sql_passes_validation(dialect: SqlDialect, query: &NativeSqlQuery) -> bool {
    let Ok(labels) = all_label_keys(dialect, &query.relations) else {
        return false;
    };
    let mut visible = HashSet::new();
    for relation in &query.relations {
        if let NativeRelationSource::Sql(sql) = &relation.source {
            let Ok(prepared) = prepare_native_sql_with_options(
                sql,
                native_dialect(dialect),
                &visible,
                &[],
                1,
                NativeSqlOptions::default(),
            ) else {
                return false;
            };
            for name in &prepared.cte_names {
                let lower = name.to_lowercase();
                if labels.contains(name) || STORED_TABLES.contains(&lower.as_str()) {
                    return false;
                }
            }
        }
        visible.extend(relation_label_keys(dialect, relation));
    }
    let Ok(subject) = prepare_native_sql_with_options(
        &query.sql,
        native_dialect(dialect),
        &labels,
        &query.bindings,
        1,
        NativeSqlOptions::default(),
    ) else {
        return false;
    };
    for name in &subject.cte_names {
        let lower = name.to_lowercase();
        if labels.contains(name) || STORED_TABLES.contains(&lower.as_str()) {
            return false;
        }
    }
    true
}

/// Returns `true` when `query` may apply a selective `search_index` prefilter
/// during [`compose_with_options`]:
/// - When `multitable_prefilter` is `false` (default): `!query.peek` and at
///   least one non-sliced ViewDefinition has either a non-empty `where` array
///   or an extractable single-table SQL `WHERE` clinical code predicate parsed
///   strictly in `dialect`.
/// - When `multitable_prefilter` is `true`: additionally allows multi-table,
///   CTE, subquery, and `IN (...)` selective clinical code predicates, and
///   validates `query`'s SQL first (so a statement refused with `400` runs
///   zero probes).
///
/// Queries that do not match bypass the prefilter transaction path completely
/// and execute with zero extra round trips.
#[cfg(any(feature = "postgres", feature = "sqlite"))]
pub(super) fn query_may_prefilter(
    dialect: SqlDialect,
    query: &NativeSqlQuery,
    multitable_prefilter: bool,
) -> bool {
    if query.peek {
        return false;
    }
    let allow_sql_extract = !query.export
        && !query
            .relations
            .iter()
            .any(|r| matches!(r.source, NativeRelationSource::Sql(_)));
    let has_candidate = query.relations.iter().any(|rel| {
        if rel.slice.is_some() {
            return false;
        }
        let NativeRelationSource::View(v) = &rel.source else {
            return false;
        };
        let has_where = v
            .get("where")
            .and_then(Value::as_array)
            .is_some_and(|w| !w.is_empty());
        has_where
            || (allow_sql_extract
                && rel.labels.len() == 1
                && if multitable_prefilter {
                    super::prefilter::extract_sql_code_prefilter(
                        v,
                        &query.sql,
                        &rel.labels[0],
                        native_dialect(dialect),
                    )
                    .is_some()
                } else {
                    super::prefilter::extract_single_table_sql_code_prefilter(
                        v,
                        &query.sql,
                        &rel.labels[0],
                        native_dialect(dialect),
                    )
                    .is_some()
                })
    });
    if !has_candidate {
        return false;
    }
    !multitable_prefilter || query_sql_passes_validation(dialect, query)
}

/// Like [`compose`], invoking `resolve_prefilter` for each non-peek,
/// non-sliced dependency ViewDefinition that carries a selective clinical token
/// equality candidate (using default [`ComposeOptions`], with all opt-in
/// rewrites disabled).
#[cfg(any(feature = "sqlite", test))]
pub(super) async fn compose_with_prefilter<F, Fut, P, PFut>(
    dialect: SqlDialect,
    fhir_version: FhirVersion,
    tenant_id: &str,
    query: &NativeSqlQuery,
    load_groups: F,
    resolve_prefilter: P,
) -> Result<ComposedQuery, SqlQueryError>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: Future<Output = Result<Vec<Value>, SofError>>,
    P: Fn(TokenPrefilterCandidate) -> PFut,
    PFut: Future<Output = Result<Option<Vec<String>>, SqlQueryError>>,
{
    compose_with_options(
        dialect,
        fhir_version,
        tenant_id,
        query,
        ComposeOptions::default(),
        load_groups,
        resolve_prefilter,
    )
    .await
}

/// Like [`compose_with_prefilter`], with explicit [`ComposeOptions`].
pub(super) async fn compose_with_options<F, Fut, P, PFut>(
    dialect: SqlDialect,
    fhir_version: FhirVersion,
    tenant_id: &str,
    query: &NativeSqlQuery,
    options: ComposeOptions,
    load_groups: F,
    resolve_prefilter: P,
) -> Result<ComposedQuery, SqlQueryError>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: Future<Output = Result<Vec<Value>, SofError>>,
    P: Fn(TokenPrefilterCandidate) -> PFut,
    PFut: Future<Output = Result<Option<Vec<String>>, SqlQueryError>>,
{
    if query.filters.slice.is_some() {
        return Err(SqlQueryError::Internal(
            "slice filters are not supported on NativeSqlQuery.filters".to_string(),
        ));
    }
    let labels = all_label_keys(dialect, &query.relations)?;
    let has_sql_view = query
        .relations
        .iter()
        .any(|r| matches!(r.source, NativeRelationSource::Sql(_)));
    let mut composer = Composer {
        dialect,
        fhir_version,
        tenant_id,
        subject_sql: &query.sql,
        // `_limit` caps the query's result, never a dependency.
        filters: ViewFilters {
            limit: None,
            ..query.filters.clone()
        },
        peek: query.peek,
        export: query.export,
        has_sql_view,
        multitable_prefilter: options.multitable_prefilter,
        timeout_secs: query.timeout.as_secs(),
        ctes: Vec::new(),
        params: Vec::new(),
        labels,
        defined: HashSet::new(),
        single_relation: query.relations.len() == 1 && is_single_unjoined_table_query(&query.sql),
        has_join: false,
        leaf_schemas: HashMap::new(),
        scalar_foreach_fusion: options.scalar_foreach_fusion,
    };
    for (index, relation) in query.relations.iter().enumerate() {
        match &relation.source {
            NativeRelationSource::View(view) => {
                composer
                    .add_view(index, relation, view, &load_groups, &resolve_prefilter)
                    .await?
            }
            NativeRelationSource::Sql(sql) => {
                if relation.slice.is_some() {
                    return Err(SqlQueryError::Internal(format!(
                        "slice filter is not valid on SQL View relation '{}'",
                        relation.name
                    )));
                }
                composer.add_sql_view(relation, sql)?
            }
            NativeRelationSource::Rows { columns, rows } => {
                if relation.slice.is_some() {
                    return Err(SqlQueryError::Internal(format!(
                        "slice filter is not valid on Rows relation '{}'",
                        relation.name
                    )));
                }
                composer.add_rows(relation, columns, rows)?
            }
        }
        composer.add_labels(relation)?;
    }

    let allow_pg_rewrites = dialect == SqlDialect::Postgres && is_full_sql_query(query);
    let subject = prepare_native_sql_with_options(
        &query.sql,
        native_dialect(dialect),
        &composer.labels,
        &query.bindings,
        composer.params.len() + 1,
        NativeSqlOptions {
            materialize_expensive_join_ctes: allow_pg_rewrites,
            decorrelate_select_subqueries: allow_pg_rewrites && options.decorrelate,
            eager_agg_schemas: allow_pg_rewrites.then_some(&composer.leaf_schemas),
            declared_labels: None,
        },
    )?;
    for name in &subject.cte_names {
        let lower = name.to_lowercase();
        if composer.labels.contains(name) {
            return Err(SqlQueryError::Unsupported(format!(
                "CTE '{name}' has the name of a relatedArtifact (depends-on) label; rename the CTE"
            )));
        }
        if STORED_TABLES.contains(&lower.as_str()) {
            return Err(SqlQueryError::Unsupported(format!(
                "CTE name '{name}' is reserved on this server; rename the CTE"
            )));
        }
    }
    for index in &subject.parameters {
        composer
            .params
            .push(NativeParam::User(query.bindings[*index].value.clone()));
    }

    let mut ctes = composer.ctes;
    ctes.extend(subject.ctes);
    let sql = if ctes.is_empty() {
        subject.body
    } else {
        format!(
            "WITH {}{}\n{}",
            if subject.recursive { "RECURSIVE " } else { "" },
            ctes.join(",\n"),
            subject.body
        )
    };
    Ok(ComposedQuery {
        sql,
        params: composer.params,
        has_join: composer.has_join || subject.has_join,
        decorrelated: subject.decorrelated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_shifted_outside_literals_identifiers_and_comments() {
        let sqlite = "SELECT json_extract(d, '$.a?1'), \"c?1\" FROM t WHERE x = ?1 AND y = ?12 -- ?1\n AND z = ?2 /* ?3 */";
        assert_eq!(
            shift_slots(sqlite, SqlDialect::Sqlite, 10),
            "SELECT json_extract(d, '$.a?1'), \"c?1\" FROM t WHERE x = ?11 AND y = ?22 -- ?1\n AND z = ?12 /* ?3 */"
        );
        let pg = "SELECT d #>> '{a,$1}', 'it''s $1', E'a\\'$1' FROM t WHERE x = $1 AND y = ANY($3::text[]) AND p @? '$[0]'";
        assert_eq!(
            shift_slots(pg, SqlDialect::Postgres, 4),
            "SELECT d #>> '{a,$1}', 'it''s $1', E'a\\'$1' FROM t WHERE x = $5 AND y = ANY($7::text[]) AND p @? '$[0]'"
        );
        // The other dialect's marker is not a slot.
        assert_eq!(shift_slots("a ?1 $1", SqlDialect::Sqlite, 1), "a ?2 $1");
        assert_eq!(shift_slots("a ?1 $1", SqlDialect::Postgres, 1), "a ?1 $2");
    }

    #[test]
    fn postgres_defines_a_mixed_case_label_folded_and_as_written() {
        assert_eq!(label_keys(SqlDialect::Postgres, "Obs"), vec!["obs", "Obs"]);
        assert_eq!(label_keys(SqlDialect::Postgres, "obs"), vec!["obs"]);
        assert_eq!(label_keys(SqlDialect::Sqlite, "Obs"), vec!["obs"]);
    }

    #[tokio::test]
    async fn postgres_view_cte_wraps_projection_with_hidden_barrier() {
        let view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "__sof_barrier", "path": "gender", "type": "code"}
            ]}]
        });
        let query = NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "patients".to_string(),
                labels: vec!["patients".to_string()],
                source: NativeRelationSource::View(view),
                slice: None,
            }],
            sql: "SELECT * FROM patients".to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 10,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export: false,
        };
        let pg = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &query,
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            pg.sql.contains(
                "\"__sof_node_0\" AS (SELECT \"id\", \"__sof_barrier\" FROM (SELECT \"c0\" AS \"id\", \"c1\" AS \"__sof_barrier\", pg_catalog.generate_series(1, 1) AS \"__sof_barrier_\" FROM \"__sof_raw_0\") AS \"__sof_p_0\")"
            ),
            "{}",
            pg.sql
        );

        let sqlite = compose(
            SqlDialect::Sqlite,
            FhirVersion::default_enabled(),
            "t",
            &query,
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(!sqlite.sql.contains("generate_series"), "{}", sqlite.sql);
    }

    #[tokio::test]
    async fn postgres_barrier_is_omitted_at_1664_column_limit() {
        let mut cols: Vec<Value> = (0..1663)
            .map(|i| serde_json::json!({"name": format!("c_{i}"), "path": "id", "type": "id"}))
            .collect();
        // Include one `r.data`-reading column so this test exercises the 1664
        // targetlist limit rather than the zero-`r.data` barrier skip.
        cols.push(serde_json::json!({"name": "c_1663", "path": "gender", "type": "code"}));
        let view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": cols}]
        });
        let query = NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "wide".to_string(),
                labels: vec!["wide".to_string()],
                source: NativeRelationSource::View(view),
                slice: None,
            }],
            sql: "SELECT * FROM wide LIMIT 1".to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 1,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export: false,
        };
        let pg = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &query,
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            !pg.sql.contains("generate_series"),
            "1664-column view must skip barrier to avoid PG MaxTupleAttributeNumber error"
        );
    }

    #[tokio::test]
    async fn postgres_barrier_is_omitted_for_single_relation_zero_data_views_only() {
        let id_only = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"}
            ]}]
        });
        let const_only = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "marker", "path": "'1'", "type": "string"}
            ]}]
        });
        let filtered_on_data = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "where": [{"path": "gender = 'female'"}],
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"}
            ]}]
        });
        let single_query = |label: &str, view: Value| NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".to_string(),
                display: label.to_string(),
                labels: vec![label.to_string()],
                source: NativeRelationSource::View(view),
                slice: None,
            }],
            sql: format!("SELECT COUNT(*) FROM {label}"),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 10,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export: false,
        };

        let pg_id = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &single_query("p", id_only.clone()),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            pg_id
                .sql
                .contains("\"__sof_node_0\" AS (SELECT \"c0\" AS \"id\" FROM \"__sof_raw_0\")"),
            "single-relation id-only view should omit generate_series barrier:\n{}",
            pg_id.sql
        );

        let pg_const = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &single_query("o", const_only.clone()),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            pg_const
                .sql
                .contains("\"__sof_node_0\" AS (SELECT \"c0\" AS \"marker\" FROM \"__sof_raw_0\")"),
            "single-relation constant-only view should omit generate_series barrier:\n{}",
            pg_const.sql
        );

        let pg_filtered = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &single_query("f", filtered_on_data),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            pg_filtered.sql.contains("pg_catalog.generate_series(1, 1)"),
            "view with WHERE reading r.data must keep generate_series barrier:\n{}",
            pg_filtered.sql
        );

        // Multi-relation query must KEEP the barrier even on an id-only view
        // to avoid join-selectivity underestimates from `resources.id`'s
        // table-wide ndistinct=-1.
        let joined_query = NativeSqlQuery {
            relations: vec![
                NativeRelation {
                    name: "__sof_node_0".to_string(),
                    display: "p".to_string(),
                    labels: vec!["p".to_string()],
                    source: NativeRelationSource::View(id_only),
                    slice: None,
                },
                NativeRelation {
                    name: "__sof_node_1".to_string(),
                    display: "o".to_string(),
                    labels: vec!["o".to_string()],
                    source: NativeRelationSource::View(const_only),
                    slice: None,
                },
            ],
            sql: "SELECT p.id, COUNT(o.marker) FROM p LEFT JOIN o ON o.marker = p.id GROUP BY 1"
                .to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 10,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export: false,
        };
        let pg_joined = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &joined_query,
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            pg_joined.sql.contains("pg_catalog.generate_series(1, 1)"),
            "multi-relation query must keep generate_series barrier on id-only views:\n{}",
            pg_joined.sql
        );
    }

    #[tokio::test]
    async fn cte_materialization_applies_only_to_non_peek_non_export_non_sliced_postgres() {
        let orders = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "ServiceRequest",
            "status": "active",
            "select": [{"column": [
                {"name": "order_id", "path": "id", "type": "id"},
                {"name": "stay_id", "path": "encounter.getReferenceKey()", "type": "string"},
                {"name": "ordered_at", "path": "authoredOn", "type": "dateTime"}
            ]}]
        });
        let stays = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Encounter",
            "status": "active",
            "select": [{"column": [
                {"name": "stay_id", "path": "id", "type": "id"},
                {"name": "discharged_at", "path": "period.end", "type": "dateTime"}
            ]}]
        });
        let sql = "\
            WITH parsed AS ( \
                SELECT o.order_id, o.stay_id, \
                       CASE WHEN regexp_like(o.ordered_at, '^20[0-9]{2}') THEN CAST(o.ordered_at AS TIMESTAMPTZ) END AS ordered_ts, \
                       CASE WHEN regexp_like(s.discharged_at, '^20[0-9]{2}') THEN CAST(s.discharged_at AS TIMESTAMPTZ) END AS discharged_ts \
                FROM orders o JOIN stays s ON s.stay_id = o.stay_id \
            ), \
            filtered AS (SELECT * FROM parsed WHERE ordered_ts < discharged_ts) \
            SELECT count(*), min(discharged_ts - ordered_ts) FROM filtered";
        let base_query =
            |peek: bool, export: bool, slice: Option<crate::core::sof_runner::ViewSlice>| {
                NativeSqlQuery {
                    relations: vec![
                        NativeRelation {
                            name: "__sof_node_0".to_string(),
                            display: "orders".to_string(),
                            labels: vec!["orders".to_string()],
                            source: NativeRelationSource::View(orders.clone()),
                            slice,
                        },
                        NativeRelation {
                            name: "__sof_node_1".to_string(),
                            display: "stays".to_string(),
                            labels: vec!["stays".to_string()],
                            source: NativeRelationSource::View(stays.clone()),
                            slice: None,
                        },
                    ],
                    sql: sql.to_string(),
                    bindings: Vec::new(),
                    filters: ViewFilters::default(),
                    max_rows: 100,
                    timeout: std::time::Duration::from_secs(30),
                    peek,
                    peek_order: crate::core::sof_runner::PeekOrder::Preserve,
                    export,
                }
            };

        let pg_full = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &base_query(false, false, None),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            pg_full.sql.contains("parsed AS MATERIALIZED ("),
            "full non-peek PG query should materialize eligible join+regex CTE:\n{}",
            pg_full.sql
        );

        let pg_peek = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &base_query(true, false, None),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            !pg_peek.sql.contains("AS MATERIALIZED"),
            "peek query must never materialize CTEs:\n{}",
            pg_peek.sql
        );

        let pg_export = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &base_query(false, true, None),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            !pg_export.sql.contains("AS MATERIALIZED"),
            "export query must never materialize CTEs:\n{}",
            pg_export.sql
        );

        let pg_sliced = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &base_query(
                false,
                false,
                Some(crate::core::sof_runner::ViewSlice::Range {
                    after: "a".to_string(),
                    through: "z".to_string(),
                }),
            ),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            !pg_sliced.sql.contains("AS MATERIALIZED"),
            "sliced query must never materialize CTEs:\n{}",
            pg_sliced.sql
        );

        // A Library's SQL may not call `regexp_like` on SQLite (#3397), so the
        // SQLite case keeps the same CTE shape with `LIKE`.
        let mut sqlite_query = base_query(false, false, None);
        sqlite_query.sql = sql
            .replace(
                "regexp_like(o.ordered_at, '^20[0-9]{2}')",
                "o.ordered_at LIKE '20%'",
            )
            .replace(
                "regexp_like(s.discharged_at, '^20[0-9]{2}')",
                "s.discharged_at LIKE '20%'",
            );
        assert!(!sqlite_query.sql.contains("regexp_like"));
        let sqlite_full = compose(
            SqlDialect::Sqlite,
            FhirVersion::default_enabled(),
            "t",
            &sqlite_query,
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            !sqlite_full.sql.contains("AS MATERIALIZED"),
            "SQLite query must never materialize CTEs:\n{}",
            sqlite_full.sql
        );
    }

    #[tokio::test]
    async fn double_eager_agg_applies_only_to_non_peek_non_export_non_sliced_postgres() {
        let obs = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "subject_id", "path": "subject.reference", "type": "string"},
                {"name": "category_code", "path": "category.coding.first().code", "type": "code"}
            ]}]
        });
        let proc = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Procedure",
            "status": "active",
            "select": [{"column": [
                {"name": "subject_id", "path": "subject.reference", "type": "string"}
            ]}]
        });
        let sql = "SELECT o.category_code, COUNT(*) AS n \
                   FROM obs o JOIN proc p ON p.subject_id = o.subject_id \
                   GROUP BY o.category_code";
        let make = |peek: bool, export: bool, slice: Option<crate::core::sof_runner::ViewSlice>| {
            NativeSqlQuery {
                relations: vec![
                    NativeRelation {
                        name: "__sof_node_0".to_string(),
                        display: "obs".to_string(),
                        labels: vec!["obs".to_string()],
                        source: NativeRelationSource::View(obs.clone()),
                        slice,
                    },
                    NativeRelation {
                        name: "__sof_node_1".to_string(),
                        display: "proc".to_string(),
                        labels: vec!["proc".to_string()],
                        source: NativeRelationSource::View(proc.clone()),
                        slice: None,
                    },
                ],
                sql: sql.to_string(),
                bindings: Vec::new(),
                filters: ViewFilters::default(),
                max_rows: 100,
                timeout: std::time::Duration::from_secs(30),
                peek,
                peek_order: crate::core::sof_runner::PeekOrder::Preserve,
                export,
            }
        };

        let pg_full = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &make(false, false, None),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            pg_full.sql.contains("\"__sof_ea_g\"") && pg_full.sql.contains("\"__sof_ea_m\""),
            "full PG grouped COUNT(*) join should apply double eager agg:\n{}",
            pg_full.sql
        );

        for (label, dialect, q) in [
            ("peek", SqlDialect::Postgres, make(true, false, None)),
            ("export", SqlDialect::Postgres, make(false, true, None)),
            (
                "sliced",
                SqlDialect::Postgres,
                make(
                    false,
                    false,
                    Some(crate::core::sof_runner::ViewSlice::Range {
                        after: "a".into(),
                        through: "z".into(),
                    }),
                ),
            ),
            ("sqlite", SqlDialect::Sqlite, make(false, false, None)),
        ] {
            let composed = compose(
                dialect,
                FhirVersion::default_enabled(),
                "t",
                &q,
                |_| async { Ok(Vec::new()) },
            )
            .await
            .unwrap();
            assert!(
                !composed.sql.contains("__sof_ea_g"),
                "{label} must never apply double eager agg:\n{}",
                composed.sql
            );
        }
    }

    #[tokio::test]
    async fn self_join_on_single_zero_data_view_keeps_generate_series_barrier() {
        let id_only_view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "name": "p",
            "resource": "Patient",
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let make = |sql: &str| NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "p".to_string(),
                labels: vec!["p".to_string()],
                source: NativeRelationSource::View(id_only_view.clone()),
                slice: None,
            }],
            sql: sql.to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export: false,
        };

        // Single unjoined scan omits the barrier for direct Index-Only Scan.
        let single = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &make("SELECT COUNT(*) FROM p"),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            !single.sql.contains("generate_series(1, 1)"),
            "unjoined single-view COUNT(*) should omit barrier:\n{}",
            single.sql
        );

        // Self-join and CTE self-join over the single relation must keep the barrier.
        for joined_sql in [
            "SELECT COUNT(*) FROM p a JOIN p b ON a.id = b.id",
            "WITH q AS NOT MATERIALIZED (SELECT id FROM p) SELECT COUNT(*) FROM q a JOIN q b ON a.id = lower(b.id)",
        ] {
            let joined = compose(
                SqlDialect::Postgres,
                FhirVersion::default_enabled(),
                "t",
                &make(joined_sql),
                |_| async { Ok(Vec::new()) },
            )
            .await
            .unwrap();
            assert!(
                joined.sql.contains("generate_series(1, 1)"),
                "joined query over single zero-data view must keep barrier:\n{joined_sql}\n{}",
                joined.sql
            );
            assert!(joined.has_join, "joined query must set has_join=true");
        }
        assert!(
            !single.has_join,
            "single-table COUNT(*) must keep has_join=false"
        );
    }

    #[tokio::test]
    async fn composed_has_join_propagates_from_dependency_sql_views() {
        let view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Patient",
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let query = NativeSqlQuery {
            relations: vec![
                NativeRelation {
                    name: "__sof_node_0".to_string(),
                    display: "p".to_string(),
                    labels: vec!["p".to_string()],
                    source: NativeRelationSource::View(view),
                    slice: None,
                },
                NativeRelation {
                    name: "__sof_node_1".to_string(),
                    display: "joined_sv".to_string(),
                    labels: vec!["joined_sv".to_string()],
                    source: NativeRelationSource::Sql(
                        "SELECT a.id FROM p a JOIN p b ON a.id = b.id".to_string(),
                    ),
                    slice: None,
                },
            ],
            sql: "SELECT COUNT(*) FROM joined_sv".to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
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
        .unwrap();
        assert!(
            composed.has_join,
            "join inside dependency SqlView must propagate to ComposedQuery::has_join"
        );
    }

    #[tokio::test]
    async fn sql_code_prefilter_fallback_emits_byte_identical_sql_and_skips_non_code_queries() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let enc_view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Encounter",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "class_code", "path": "class.code", "type": "code"}
            ]}]
        });
        let obs_view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Observation",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "encounter_reference", "path": "encounter.reference"},
                {"name": "code_coding_code", "path": "code.coding.first().code"}
            ]}]
        });
        let mk_query = |sql: &str, export: bool| NativeSqlQuery {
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
            ],
            sql: sql.to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export,
        };

        // 1. Multi-table query with selective code predicate:
        //    - Default off (`multitable_prefilter = false`): never enters prefilter path or probes.
        //    - Opt-in (`multitable_prefilter = true`): probe fires once, and returning `None`
        //      (exceeded_cap fallback) emits the EXACT same SQL & params as `export = true`
        //      (which skips probing entirely).
        let code_sql = "SELECT e.class_code, count(*) AS n \
                        FROM observations o JOIN encounters e ON o.encounter_reference = 'Encounter/' || e.id \
                        WHERE o.code_coding_code = '96574-9' GROUP BY 1";
        let code_q = mk_query(code_sql, false);
        let export_code_q = mk_query(code_sql, true);
        #[cfg(any(feature = "postgres", feature = "sqlite"))]
        {
            assert!(!query_may_prefilter(SqlDialect::Postgres, &code_q, false));
            assert!(query_may_prefilter(SqlDialect::Postgres, &code_q, true));
            assert!(!query_may_prefilter(
                SqlDialect::Postgres,
                &export_code_q,
                true
            ));
        }
        let default_probes = AtomicUsize::new(0);
        let _ = compose_with_options(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &code_q,
            ComposeOptions::default(),
            |_| async { Ok(Vec::new()) },
            |_| {
                default_probes.fetch_add(1, Ordering::Relaxed);
                async { Ok(None) }
            },
        )
        .await
        .unwrap();
        assert_eq!(default_probes.load(Ordering::Relaxed), 0);

        let probes = AtomicUsize::new(0);
        let fallback = compose_with_options(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &code_q,
            ComposeOptions {
                multitable_prefilter: true,
                ..ComposeOptions::default()
            },
            |_| async { Ok(Vec::new()) },
            |cand| {
                probes.fetch_add(1, Ordering::Relaxed);
                assert_eq!(cand.resource_type, "Observation");
                assert_eq!(cand.codes, vec!["96574-9".to_string()]);
                async { Ok(None) }
            },
        )
        .await
        .unwrap();
        assert_eq!(probes.load(Ordering::Relaxed), 1);

        let export_probes = AtomicUsize::new(0);
        let export_q = compose_with_options(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &export_code_q,
            ComposeOptions {
                multitable_prefilter: true,
                ..ComposeOptions::default()
            },
            |_| async { Ok(Vec::new()) },
            |_| {
                export_probes.fetch_add(1, Ordering::Relaxed);
                async { Ok(None) }
            },
        )
        .await
        .unwrap();
        assert_eq!(export_probes.load(Ordering::Relaxed), 0);
        assert_eq!(fallback.sql, export_q.sql);
        assert_eq!(fallback.params.len(), export_q.params.len());
        assert!(
            !fallback.sql.contains("ANY("),
            "fallback must not inject ANY(): {}",
            fallback.sql
        );

        // 2. Non-code multi-table query must NEVER enter the prefilter path or
        //    invoke resolve_prefilter.
        let non_code_sql = "SELECT e.class_code, count(*) AS n \
                            FROM observations o JOIN encounters e ON o.encounter_reference = 'Encounter/' || e.id \
                            WHERE e.class_code = 'IMP' GROUP BY 1";
        let non_code_q = mk_query(non_code_sql, false);
        #[cfg(any(feature = "postgres", feature = "sqlite"))]
        assert!(!query_may_prefilter(
            SqlDialect::Postgres,
            &non_code_q,
            true
        ));
        let non_code_probes = AtomicUsize::new(0);
        let _ = compose_with_options(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &non_code_q,
            ComposeOptions {
                multitable_prefilter: true,
                ..ComposeOptions::default()
            },
            |_| async { Ok(Vec::new()) },
            |_| {
                non_code_probes.fetch_add(1, Ordering::Relaxed);
                async { Ok(None) }
            },
        )
        .await
        .unwrap();
        assert_eq!(non_code_probes.load(Ordering::Relaxed), 0);

        // 3. Under opt-in, a statement refused by the SQL validator (e.g.
        //    forbidden function `current_setting`) must NOT enter the prefilter
        //    path so zero DB probes run before returning 400.
        let forbidden_q = mk_query(
            "SELECT current_setting('server_version') AS v \
             FROM observations o JOIN encounters e ON o.encounter_reference = 'Encounter/' || e.id \
             WHERE o.code_coding_code = '96574-9'",
            false,
        );
        #[cfg(any(feature = "postgres", feature = "sqlite"))]
        assert!(
            !query_may_prefilter(SqlDialect::Postgres, &forbidden_q, true),
            "invalid/forbidden statement must bypass prefilter probes"
        );
    }

    #[tokio::test]
    async fn default_single_table_sql_code_prefilter_runs_when_multitable_is_disabled() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let typed_obs = serde_json::json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Observation",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code", "path": "code.coding.first().code", "type": "code"}
            ]}]
        });
        let single_q = NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "obs".to_string(),
                labels: vec!["obs".to_string()],
                source: NativeRelationSource::View(typed_obs),
                slice: None,
            }],
            sql: "SELECT id FROM obs WHERE code = '5905-5'".to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export: false,
        };

        #[cfg(any(feature = "postgres", feature = "sqlite"))]
        {
            assert!(
                query_may_prefilter(SqlDialect::Postgres, &single_q, false),
                "default single-table SQL code prefilter must remain active on PostgreSQL"
            );
            assert!(
                query_may_prefilter(SqlDialect::Sqlite, &single_q, false),
                "default single-table SQL code prefilter must remain active on SQLite"
            );
        }

        let probes = AtomicUsize::new(0);
        let composed = compose_with_options(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &single_q,
            ComposeOptions::default(),
            |_| async { Ok(Vec::new()) },
            |cand| {
                probes.fetch_add(1, Ordering::Relaxed);
                assert_eq!(cand.resource_type, "Observation");
                assert_eq!(cand.field_name, "code");
                assert_eq!(cand.param_name, "code");
                assert_eq!(cand.codes, vec!["5905-5".to_string()]);
                assert_eq!(cand.system, None);
                async { Ok(Some(vec!["obs-1".to_string()])) }
            },
        )
        .await
        .unwrap();
        assert_eq!(probes.load(Ordering::Relaxed), 1);
        assert!(
            composed.sql.contains("ANY("),
            "default single-table prefilter must inject ANY() when resolved: {}",
            composed.sql
        );
    }

    #[tokio::test]
    async fn decorrelate_select_subqueries_applies_only_when_opted_in_on_full_postgres_queries() {
        let enc_view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Encounter",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "subject_reference", "path": "subject.reference", "type": "string"}
            ]}]
        });
        let obs_view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "encounter_reference", "path": "encounter.reference", "type": "string"},
                {"name": "code", "path": "code.coding.first().code", "type": "code"}
            ]}]
        });
        let sql = "\
            WITH idx AS (SELECT e.id, e.subject_reference FROM enc AS e) \
            SELECT i.*, \
              EXISTS (SELECT 1 FROM obs AS o WHERE o.encounter_reference = 'Encounter/' || i.id) AS has_obs \
            FROM idx AS i";
        let make = |peek: bool, export: bool, slice: Option<crate::core::sof_runner::ViewSlice>| {
            NativeSqlQuery {
                relations: vec![
                    NativeRelation {
                        name: "__sof_node_0".to_string(),
                        display: "enc".to_string(),
                        labels: vec!["enc".to_string()],
                        source: NativeRelationSource::View(enc_view.clone()),
                        slice,
                    },
                    NativeRelation {
                        name: "__sof_node_1".to_string(),
                        display: "obs".to_string(),
                        labels: vec!["obs".to_string()],
                        source: NativeRelationSource::View(obs_view.clone()),
                        slice: None,
                    },
                ],
                sql: sql.to_string(),
                bindings: Vec::new(),
                filters: ViewFilters::default(),
                max_rows: 100,
                timeout: std::time::Duration::from_secs(30),
                peek,
                peek_order: crate::core::sof_runner::PeekOrder::Preserve,
                export,
            }
        };

        // (run, dialect, opted in, peek, export, slice, expect decorrelation)
        let range = || crate::core::sof_runner::ViewSlice::Range {
            after: "a".to_string(),
            through: "z".to_string(),
        };
        let on = ComposeOptions {
            decorrelate: true,
            ..ComposeOptions::default()
        };
        let off = ComposeOptions {
            decorrelate: false,
            ..ComposeOptions::default()
        };
        let runs = [
            (
                "full PG",
                SqlDialect::Postgres,
                on,
                false,
                false,
                None,
                true,
            ),
            (
                "full PG, not opted in",
                SqlDialect::Postgres,
                off,
                false,
                false,
                None,
                false,
            ),
            (
                "full PG, default options",
                SqlDialect::Postgres,
                ComposeOptions::default(),
                false,
                false,
                None,
                false,
            ),
            (
                "peek PG",
                SqlDialect::Postgres,
                on,
                true,
                false,
                None,
                false,
            ),
            (
                "export PG",
                SqlDialect::Postgres,
                on,
                false,
                true,
                None,
                false,
            ),
            (
                "sliced PG",
                SqlDialect::Postgres,
                on,
                false,
                false,
                Some(range()),
                false,
            ),
            ("SQLite", SqlDialect::Sqlite, on, false, false, None, false),
        ];
        for (run, dialect, options, peek, export, slice, decorrelated) in runs {
            let composed = compose_with_options(
                dialect,
                FhirVersion::default_enabled(),
                "t",
                &make(peek, export, slice),
                options,
                |_| async { Ok(Vec::new()) },
                |_| async { Ok(None) },
            )
            .await
            .unwrap();
            assert_eq!(
                composed.decorrelated, decorrelated,
                "{run}: ComposedQuery::decorrelated"
            );
            if decorrelated {
                assert!(
                    composed.sql.contains("\"__sof_dc_o0\" AS MATERIALIZED")
                        && composed.sql.contains("\"__sof_dc_ex1\"")
                        && !composed.sql.contains("EXISTS"),
                    "{run} query must decorrelate SELECT EXISTS:\n{}",
                    composed.sql
                );
            } else {
                assert!(
                    !composed.sql.contains("__sof_dc_"),
                    "{run} query must not decorrelate:\n{}",
                    composed.sql
                );
            }
        }

        // `compose` takes no options: it must compose the statement as written.
        let as_written = compose(
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
            "t",
            &make(false, false, None),
            |_| async { Ok(Vec::new()) },
        )
        .await
        .unwrap();
        assert!(
            !as_written.decorrelated
                && as_written.sql.contains("EXISTS")
                && !as_written.sql.contains("__sof_dc_"),
            "compose() must not decorrelate:\n{}",
            as_written.sql
        );
    }

    /// A dependency SQL View may read only labels whose CTE precedes its own.
    /// Its own label, or a later relation's, is not defined yet where its CTE
    /// stands, so in a non-recursive `WITH` PostgreSQL would resolve the name
    /// to a stored table (`login_sessions`, `resource_history`, a catalog
    /// view) and skip the tenant filter.
    #[tokio::test]
    async fn sql_view_cannot_read_its_own_or_a_later_label() {
        let view = serde_json::json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Patient",
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let sql_view = |index: usize, label: &str, sql: &str| NativeRelation {
            name: format!("__sof_node_{index}"),
            display: label.to_string(),
            labels: vec![label.to_string()],
            source: NativeRelationSource::Sql(sql.to_string()),
            slice: None,
        };
        let make = |relations: Vec<NativeRelation>, sql: &str| NativeSqlQuery {
            relations,
            sql: sql.to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export: false,
        };
        let leaf = || NativeRelation {
            name: "__sof_node_0".to_string(),
            display: "p".to_string(),
            labels: vec!["p".to_string()],
            source: NativeRelationSource::View(view.clone()),
            slice: None,
        };
        // Each query with the refused SQL View and the table it names.
        let cases = [
            // Its own label.
            (
                make(
                    vec![sql_view(
                        0,
                        "login_sessions",
                        "SELECT * FROM login_sessions",
                    )],
                    "SELECT * FROM login_sessions",
                ),
                "login_sessions",
                "login_sessions",
            ),
            // The label of a relation after it.
            (
                make(
                    vec![
                        sql_view(0, "a", "SELECT * FROM resource_history"),
                        sql_view(1, "resource_history", "SELECT 1 AS x"),
                    ],
                    "SELECT * FROM a",
                ),
                "a",
                "resource_history",
            ),
            // The same under the subject's WITH RECURSIVE.
            (
                make(
                    vec![sql_view(0, "tenants", "SELECT * FROM tenants")],
                    "WITH RECURSIVE q AS (SELECT * FROM tenants) SELECT * FROM q",
                ),
                "tenants",
                "tenants",
            ),
            // The second label of a relation with two.
            (
                make(
                    vec![NativeRelation {
                        labels: vec!["first".to_string(), "second".to_string()],
                        ..sql_view(0, "first", "SELECT * FROM second")
                    }],
                    "SELECT * FROM first",
                ),
                "first",
                "second",
            ),
        ];
        for dialect in [SqlDialect::Postgres, SqlDialect::Sqlite] {
            for (query, display, table) in &cases {
                let error = compose(
                    dialect,
                    FhirVersion::default_enabled(),
                    "t",
                    query,
                    |_| async { Ok(Vec::new()) },
                )
                .await
                .expect_err("a self or forward label reference must be refused");
                assert!(
                    matches!(
                        &error,
                        SqlQueryError::Unsupported(m)
                            if m.starts_with(&format!("SQL View '{display}': table '{table}' "))
                                && m.contains("this SQL View cannot read it")
                    ),
                    "{dialect:?}: {error:?}"
                );
            }
            // A table that is no label at all keeps the undeclared message.
            let error = compose(
                dialect,
                FhirVersion::default_enabled(),
                "t",
                &make(
                    vec![leaf(), sql_view(1, "ids", "SELECT * FROM resources")],
                    "SELECT * FROM ids",
                ),
                |_| async { Ok(Vec::new()) },
            )
            .await
            .expect_err("an undeclared table must be refused");
            assert!(
                matches!(
                    &error,
                    SqlQueryError::Unsupported(m)
                        if m.starts_with("SQL View 'ids': ")
                            && m.contains("'resources' is not a label this Library declares")
                ),
                "{dialect:?}: {error:?}"
            );
            // A label defined before the SQL View is still readable. A relation
            // carries no edges, so this holds whether or not the SQL View lists
            // the artifact in its own relatedArtifact.
            let composed = compose(
                dialect,
                FhirVersion::default_enabled(),
                "t",
                &make(
                    vec![leaf(), sql_view(1, "ids", "SELECT id FROM p")],
                    "SELECT * FROM ids",
                ),
                |_| async { Ok(Vec::new()) },
            )
            .await
            .unwrap();
            assert!(
                composed.sql.contains("SELECT id FROM p"),
                "{}",
                composed.sql
            );
        }
    }

    /// On PostgreSQL a label `Obs` is found as `obs`, `OBS` and `"Obs"`, so
    /// each of those from the SQL View labelled `Obs` names its own label;
    /// `"OBS"` is another name, which nothing declares.
    #[tokio::test]
    async fn postgres_own_mixed_case_label_is_recognized_in_every_readable_form() {
        for (table, own_label) in [
            ("obs", true),
            ("OBS", true),
            ("\"Obs\"", true),
            ("\"OBS\"", false),
        ] {
            let query = NativeSqlQuery {
                relations: vec![NativeRelation {
                    name: "__sof_node_0".to_string(),
                    display: "Obs".to_string(),
                    labels: vec!["Obs".to_string()],
                    source: NativeRelationSource::Sql(format!("SELECT * FROM {table}")),
                    slice: None,
                }],
                sql: "SELECT * FROM obs".to_string(),
                bindings: Vec::new(),
                filters: ViewFilters::default(),
                max_rows: 100,
                timeout: std::time::Duration::from_secs(30),
                peek: false,
                peek_order: crate::core::sof_runner::PeekOrder::Preserve,
                export: false,
            };
            let error = compose(
                SqlDialect::Postgres,
                FhirVersion::default_enabled(),
                "t",
                &query,
                |_| async { Ok(Vec::new()) },
            )
            .await
            .expect_err("a SQL View cannot read its own label");
            let reason = if own_label {
                "this SQL View cannot read it"
            } else {
                "is not a label this Library declares"
            };
            assert!(
                matches!(
                    &error,
                    SqlQueryError::Unsupported(m)
                        if m.starts_with(&format!("SQL View 'Obs': table '{table}' "))
                            && m.contains(reason)
                ),
                "{table}: {error:?}"
            );
        }
    }

    /// A relation over one Patient view, under `labels`.
    fn labelled_view(index: usize, labels: &[&str]) -> NativeRelation {
        NativeRelation {
            name: format!("__sof_node_{index}"),
            display: format!("view{index}"),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            source: NativeRelationSource::View(serde_json::json!({
                "resourceType": "ViewDefinition",
                "status": "active",
                "resource": "Patient",
                "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
            })),
            slice: None,
        }
    }

    fn query_over(relations: Vec<NativeRelation>, sql: &str) -> NativeSqlQuery {
        NativeSqlQuery {
            relations,
            sql: sql.to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: std::time::Duration::from_secs(30),
            peek: false,
            peek_order: crate::core::sof_runner::PeekOrder::Preserve,
            export: false,
        }
    }

    /// One artifact labelled `OBS` in one Library and `Obs` in another: every
    /// declared spelling is found, and no table name is defined twice.
    #[tokio::test]
    async fn labels_of_one_relation_differing_only_in_case_are_each_defined_once() {
        for (dialect, defined, refused) in [
            (
                SqlDialect::Postgres,
                &["obs", "OBS", "Obs"][..],
                &["\"oBS\""][..],
            ),
            (SqlDialect::Sqlite, &["obs"][..], &[][..]),
        ] {
            let run = |table: &str| {
                let query = query_over(
                    vec![labelled_view(0, &["OBS", "Obs"])],
                    &format!("SELECT id FROM {table}"),
                );
                async move {
                    let valid = query_sql_passes_validation(dialect, &query);
                    let composed = compose(
                        dialect,
                        FhirVersion::default_enabled(),
                        "t",
                        &query,
                        |_| async { Ok(Vec::new()) },
                    )
                    .await;
                    assert_eq!(valid, composed.is_ok(), "{dialect:?}: {:?}", query.sql);
                    composed
                }
            };
            for table in ["obs", "oBs", "\"obs\"", "\"Obs\"", "\"OBS\""] {
                let sql = run(table).await.expect(table).sql;
                for key in defined {
                    let cte = format!("\"{key}\" AS (SELECT * FROM \"__sof_node_0\")");
                    assert_eq!(sql.matches(&cte).count(), 1, "{dialect:?} {key}: {sql}");
                }
                assert_eq!(
                    sql.matches("AS (SELECT * FROM \"__sof_node_0\")").count(),
                    defined.len(),
                    "{dialect:?}: {sql}"
                );
            }
            for table in refused {
                assert!(run(table).await.is_err(), "{dialect:?} {table}");
            }
        }
    }

    /// Two relations whose labels are one table name are refused: skipping
    /// the second would read the first one's rows under its name.
    #[tokio::test]
    async fn labels_of_two_relations_differing_only_in_case_are_refused() {
        for dialect in [SqlDialect::Postgres, SqlDialect::Sqlite] {
            for second in ["Obs", "obs", "OBS"] {
                let query = query_over(
                    vec![labelled_view(0, &["Obs"]), labelled_view(1, &[second])],
                    "SELECT id FROM obs",
                );
                assert!(!query_sql_passes_validation(dialect, &query));
                let error = compose(
                    dialect,
                    FhirVersion::default_enabled(),
                    "t",
                    &query,
                    |_| async { Ok(Vec::new()) },
                )
                .await
                .expect_err("one table name for two relations");
                assert!(
                    matches!(&error, SqlQueryError::MalformedLibrary(m)
                        if *m == duplicate_label_message("Obs", second)),
                    "{dialect:?} {second}: {error:?}"
                );
            }
        }
    }
}
