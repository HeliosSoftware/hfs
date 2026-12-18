//! Running a SQL Query Library inside the primary PostgreSQL database (#2902).
//!
//! The statement comes from [`super::native_query::compose`]. It runs in a
//! `READ ONLY` transaction with `statement_timeout` set to the query's time
//! limit, the layer below the SQL check of `helios_sof::sqlquery::native`:
//! whatever the statement contains, PostgreSQL refuses a write and stops it
//! at the limit. JIT thresholds are raised to `50_000_000` for the statement's
//! transaction (`apply_planner_guards`): normal composed JSONB/view queries
//! (cost ~10k–2M) avoid LLVM compilation overhead while genuinely massive
//! nested-loop plans (cost >= 50M) still receive optimized+inlined JIT. On
//! PostgreSQL 18+, full (non-peek, non-export, non-sliced, non-compartment)
//! join queries also set `enable_nestloop = off` transaction-locally so
//! multi-predicate JSONB selectivity collapse does not trap joins in nested
//! loops.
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
use tracing::{debug, trace, warn};

use crate::backends::postgres::tls::PostgresTlsConnector;
use crate::core::sof_runner::{NativeSqlQuery, PeekOrder, SofError};
use crate::tenant::TenantContext;

use super::compiler::SqlDialect;
use super::decode::{ColumnDecode, decode_text};
use super::native_query::{
    ComposeOptions, ComposedQuery, NativeParam, compose_with_options, is_full_sql_query,
    query_may_prefilter,
};
use super::postgres::{
    PgCancelGuard, PgParam, box_params, is_settled_db_error, load_group_documents,
    load_group_documents_on_client,
};
use super::prefilter::{
    PrefilterContext, PrefilterOutcome, TokenPrefilterCandidate, resolve_pg_prefilter,
};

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

/// The resource ids a token prefilter narrows `candidate` to, or `None` when
/// the prefilter does not apply and the view is read whole.
async fn resolve_prefilter_ids(
    tx: &tokio_postgres::Transaction<'_>,
    prefilter: &PrefilterContext,
    tenant_id: &str,
    requested_version: Option<FhirVersion>,
    candidate: TokenPrefilterCandidate,
    timeout_secs: u64,
) -> Result<Option<Vec<String>>, SqlQueryError> {
    match resolve_pg_prefilter(tx, prefilter, tenant_id, requested_version, &candidate).await {
        Ok(PrefilterOutcome::Applied { ids }) => Ok(Some(ids)),
        Ok(PrefilterOutcome::Fallback { .. }) => Ok(None),
        Err(e) => Err(query_error(&e, timeout_secs)),
    }
}

