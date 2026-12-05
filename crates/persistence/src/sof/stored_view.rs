//! The SQL that keeps a stored copy of a ViewDefinition's rows in PostgreSQL.
//!
//! A SQL Query reads its `depends-on` ViewDefinitions as common table
//! expressions over the `resources` table (see `native_query`), so every run
//! extracts every column from every JSON document again. A stored view is the
//! same rows kept in an ordinary table: one row per row of the view, the
//! columns already typed as a query sees them, plus the id of the resource
//! each row came from.
//!
//! This module only writes SQL text. [`plan_stored_view`] compiles a
//! ViewDefinition with the compiler the live path uses and returns:
//!
//! - the columns of the table,
//! - `fill_sql`, which inserts the rows of every resource (no parameters), and
//! - `maintain_sql`, which replaces the rows of the resources whose ids are
//!   bound as `$1` (a `text[]`). It deletes and inserts in ONE statement, so
//!   both halves read one snapshot: a resource committed between two separate
//!   statements would otherwise have its rows inserted twice.
//!
//! Neither statement has any other parameter: the tenant, the resource type
//! and the view's constants are written into the text as literals, because a
//! trigger function runs `maintain_sql` and has nothing to bind them from.
//!
//! What creates the table and runs these statements is
//! `backends::postgres::sof_views`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use helios_fhir::FhirVersion;
use helios_sof::sqlquery::{ColumnFhirType, TableSchema};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::core::sof_runner::{SofError, ViewFilters};

use super::compiler::SqlDialect;
use super::dialect::pg_string_literal;
use super::emit::strip_trailing_order_by;
use super::ir::LitValue;
use super::native_query::{map_slots, sql_type, typed_column};
use super::runtime::{PreparedSqlRun, RuntimeParam, SqlRunPlan};

/// Name of the column added to the view to carry the resource id. A
/// ViewDefinition that declares a column of this name is not stored.
const RESOURCE_KEY_COLUMN: &str = "hfs_stored_view_resource_key";

/// Column of a stored view table holding the id of the resource a row came
/// from.
pub(crate) const RID: &str = "rid";

/// Schema holding one table per stored view. Nothing else lives in it, and a
/// SQL Query cannot name it: its SQL may only read single-part names.
pub(crate) const SCHEMA: &str = "hfs_sof_views";

/// The catalog: one row per ViewDefinition the server keeps (or tried to
/// keep) a stored copy of.
pub(crate) const CATALOG_TABLE: &str = "sof_stored_views";

/// Resource ids written while a view's table was being filled, replayed
/// before the table is first read.
pub(crate) const PENDING_TABLE: &str = "sof_stored_view_pending";

/// One row per (tenant, resource type) written by a transaction that skipped
/// view maintenance (a bulk load). While a row exists, the stored views of
/// that type are not read; a rebuild removes it.
pub(crate) const STALE_TABLE: &str = "sof_stored_view_stale";

/// Transaction setting a bulk load turns `on` to skip view maintenance.
pub(crate) const DEFER_SETTING: &str = "hfs.sof_views_defer";

/// Channel the triggers notify when a transaction wrote a ViewDefinition.
pub(crate) const NOTIFY_CHANNEL: &str = "hfs_sof_views";

/// What a backend shares with its clones and its SQL-on-FHIR runners about
/// stored views.
#[derive(Debug, Default)]
pub(crate) struct StoredViewsState {
    /// Set once the catalog and triggers are installed; SQL Queries read
    /// stored views only then.
    enabled: AtomicBool,
    /// How long after a ViewDefinition was written a SQL Query waits for its
    /// table, in milliseconds; 0 never waits.
    wait_ms: AtomicU64,
    /// Signalled when a reconcile pass has work before its interval is up.
    wake: tokio::sync::Notify,
}

impl StoredViewsState {
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn wait(&self) -> Duration {
        Duration::from_millis(self.wait_ms.load(Ordering::Relaxed))
    }

