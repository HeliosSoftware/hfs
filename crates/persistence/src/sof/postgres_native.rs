//! Running a SQL Query Library inside the primary PostgreSQL database (#2902).
//!
//! The statement comes from [`super::native_query::compose`]. It runs in a
//! `READ ONLY` transaction with `statement_timeout` set to the query's time
//! limit, the layer below the SQL check of `helios_sof::sqlquery::native`:
//! whatever the statement contains, PostgreSQL refuses a write and stops it
//! at the limit.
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
use deadpool_postgres::{GenericClient, Pool};
use helios_fhir::FhirVersion;
use helios_sof::sqlquery::{ColumnFhirType, QueryResult, SqlQueryError, SqlValue};
use serde_json::Value;

use tokio_postgres::error::SqlState;
use tokio_postgres::types::{FromSql, ToSql, Type};
use tracing::{debug, trace, warn};

use crate::backends::postgres::tls::PostgresTlsConnector;
use crate::core::sof_runner::{
    NativeRelation, NativeRelationSource, NativeSqlQuery, view_definition_key,
};
use crate::tenant::TenantContext;

use super::compiler::SqlDialect;
use super::decode::{ColumnDecode, decode_text};
use super::native_query::{NativeParam, StoredViewRef, StoredViews, compose};
use super::postgres::{
    PgCancelGuard, PgParam, box_params, is_settled_db_error, load_group_documents,
};
use super::stored_view::{CATALOG_TABLE, STALE_TABLE, StoredViewsState, qualified_table};

/// Stored copies of the query's ViewDefinitions that are complete as of the
/// transaction's snapshot: built (`ready`) with the FHIR version this runner
/// compiles with, and with no bulk load of their resource type waiting for a
/// rebuild.
async fn stored_views(
    tx: &tokio_postgres::Transaction<'_>,
    tenant_id: &str,
    fhir_version: FhirVersion,
    keys: &[String],
) -> Result<StoredViews, tokio_postgres::Error> {
    let rows = tx
        .query(
            &format!(
                "SELECT s.definition_key, s.table_name, s.columns
                   FROM {CATALOG_TABLE} s
                  WHERE s.tenant_id = $1
                    AND s.definition_key = ANY($2)
                    AND s.fhir_version = $3
                    AND s.status = 'ready'
                    AND s.table_name IS NOT NULL
                    AND NOT EXISTS (SELECT 1 FROM {STALE_TABLE} d
                                     WHERE d.tenant_id = s.tenant_id
                                       AND d.resource_type = s.resource_type)"
            ),
            &[&tenant_id, &keys, &fhir_version.as_mime_param()],
        )
        .await?;
    let mut stored = StoredViews::new();
    for row in rows {
        let key: String = row.get(0);
        let table: String = row.get(1);
        let columns: Value = row.get(2);
        let Some(columns) = columns.as_array().map(|names| {
            names
                .iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        }) else {
            continue;
        };
        stored.insert(
            key,
            StoredViewRef {
                table: qualified_table(&table),
                columns,
            },
        );
    }
    Ok(stored)
}

/// How often a query that waits for a stored view looks again.
const BUILD_POLL: Duration = Duration::from_millis(100);

/// A ViewDefinition of the query that may be a stored one: its resource id
/// and [`view_definition_key`].
struct Candidate {
    id: String,
    key: String,
}

