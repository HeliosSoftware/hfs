//! Running a SQL Query Library inside the primary PostgreSQL database (#2902).
//!
//! The statement comes from [`super::native_query::compose`]. It runs in a
//! `READ ONLY` transaction with `statement_timeout` set to the query's time
//! limit, the layer below the SQL check of `helios_sof::sqlquery::native`:
//! whatever the statement contains, PostgreSQL refuses a write and stops it
//! at the limit. Unless a `patient` or `group` filter narrows the views,
//! nested-loop joins are disabled for the statement as well
//! (`apply_planner_guard`): the planner's distinct-value estimates for view
//! columns are too low for it to choose them safely.
//!
//! At most `max_rows` rows are returned: the statement runs as
//! `SELECT * FROM (<statement>) AS hfs_query_result LIMIT <max_rows>`, so the
//! server computes and sends no more, and it is executed to completion in one
//! round. It used to be fetched `max_rows` at a time through a portal, and a
//! statement whose execution may be suspended like that is never planned in
//! parallel by PostgreSQL: the joins and aggregates of a query over large
//! views ran on one core. The wrapper keeps the statement's row order (a
//! subquery with `ORDER BY` is not flattened) and its column names and types.

use std::error::Error;
use std::time::{Duration, Instant};

use base64::Engine as _;
use deadpool_postgres::Pool;
use helios_fhir::FhirVersion;
use helios_sof::sqlquery::{ColumnFhirType, QueryResult, SqlQueryError, SqlValue};
use serde_json::Value;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::{FromSql, ToSql, Type};
use tracing::{debug, trace};

use crate::core::sof_runner::{NativeSqlQuery, PeekOrder, SofError, ViewFilters};
use crate::tenant::TenantContext;

use super::compiler::SqlDialect;
use super::decode::{ColumnDecode, decode_text};
use super::native_query::{NativeParam, compose};
use super::postgres::{PgParam, box_params, load_group_documents};

/// Remaining whole milliseconds until `deadline`, or [`SqlQueryError::Timeout`]
/// once the deadline has passed (or fewer than 1 ms remain, since PostgreSQL
/// `statement_timeout = 0` disables the limit and we never run a 1 ms
/// statement past the budget).
fn remaining_ms(deadline: Instant, secs: u64) -> Result<u64, SqlQueryError> {
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Err(SqlQueryError::Timeout { secs });
    };
    let ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
    if ms == 0 {
        return Err(SqlQueryError::Timeout { secs });
    }
    Ok(ms)
}

/// Wraps the composed statement with the row limit and, when requested, the
/// canonical peek row order.
///
/// The canonical branch uses `ORDER BY ROW(__hfs_peek_q.*)::text COLLATE "C"`:
/// - `__hfs_peek_q.*` is a range-table-qualified star expansion, so PostgreSQL
///   always resolves `__hfs_peek_q` to the subquery alias in `FROM`, never to
///   an output column of the subject query (even if the subject projects a
///   column named `__hfs_peek_q` or duplicate column names).
/// - `ROW(...)::text` converts the full tuple (including columns whose own
///   PostgreSQL type such as `json` has no btree ordering operator) to a
///   single bytewise-ordered text key without changing the returned column
///   names or types.
pub(super) fn wrap_peek_order(sql: &str, peek_order: PeekOrder, max_rows: usize) -> String {
    let limit = i64::try_from(max_rows).unwrap_or(i64::MAX);
    match peek_order {
        PeekOrder::Canonical { .. } => format!(
            "SELECT * FROM (\n{sql}\n) AS __hfs_peek_q ORDER BY ROW(__hfs_peek_q.*)::text COLLATE \"C\" LIMIT {limit}"
        ),
        PeekOrder::Preserve => {
            format!("SELECT * FROM (\n{sql}\n) AS hfs_query_result LIMIT {limit}")
        }
    }
}