    pub(crate) fn set_wait(&self, wait: Duration) {
        let ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        self.wait_ms.store(ms, Ordering::Relaxed);
    }

    /// Asks for a reconcile pass. Kept until one is asked for next, so a
    /// request made during a pass starts another.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    pub(crate) async fn woken(&self) {
        self.wake.notified().await;
    }
}

/// The table of a stored view, schema-qualified and quoted.
pub(crate) fn qualified_table(name: &str) -> String {
    format!("{SCHEMA}.\"{}\"", name.replace('"', ""))
}

/// The function that maintains the table `name`, schema-qualified and
/// quoted. The trigger function derives the same name from the catalog's
/// `table_name`.
pub(crate) fn maintain_function(name: &str) -> String {
    format!("{SCHEMA}.\"{}{MAINTAIN_SUFFIX}\"", name.replace('"', ""))
}

/// Appended to a table name to name its maintenance function.
pub(crate) const MAINTAIN_SUFFIX: &str = "_maintain";

/// One column of a stored view table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredColumn {
    /// The ViewDefinition column's name.
    pub name: String,
    /// The column's PostgreSQL type: what a SQL Query sees for it.
    pub sql_type: &'static str,
}

impl StoredColumn {
    /// The table column holding the view column at `position`. Positional,
    /// so no ViewDefinition column name can collide with [`RID`].
    pub(crate) fn storage_name(position: usize) -> String {
        format!("c{position}")
    }
}

/// Everything needed to create and maintain the stored copy of one view.
#[derive(Debug, Clone)]
pub(crate) struct StoredViewPlan {
    /// The resource type the view reads.
    pub resource_type: String,
    /// Columns in table order.
    pub columns: Vec<StoredColumn>,
    /// `SELECT` of `(rid, c0, c1, ...)` for every resource. No parameters.
    select_all: String,
    /// The same for the resources whose ids are `$1::text[]`.
    select_ids: String,
}

impl StoredViewPlan {
    fn column_list(&self) -> String {
        let mut names = vec![RID.to_string()];
        names.extend((0..self.columns.len()).map(StoredColumn::storage_name));
        names.join(", ")
    }

    /// `CREATE TABLE` for `table` (schema-qualified, already quoted).
    pub(crate) fn create_table_sql(&self, table: &str) -> String {
        let mut columns = vec![format!("{RID} text NOT NULL")];
        columns.extend(
            self.columns
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{} {}", StoredColumn::storage_name(i), c.sql_type)),
        );
        format!("CREATE TABLE {table} ({})", columns.join(", "))
    }

    /// Inserts the rows of every resource into `table`.
    pub(crate) fn fill_sql(&self, table: &str) -> String {
        format!(
            "INSERT INTO {table} ({})\n{}",
            self.column_list(),
            self.select_all
        )
    }

    /// Replaces the rows of the resources in `$1::text[]`.
    pub(crate) fn maintain_sql(&self, table: &str) -> String {
        format!(
            "WITH removed AS (DELETE FROM {table} WHERE {RID} = ANY($1::text[]))\n\
             INSERT INTO {table} ({})\n{}",
            self.column_list(),
            self.select_ids
        )
    }

    /// `CREATE FUNCTION` of [`maintain_function`]`(table_name)`, which takes
    /// the resource ids as `text[]` and runs [`Self::maintain_sql`].
    ///
    /// The statement is static SQL of a PL/pgSQL function so that each
    /// session plans it once: run as dynamic SQL from the trigger it was
    /// planned on every write, which cost several times its execution.
    pub(crate) fn create_maintain_function_sql(&self, table_name: &str) -> String {
        let body = self.maintain_sql(&qualified_table(table_name));
        // A tag the body cannot contain.
        let mut tag = String::from("hfs_view");
        while body.contains(&format!("${tag}$")) {
            tag.push('_');
        }
        format!(
            "CREATE FUNCTION {}(text[]) RETURNS void\nLANGUAGE plpgsql AS ${tag}$\nBEGIN\n{body};\nEND\n${tag}$",
            maintain_function(table_name)
        )
    }