/// How much longer to wait for the stored copies of `candidates`: the time
/// left until the newest ViewDefinition whose copy is still to be built was
/// written `wait` ago. `None` when there is nothing to wait for.
///
/// A copy is on its way when the ViewDefinition is stored in the tenant with
/// the content the query uses and the catalog does not know that content yet,
/// or is building it. A view that failed or cannot be stored, and a resource
/// type a bulk load is writing, is not waited for, and neither is an inline
/// view (no such resource).
async fn builds_to_wait_for(
    client: &impl GenericClient,
    tenant_id: &str,
    fhir_version: FhirVersion,
    candidates: &[Candidate],
    wait: Duration,
) -> Result<Option<Duration>, tokio_postgres::Error> {
    let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
    let keys: Vec<&str> = candidates.iter().map(|c| c.key.as_str()).collect();
    let rows = client
        .query(
            &format!(
                "SELECT w.key, r.data,
                        EXTRACT(EPOCH FROM (clock_timestamp() - r.last_updated))::float8
                   FROM unnest($2::text[], $3::text[]) AS w(id, key)
                   JOIN resources r
                     ON r.tenant_id = $1 AND r.resource_type = 'ViewDefinition'
                    AND r.id = w.id AND r.is_deleted = false
                   LEFT JOIN {CATALOG_TABLE} s
                     ON s.tenant_id = $1 AND s.view_id = w.id AND s.definition_key = w.key
                  WHERE (s.status IS NULL OR s.status IN ('building', 'catchup'))
                    AND clock_timestamp() - r.last_updated
                        < make_interval(secs => $4::float8)
                    AND NOT EXISTS (SELECT 1 FROM {CATALOG_TABLE} c
                                     WHERE c.tenant_id = $1 AND c.definition_key = w.key
                                       AND c.fhir_version = $5 AND c.status = 'ready')
                    AND NOT EXISTS (SELECT 1 FROM {STALE_TABLE} d
                                     WHERE d.tenant_id = $1
                                       AND d.resource_type = r.data->>'resource')"
            ),
            &[
                &tenant_id,
                &ids,
                &keys,
                &wait.as_secs_f64(),
                &fhir_version.as_mime_param(),
            ],
        )
        .await?;
    let mut left: Option<Duration> = None;
    for row in rows {
        let key: String = row.get(0);
        let stored: Value = row.get(1);
        let age: f64 = row.get(2);
        if view_definition_key(&stored) == key {
            // `last_updated` is the writing node's clock; one that is ahead
            // of the database's must not stretch the wait.
            let remaining = wait.saturating_sub(Duration::from_secs_f64(age.max(0.0)));
            left = left.max(Some(remaining));
        }
    }
    Ok(left)
}

/// Waits until no copy of `candidates` is on its way any more, or `left` has
/// passed. Holds no connection while it sleeps.
async fn wait_for_builds(
    pool: &Pool,
    tls: Option<&PostgresTlsConnector>,
    tenant_id: &str,
    fhir_version: FhirVersion,
    candidates: &[Candidate],
    wait: Duration,
    left: Duration,
) {
    let started = Instant::now();
    while let Some(rest) = left.checked_sub(started.elapsed()).filter(|r| !r.is_zero()) {
        tokio::time::sleep(BUILD_POLL.min(rest)).await;
        let Ok(client) = pool.get().await else { break };
        let mut guard = PgCancelGuard::armed(client, tls.cloned());
        let pending =
            builds_to_wait_for(guard.client(), tenant_id, fhir_version, candidates, wait).await;
        match pending {
            Ok(Some(_)) => {
                guard.disarm();
            }
            Ok(None) => {
                guard.disarm();
                break;
            }
            Err(e) => {
                if is_settled_db_error(&e) {
                    guard.disarm();
                }
                warn!(runner = "postgres-indb", error = %e, "stored view wait ended early");
                break;
            }
        }
    }
    debug!(
        runner = "postgres-indb",
        tenant = %tenant_id,
        waited_ms = started.elapsed().as_millis() as u64,
        "waited for the stored views of a SQL query"
    );
}

