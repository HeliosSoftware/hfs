//! Running a SQL Query Library inside the primary SQLite database (#2902).
//!
//! The statement comes from [`super::native_query::compose`]. It runs on a
//! pooled connection of the primary database under two per-statement hooks
//! and a per-statement value size limit, all removed before the connection
//! goes back to the pool:
//!
//! - an authorizer that allows only reads (the layer below the SQL check of
//!   `helios_sof::sqlquery::native`): no write, DDL, `PRAGMA`, `ATTACH`, no
//!   read of the `sqlite_*` schema tables, no `load_extension`;
//! - a progress handler that interrupts the statement at its time limit, or as
//!   soon as nobody waits for its result;
//! - `SQLITE_LIMIT_LENGTH` lowered to
//!   [`MAX_SQL_VALUE_BYTES`], so a value past it fails the statement instead
//!   of being allocated.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use helios_fhir::FhirVersion;
use helios_sof::sqlquery::{MAX_SQL_VALUE_BYTES, QueryResult, SqlQueryError, read_query_result};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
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
        AuthAction::Function { function_name }
            if !function_name.eq_ignore_ascii_case("load_extension") =>
        {
            Authorization::Allow
        }
        other => {
            let _ = record.set(refusal(&other));
            Authorization::Deny
        }
    };
    let stored_limit = conn.limit(Limit::SQLITE_LIMIT_LENGTH)?;
    let hooks = Hooks(conn, stored_limit);
    hooks
        .0
        .set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_SQL_VALUE_BYTES)?;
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
    use std::time::Duration;

    use super::*;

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
            },
            10,
            Duration::from_secs(30),
            None,
            30,
            Arc::new(AtomicBool::new(false)),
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
