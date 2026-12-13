//! Running a SQL Query Library inside the primary SQLite database (#2902).
//!
//! The statement comes from [`super::native_query::compose`]. It runs on a
//! pooled connection of the primary database under two per-statement hooks
//! and per-statement SQLite limits, all removed before the connection goes
//! back to the pool:
//!
//! - an authorizer that allows only reads (the layer below the SQL check of
//!   `helios_sof::sqlquery::native`): no write, DDL, `PRAGMA`, `ATTACH`, no
//!   read of the `sqlite_*` schema tables, and no call to a function that
//!   is neither on the list a SQL Query may call
//!   (`helios_sof::sqlquery::sqlite_function_allowed`) nor one the compiled
//!   views call;
//! - a progress handler that interrupts the statement at its time limit, or as
//!   soon as nobody waits for its result;
//! - the run-time limits of [`CALLER_SQL_LIMITS`]
//!   (`SQLITE_LIMIT_LENGTH` and the limits on the statement's length,
//!   expression depth, `LIKE` pattern length and compound `SELECT` terms), so
//!   a value or a statement past one fails instead of being allocated or
//!   compiled (#3512). The statement they bound is the composed one, the
//!   compiled views included.
//!
//! The rows read from the statement are bounded by [`MAX_SQL_RESULT_BYTES`]
//! as well as by the row limit (#3768).
//!
//! [`MAX_SQL_RESULT_BYTES`]: helios_sof::sqlquery::MAX_SQL_RESULT_BYTES
//! [`CALLER_SQL_LIMITS`]: helios_sof::sqlquery::CALLER_SQL_LIMITS

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use helios_fhir::FhirVersion;
use helios_sof::sqlquery::{
    QueryResult, SavedSqlLimits, SqlQueryError, read_query_result, sqlite_function_allowed,
};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use tracing::{debug, trace};

use crate::core::sof_runner::{NativeRelationSource, NativeSqlQuery, PeekOrder, SofError};
use crate::tenant::TenantContext;

use super::compiler::SqlDialect;
use super::native_query::{ComposedQuery, NativeParam, compose, compose_with_prefilter};
use super::prefilter::{PrefilterContext, PrefilterOutcome, resolve_sqlite_prefilter};
use super::sqlite::{
    SqliteParam, acquire_sqlite_conn, load_group_documents, load_group_documents_with_deadline,
    query_group_documents_on_conn,
};

/// SQLite virtual-machine steps between two checks of the time limit and of
/// whether the result is still wanted.
const PROGRESS_STEPS: i32 = 10_000;

/// Signals the SQLite progress handler to abort the running statement if the
/// async caller is dropped (a request timeout, a disconnect, a cancelled export
/// job, or an outer peek timeout).
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Returns true when `query` has at least one non-sliced ViewDefinition with a
/// non-empty `where` array (the only shape that can yield a selective token
/// prefilter candidate).
fn has_non_sliced_view_where(query: &NativeSqlQuery) -> bool {
    query.relations.iter().any(|rel| {
        rel.slice.is_none()
            && matches!(
                &rel.source,
                NativeRelationSource::View(v)
                    if v.get("where")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|w| !w.is_empty())
            )
    })
}

/// RAII guard for a `BEGIN DEFERRED` SQLite read transaction. Dereferences to
/// `&mut Connection` so callers can compose/prefilter before installing
/// [`Hooks`], then install/drop [`Hooks`] while the snapshot stays open, and
/// finally roll back cleanly on drop after the authorizer is removed.
struct SqliteReadTx<'c>(&'c mut rusqlite::Connection);

impl<'c> SqliteReadTx<'c> {
    fn begin(conn: &'c mut rusqlite::Connection) -> rusqlite::Result<Self> {
        conn.execute_batch("BEGIN DEFERRED")?;
        Ok(Self(conn))
    }
}

impl std::ops::Deref for SqliteReadTx<'_> {
    type Target = rusqlite::Connection;
    fn deref(&self) -> &Self::Target {
        self.0
    }
}

impl std::ops::DerefMut for SqliteReadTx<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
    }
}

impl Drop for SqliteReadTx<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK");
    }
}

/// Functions the compiled views call that are not on the list a Library's
/// own SQL may call: `fhir_last_segment` for `getReferenceKey()` and
/// `sof_repeat_guard` for `repeat`. The authorizer sees the composed
/// statement, compiled views included, so it allows them; the SQL check
/// refuses them in the Library's SQL before the statement is composed.
const COMPILED_VIEW_FUNCTIONS: &[&str] = &["fhir_last_segment", "sof_repeat_guard"];

fn function_allowed(name: &str) -> bool {
    sqlite_function_allowed(name)
        || COMPILED_VIEW_FUNCTIONS
            .iter()
            .any(|function| function.eq_ignore_ascii_case(name))
}