fn log_composed_query(tenant_id: &str, query: &NativeSqlQuery, sql: &str) {
    debug!(runner = "postgres-indb", tenant = %tenant_id, relations = query.relations.len(), "running SQL query in the primary database");
    trace!(runner = "postgres-indb", sql = %sql, "composed SQL query");
}
/// Runs `query` for `tenant` as one read-only statement.
///
/// `decorrelate` (`HFS_SOF_PG_DECORRELATE`) opts a full-mode query into
/// SELECT-subquery decorrelation. When it is `false`, or the rewrite left the
/// statement alone, the statement is composed and executed exactly as written:
/// no savepoint and no extra round trip. A statement the rewrite did change
/// runs inside a savepoint, and if PostgreSQL rejects it with an SQL or data
/// error the original SQL runs once in the same transaction, within the same
/// time budget (see [`execute_attempt_in_savepoint`]).
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_sql_query(
    pool: &Pool,
    tls: Option<&PostgresTlsConnector>,
    fhir_version: FhirVersion,
    tenant: &TenantContext,
    query: NativeSqlQuery,
    prefilter: PrefilterContext,
    decorrelate: bool,
    scalar_foreach_fusion: bool,
) -> Result<QueryResult, SqlQueryError> {
    let options = ComposeOptions {
        decorrelate,
        multitable_prefilter: prefilter.multitable_prefilter,
        scalar_foreach_fusion,
    };
    let peek = query.peek;
    let timeout = query.timeout;
    let peek_deadline = peek.then(|| Instant::now() + timeout);
    let secs = timeout.as_secs();
    let tenant_id = tenant.tenant_id().to_string();
    let requested_version = query.filters.fhir_version;
    let stored_version = requested_version.map(|v| v.as_mime_param());
    let group_tenant = tenant_id.as_str();

    if query_may_prefilter(SqlDialect::Postgres, &query, prefilter.multitable_prefilter) {
        let client = pool.get().await.map_err(|e| {
            SqlQueryError::SourceUnavailable(format!("failed to acquire Postgres connection: {e}"))
        })?;
        let mut guard = PgCancelGuard::armed(client, tls.cloned());
        // `mut` only for the savepoint of a decorrelated statement.
        let mut tx = guard
            .client_mut()
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| query_error(&e, secs))?;
        let deadline = Instant::now() + timeout;
        let ms = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        if let Err(e) = async {
            tx.batch_execute(JIT_GUARD).await?;
            tx.batch_execute(&format!("SET LOCAL statement_timeout = {ms}"))
                .await
        }
        .await
        {
            if tx.rollback().await.is_ok() {
                guard.disarm();
            }
            return Err(query_error(&e, secs));
        }
        let composed = match compose_with_options(
            SqlDialect::Postgres,
            fhir_version,
            &tenant_id,
            &query,
            options,
            |refs| {
                let tx: &tokio_postgres::Transaction<'_> = &tx;
                async move {
                    load_group_documents_on_client(tx, group_tenant, stored_version, &refs).await
                }
            },
            |candidate| {
                resolve_prefilter_ids(
                    &tx,
                    &prefilter,
                    group_tenant,
                    requested_version,
                    candidate,
                    secs,
                )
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
        // `JIT_GUARD` is already set on this transaction, so only the
        // nested-loop guard is still due.
        let result = if composed.decorrelated {
            log_composed_query(&tenant_id, &query, &composed.sql);
            match execute_attempt_in_savepoint(
                &mut tx,
                composed,
                &query,
                Some(deadline),
                false,
                secs,
                GuardKind::Pg18NestloopOnly,
            )
            .await
            {
                Ok(result) => Ok(result),
                Err(AttemptError::Final(failure)) => Err(failure),
                Err(AttemptError::FallbackEligible(pg_err)) => {
                    log_decorrelate_fallback(&tenant_id, &pg_err);
                    run_original_after_rollback(
                        &tx,
                        fhir_version,
                        &tenant_id,
                        &query,
                        options,
                        deadline,
                        false,
                        secs,
                        GuardKind::Pg18NestloopOnly,
                        |refs| {
                            let tx: &tokio_postgres::Transaction<'_> = &tx;
                            async move {
                                load_group_documents_on_client(
                                    tx,
                                    group_tenant,
                                    stored_version,
                                    &refs,
                                )
                                .await
                            }
                        },
                        |candidate| {
                            resolve_prefilter_ids(
                                &tx,
                                &prefilter,
                                group_tenant,
                                requested_version,
                                candidate,
                                secs,
                            )
                        },
                    )
                    .await
                }
            }
        } else {
            async {
                apply_pg18_nestloop_guard(&tx, &query, composed.has_join).await?;
                log_composed_query(&tenant_id, &query, &composed.sql);
                execute(
                    &tx,
                    &composed.sql,
                    composed.params,
                    query.max_rows,
                    timeout,
                    Some(deadline),
                    false,
                    secs,
                    query.peek_order,
                )
                .await
            }
            .await
        };
        if tx.rollback().await.is_ok() {
            guard.disarm();
        }
        return result.map_err(|e| match e {
            Failure::Postgres(e) => query_error(&e, secs),
            Failure::Query(e) => e,
        });
    }

    let composed = compose_with_options(
        SqlDialect::Postgres,
        fhir_version,
        &tenant_id,
        &query,
        options,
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
            load_group_documents(pool, tls, group_tenant, stored_version, group_budget, &refs).await
        },
        |_| async { Ok(None) },
    )
    .await?;
    if let Some(deadline) = peek_deadline {
        let _ = remaining_ms(deadline, secs)?;
    }
    log_composed_query(&tenant_id, &query, &composed.sql);

    let client = pool.get().await.map_err(|e| {
        SqlQueryError::SourceUnavailable(format!("failed to acquire Postgres connection: {e}"))
    })?;
    let mut guard = PgCancelGuard::armed(client, tls.cloned());
    // `mut` only for the savepoint of a decorrelated statement.
    let mut tx = guard
        .client_mut()
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .map_err(|e| query_error(&e, secs))?;
    let result = if composed.decorrelated {
        // The rewritten statement and its fallback share one time budget,
        // counted from here.
        let deadline = Instant::now() + timeout;
        match execute_attempt_in_savepoint(
            &mut tx,
            composed,
            &query,
            Some(deadline),
            query.peek,
            secs,
            GuardKind::Full,
        )
        .await
        {
            Ok(result) => Ok(result),
            Err(AttemptError::Final(failure)) => Err(failure),
            Err(AttemptError::FallbackEligible(pg_err)) => {
                log_decorrelate_fallback(&tenant_id, &pg_err);
                run_original_after_rollback(
                    &tx,
                    fhir_version,
                    &tenant_id,
                    &query,
                    options,
                    deadline,
                    query.peek,
                    secs,
                    GuardKind::Full,
                    |refs| {
                        let tx: &tokio_postgres::Transaction<'_> = &tx;
                        async move {
                            load_group_documents_on_client(tx, group_tenant, stored_version, &refs)
                                .await
                        }
                    },
                    |_| async { Ok(None) },
                )
                .await
            }
        }
    } else {
        async {
            apply_planner_guards(&tx, &query, composed.has_join).await?;
            execute(
                &tx,
                &composed.sql,
                composed.params,
                query.max_rows,
                timeout,
                peek_deadline,
                query.peek,
                secs,
                query.peek_order,
            )
            .await
        }
        .await
    };
    if tx.rollback().await.is_ok() {
        guard.disarm();
    }
    result.map_err(|e| match e {
        Failure::Postgres(e) => query_error(&e, secs),
        Failure::Query(e) => e,
    })
}