    /// Identifies the generated SQL: two plans with the same value keep a
    /// table the same way. A table built from other SQL is rebuilt.
    pub(crate) fn sql_fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.select_all.as_bytes());
        hasher.update([0]);
        hasher.update(self.select_ids.as_bytes());
        for column in &self.columns {
            hasher.update([0]);
            hasher.update(column.name.as_bytes());
            hasher.update([1]);
            hasher.update(column.sql_type.as_bytes());
        }
        hex(&hasher.finalize())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn uncompilable(reason: impl Into<String>) -> SofError {
    SofError::Uncompilable {
        reason: reason.into(),
    }
}

/// A slot's value as SQL text. The runners bind every constant as text (see
/// `postgres::box_params`), so a constant is written as a string literal and
/// takes its type from the expression around it, exactly as the slot did.
fn literal(param: &RuntimeParam) -> Result<String, SofError> {
    Ok(match param {
        RuntimeParam::Text(value) => pg_string_literal(value),
        RuntimeParam::Literal(LitValue::Null) => "NULL".to_string(),
        RuntimeParam::Literal(LitValue::Bool(value)) => {
            pg_string_literal(if *value { "true" } else { "false" })
        }
        RuntimeParam::Literal(LitValue::Int(value)) => pg_string_literal(&value.to_string()),
        RuntimeParam::Literal(LitValue::Decimal(value) | LitValue::Str(value)) => {
            pg_string_literal(value)
        }
        RuntimeParam::TextList(_) | RuntimeParam::Timestamp(_) => {
            return Err(SofError::Backend(
                "a stored view statement has a runtime filter slot".to_string(),
            ));
        }
    })
}

/// The typed `SELECT rid, c0, ...` around one compiled form of the view.
/// `ids_slot` is the slot holding the id list, written as `$1`.
fn typed_select(
    prepared: PreparedSqlRun,
    schema: &TableSchema,
    kept: &[(usize, String)],
    key_index: usize,
    ids_slot: Option<usize>,
) -> Result<String, SofError> {
    let mut failure = None;
    let params = prepared.params;
    let inlined = map_slots(
        strip_trailing_order_by(&prepared.query.sql),
        SqlDialect::Postgres,
        |slot| {
            if Some(slot) == ids_slot {
                return "$1".to_string();
            }
            match params.get(slot - 1).map(literal) {
                Some(Ok(text)) => text,
                Some(Err(e)) => {
                    failure.get_or_insert(e);
                    String::new()
                }
                None => {
                    failure.get_or_insert(SofError::Backend(format!(
                        "compiled view names slot {slot}, which has no value"
                    )));
                    String::new()
                }
            }
        },
    );
    if let Some(e) = failure {
        return Err(e);
    }
    let raw_columns: Vec<String> = (0..prepared.query.columns.len())
        .map(|i| format!("\"r{i}\""))
        .collect();
    let mut projection = vec![format!("{} AS {RID}", raw_columns[key_index])];
    for (position, (raw_index, name)) in kept.iter().enumerate() {
        let fhir_type = schema
            .columns
            .iter()
            .find(|c| &c.name == name)
            .map(|c| c.fhir_type.clone())
            .unwrap_or_else(|| ColumnFhirType::String("string".to_string()));
        let decode = prepared
            .query
            .column_decodes
            .get(*raw_index)
            .copied()
            .unwrap_or_default();
        projection.push(format!(
            "{} AS {}",
            typed_column(
                SqlDialect::Postgres,
                &raw_columns[*raw_index],
                &fhir_type,
                decode
            ),
            StoredColumn::storage_name(position)
        ));
    }
    Ok(format!(
        "SELECT {}\nFROM (\n{inlined}\n) AS hfs_view_rows({})",
        projection.join(", "),
        raw_columns.join(", ")
    ))
}