/// Runs `query` for `tenant` as one read-only statement. Dropping the returned
/// future (a request timeout, a disconnect, a cancelled export job, or a peek
/// deadline) interrupts it.
pub(super) async fn run_sql_query(
    pool: &Pool<SqliteConnectionManager>,
    fhir_version: FhirVersion,
    tenant: &TenantContext,
    query: NativeSqlQuery,
    prefilter: PrefilterContext,
) -> Result<QueryResult, SqlQueryError> {
    let peek = query.peek;
    let timeout = query.timeout;
    let peek_deadline = peek.then(|| Instant::now() + timeout);
    let timeout_secs = timeout.as_secs();
    let tenant_id = tenant.tenant_id().to_string();
    let requested_version = query.filters.fhir_version;
    let stored_version = requested_version.map(|v| v.as_mime_param());

    if !peek && has_non_sliced_view_where(&query) {
        let pool = pool.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_guard = CancelOnDrop(Arc::clone(&cancelled));
        return tokio::task::spawn_blocking(move || {
            let mut conn = pool.get().map_err(|e| {
                SqlQueryError::SourceUnavailable(format!(
                    "failed to acquire SQLite connection: {e}"
                ))
            })?;
            let deadline = Instant::now() + timeout;
            let mut tx = SqliteReadTx::begin(&mut conn)?;
            let timed_out = Arc::new(AtomicBool::new(false));
            let composed = {
                struct ProgressGuard<'c>(&'c mut rusqlite::Connection);
                impl Drop for ProgressGuard<'_> {
                    fn drop(&mut self) {
                        let _ = self.0.progress_handler(0, None::<fn() -> bool>);
                    }
                }
                let guard = ProgressGuard(&mut tx);
                let flag = Arc::clone(&timed_out);
                let cancel_flag = Arc::clone(&cancelled);
                guard
                    .0
                    .progress_handler(
                        PROGRESS_STEPS,
                        Some(move || {
                            let over = Instant::now() >= deadline;
                            if over {
                                flag.store(true, Ordering::Relaxed);
                            }
                            over || cancel_flag.load(Ordering::Relaxed)
                        }),
                    )
                    .map_err(|e| {
                        SqlQueryError::SourceUnavailable(format!(
                            "failed to install SQLite progress handler: {e}"
                        ))
                    })?;
                let conn_ref: &rusqlite::Connection = guard.0;
                futures::executor::block_on(compose_with_prefilter(
                    SqlDialect::Sqlite,
                    fhir_version,
                    &tenant_id,
                    &query,
                    |refs| {
                        std::future::ready(query_group_documents_on_conn(
                            conn_ref,
                            &tenant_id,
                            stored_version,
                            Some(deadline),
                            &refs,
                        ))
                    },
                    |cand| {
                        let timed_out = &timed_out;
                        std::future::ready(
                            match resolve_sqlite_prefilter(
                                conn_ref,
                                &prefilter,
                                &tenant_id,
                                requested_version,
                                &cand,
                            ) {
                                Ok(PrefilterOutcome::Applied { ids }) => Ok(Some(ids)),
                                Ok(PrefilterOutcome::Fallback { .. }) => Ok(None),
                                Err(e) => {
                                    if timed_out.load(Ordering::Relaxed)
                                        || Instant::now() >= deadline
                                    {
                                        Err(SqlQueryError::Timeout { secs: timeout_secs })
                                    } else {
                                        Err(SqlQueryError::SourceUnavailable(format!(
                                            "SQLite prefilter interrupted: {e}"
                                        )))
                                    }
                                }
                            },
                        )
                    },
                ))?
            };
            if timed_out.load(Ordering::Relaxed) || Instant::now() >= deadline {
                return Err(SqlQueryError::Timeout { secs: timeout_secs });
            }
            let max_rows = query.max_rows;
            let composed = ComposedQuery {
                sql: wrap_peek_order(composed.sql, query.peek_order, max_rows),
                params: composed.params,
                has_join: composed.has_join,
                decorrelated: composed.decorrelated,
            };
            debug!(runner = "sqlite-indb", tenant = %tenant_id, relations = query.relations.len(), "running SQL query in the primary database");
            trace!(runner = "sqlite-indb", sql = %composed.sql, "composed SQL query");
            execute_on_conn(
                &mut tx,
                composed,
                max_rows,
                deadline,
                timeout_secs,
                cancelled,
            )
        })
        .await
        .map_err(|e| SqlQueryError::Internal(format!("sqlquery worker panicked: {e}")))?;
    }

    let composed = compose(
        SqlDialect::Sqlite,
        fhir_version,
        &tenant_id,
        &query,
        |refs| {
            let pool = pool.clone();
            let tenant_id = tenant_id.clone();
            async move {
                match peek_deadline {
                    Some(deadline) => {
                        load_group_documents_with_deadline(
                            pool,
                            tenant_id,
                            stored_version,
                            deadline,
                            refs,
                        )
                        .await
                    }
                    None => {
                        // C7: Ordinary (non-peek) native Group reads keep a
                        // relative budget that starts after pool checkout.
                        load_group_documents(pool, tenant_id, stored_version, Some(timeout), refs)
                            .await
                    }
                }
            }
        },
    )
    .await?;
    if let Some(deadline) = peek_deadline {
        if deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .is_none()
        {
            return Err(SqlQueryError::Timeout { secs: timeout_secs });
        }
    }
    let max_rows = query.max_rows;
    let composed = ComposedQuery {
        sql: wrap_peek_order(composed.sql, query.peek_order, max_rows),
        params: composed.params,
        has_join: composed.has_join,
        decorrelated: composed.decorrelated,
    };
    debug!(runner = "sqlite-indb", tenant = %tenant_id, relations = query.relations.len(), "running SQL query in the primary database");
    trace!(runner = "sqlite-indb", sql = %composed.sql, "composed SQL query");
    let pool = pool.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_guard = CancelOnDrop(Arc::clone(&cancelled));
    tokio::task::spawn_blocking(move || {
        execute(
            &pool,
            composed,
            max_rows,
            timeout,
            peek_deadline,
            timeout_secs,
            cancelled,
        )
    })
    .await
    .map_err(|e| SqlQueryError::Internal(format!("sqlquery worker panicked: {e}")))?
}