/// Runs `query` for `tenant` as one read-only statement.
pub(super) async fn run_sql_query(
    pool: &Pool,
    fhir_version: FhirVersion,
    tenant: &TenantContext,
    query: NativeSqlQuery,
) -> Result<QueryResult, SqlQueryError> {
    let peek = query.peek;
    let timeout = query.timeout;
    let peek_deadline = peek.then(|| Instant::now() + timeout);
    let secs = timeout.as_secs();
    let tenant_id = tenant.tenant_id().to_string();
    let stored_version = query.filters.fhir_version.map(|v| v.as_mime_param());
    let group_tenant = tenant_id.as_str();
    let composed = compose(
        SqlDialect::Postgres,
        fhir_version,
        &tenant_id,
        &query,
        |refs| async move {
            let group_budget = match peek_deadline {
                Some(deadline) => Some(
                    deadline
                        .checked_duration_since(Instant::now())
                        .filter(|d| !d.is_zero())
                        .ok_or_else(|| {
                            SofError::Timeout("SQL query group load timed out".into())
                        })?,
                ),
                None => Some(timeout),
            };
            load_group_documents(pool, group_tenant, stored_version, group_budget, &refs).await
        },
    )
    .await?;
    if let Some(deadline) = peek_deadline {
        let _ = remaining_ms(deadline, secs)?;
    }
    debug!(runner = "postgres-indb", tenant = %tenant_id, relations = query.relations.len(), "running SQL query in the primary database");
    trace!(runner = "postgres-indb", sql = %composed.sql, "composed SQL query");

    let mut client = pool.get().await.map_err(|e| {
        SqlQueryError::SourceUnavailable(format!("failed to acquire Postgres connection: {e}"))
    })?;
    let tx = client
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .map_err(|e| query_error(&e, secs))?;
    if let Err(e) = apply_planner_guard(&tx, &query.filters, peek).await {
        let _ = tx.rollback().await;
        return Err(query_error(&e, secs));
    }
    let result = execute(
        &tx,
        &composed.sql,
        composed.params,
        query.max_rows,
        timeout,
        peek_deadline,
        secs,
        query.peek_order,
    )
    .await;
    let _ = tx.rollback().await;
    result.map_err(|e| match e {
        Failure::Postgres(e) => query_error(&e, secs),
        Failure::Query(e) => e,
    })
}

/// Runs `EXPLAIN (FORMAT JSON)` on the composed and peek-wrapped production
/// statement for `query` with its bound parameters.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) async fn explain_sql_query(
    pool: &Pool,
    fhir_version: FhirVersion,
    tenant: &TenantContext,
    query: NativeSqlQuery,
) -> Result<Value, SqlQueryError> {
    let secs = query.timeout.as_secs();
    let tenant_id = tenant.tenant_id().to_string();
    let stored_version = query.filters.fhir_version.map(|v| v.as_mime_param());
    let group_tenant = tenant_id.as_str();
    let composed = compose(
        SqlDialect::Postgres,
        fhir_version,
        &tenant_id,
        &query,
        |refs| async move {
            load_group_documents(
                pool,
                group_tenant,
                stored_version,
                Some(query.timeout),
                &refs,
            )
            .await
        },
    )
    .await?;
    let wrapped = wrap_peek_order(&composed.sql, query.peek_order, query.max_rows);
    let explain_sql = format!("EXPLAIN (FORMAT JSON)\n{wrapped}");
    let mut client = pool.get().await.map_err(|e| {
        SqlQueryError::SourceUnavailable(format!("failed to acquire Postgres connection: {e}"))
    })?;
    let tx = client
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .map_err(|e| query_error(&e, secs))?;
    let result: Result<Value, tokio_postgres::Error> = async {
        if query.peek {
            tx.batch_execute("SET LOCAL max_parallel_workers_per_gather = 0")
                .await?;
        } else {
            apply_planner_guard(&tx, &query.filters, false).await?;
        }
        let statement = tx.prepare(&explain_sql).await?;
        let boxed = bind(composed.params);
        let refs: Vec<&(dyn ToSql + Sync)> = boxed
            .iter()
            .map(|p| p.as_ref() as &(dyn ToSql + Sync))
            .collect();
        let row = tx.query_one(&statement, &refs).await?;
        row.try_get::<_, Value>(0)
    }
    .await;
    let _ = tx.rollback().await;
    result.map_err(|e| query_error(&e, secs))
}