/// Compiles `view` for `tenant_id` into the statements that fill and maintain
/// its stored copy.
///
/// Fails with [`SofError::Uncompilable`] for a view the SQL compiler cannot
/// run, and for one that declares a column named like the resource-key column
/// this adds; such a view is simply not stored and keeps running live.
pub(crate) fn plan_stored_view(
    view: &Value,
    fhir_version: FhirVersion,
    tenant_id: &str,
) -> Result<StoredViewPlan, SofError> {
    let schema = TableSchema::try_from_view_definition(view)
        .map_err(|e| SofError::InvalidViewDefinition(e.to_string()))?;
    if schema.columns.iter().any(|c| c.name == RESOURCE_KEY_COLUMN) {
        return Err(uncompilable(format!(
            "column name '{RESOURCE_KEY_COLUMN}' is reserved for stored views"
        )));
    }
    let resource_type = view
        .get("resource")
        .and_then(Value::as_str)
        .ok_or_else(|| SofError::InvalidViewDefinition("missing 'resource'".to_string()))?
        .to_string();

    // One more top-level select: a single column, one value per resource, so
    // it multiplies no row and drops none.
    let mut keyed = view.clone();
    let selects = keyed
        .get_mut("select")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| SofError::InvalidViewDefinition("missing 'select'".to_string()))?;
    selects.push(json!({
        "column": [{"name": RESOURCE_KEY_COLUMN, "path": "getResourceKey()"}]
    }));

    let all = SqlRunPlan::compile(&keyed, SqlDialect::Postgres, fhir_version)?
        .finish(tenant_id, &ViewFilters::default())?;
    let by_id = SqlRunPlan::compile(&keyed, SqlDialect::Postgres, fhir_version)?
        .finish_for_ids(tenant_id)?;
    if all.query.columns != by_id.query.columns {
        return Err(SofError::Backend(
            "the two compiled forms of a stored view disagree on columns".to_string(),
        ));
    }
    let key_index = all
        .query
        .columns
        .iter()
        .position(|name| name == RESOURCE_KEY_COLUMN)
        .ok_or_else(|| SofError::Backend("compiled view lost its resource key".to_string()))?;

    // A name declared twice is one column, the first declaration, as in the
    // live path.
    let mut kept: Vec<(usize, String)> = Vec::new();
    for (index, name) in all.query.columns.iter().enumerate() {
        if index != key_index && !kept.iter().any(|(_, seen)| seen == name) {
            kept.push((index, name.clone()));
        }
    }
    if kept.is_empty() {
        return Err(uncompilable("the view selects no columns"));
    }
    let columns = kept
        .iter()
        .map(|(_, name)| StoredColumn {
            name: name.clone(),
            sql_type: schema
                .columns
                .iter()
                .find(|c| &c.name == name)
                .and_then(|c| sql_type(SqlDialect::Postgres, &c.fhir_type))
                .unwrap_or("text"),
        })
        .collect();

    let ids_slot = by_id.params.len();
    Ok(StoredViewPlan {
        resource_type,
        columns,
        select_all: typed_select(all, &schema, &kept, key_index, None)?,
        select_ids: typed_select(by_id, &schema, &kept, key_index, Some(ids_slot))?,
    })
}

#[cfg(all(test, feature = "R4"))]
mod tests {
    use super::*;