fn wrap_peek_order(sql: String, peek_order: PeekOrder, max_rows: usize) -> String {
    match peek_order {
        PeekOrder::Canonical { columns } if columns > 0 => {
            let ordinals = (1..=columns)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let limit = i64::try_from(max_rows).unwrap_or(i64::MAX);
            format!("SELECT * FROM (\n{sql}\n) AS __hfs_peek_q ORDER BY {ordinals} LIMIT {limit}")
        }
        _ => sql,
    }
}

/// Removes the statement's hooks and puts back the connection's own limits
/// (the second field) when the statement is done, however it ends, so the
/// pooled connection is returned as it was taken.
struct Hooks<'c>(&'c mut rusqlite::Connection, SavedSqlLimits);

impl Drop for Hooks<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let _ = self.0.progress_handler(0, None::<fn() -> bool>);
        self.1.restore(self.0);
    }
}

fn execute(
    pool: &Pool<SqliteConnectionManager>,
    composed: ComposedQuery,
    max_rows: usize,
    timeout: Duration,
    peek_deadline: Option<Instant>,
    timeout_secs: u64,
    cancelled: Arc<AtomicBool>,
) -> Result<QueryResult, SqlQueryError> {
    // C7 / S4: Native SQLite peek execution bounds pool checkout by the
    // remaining time and rechecks the absolute deadline after checkout.
    // Non-peek runs keep the standard `pool.get()` with a relative statement
    // budget starting *after* checkout.
    let (mut conn, deadline) = match peek_deadline {
        Some(deadline) => {
            let conn = acquire_sqlite_conn(pool, Some(deadline), "native SQLite peek").map_err(
                |e| match e {
                    SofError::Timeout(_) => SqlQueryError::Timeout { secs: timeout_secs },
                    other => SqlQueryError::SourceUnavailable(other.to_string()),
                },
            )?;
            (conn, deadline)
        }
        None => {
            let conn = pool.get().map_err(|e| {
                SqlQueryError::SourceUnavailable(format!(
                    "failed to acquire SQLite connection: {e}"
                ))
            })?;
            (conn, Instant::now() + timeout)
        }
    };

    execute_on_conn(
        &mut conn,
        composed,
        max_rows,
        deadline,
        timeout_secs,
        cancelled,
    )
}

fn execute_on_conn(
    conn: &mut rusqlite::Connection,
    composed: ComposedQuery,
    max_rows: usize,
    deadline: Instant,
    timeout_secs: u64,
    cancelled: Arc<AtomicBool>,
) -> Result<QueryResult, SqlQueryError> {
    let refused: Arc<OnceLock<String>> = Arc::default();
    let record = Arc::clone(&refused);
    let read_only = move |ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Read { table_name, .. } if !table_name.starts_with("sqlite_") => {
            Authorization::Allow
        }
        AuthAction::Function { function_name } if function_allowed(function_name) => {
            Authorization::Allow
        }
        other => {
            let _ = record.set(refusal(&other));
            Authorization::Deny
        }
    };
    let stored_limits = SavedSqlLimits::lower(conn)?;
    let hooks = Hooks(conn, stored_limits);
    // Fail closed: if the authorizer cannot be installed, run nothing.
    hooks.0.authorizer(Some(read_only))?;
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&timed_out);
    let cancel_flag = Arc::clone(&cancelled);
    hooks.0.progress_handler(
        PROGRESS_STEPS,
        Some(move || {
            let over = Instant::now() >= deadline;
            if over {
                flag.store(true, Ordering::Relaxed);
            }
            over || cancel_flag.load(Ordering::Relaxed)
        }),
    )?;

    let result = run(hooks.0, &composed, max_rows);
    drop(hooks);
    if let Some(message) = refused.get() {
        return Err(SqlQueryError::NotSelect(message.clone()));
    }
    if timed_out.load(Ordering::Relaxed) && result.is_err() {
        return Err(SqlQueryError::Timeout { secs: timeout_secs });
    }
    result
}