/// Planner settings for a SQL Query statement, scoped to its transaction:
/// nested-loop joins disfavoured, and before PostgreSQL 18 JIT off as well.
const PLANNER_GUARD: &str = "SET LOCAL enable_nestloop = off; \
     SELECT set_config('jit', 'off', true) \
     WHERE current_setting('server_version_num')::int < 180000";

/// The planner settings [`apply_planner_guard`] sends for a statement with
/// these filters, or `None` when it is better planned as it is.
///
/// Peek statements (whether sliced to a bounded id window or bounded
/// caller-filtered peeks) never apply the guard. A non-peek `patient` or
/// `group` filter compiles to an `EXISTS` over `search_index` that PostgreSQL
/// runs best as index lookups in a nested loop, and it keeps every view small,
/// so those statements keep the default planner too.
fn planner_guard(filters: &ViewFilters, peek: bool) -> Option<&'static str> {
    if !peek && filters.patient.is_empty() && filters.group.is_empty() {
        Some(PLANNER_GUARD)
    } else {
        None
    }
}

/// Steers the planner away from nested-loop joins for the composed statement.
///
/// Flat and `forEach` views read each resource through the detoast-once
/// `LATERAL (… OFFSET 0)` subquery `r` of the compiled view SQL, which the
/// planner sizes at one row. Its count of distinct values for an expression
/// over `r` is then one: a `GROUP BY` on such a view column is estimated at
/// one group, and an equality join on them at up to the product of both
/// sides. On those numbers it may run a join against the "one-row" aggregate
/// as a nested loop that compares every row of one side with every row of
/// the other; measured with about 200 thousand rows per resource type, that
/// took minutes where a hash join takes seconds. With nested loops disabled
/// the planner picks a hash or merge join wherever one applies; a node only
/// a loop can run (a `LATERAL` subquery, a join on an inequality) is still
/// planned.
///
/// Before PostgreSQL 18 a disabled node is planned at an added cost of
/// 10^10, which puts every statement past the JIT cost thresholds, so on
/// those versions JIT is switched off with it. Both settings end with the
/// transaction; the pooled connection keeps its own.
async fn apply_planner_guard(
    tx: &tokio_postgres::Transaction<'_>,
    filters: &ViewFilters,
    peek: bool,
) -> Result<(), tokio_postgres::Error> {
    match planner_guard(filters, peek) {
        Some(settings) => tx.batch_execute(settings).await,
        None => Ok(()),
    }
}

enum Failure {
    Postgres(tokio_postgres::Error),
    Query(SqlQueryError),
}

