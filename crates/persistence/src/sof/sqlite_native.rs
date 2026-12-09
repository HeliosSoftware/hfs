//! Running a SQL Query Library inside the primary SQLite database (#2902).
//!
//! The statement comes from [`super::native_query::compose`]. It runs on a
//! pooled connection of the primary database under two per-statement hooks
//! and a per-statement value size limit, all removed before the connection
//! goes back to the pool:
//!
//! - an authorizer that allows only reads (the layer below the SQL check of
//!   `helios_sof::sqlquery::native`): no write, DDL, `PRAGMA`, `ATTACH`, no
//!   read of the `sqlite_*` schema tables, and no call to a function that
//!   is neither on the list a SQL Query may call
//!   (`helios_sof::sqlquery::sqlite_function_allowed`) nor one the compiled
//!   views call;
//! - a progress handler that interrupts the statement at its time limit, or as
//!   soon as nobody waits for its result;
//! - `SQLITE_LIMIT_LENGTH` lowered to
//!   [`MAX_SQL_VALUE_BYTES`], so a value past it fails the statement instead
//!   of being allocated.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use helios_fhir::FhirVersion;
use helios_sof::sqlquery::{
    MAX_SQL_VALUE_BYTES, QueryResult, SqlQueryError, read_query_result, sqlite_function_allowed,
};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use tokio::sync::oneshot;
use tracing::{debug, trace};

use crate::core::sof_runner::NativeSqlQuery;
use crate::tenant::TenantContext;

use super::compiler::SqlDialect;
use super::native_query::{ComposedQuery, NativeParam, compose};
use super::sqlite::{SqliteParam, load_group_documents};

/// SQLite virtual-machine steps between two checks of the time limit and of
/// whether the result is still wanted.
const PROGRESS_STEPS: i32 = 10_000;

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
/// future (a request timeout, a disconnect, a cancelled export job) interrupts
/// it.
pub(super) async fn run_sql_query(
    pool: &Pool<SqliteConnectionManager>,
    fhir_version: FhirVersion,
    tenant: &TenantContext,
    query: NativeSqlQuery,
) -> Result<QueryResult, SqlQueryError> {
    let tenant_id = tenant.tenant_id().to_string();
    let stored_version = query.filters.fhir_version.map(|v| v.as_mime_param());
    let composed = compose(
        SqlDialect::Sqlite,
        fhir_version,
        &tenant_id,
        &query,
        // SQLite keeps no stored copies of views.
        &Default::default(),
        |refs| load_group_documents(pool.clone(), tenant_id.clone(), stored_version, refs),
    )
    .await?;
    debug!(runner = "sqlite-indb", tenant = %tenant_id, relations = query.relations.len(), "running SQL query in the primary database");
    trace!(runner = "sqlite-indb", sql = %composed.sql, "composed SQL query");
    let pool = pool.clone();
    let max_rows = query.max_rows;
    let timeout = query.timeout;
    // `_caller` lives as long as this future, so dropping the future closes
    // `watch`.
    let (watch, _caller) = oneshot::channel::<()>();
    tokio::task::spawn_blocking(move || execute(&pool, composed, max_rows, timeout, watch))
        .await
        .map_err(|e| SqlQueryError::Internal(format!("sqlquery worker panicked: {e}")))?
}

/// Removes the statement's hooks and puts back the connection's value size
/// limit (the second field) when the statement is done, however it ends, so
/// the pooled connection is returned as it was taken.
struct Hooks<'c>(&'c mut rusqlite::Connection, i32);

impl Drop for Hooks<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let _ = self.0.progress_handler(0, None::<fn() -> bool>);
        let _ = self.0.set_limit(Limit::SQLITE_LIMIT_LENGTH, self.1);
    }
}

fn execute(
    pool: &Pool<SqliteConnectionManager>,
    composed: ComposedQuery,
    max_rows: usize,
    timeout: Duration,
    watch: oneshot::Sender<()>,
) -> Result<QueryResult, SqlQueryError> {
    let mut conn = pool.get().map_err(|e| {
        SqlQueryError::SourceUnavailable(format!("failed to acquire SQLite connection: {e}"))
    })?;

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
    let stored_limit = conn.limit(Limit::SQLITE_LIMIT_LENGTH)?;
    let hooks = Hooks(&mut conn, stored_limit);
    hooks
        .0
        .set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_SQL_VALUE_BYTES)?;
    // Fail closed: if the authorizer cannot be installed, run nothing.
    hooks.0.authorizer(Some(read_only))?;
    let deadline = Instant::now() + timeout;
    let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&timed_out);
    hooks.0.progress_handler(
        PROGRESS_STEPS,
        Some(move || {
            let over = Instant::now() >= deadline;
            if over {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            over || watch.is_closed()
        }),
    )?;

    let result = run(hooks.0, &composed, max_rows);
    drop(hooks);
    if let Some(message) = refused.get() {
        return Err(SqlQueryError::NotSelect(message.clone()));
    }
    if timed_out.load(std::sync::atomic::Ordering::Relaxed) && result.is_err() {
        return Err(SqlQueryError::Timeout {
            secs: timeout.as_secs(),
        });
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
        let (watch, _caller) = oneshot::channel::<()>();
        execute(
            pool,
            ComposedQuery {
                sql: sql.to_string(),
                params: Vec::new(),
                used_stored: false,
            },
            10,
            Duration::from_secs(30),
            watch,
        )
    }

    fn length_limit(pool: &Pool<SqliteConnectionManager>) -> i32 {
        pool.get()
            .expect("connection")
            .limit(Limit::SQLITE_LIMIT_LENGTH)
            .expect("limit")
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

    #[test]
    fn the_pooled_connection_gets_its_own_limit_back() {
        let pool = pool();
        let before = length_limit(&pool);
        assert!(before > MAX_SQL_VALUE_BYTES);

        select(&pool, "SELECT 1 AS n").expect("query");
        assert_eq!(length_limit(&pool), before);

        assert!(select(&pool, "SELECT length(zeroblob(900000000)) AS n").is_err());
        assert_eq!(length_limit(&pool), before);

        assert!(select(&pool, "DELETE FROM sqlite_master").is_err());
        assert_eq!(length_limit(&pool), before);
    }

    fn count_to(rows: u64) -> ComposedQuery {
        ComposedQuery {
            sql: format!(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT {rows}) \
                 SELECT COUNT(*) AS n FROM c"
            ),
            params: Vec::new(),
            used_stored: false,
        }
    }

    /// #3131: a query whose caller is gone stops long before its time limit,
    /// and its connection goes back without the handler that stopped it.
    #[test]
    fn a_query_nobody_waits_for_is_interrupted() {
        let pool = pool();
        let (watch, caller) = oneshot::channel::<()>();
        drop(caller);
        let abandoned = execute(
            &pool,
            count_to(100_000_000),
            10,
            Duration::from_secs(3_600),
            watch,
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
        let (watch, _caller) = oneshot::channel::<()>();
        let result = execute(
            &pool(),
            count_to(1_000_000),
            10,
            Duration::from_secs(3_600),
            watch,
        )
        .unwrap();
        assert_eq!(result.rows.len(), 1);
    }
}