fn run(
    conn: &rusqlite::Connection,
    composed: &ComposedQuery,
    max_rows: usize,
) -> Result<QueryResult, SqlQueryError> {
    let mut stmt = conn.prepare(&composed.sql)?;
    // SQLite has no authorizer action for VACUUM; a prepared statement that
    // would write reports itself as not read-only.
    if !stmt.readonly() {
        return Err(SqlQueryError::NotSelect(
            "only SELECT queries are allowed".to_string(),
        ));
    }
    for (index, param) in composed.params.iter().enumerate() {
        match param {
            NativeParam::Runtime(value) => {
                stmt.raw_bind_parameter(index + 1, SqliteParam::from_runtime(value.clone()))?
            }
            NativeParam::User(value) => stmt.raw_bind_parameter(index + 1, value)?,
            NativeParam::Json(text) => stmt.raw_bind_parameter(index + 1, text)?,
        }
    }
    read_query_result(&mut stmt, max_rows)
}

fn refusal(action: &AuthAction<'_>) -> String {
    let what = match action {
        AuthAction::Read { table_name, .. } => {
            return format!("table '{table_name}' cannot be read by a SQL Query");
        }
        AuthAction::Function { function_name } => {
            return format!("function '{function_name}' is not available to SQL Queries");
        }
        AuthAction::Insert { table_name } if table_name.starts_with("sqlite_") => "CREATE",
        AuthAction::Delete { table_name } if table_name.starts_with("sqlite_") => "DROP",
        AuthAction::Insert { .. } => "INSERT",
        AuthAction::Update { .. } => "UPDATE",
        AuthAction::Delete { .. } => "DELETE",
        AuthAction::Pragma { .. } => "PRAGMA",
        AuthAction::Attach { .. } => "ATTACH",
        AuthAction::Detach { .. } => "DETACH",
        _ => "non-SELECT",
    };
    format!("only SELECT queries are allowed; {what} statements are not permitted")
}

#[cfg(test)]
mod tests {
    use helios_sof::sqlquery::{
        CALLER_SQL_LIMITS, MAX_SQL_COMPOUND_SELECT_TERMS, MAX_SQL_LIKE_PATTERN_BYTES,
        MAX_SQL_RESULT_BYTES, MAX_SQL_STATEMENT_BYTES, MAX_SQL_VALUE_BYTES,
    };
    use rusqlite::limits::Limit;
    use serde_json::{Value, json};

    use crate::backends::sqlite::SqliteBackend;
    use crate::core::ResourceStorage;
    use crate::core::sof_runner::{NativeRelation, NativeRelationSource, SofError, ViewFilters};
    use crate::tenant::{TenantId, TenantPermissions};
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_authorizer_allows_only_listed_functions_and_those_of_the_compiled_views() {
        for name in [
            "json_extract",
            "JSON_EXTRACT",
            "coalesce",
            "like",
            "->>",
            "fhir_last_segment",
            "FHIR_LAST_SEGMENT",
            "sof_repeat_guard",
        ] {
            assert!(function_allowed(name), "{name}");
        }
        // Only the composed statement may call these, not a Library's SQL.
        for name in COMPILED_VIEW_FUNCTIONS {
            assert!(!sqlite_function_allowed(name), "{name}");
        }
        for name in [
            "load_extension",
            "sqlite_version",
            "sqlite_source_id",
            "sqlite_compileoption_get",
            "sqlite_compileoption_used",
            "fts3_tokenizer",
            "fts5_source_id",
            "rtreecheck",
            "changes",
            "a_function_registered_later",
        ] {
            assert!(!function_allowed(name), "{name}");
        }
    }

    fn pool() -> Pool<SqliteConnectionManager> {
        Pool::builder()
            .max_size(1)
            .build(SqliteConnectionManager::memory())
            .expect("pool")
    }