    fn observations() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "constant": [{"name": "wanted", "valueCode": "it's final"}],
            "select": [
                {"column": [
                    {"name": "id", "path": "id"},
                    {"name": "amount", "path": "value.ofType(Quantity).value", "type": "decimal"}
                ]},
                {"forEach": "category.coding", "column": [{"name": "code", "path": "code"}]}
            ],
            "where": [{"path": "status = %wanted"}]
        })
    }

    #[test]
    fn statements_carry_no_slot_but_the_id_list() {
        let plan = plan_stored_view(&observations(), FhirVersion::R4, "ten'ant").expect("plan");
        assert_eq!(plan.resource_type, "Observation");
        assert_eq!(
            plan.columns,
            vec![
                StoredColumn {
                    name: "id".into(),
                    sql_type: "text"
                },
                StoredColumn {
                    name: "amount".into(),
                    sql_type: "numeric"
                },
                StoredColumn {
                    name: "code".into(),
                    sql_type: "text"
                },
            ]
        );
        let fill = plan.fill_sql("s.t");
        assert!(
            fill.starts_with("INSERT INTO s.t (rid, c0, c1, c2)\nSELECT "),
            "{fill}"
        );
        assert!(!fill.contains('$'), "{fill}");
        // Tenant and constant are literals, quotes doubled.
        assert!(fill.contains("'ten''ant'"), "{fill}");
        assert!(fill.contains("'it''s final'"), "{fill}");
        assert!(fill.contains("'Observation'"), "{fill}");

        let maintain = plan.maintain_sql("s.t");
        assert!(
            maintain.starts_with(
                "WITH removed AS (DELETE FROM s.t WHERE rid = ANY($1::text[]))\nINSERT INTO s.t"
            ),
            "{maintain}"
        );
        assert!(maintain.contains(".id = ANY($1::text[])"), "{maintain}");
        assert_eq!(maintain.matches('$').count(), 2, "{maintain}");
    }

    #[test]
    fn fingerprint_follows_the_definition() {
        let a = plan_stored_view(&observations(), FhirVersion::R4, "t").expect("plan");
        let b = plan_stored_view(&observations(), FhirVersion::R4, "t").expect("plan");
        assert_eq!(a.sql_fingerprint(), b.sql_fingerprint());
        let mut changed = observations();
        changed["select"][0]["column"][1]["path"] = json!("value.ofType(Quantity).code");
        let c = plan_stored_view(&changed, FhirVersion::R4, "t").expect("plan");
        assert_ne!(a.sql_fingerprint(), c.sql_fingerprint());
        // The tenant is part of the statements.
        let d = plan_stored_view(&observations(), FhirVersion::R4, "u").expect("plan");
        assert_ne!(a.sql_fingerprint(), d.sql_fingerprint());
    }

    #[test]
    fn definition_key_ignores_identity_and_key_order_only() {
        use crate::core::sof_runner::view_definition_key;
        let key = view_definition_key(&observations());
        let mut same = observations();
        same["id"] = json!("another-id");
        same["meta"] = json!({"versionId": "7"});
        let reordered: Value = serde_json::from_str(
            r#"{"where":[{"path":"status = %wanted"}],"select":[
                {"column":[{"path":"id","name":"id"},
                           {"type":"decimal","name":"amount","path":"value.ofType(Quantity).value"}]},
                {"column":[{"name":"code","path":"code"}],"forEach":"category.coding"}],
               "constant":[{"valueCode":"it's final","name":"wanted"}],
               "resource":"Observation","resourceType":"ViewDefinition"}"#,
        )
        .unwrap();
        assert_eq!(view_definition_key(&same), key);
        assert_eq!(view_definition_key(&reordered), key);
        let mut other = observations();
        other["where"][0]["path"] = json!("status != %wanted");
        assert_ne!(view_definition_key(&other), key);
        // Array order is content: columns come out in it.
        let mut swapped = observations();
        swapped["select"].as_array_mut().unwrap().swap(0, 1);
        assert_ne!(view_definition_key(&swapped), key);
    }

    #[test]
    fn a_view_using_the_reserved_column_name_is_not_stored() {
        let mut view = observations();
        view["select"][0]["column"][0]["name"] = json!(RESOURCE_KEY_COLUMN);
        let error = plan_stored_view(&view, FhirVersion::R4, "t").expect_err("reserved");
        assert!(matches!(error, SofError::Uncompilable { .. }), "{error}");
    }
}