/// Runs `EXPLAIN (FORMAT JSON)` on the composed and peek-wrapped production
/// statement for `query` with its bound parameters.
#[cfg(any(test, feature = "test-utils"))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn explain_sql_query(
    pool: &Pool,
    fhir_version: FhirVersion,
    tenant: &TenantContext,
    query: NativeSqlQuery,
    prefilter: PrefilterContext,
    decorrelate: bool,
    scalar_foreach_fusion: bool,
) -> Result<Value, SqlQueryError> {
    let options = ComposeOptions {
        decorrelate,
        multitable_prefilter: prefilter.multitable_prefilter,
        scalar_foreach_fusion,
    };
    let secs = query.timeout.as_secs();
    let tenant_id = tenant.tenant_id().to_string();
    let requested_version = query.filters.fhir_version;
    let stored_version = requested_version.map(|v| v.as_mime_param());
    let group_tenant = tenant_id.as_str();

    if query_may_prefilter(SqlDialect::Postgres, &query, prefilter.multitable_prefilter) {
        let mut client = pool.get().await.map_err(|e| {
            SqlQueryError::SourceUnavailable(format!("failed to acquire Postgres connection: {e}"))
        })?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| query_error(&e, secs))?;
        let composed = match compose_with_options(
            SqlDialect::Postgres,
            fhir_version,
            &tenant_id,
            &query,
            options,
            |refs| {
                let tx: &tokio_postgres::Transaction<'_> = &tx;
                async move {
                    load_group_documents_on_client(tx, group_tenant, stored_version, &refs).await
                }
            },
            |candidate| {
                resolve_prefilter_ids(
                    &tx,
                    &prefilter,
                    group_tenant,
                    requested_version,
                    candidate,
                    secs,
                )
            },
        )
        .await
        {
            Ok(composed) => composed,
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(e);
            }
        };
        let wrapped = wrap_peek_order(&composed.sql, query.peek_order, query.max_rows);
        let explain_sql = format!("EXPLAIN (FORMAT JSON)\n{wrapped}");
        let result: Result<Value, tokio_postgres::Error> = async {
            apply_planner_guards(&tx, &query, composed.has_join).await?;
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
        return result.map_err(|e| query_error(&e, secs));
    }

    let composed = compose_with_options(
        SqlDialect::Postgres,
        fhir_version,
        &tenant_id,
        &query,
        options,
        |refs| async move {
            load_group_documents(
                pool,
                None,
                group_tenant,
                stored_version,
                Some(query.timeout),
                &refs,
            )
            .await
        },
        |_| async { Ok(None) },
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
        apply_planner_guards(&tx, &query, composed.has_join).await?;
        if query.peek {
            tx.batch_execute("SET LOCAL max_parallel_workers_per_gather = 0")
                .await?;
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

/// Transaction-scoped JIT cost threshold for composed SQL Query runs on all
/// PostgreSQL versions.
///
/// Setting all three thresholds to `50_000_000`:
/// - keeps normal composed JSONB/view queries (typical root cost 10k–2M, even
///   on multi-million-row corpora) completely off JIT (0 ms LLVM compile);
/// - lets genuinely massive CPU-bound nested-loop plans (cost >= 50M, e.g.
///   correlated `EXISTS` over materialized CTEs at ~300M cost) keep full
///   optimized+inlined LLVM JIT (~20% faster than interpreted execution);
/// - avoids the unoptimized `O0` JIT cliff (where `jit_above_cost` triggers
///   without `jit_inline_above_cost` / `jit_optimize_above_cost`, which
///   measured ~30% slower than the interpreter on PostgreSQL 18.3).
const JIT_GUARD: &str = "SET LOCAL jit_above_cost = 50000000; \
                         SET LOCAL jit_inline_above_cost = 50000000; \
                         SET LOCAL jit_optimize_above_cost = 50000000";

/// Transaction-scoped `enable_nestloop = off` on PostgreSQL 18+ only.
///
/// Gated strictly to `server_version_num >= 180000`:
/// - PostgreSQL 18 tracks disabled plan nodes via `disabled_nodes` separately
///   from `startup_cost` / `total_cost`, so mandatory `LATERAL` view detoast
///   fences keep exact costs, preserve parallel workers, keep Hash Join over
///   Merge Join on `LIMIT` queries, and never trip the 50M JIT threshold.
/// - Earlier versions (16/17) add `disable_cost = 1e10` directly into cost for
///   every `LATERAL` fence, causing PostgreSQL's 1% fuzzy cost tie-breaker
///   (`STD_FUZZ_FACTOR`) to drop parallel plans and pick full-Sort Merge Joins
///   even with `jit = off`.
const PG18_NESTLOOP_GUARD: &str = concat!(
    "SELECT pg_catalog.set_config('enable_nestloop', 'off', true) ",
    "WHERE pg_catalog.current_setting('server_version_num')::pg_catalog.int4 >= 180000"
);

/// Transaction-scoped JIT guard plus `enable_nestloop = off` on PostgreSQL 18+
/// in the same round trip.
const JIT_AND_PG18_NESTLOOP_GUARD: &str = concat!(
    "SET LOCAL jit_above_cost = 50000000; ",
    "SET LOCAL jit_inline_above_cost = 50000000; ",
    "SET LOCAL jit_optimize_above_cost = 50000000; ",
    "SELECT pg_catalog.set_config('enable_nestloop', 'off', true) ",
    "WHERE pg_catalog.current_setting('server_version_num')::pg_catalog.int4 >= 180000"
);

/// Returns `true` when the composed statement should run with
/// `enable_nestloop = off` on PostgreSQL 18+.
///
/// Multi-predicate JSONB filters on unindexed view CTEs can collapse
/// PostgreSQL's row estimate to single digits while yielding tens of thousands
/// of rows, trapping joins in nested loops that run for minutes where a hash
/// join finishes in seconds. Disabling nested loops is strictly limited to:
/// - full SQL Queries (`is_full_sql_query`: `!peek`, `!export`, no per-relation `slice`);
/// - queries without `patient` or `group` compartment filters (which compile
///   to indexed `EXISTS` lookups over `search_index` that want nested loops);
/// - queries whose user SQL or dependency SQL View actually contains a join or
///   subquery existence/membership predicate (`composed_has_join`).
fn should_disable_nestloop(query: &NativeSqlQuery, composed_has_join: bool) -> bool {
    composed_has_join
        && is_full_sql_query(query)
        && query.filters.patient.is_empty()
        && query.filters.group.is_empty()
}

/// Applies transaction-scoped JIT thresholds and (when eligible on PostgreSQL
/// 18+) `enable_nestloop = off` in one round trip.
///
/// Every setting is transaction-local (`SET LOCAL` / `set_config(..., true)`),
/// so pooled connections keep their default settings after rollback.
async fn apply_planner_guards(
    tx: &tokio_postgres::Transaction<'_>,
    query: &NativeSqlQuery,
    composed_has_join: bool,
) -> Result<(), tokio_postgres::Error> {
    apply_planner_guards_raw(tx, should_disable_nestloop(query, composed_has_join)).await
}

/// Applies only the PostgreSQL 18+ `enable_nestloop = off` guard when `query`
/// is eligible (used after `compose_with_prefilter` when `JIT_GUARD` was
/// already applied at transaction start).
async fn apply_pg18_nestloop_guard(
    tx: &tokio_postgres::Transaction<'_>,
    query: &NativeSqlQuery,
    composed_has_join: bool,
) -> Result<(), tokio_postgres::Error> {
    if should_disable_nestloop(query, composed_has_join) {
        tx.batch_execute(PG18_NESTLOOP_GUARD).await?;
    }
    Ok(())
}

async fn apply_planner_guards_raw(
    tx: &tokio_postgres::Transaction<'_>,
    disable_nestloop: bool,
) -> Result<(), tokio_postgres::Error> {
    let sql = if disable_nestloop {
        JIT_AND_PG18_NESTLOOP_GUARD
    } else {
        JIT_GUARD
    };
    tx.batch_execute(sql).await
}

#[derive(Debug)]
enum Failure {
    Postgres(tokio_postgres::Error),
    Query(SqlQueryError),
}

impl From<tokio_postgres::Error> for Failure {
    fn from(e: tokio_postgres::Error) -> Self {
        Failure::Postgres(e)
    }
}

/// Which transaction-scoped planner settings a statement still needs before
/// it runs.
#[derive(Clone, Copy)]
enum GuardKind {
    /// The JIT thresholds and, when eligible, the PostgreSQL 18+ nested-loop
    /// guard ([`apply_planner_guards`]).
    Full,
    /// Only the nested-loop guard: the transaction already set `JIT_GUARD`
    /// when it started ([`apply_pg18_nestloop_guard`]).
    Pg18NestloopOnly,
}

impl GuardKind {
    async fn apply(
        self,
        tx: &tokio_postgres::Transaction<'_>,
        query: &NativeSqlQuery,
        composed_has_join: bool,
    ) -> Result<(), tokio_postgres::Error> {
        match self {
            GuardKind::Full => apply_planner_guards(tx, query, composed_has_join).await,
            GuardKind::Pg18NestloopOnly => {
                apply_pg18_nestloop_guard(tx, query, composed_has_join).await
            }
        }
    }
}

/// Why a decorrelated statement did not return a result.
enum AttemptError {
    /// Savepoint was rolled back cleanly after a fallback-eligible PostgreSQL
    /// error; the caller should log and retry the original (non-decorrelated)
    /// SQL once within the same transaction.
    FallbackEligible(tokio_postgres::Error),
    /// Non-retryable error (timeout, connection/shutdown error, query error).
    Final(Failure),
}

/// Returns `true` when `e` is a settled PostgreSQL SQL/data error from a
/// decorrelated statement that can safely be recovered by rolling back the
/// savepoint and retrying the original SQL once.
///
/// Timeouts (`QUERY_CANCELED`), read-only violations, connection errors,
/// shutdowns, and fatal errors are never retried.
fn should_fallback_from_decorrelation(e: &tokio_postgres::Error) -> bool {
    // An unsettled error leaves the session mid-statement or closed, where no
    // `ROLLBACK TO SAVEPOINT` can run.
    if !is_settled_db_error(e) {
        return false;
    }
    let Some(db) = e.as_db_error() else {
        return false;
    };
    is_decorrelate_fallback_sqlstate(db.code())
}

/// Whether `code` reports the statement's own SQL or data (the classes
/// [`query_error`] maps to a database error, plus internal errors), which the
/// rewrite may have caused and the original SQL may not hit.
///
/// A timeout is never retried: the original SQL is the slower plan, and the
/// request's budget is already spent.
fn is_decorrelate_fallback_sqlstate(code: &SqlState) -> bool {
    if *code == SqlState::QUERY_CANCELED || *code == SqlState::READ_ONLY_SQL_TRANSACTION {
        return false;
    }
    matches!(
        &code.code()[..2],
        "42" | "22" | "21" | "0A" | "54" | "2F" | "XX"
    )
}

fn log_decorrelate_fallback(tenant_id: &str, pg_err: &tokio_postgres::Error) {
    if let Some(db) = pg_err.as_db_error() {
        warn!(
            runner = "postgres-indb",
            tenant = %tenant_id,
            sqlstate = %db.code().code(),
            error = %db.message(),
            "decorrelated SQL query failed; retrying original SQL without decorrelation"
        );
    }
}

/// Runs a decorrelated statement inside `SAVEPOINT hfs_sof_dc`, so that an
/// error it raises does not abort the surrounding read-only transaction.
///
/// The planner guards and the statement timeout are set inside the savepoint
/// too: a rollback to it restores the settings the transaction had before the
/// attempt. [`execute`] collects every row before it returns, so a failed
/// attempt has delivered nothing by the time the caller falls back.
#[allow(clippy::too_many_arguments)]
async fn execute_attempt_in_savepoint(
    tx: &mut tokio_postgres::Transaction<'_>,
    composed: ComposedQuery,
    query: &NativeSqlQuery,
    deadline: Option<Instant>,
    disable_parallel: bool,
    timeout_secs: u64,
    guards: GuardKind,
) -> Result<QueryResult, AttemptError> {
    let sp = tx
        .savepoint("hfs_sof_dc")
        .await
        .map_err(|e| AttemptError::Final(Failure::Postgres(e)))?;
    if let Err(e) = guards.apply(&sp, query, composed.has_join).await {
        return Err(AttemptError::Final(Failure::Postgres(e)));
    }
    match execute(
        &sp,
        &composed.sql,
        composed.params,
        query.max_rows,
        query.timeout,
        deadline,
        disable_parallel,
        timeout_secs,
        query.peek_order,
    )
    .await
    {
        Ok(qr) => {
            sp.commit()
                .await
                .map_err(|e| AttemptError::Final(Failure::Postgres(e)))?;
            Ok(qr)
        }
        Err(Failure::Postgres(pg_err)) if should_fallback_from_decorrelation(&pg_err) => {
            sp.rollback()
                .await
                .map_err(|e| AttemptError::Final(Failure::Postgres(e)))?;
            Err(AttemptError::FallbackEligible(pg_err))
        }
        Err(other) => Err(AttemptError::Final(other)),
    }
}

/// Composes `query` again without decorrelation and runs it on `tx`, once the
/// decorrelated attempt's savepoint has been rolled back.
///
/// The rollback undid the attempt's `SET LOCAL` settings, so `guards` are
/// applied again. The statement gets what is left of `deadline`: the retry
/// never extends the request's time budget, and with nothing left the request
/// has timed out.
#[allow(clippy::too_many_arguments)]
async fn run_original_after_rollback<F, Fut, P, PFut>(
    tx: &tokio_postgres::Transaction<'_>,
    fhir_version: FhirVersion,
    tenant_id: &str,
    query: &NativeSqlQuery,
    options: ComposeOptions,
    deadline: Instant,
    disable_parallel: bool,
    timeout_secs: u64,
    guards: GuardKind,
    load_groups: F,
    resolve_prefilter: P,
) -> Result<QueryResult, Failure>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: Future<Output = Result<Vec<Value>, SofError>>,
    P: Fn(TokenPrefilterCandidate) -> PFut,
    PFut: Future<Output = Result<Option<Vec<String>>, SqlQueryError>>,
{
    let lookup_ms = remaining_ms(deadline, timeout_secs).map_err(Failure::Query)?;
    // `ROLLBACK TO SAVEPOINT` reverted the decorrelated attempt's
    // `SET LOCAL statement_timeout`, so re-apply the remaining request budget
    // before re-composition runs any group-document or prefilter lookups on `tx`.
    tx.batch_execute(&format!("SET LOCAL statement_timeout = {lookup_ms}"))
        .await?;
    let original = compose_with_options(
        SqlDialect::Postgres,
        fhir_version,
        tenant_id,
        query,
        ComposeOptions {
            decorrelate: false,
            ..options
        },
        load_groups,
        resolve_prefilter,
    )
    .await
    .map_err(Failure::Query)?;
    guards.apply(tx, query, original.has_join).await?;
    execute(
        tx,
        &original.sql,
        original.params,
        query.max_rows,
        query.timeout,
        Some(deadline),
        disable_parallel,
        timeout_secs,
        query.peek_order,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute(
    tx: &tokio_postgres::Transaction<'_>,
    sql: &str,
    params: Vec<NativeParam>,
    max_rows: usize,
    timeout: Duration,
    deadline: Option<Instant>,
    disable_parallel: bool,
    timeout_secs: u64,
    peek_order: PeekOrder,
) -> Result<QueryResult, Failure> {
    let prep_ms = if let Some(deadline) = deadline {
        remaining_ms(deadline, timeout_secs).map_err(Failure::Query)?
    } else {
        // Non-peek without a caller-provided deadline: at least 1 ms (`0` would lift the limit).
        u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    };
    let stmt = if disable_parallel {
        format!(
            "SET LOCAL statement_timeout = {prep_ms}; SET LOCAL max_parallel_workers_per_gather = 0"
        )
    } else {
        format!("SET LOCAL statement_timeout = {prep_ms}")
    };
    tx.batch_execute(&stmt).await?;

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
    // the deadline immediately before `tx.query` so expiry returns `Timeout`
    // cleanly through the transaction rollback path.
    let boxed = bind(params);
    let refs: Vec<&(dyn ToSql + Sync)> = boxed
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();
    if let Some(deadline) = deadline {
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
    use crate::core::sof_runner::NativeRelationSource;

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
    fn nestloop_guard_applies_only_to_full_unfiltered_join_queries() {
        use crate::core::sof_runner::{
            NativeRelation, NativeRelationSource, ViewFilters, ViewSlice,
        };
        use serde_json::json;

        let base = NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".into(),
                display: "obs".into(),
                labels: vec!["obs".into()],
                source: NativeRelationSource::View(json!({
                    "resourceType": "ViewDefinition",
                    "status": "active",
                    "resource": "Observation",
                    "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
                })),
                slice: None,
            }],
            sql: "SELECT * FROM obs a JOIN obs b ON a.id = b.id".into(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: Duration::from_secs(30),
            peek: false,
            peek_order: PeekOrder::Preserve,
            export: false,
        };

        // Full unfiltered join query -> enabled (PG 18+ at runtime).
        assert!(should_disable_nestloop(&base, true));

        // Single-table / non-join query -> disabled.
        assert!(!should_disable_nestloop(&base, false));

        // Peek -> disabled.
        let mut peek = base.clone();
        peek.peek = true;
        assert!(!should_disable_nestloop(&peek, true));

        // Export -> disabled.
        let mut export = base.clone();
        export.export = true;
        assert!(!should_disable_nestloop(&export, true));

        // Per-relation slice -> disabled (even if peek were false).
        let mut sliced = base.clone();
        sliced.relations[0].slice = Some(ViewSlice::Ids(vec!["1".into()].into()));
        assert!(!should_disable_nestloop(&sliced, true));

        // Patient compartment filter -> disabled.
        let mut patient = base.clone();
        patient.filters.patient = vec!["Patient/1".into()];
        assert!(!should_disable_nestloop(&patient, true));

        // Group compartment filter -> disabled.
        let mut group = base.clone();
        group.filters.group = vec!["Group/1".into()];
        assert!(!should_disable_nestloop(&group, true));
    }

    #[test]
    fn decorrelate_fallback_sqlstate_retries_sql_and_data_errors_only() {
        for retryable in [
            SqlState::SYNTAX_ERROR,
            SqlState::UNDEFINED_COLUMN,
            SqlState::AMBIGUOUS_COLUMN,
            SqlState::DIVISION_BY_ZERO,
            SqlState::INVALID_TEXT_REPRESENTATION,
            SqlState::CARDINALITY_VIOLATION,
            SqlState::FEATURE_NOT_SUPPORTED,
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            SqlState::INTERNAL_ERROR,
        ] {
            assert!(
                is_decorrelate_fallback_sqlstate(&retryable),
                "expected {retryable:?} to trigger decorrelation fallback"
            );
        }
        for non_retryable in [
            SqlState::QUERY_CANCELED,
            SqlState::READ_ONLY_SQL_TRANSACTION,
            SqlState::ADMIN_SHUTDOWN,
            SqlState::CRASH_SHUTDOWN,
            SqlState::CONNECTION_FAILURE,
            SqlState::DISK_FULL,
            SqlState::OUT_OF_MEMORY,
        ] {
            assert!(
                !is_decorrelate_fallback_sqlstate(&non_retryable),
                "expected {non_retryable:?} NOT to trigger decorrelation fallback"
            );
        }
    }
}

/// Transaction-scoped JIT and peek planner settings against real PostgreSQL
/// (starts containers).
#[cfg(test)]
mod jit_guard_tests;

/// Plan guarantees for the `generate_series(1, 1)` narrow-projection barrier
/// on PostgreSQL 16 and 18 (starts containers).
#[cfg(test)]
mod barrier_plan_tests;

/// The `@>` containment form of `where(...).exists()` against the `EXISTS`
/// form, on stored JSON that does not follow the FHIR schema (starts
/// containers).
#[cfg(test)]
mod containment_parity_tests;