    fn select(
        pool: &Pool<SqliteConnectionManager>,
        sql: &str,
    ) -> Result<QueryResult, SqlQueryError> {
        execute(
            pool,
            ComposedQuery {
                sql: sql.to_string(),
                params: Vec::new(),
                has_join: false,
                decorrelated: false,
            },
            1000,
            Duration::from_secs(30),
            None,
            30,
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// The pooled connection's value of every limit of [`CALLER_SQL_LIMITS`],
    /// in the order of that list.
    fn limits(pool: &Pool<SqliteConnectionManager>) -> Vec<i32> {
        let conn = pool.get().expect("connection");
        CALLER_SQL_LIMITS
            .iter()
            .map(|(limit, _)| conn.limit(*limit).expect("limit"))
            .collect()
    }

    /// One statement past each limit of [`CALLER_SQL_LIMITS`] that bounds the
    /// statement itself, named by the text SQLite refuses it with.
    fn statements_over_a_limit() -> Vec<(&'static str, String)> {
        vec![
            (
                "statement too long",
                format!(
                    "SELECT 1 AS n /* {} */",
                    "x".repeat(MAX_SQL_STATEMENT_BYTES as usize)
                ),
            ),
            (
                "LIKE or GLOB pattern too complex",
                format!(
                    "SELECT 'a' LIKE '{}' AS n",
                    "x".repeat(MAX_SQL_LIKE_PATTERN_BYTES as usize + 1)
                ),
            ),
            (
                "too many terms in compound SELECT",
                format!(
                    "SELECT 1 AS n{}",
                    " UNION ALL SELECT 1".repeat(MAX_SQL_COMPOUND_SELECT_TERMS as usize)
                ),
            ),
        ]
    }

    #[test]
    fn a_value_past_the_length_limit_fails_the_statement() {
        let pool = pool();
        let over = i64::from(MAX_SQL_VALUE_BYTES) + 1;
        for sql in [
            "SELECT length(zeroblob(900000000)) AS n".to_string(),
            "SELECT length(randomblob(200000000)) AS n".to_string(),
            format!("SELECT length(zeroblob({over})) AS n"),
        ] {
            let err = match select(&pool, &sql) {
                Ok(result) => panic!("{sql}: expected a refusal, got {:?}", result.rows),
                Err(e) => e,
            };
            assert!(
                matches!(
                    &err,
                    SqlQueryError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                        if e.code == rusqlite::ErrorCode::TooBig
                ),
                "{sql}: {err}"
            );
        }
    }

    #[test]
    fn a_value_under_the_length_limit_is_returned() {
        let pool = pool();
        let result = select(&pool, "SELECT length(randomblob(1000000)) AS n").expect("query");
        assert_eq!(result.rows, vec![vec![Some(serde_json::json!(1_000_000))]]);
    }

    fn rows_of(rows: usize, value: &str) -> String {
        format!(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT {rows}) \
             SELECT {value} FROM c"
        )
    }

    /// #3768: 12 rows with one value of about 100 MB each end at the result
    /// budget instead of being buffered, and the connection stays usable.
    #[test]
    fn a_result_past_the_byte_budget_fails_the_statement() {
        let pool = pool();
        let before = limits(&pool);
        let sql = rows_of(12, "printf('%.*c', 100000000, 'x') AS v");
        let err = match select(&pool, &sql) {
            Ok(result) => panic!("expected a refusal, got {} rows", result.rows.len()),
            Err(e) => e,
        };
        assert!(
            matches!(
                err,
                SqlQueryError::ResultTooLarge {
                    max_bytes: MAX_SQL_RESULT_BYTES
                }
            ),
            "{err}"
        );
        assert!(
            err.to_string().contains(&MAX_SQL_RESULT_BYTES.to_string()),
            "{err}"
        );
        assert_eq!(limits(&pool), before);
        let result = select(&pool, "SELECT 1 AS n").expect("query");
        assert_eq!(result.rows, vec![vec![Some(json!(1))]]);
    }

    #[test]
    fn a_result_inside_the_byte_budget_is_returned() {
        let pool = pool();
        let result =
            select(&pool, &rows_of(12, "printf('%.*c', 1000000, 'x') AS v")).expect("query");
        assert_eq!(result.rows.len(), 12);
    }

    #[test]
    fn a_statement_over_a_caller_sql_limit_fails_the_statement() {
        let pool = pool();
        for (expected, sql) in statements_over_a_limit() {
            let err = match select(&pool, &sql) {
                Ok(result) => panic!("{expected}: expected a refusal, got {:?}", result.rows),
                Err(e) => e,
            };
            assert!(matches!(err, SqlQueryError::Sqlite(_)), "{expected}");
            let message = err.to_string();
            assert!(
                message.contains(expected),
                "{expected}: {}",
                message.chars().take(200).collect::<String>()
            );
        }
        let result = select(&pool, "SELECT 1 AS n").expect("query");
        assert_eq!(result.rows, vec![vec![Some(json!(1))]]);
    }

    #[test]
    fn a_statement_inside_the_caller_sql_limits_runs() {
        let pool = pool();
        for sql in [
            format!(
                "SELECT 'a' LIKE '{}' AS n",
                "x".repeat(MAX_SQL_LIKE_PATTERN_BYTES as usize / 2)
            ),
            format!(
                "SELECT 1 AS n{}",
                " UNION ALL SELECT 1".repeat(MAX_SQL_COMPOUND_SELECT_TERMS as usize / 2)
            ),
        ] {
            if let Err(e) = select(&pool, &sql) {
                panic!("{sql}: {e}");
            }
        }
    }

    #[test]
    fn the_pooled_connection_gets_its_own_limits_back() {
        let pool = pool();
        let before = limits(&pool);
        for (stored, (limit, lowered)) in before.iter().zip(CALLER_SQL_LIMITS) {
            assert!(*stored > lowered, "{limit:?}: {stored}");
        }

        select(&pool, "SELECT 1 AS n").expect("query");
        assert_eq!(limits(&pool), before);

        assert!(select(&pool, "SELECT length(zeroblob(900000000)) AS n").is_err());
        assert_eq!(limits(&pool), before);

        for (expected, sql) in statements_over_a_limit() {
            assert!(select(&pool, &sql).is_err(), "{expected}");
            assert_eq!(limits(&pool), before, "{expected}");
        }

        assert!(select(&pool, "DELETE FROM sqlite_master").is_err());
        assert_eq!(limits(&pool), before);
    }

    /// A limit the connection already holds below the caller SQL value is
    /// kept while the statement runs, and given back as it was.
    #[test]
    fn a_limit_already_below_the_caller_sql_value_is_kept() {
        let pool = pool();
        pool.get()
            .expect("connection")
            .set_limit(Limit::SQLITE_LIMIT_COMPOUND_SELECT, 2)
            .expect("limit");
        let before = limits(&pool);

        let err = select(&pool, "SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3")
            .err()
            .expect("three terms pass the connection's own limit of two");
        assert!(
            err.to_string()
                .contains("too many terms in compound SELECT"),
            "{err}"
        );
        assert_eq!(limits(&pool), before);
    }

    /// Views in the widest plan: `HFS_SOF_SQLQUERY_MAX_VDS` at its default.
    const WIDEST_PLAN_VIEWS: usize = 16;
    /// Columns of each view in the widest plan.
    const WIDEST_PLAN_COLUMNS: usize = 64;
    /// How many times over the widest plan has to fit the limits.
    const WIDEST_PLAN_MARGIN: usize = 4;

    /// An Observation view of [`WIDEST_PLAN_COLUMNS`] columns: typed and
    /// untyped root columns, a reference key, a `first()`, an `ofType()`, an
    /// `extension()` filter per column, a `where` and a `forEach`.
    fn wide_view(index: usize) -> Value {
        let mut columns = vec![
            json!({"name": "id", "path": "id", "type": "id"}),
            json!({"name": "patient_id", "path": "subject.getReferenceKey(Patient)",
                   "type": "string"}),
        ];
        for c in columns.len()..WIDEST_PLAN_COLUMNS - 2 {
            columns.push(match c % 4 {
                0 => json!({"name": format!("code_{c}"), "path": "code.coding.first().code",
                            "type": "code"}),
                1 => json!({"name": format!("value_{c}"),
                            "path": "value.ofType(Quantity).value", "type": "decimal"}),
                2 => json!({"name": format!("rank_{c}"),
                            "path": format!(
                                "extension('http://example.org/rank-{c}').value.ofType(integer)"
                            ),
                            "type": "integer"}),
                _ => json!({"name": format!("status_{c}"), "path": "status"}),
            });
        }
        json!({
            "resourceType": "ViewDefinition", "name": format!("wide_{index}"),
            "resource": "Observation", "status": "active",
            "where": [{"path": "status = 'final'"}],
            "select": [
                {"column": columns},
                {"forEach": "code.coding", "column": [
                    {"name": "coding_code", "path": "code", "type": "code"},
                    {"name": "coding_system", "path": "system", "type": "uri"}
                ]}
            ]
        })
    }

    /// [`WIDEST_PLAN_VIEWS`] wide views under the labels `v0`, `v1`, ..., and
    /// a query that joins them all and reads a column of each.
    fn widest_plan() -> NativeSqlQuery {
        let relations = (0..WIDEST_PLAN_VIEWS)
            .map(|v| NativeRelation {
                name: format!("__sof_node_{v}"),
                display: format!("wide_{v}"),
                labels: vec![format!("v{v}")],
                source: NativeRelationSource::View(wide_view(v)),
                slice: None,
            })
            .collect();
        let values: String = (0..WIDEST_PLAN_VIEWS)
            .map(|v| format!(", v{v}.value_5 AS value_{v}, v{v}.coding_code AS code_{v}"))
            .collect();
        let joins: String = (1..WIDEST_PLAN_VIEWS)
            .map(|v| format!(" JOIN v{v} ON v{v}.id = v0.id"))
            .collect();
        NativeSqlQuery {
            relations,
            sql: format!(
                "SELECT v0.id AS id{values} FROM v0{joins} \
                 WHERE v0.patient_id = 'p1' AND v0.value_5 > 100 ORDER BY v0.id"
            ),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 1000,
            timeout: Duration::from_secs(60),
            peek: false,
            peek_order: PeekOrder::Preserve,
            export: false,
        }
    }

    async fn compose_widest_plan(tenant_id: &str) -> ComposedQuery {
        compose(
            SqlDialect::Sqlite,
            FhirVersion::default_enabled(),
            tenant_id,
            &widest_plan(),
            |_refs: Vec<String>| async { Ok::<Vec<Value>, SofError>(Vec::new()) },
        )
        .await
        .expect("the widest plan composes")
    }

    /// A primary database with two Observations of one patient under `wide`.
    async fn widest_plan_backend() -> (SqliteBackend, TenantContext) {
        let backend = SqliteBackend::with_config(":memory:", Default::default()).expect("backend");
        backend.init_schema().expect("schema");
        let tenant = TenantContext::new(TenantId::new("wide"), TenantPermissions::full_access());
        for (id, value) in [("o1", 170.5), ("o2", 171.0)] {
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({"resourceType": "Observation", "id": id, "status": "final",
                           "subject": {"reference": "Patient/p1"},
                           "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
                           "valueQuantity": {"value": value, "unit": "cm"}}),
                    FhirVersion::default_enabled(),
                )
                .await
                .expect("seed observation");
        }
        (backend, tenant)
    }