impl From<tokio_postgres::Error> for Failure {
    fn from(e: tokio_postgres::Error) -> Self {
        Failure::Postgres(e)
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute(
    tx: &tokio_postgres::Transaction<'_>,
    sql: &str,
    params: Vec<NativeParam>,
    max_rows: usize,
    timeout: Duration,
    peek_deadline: Option<Instant>,
    timeout_secs: u64,
    peek_order: PeekOrder,
) -> Result<QueryResult, Failure> {
    if let Some(deadline) = peek_deadline {
        let prep_ms = remaining_ms(deadline, timeout_secs).map_err(Failure::Query)?;
        tx.batch_execute(&format!(
            "SET LOCAL statement_timeout = {prep_ms}; SET LOCAL max_parallel_workers_per_gather = 0"
        ))
        .await?;
    } else {
        // Non-peek: at least 1 ms (`0` would lift the limit).
        let ms = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        tx.batch_execute(&format!("SET LOCAL statement_timeout = {ms}"))
            .await?;
    }

    let sql = wrap_peek_order(sql, peek_order, max_rows);
    let statement = tx.prepare(&sql).await?;
    let mut columns = Vec::with_capacity(statement.columns().len());
    let mut column_types = Vec::with_capacity(statement.columns().len());
    for column in statement.columns() {
        let Some(fhir_type) = fhir_type_of(column.type_()) else {
            return Err(Failure::Query(SqlQueryError::Unsupported(format!(
                "result column '{}' has PostgreSQL type '{}', which a SQL Query cannot return; \
                 cast it in the query, for example to text or with to_jsonb()",
                column.name(),
                column.type_()
            ))));
        };
        columns.push(column.name().to_string());
        column_types.push(fhir_type);
    }

    // S4: Bind parameters first, then refresh `statement_timeout` and recheck
    // the peek deadline immediately before `tx.query` so expiry returns
    // `Timeout` cleanly through the transaction rollback path.
    let boxed = bind(params);
    let refs: Vec<&(dyn ToSql + Sync)> = boxed
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();
    if let Some(deadline) = peek_deadline {
        let exec_ms = remaining_ms(deadline, timeout_secs).map_err(Failure::Query)?;
        tx.batch_execute(&format!("SET LOCAL statement_timeout = {exec_ms}"))
            .await?;
        let _ = remaining_ms(deadline, timeout_secs).map_err(Failure::Query)?;
    }
    let fetched = tx.query(&statement, &refs).await?;

    let mut rows = Vec::with_capacity(fetched.len().min(max_rows));
    for row in fetched.iter().take(max_rows) {
        let mut values = Vec::with_capacity(columns.len());
        for (index, name) in columns.iter().enumerate() {
            let cell: Cell = row.try_get(index).map_err(|e| {
                Failure::Query(SqlQueryError::Internal(format!(
                    "failed to read result column '{name}': {e}"
                )))
            })?;
            values.push(cell.0);
        }
        rows.push(values);
    }
    Ok(QueryResult {
        columns,
        column_types,
        rows,
    })
}

/// Every slot as the driver sends it. A view's slots keep the encoding the
/// view runner uses. A `Library.parameter` value and a relation's rows go as
/// text: the statement casts each to the type it needs, so the type
/// PostgreSQL infers for the slot is always `text`.
fn bind(params: Vec<NativeParam>) -> Vec<Box<dyn ToSql + Sync + Send>> {
    let mut boxed: Vec<Box<dyn ToSql + Sync + Send>> = Vec::with_capacity(params.len());
    for param in params {
        match param {
            NativeParam::Runtime(value) => {
                boxed.extend(box_params(vec![PgParam::from_runtime(value)]))
            }
            NativeParam::User(value) => boxed.push(match value {
                SqlValue::Null => Box::new(None::<String>),
                SqlValue::Integer(i) => Box::new(i.to_string()),
                SqlValue::Real(f) => Box::new(f.to_string()),
                SqlValue::Text(s) => Box::new(s),
                SqlValue::Blob(b) => Box::new(base64::engine::general_purpose::STANDARD.encode(b)),
            }),
            NativeParam::Json(text) => boxed.push(Box::new(text)),
        }
    }
    boxed
}

/// The FHIR type a result column of PostgreSQL type `ty` is reported as, or
/// `None` when [`Cell`] cannot read the type.
fn fhir_type_of(ty: &Type) -> Option<ColumnFhirType> {
    Some(match *ty {
        Type::BOOL => ColumnFhirType::Boolean,
        // Every integer is `integer`; the FHIR formatter widens a value past
        // 32 bits to integer64 itself, as it does for the embedded engine.
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => ColumnFhirType::Integer,
        Type::FLOAT4 | Type::FLOAT8 | Type::NUMERIC => ColumnFhirType::Decimal,
        Type::DATE => ColumnFhirType::Date,
        Type::TIMESTAMPTZ => ColumnFhirType::Instant,
        Type::TIME => ColumnFhirType::Time,
        Type::BYTEA => ColumnFhirType::Base64Binary,
        Type::TEXT
        | Type::VARCHAR
        | Type::BPCHAR
        | Type::NAME
        | Type::UNKNOWN
        | Type::TIMESTAMP
        | Type::JSON
        | Type::JSONB
        | Type::UUID => ColumnFhirType::String("string".to_string()),
        _ => return None,
    })
}

/// One result cell as JSON; `None` is SQL NULL.
struct Cell(Option<Value>);

type BoxError = Box<dyn Error + Sync + Send>;

impl<'a> FromSql<'a> for Cell {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxError> {
        let value = match *ty {
            Type::BOOL => Value::Bool(bool::from_sql(ty, raw)?),
            Type::INT2 => Value::from(i16::from_sql(ty, raw)?),
            Type::INT4 => Value::from(i32::from_sql(ty, raw)?),
            Type::INT8 => Value::from(i64::from_sql(ty, raw)?),
            Type::OID => Value::from(u32::from_sql(ty, raw)?),
            Type::FLOAT4 => float(f64::from(f32::from_sql(ty, raw)?)),
            Type::FLOAT8 => float(f64::from_sql(ty, raw)?),
            Type::NUMERIC => decode_text(ColumnDecode::Decimal, numeric_text(raw)?),
            Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
                Value::String(String::from_utf8(raw.to_vec())?)
            }
            Type::DATE => Value::String(chrono::NaiveDate::from_sql(ty, raw)?.to_string()),
            Type::TIME => Value::String(chrono::NaiveTime::from_sql(ty, raw)?.to_string()),
            Type::TIMESTAMP => Value::String(
                chrono::NaiveDateTime::from_sql(ty, raw)?
                    .format("%Y-%m-%dT%H:%M:%S%.f")
                    .to_string(),
            ),
            Type::TIMESTAMPTZ => Value::String(
                chrono::DateTime::<chrono::Utc>::from_sql(ty, raw)?
                    .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            ),
            Type::BYTEA => Value::String(base64::engine::general_purpose::STANDARD.encode(raw)),
            Type::UUID => Value::String(uuid::Uuid::from_sql(ty, raw)?.to_string()),
            // A JSON scalar is its value; an array or object is JSON text,
            // as the embedded engine returns one.
            Type::JSON | Type::JSONB => match Value::from_sql(ty, raw)? {
                Value::Null => return Ok(Cell(None)),
                composite @ (Value::Array(_) | Value::Object(_)) => {
                    Value::String(composite.to_string())
                }
                scalar => scalar,
            },
            _ => return Err(format!("unsupported PostgreSQL type '{ty}'").into()),
        };
        Ok(Cell(Some(value)))
    }

    fn from_sql_null(_ty: &Type) -> Result<Self, BoxError> {
        Ok(Cell(None))
    }

    fn accepts(ty: &Type) -> bool {
        fhir_type_of(ty).is_some()
    }
}

/// A float as a JSON number; `NaN` and the infinities, which JSON has no
/// number for, as their names.
fn float(value: f64) -> Value {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or_else(|| Value::String(value.to_string()))
}

/// The decimal text of a `numeric` in PostgreSQL's binary form: a header of
/// four 16-bit fields (digit count, weight of the first digit, sign, display
/// scale) followed by base-10000 digits.
fn numeric_text(raw: &[u8]) -> Result<String, BoxError> {
    let field = |index: usize| -> Result<i16, BoxError> {
        let bytes = raw
            .get(index * 2..index * 2 + 2)
            .ok_or("numeric value is truncated")?;
        Ok(i16::from_be_bytes([bytes[0], bytes[1]]))
    };
    let count = usize::try_from(field(0)?)?;
    let weight = i32::from(field(1)?);
    let sign = field(2)? as u16;
    let scale = usize::try_from(field(3)?)?;
    match sign {
        0xC000 => return Ok("NaN".to_string()),
        0xD000 => return Ok("Infinity".to_string()),
        0xF000 => return Ok("-Infinity".to_string()),
        _ => {}
    }
    let mut digits = Vec::with_capacity(count);
    for index in 0..count {
        digits.push(field(4 + index)?);
    }
    let digit = |position: i32| -> i16 {
        usize::try_from(position)
            .ok()
            .and_then(|p| digits.get(p).copied())
            .unwrap_or(0)
    };
    let mut text = String::new();
    if sign == 0x4000 {
        text.push('-');
    }
    if weight < 0 {
        text.push('0');
    } else {
        for position in 0..=weight {
            let group = digit(position);
            if position == 0 {
                text.push_str(&group.to_string());
            } else {
                text.push_str(&format!("{group:04}"));
            }
        }
    }
    if scale > 0 {
        text.push('.');
        let mut fraction = String::new();
        let mut position = weight + 1;
        while fraction.len() < scale {
            fraction.push_str(&format!("{:04}", digit(position)));
            position += 1;
        }
        fraction.truncate(scale);
        text.push_str(&fraction);
    }
    Ok(text)
}

/// How a PostgreSQL failure of the statement is reported.
///
/// The statement is mostly the caller's SQL, so an error PostgreSQL raises
/// about the SQL or its data (syntax, an unknown column, a failed cast,
/// division by zero) is the caller's to fix and carries PostgreSQL's message.
fn query_error(e: &tokio_postgres::Error, secs: u64) -> SqlQueryError {
    let Some(db) = e.as_db_error() else {
        return SqlQueryError::SourceUnavailable(e.to_string());
    };
    let code = db.code();
    if *code == SqlState::QUERY_CANCELED {
        return SqlQueryError::Timeout { secs };
    }
    if *code == SqlState::READ_ONLY_SQL_TRANSACTION {
        return SqlQueryError::NotSelect(format!(
            "only SELECT queries are allowed: {}",
            db.message()
        ));
    }
    let text = format!(
        "PostgreSQL error: {} (SQLSTATE {})",
        db.message(),
        code.code()
    );
    match &code.code()[..2] {
        // Syntax and access-rule errors, data exceptions, cardinality
        // violations, unsupported features, program limits.
        "42" | "22" | "21" | "0A" | "54" | "2F" => SqlQueryError::Database(text),
        // Connection failures, resource shortage, shutdown.
        "08" | "53" | "57" => SqlQueryError::SourceUnavailable(text),
        _ => SqlQueryError::Internal(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric(count_weight_sign_scale: [i16; 4], digits: &[i16]) -> Vec<u8> {
        let mut raw = Vec::new();
        for field in count_weight_sign_scale.iter().chain(digits) {
            raw.extend_from_slice(&field.to_be_bytes());
        }
        raw
    }

    #[test]
    fn numeric_binary_form_decodes_to_decimal_text() {
        for (header, digits, expected) in [
            ([0, 0, 0, 0], vec![], "0"),
            ([1, 0, 0, 0], vec![42], "42"),
            ([2, 1, 0, 0], vec![1, 2345], "12345"),
            ([2, 0, 0, 2], vec![170, 5000], "170.50"),
            ([1, -1, 0, 3], vec![1200], "0.120"),
            ([1, -2, 0, 6], vec![1200], "0.000012"),
            ([1, 0, 0x4000, 1], vec![3], "-3.0"),
            ([1, 1, 0, 0], vec![7], "70000"),
            ([0, 0, 0, 2], vec![], "0.00"),
        ] {
            assert_eq!(numeric_text(&numeric(header, &digits)).unwrap(), expected);
        }
        assert_eq!(
            numeric_text(&numeric([0, 0, 0xC000u16 as i16, 0], &[])).unwrap(),
            "NaN"
        );
        assert!(numeric_text(&[0, 1]).is_err());
    }

    #[test]
    fn the_planner_guard_is_left_out_when_a_patient_or_group_filter_narrows_the_views() {
        assert_eq!(
            planner_guard(&ViewFilters::default(), false),
            Some(PLANNER_GUARD)
        );
        let patient = ViewFilters {
            patient: vec!["Patient/1".to_string()],
            ..Default::default()
        };
        assert_eq!(planner_guard(&patient, false), None);
        let group = ViewFilters {
            group: vec!["Group/1".to_string()],
            ..Default::default()
        };
        assert_eq!(planner_guard(&group, false), None);
    }

    #[test]
    fn the_planner_guard_is_left_out_for_peek_statements() {
        assert_eq!(planner_guard(&ViewFilters::default(), true), None);
    }
}

/// The planner guard against a real PostgreSQL (starts a container).
#[cfg(test)]
mod planner_guard_tests;

/// Plan guarantees for the `generate_series(1, 1)` narrow-projection barrier
/// on PostgreSQL 16 and 18 (starts containers).
#[cfg(test)]
mod barrier_plan_tests;