/// Runs `query` for `tenant` as one read-only statement.
///
/// When `state` is enabled, a ViewDefinition that has a complete stored copy
/// is read from it. A query that needs the copy of a ViewDefinition written
/// moments ago asks for a reconcile pass and waits for the copy (see
/// [`builds_to_wait_for`]); one that is not there in time is compiled live.
/// The wait comes before, and does not count against, the query's time limit.
///
/// The catalog lookup and the statement share one
/// `REPEATABLE READ` snapshot, so a copy found complete is complete for the
/// statement too. If a table found there is gone by the time the statement
/// is prepared (a rebuild replaced it), the query runs again with every view
/// compiled live.
pub(super) async fn run_sql_query(
    pool: &Pool,
    tls: Option<&PostgresTlsConnector>,
    fhir_version: FhirVersion,
    tenant: &TenantContext,
    query: NativeSqlQuery,
    state: &StoredViewsState,
) -> Result<QueryResult, SqlQueryError> {
    let tenant_id = tenant.tenant_id().to_string();
    let stored_version = query.filters.fhir_version.map(|v| v.as_mime_param());
    let group_tenant = tenant_id.as_str();
    let keys: Vec<String> = query
        .relations
        .iter()
        .filter_map(|relation| relation.definition_key.clone())
        .collect();
    // A run restricted to one stored FHIR version compiles its views in that
    // version; the copies are compiled in the runner's.
    let mut try_stored = state.enabled()
        && !keys.is_empty()
        && query.filters.fhir_version.is_none_or(|v| v == fhir_version);

    let wait = state.wait();
    let mut may_wait = !wait.is_zero();

    let secs = query.timeout.as_secs();
    loop {
        let client = pool.get().await.map_err(|e| {
            SqlQueryError::SourceUnavailable(format!("failed to acquire Postgres connection: {e}"))
        })?;
        let mut guard = PgCancelGuard::armed(client, tls.cloned());
        let mut builder = guard.client_mut().build_transaction().read_only(true);
        if try_stored {
            builder = builder.isolation_level(tokio_postgres::IsolationLevel::RepeatableRead);
        }
        let tx = builder.start().await.map_err(|e| query_error(&e, secs))?;
        let stored = if try_stored {
            match stored_views(&tx, &tenant_id, fhir_version, &keys).await {
                Ok(stored) => stored,
                Err(e) => {
                    // The failed statement aborted the transaction.
                    warn!(runner = "postgres-indb", error = %e, "stored view lookup failed; compiling every view");
                    if tx.rollback().await.is_ok() {
                        guard.disarm();
                    }
                    try_stored = false;
                    continue;
                }
            }
        } else {
            StoredViews::new()
        };
        if try_stored && may_wait {
            may_wait = false;
            let missing: Vec<Candidate> = query
                .relations
                .iter()
                .filter_map(|relation| candidate(relation, &stored))
                .collect();
            if !missing.is_empty() {
                match builds_to_wait_for(&tx, &tenant_id, fhir_version, &missing, wait).await {
                    Ok(None) => {}
                    Ok(Some(left)) => {
                        if tx.rollback().await.is_ok() {
                            guard.disarm();
                        }
                        drop(guard);
                        // The write has asked already, unless the listener
                        // is down.
                        state.wake();
                        wait_for_builds(pool, tls, &tenant_id, fhir_version, &missing, wait, left)
                            .await;
                        continue;
                    }
                    Err(e) => {
                        warn!(runner = "postgres-indb", error = %e, "looking for stored views being built failed; not waiting");
                        if tx.rollback().await.is_ok() {
                            guard.disarm();
                        }
                        continue;
                    }
                }
            }
        }
        let composed = match compose(
            SqlDialect::Postgres,
            fhir_version,
            &tenant_id,
            &query,
            &stored,
            |refs| async move {
                load_group_documents(pool, tls, group_tenant, stored_version, &refs).await
            },
        )
        .await
        {
            Ok(composed) => composed,
            Err(e) => {
                if tx.rollback().await.is_ok() {
                    guard.disarm();
                }
                return Err(e);
            }
        };
        debug!(runner = "postgres-indb", tenant = %tenant_id, relations = query.relations.len(), stored = composed.used_stored, "running SQL query in the primary database");
        trace!(runner = "postgres-indb", sql = %composed.sql, "composed SQL query");

        let used_stored = composed.used_stored;
        let result = execute(
            &tx,
            &composed.sql,
            composed.params,
            query.max_rows,
            query.timeout,
        )
        .await;
        if tx.rollback().await.is_ok() {
            guard.disarm();
        }
        return match result {
            Ok(result) => Ok(result),
            Err(Failure::Postgres(e))
                if used_stored && e.code() == Some(&SqlState::UNDEFINED_TABLE) =>
            {
                debug!(
                    runner = "postgres-indb",
                    "a stored view table was replaced; compiling every view"
                );
                try_stored = false;
                continue;
            }
            Err(Failure::Postgres(e)) => Err(query_error(&e, secs)),
            Err(Failure::Query(e)) => Err(e),
        };
    }
}

/// The ViewDefinition of `relation`, when `stored` has no copy of it.
fn candidate(relation: &NativeRelation, stored: &StoredViews) -> Option<Candidate> {
    let key = relation.definition_key.as_ref()?;
    let NativeRelationSource::View(view) = &relation.source else {
        return None;
    };
    if stored.contains_key(key) {
        return None;
    }
    Some(Candidate {
        id: view.get("id")?.as_str()?.to_string(),
        key: key.clone(),
    })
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

async fn execute(
    tx: &tokio_postgres::Transaction<'_>,
    sql: &str,
    params: Vec<NativeParam>,
    max_rows: usize,
    timeout: Duration,
) -> Result<QueryResult, Failure> {
    // At least 1 ms: `0` would lift the limit.
    let ms = u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    tx.batch_execute(&format!("SET LOCAL statement_timeout = {ms}"))
        .await?;

    let limit = i64::try_from(max_rows).unwrap_or(i64::MAX);
    let sql = format!("SELECT * FROM (\n{sql}\n) AS hfs_query_result LIMIT {limit}");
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

    let boxed = bind(params);
    let refs: Vec<&(dyn ToSql + Sync)> = boxed
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();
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
}