    /// Whether `sql` prepares on a pooled connection once `limit` is `value`.
    /// The connection gets its own value back.
    fn prepares_with(
        pool: &Pool<SqliteConnectionManager>,
        sql: &str,
        limit: Limit,
        value: i32,
    ) -> Result<(), String> {
        let conn = pool.get().expect("connection");
        let stored = conn.set_limit(limit, value).expect("limit");
        let prepared = conn
            .prepare(sql)
            .map(|_| ())
            .map_err(|e| e.to_string().chars().take(200).collect());
        conn.set_limit(limit, stored).expect("limit");
        prepared
    }

    /// The widest supported plan, composed as `run_sql_query` composes it,
    /// runs under the caller SQL limits, and would still fit if every limit on
    /// the statement were [`WIDEST_PLAN_MARGIN`] times lower (#3512).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_widest_plan_runs_under_the_caller_sql_limits_with_margin() {
        let (backend, tenant) = widest_plan_backend().await;
        let pool = backend.pool();
        let composed = compose_widest_plan(tenant.tenant_id().as_ref()).await;
        let sql = composed.sql.clone();

        let result = tokio::task::spawn_blocking({
            let pool = pool.clone();
            move || {
                execute(
                    &pool,
                    composed,
                    1000,
                    Duration::from_secs(60),
                    None,
                    60,
                    Arc::new(AtomicBool::new(false)),
                )
            }
        })
        .await
        .expect("worker")
        .expect("the widest plan runs");
        assert_eq!(result.columns.len(), 1 + 2 * WIDEST_PLAN_VIEWS);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0], Some(json!("o1")));
        assert_eq!(result.rows[0][1], Some(json!(170.5)));
        assert_eq!(result.rows[0][2], Some(json!("8302-2")));

        assert!(
            sql.len() * WIDEST_PLAN_MARGIN <= MAX_SQL_STATEMENT_BYTES as usize,
            "the composed statement is {} bytes",
            sql.len()
        );
        let limit = Limit::SQLITE_LIMIT_COMPOUND_SELECT;
        let value = MAX_SQL_COMPOUND_SELECT_TERMS / WIDEST_PLAN_MARGIN as i32;
        if let Err(e) = prepares_with(&pool, &sql, limit, value) {
            panic!("{limit:?} = {value}: {e}");
        }
    }

    /// Prints what the widest plan needs of each limit. Run it to choose the
    /// values of `CALLER_SQL_LIMITS`:
    /// `cargo test -p helios-persistence --lib sof::sqlite_native -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "a measurement, not a check"]
    async fn measure_the_widest_plan() {
        let (backend, tenant) = widest_plan_backend().await;
        let pool = backend.pool();
        let composed = compose_widest_plan(tenant.tenant_id().as_ref()).await;
        println!(
            "widest plan: {WIDEST_PLAN_VIEWS} views of {WIDEST_PLAN_COLUMNS} columns: \
             {} bytes (limit {MAX_SQL_STATEMENT_BYTES}), {} bound slots",
            composed.sql.len(),
            composed.params.len()
        );
        for (limit, lowered) in [
            (Limit::SQLITE_LIMIT_EXPR_DEPTH, 1000),
            (
                Limit::SQLITE_LIMIT_COMPOUND_SELECT,
                MAX_SQL_COMPOUND_SELECT_TERMS,
            ),
            (Limit::SQLITE_LIMIT_COLUMN, 2000),
            (Limit::SQLITE_LIMIT_FUNCTION_ARG, 1000),
            (Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 32766),
        ] {
            let needed = (1..=lowered)
                .find(|value| prepares_with(&pool, &composed.sql, limit, *value).is_ok());
            println!("{limit:?}: needs {needed:?} (limit {lowered})");
        }
    }

    #[tokio::test]
    async fn sliced_cte_uses_primary_key_index_in_sqlite_explain() {
        use crate::backends::sqlite::SqliteBackend;
        use crate::core::ResourceStorage;
        use crate::core::sof_runner::{
            NativeRelation, NativeRelationSource, NativeSqlQuery, ViewFilters, ViewSlice,
        };
        use crate::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        let backend = SqliteBackend::in_memory().expect("sqlite in-memory");
        backend.init_schema().expect("init schema");
        let tenant =
            TenantContext::new(TenantId::new("explain-t"), TenantPermissions::full_access());
        for i in 0..20 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p-{i:04}"),
                        "gender": if i % 2 == 0 { "female" } else { "male" }
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed");
        }

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "gender", "path": "gender", "type": "code"}
            ]}]
        });
        let query = NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "pts".to_string(),
                labels: vec!["pts".to_string()],
                source: NativeRelationSource::View(view),
                slice: Some(ViewSlice::Range {
                    after: "p-0001".to_string(),
                    through: "p-0005".to_string(),
                }),
            }],
            sql: "SELECT id, gender FROM pts".to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 101,
            timeout: Duration::from_secs(5),
            peek: true,
            peek_order: PeekOrder::Canonical { columns: 2 },
            export: false,
        };
        let composed = compose(
            SqlDialect::Sqlite,
            FhirVersion::R4,
            tenant.tenant_id().as_str(),
            &query,
            |_| async { Ok(Vec::new()) },
        )
        .await
        .expect("compose");
        let wrapped = wrap_peek_order(composed.sql, query.peek_order, query.max_rows);

        let conn = backend.get_connection().expect("conn");
        let explain_sql = format!("EXPLAIN QUERY PLAN {wrapped}");
        let mut stmt = conn.prepare(&explain_sql).expect("prepare explain");
        for (index, param) in composed.params.iter().enumerate() {
            if let NativeParam::Runtime(value) = param {
                stmt.raw_bind_parameter(index + 1, SqliteParam::from_runtime(value.clone()))
                    .expect("bind");
            }
        }
        let mut rows = stmt.raw_query();
        let mut details = Vec::new();
        while let Some(row) = rows.next().expect("explain row") {
            let detail: String = row.get(3).expect("detail col");
            details.push(detail);
        }
        let joined = details.join("\n");
        assert!(
            details.iter().any(|d| d.contains("SEARCH")
                && (d.contains("PRIMARY KEY") || d.contains("sqlite_autoindex_resources_1"))
                && d.contains("id>?")
                && (d.contains("id<?") || d.contains("id<=?"))),
            "expected SQLite EXPLAIN QUERY PLAN to range-scan id via the resources primary key:\n{joined}"
        );
        assert!(
            !details.iter().any(|d| d.starts_with("SCAN r")),
            "sliced CTE must not full-scan resources:\n{joined}"
        );
    }

    /// C7: Native SQLite peek execution bounds pool checkout by the remaining
    /// time rather than waiting for r2d2's default 30 s checkout timeout.
    #[test]
    fn native_sqlite_peek_bounds_pool_checkout() {
        let pool = pool();
        let _held = pool.get().expect("hold sole connection");
        let started = Instant::now();
        let deadline = started + Duration::from_millis(40);
        let Err(err) = execute(
            &pool,
            ComposedQuery {
                sql: "SELECT 1".to_string(),
                params: Vec::new(),
                has_join: false,
                decorrelated: false,
            },
            10,
            Duration::from_secs(1),
            Some(deadline),
            1,
            Arc::new(AtomicBool::new(false)),
        ) else {
            panic!("held pool must time out peek checkout under remaining deadline");
        };
        assert!(
            matches!(err, SqlQueryError::Timeout { .. }),
            "expected Timeout, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "bounded peek checkout took too long: {:?}",
            started.elapsed()
        );
    }

    fn count_to(rows: u64) -> ComposedQuery {
        ComposedQuery {
            sql: format!(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT {rows}) \
                 SELECT COUNT(*) AS n FROM c"
            ),
            params: Vec::new(),
            has_join: false,
            decorrelated: false,
        }
    }

    /// #3131: a query whose caller is gone stops long before its time limit,
    /// and its connection goes back without the handler that stopped it.
    #[test]
    fn a_query_nobody_waits_for_is_interrupted() {
        let pool = pool();
        let cancelled = Arc::new(AtomicBool::new(false));
        let caller = CancelOnDrop(Arc::clone(&cancelled));
        drop(caller);
        let abandoned = execute(
            &pool,
            count_to(100_000_000),
            10,
            Duration::from_secs(3_600),
            None,
            3_600,
            cancelled,
        );
        let Err(SqlQueryError::Sqlite(e)) = abandoned else {
            panic!("expected an interrupted statement");
        };
        assert_eq!(
            e.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );

        let counted: i64 = pool
            .get()
            .unwrap()
            .query_row(&count_to(1_000_000).sql, [], |row| row.get(0))
            .unwrap();
        assert_eq!(counted, 1_000_000);
    }

    /// #3131: a query somebody waits for runs to its end.
    #[test]
    fn a_query_with_a_waiting_caller_completes() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let _caller = CancelOnDrop(Arc::clone(&cancelled));
        let result = execute(
            &pool(),
            count_to(1_000_000),
            10,
            Duration::from_secs(3_600),
            None,
            3_600,
            cancelled,
        )
        .unwrap();
        assert_eq!(result.rows.len(), 1);
    }
}
