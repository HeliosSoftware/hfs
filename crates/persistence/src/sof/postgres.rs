//! PostgreSQL in-DB SQL-on-FHIR runner.
//!
//! [`PgInDbRunner`] compiles a ViewDefinition to a parameterised PostgreSQL
//! `SELECT` statement and executes it directly against the `resources` table,
//! bypassing in-process FHIRPath evaluation entirely.
//!
//! ## Streaming
//!
//! Rows are fetched lazily via `tokio_postgres::Client::query_raw` and sent
//! through a bounded `tokio::sync::mpsc` channel (buffer: 256) so the HTTP
//! layer can begin flushing before the full result set has been transferred.
//! The async fetch loop runs in a `tokio::spawn` task that holds the pooled
//! connection open until the consumer drops the receiver. That task's
//! `JoinHandle` is watched by [`watch_row_producer`](crate::core::sof_runner::watch_row_producer)
//! so a panic or cancellation reaches the consumer as an `Err` item instead
//! of a silent end of stream.

use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::Pool;
use futures::{FutureExt as _, StreamExt as _};
use helios_fhir::FhirVersion;
use helios_sof::columnar::{COLUMNAR_BATCH_ROWS, ColumnKind, ColumnarBatchBuilder};
use helios_sof::sqlquery::engine::{DeclaredColumn, declared_columns};
use helios_sof::sqlquery::{NativeDialect, QueryResult, SqlQueryError};
use serde_json::{Map, Value};
use tokio_postgres::GenericClient;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, trace, warn};

use helios_sof::arrow::record_batch::RecordBatch;

use crate::backends::postgres::tls::PostgresTlsConnector;

use crate::core::sof_runner::{
    BatchSender, BatchStream, NativeSqlQuery, RowBatchSender, RowBatcher, RowStream, SofError,
    SofRunner, ViewFilters, ViewRow, row_batch_channel, row_stream, watch_row_producer,
};
use crate::tenant::TenantContext;

use super::decode::{ColumnDecode, decode_text};
use super::emit::repeat_limit_refusal;

use super::compiler::SqlDialect;
use super::runtime::{RuntimeParam, prepare_sql_export_page, prepare_sql_run};
use super::stored_view::StoredViewsState;

/// Channel buffer depth for the columnar path (batches, not rows).
const BATCH_CHANNEL_BUFFER: usize = 2;

/// Resources read per page by the export reader.
const EXPORT_PAGE_RESOURCES: usize = 10_000;

/// Timeout for the out-of-band PostgreSQL `CancelRequest` sent when a running
/// SQL-on-FHIR statement is abandoned (client disconnect, request timeout, or
/// cancelled export).
const PG_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Holds a checked-out pooled client until dropped, then detaches it from
/// deadpool via [`deadpool_postgres::Object::take`] and drops the raw client
/// so its TCP connection is closed instead of returned to the pool.
///
/// Keeping the [`deadpool_postgres::Object`] inside the background cancel task
/// until `cancel_query` finishes (or times out) preserves `pool.max_size` as
/// an upper bound on live server sessions while cancellation is in flight, and
/// ensures the session is still detached (never recycled) even if the cancel
/// task is aborted at runtime shutdown.
struct DetachingClient(Option<deadpool_postgres::Object>);

impl Drop for DetachingClient {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            drop(deadpool_postgres::Object::take(client));
        }
    }
}

/// Guards a checked-out PostgreSQL pooled session while a SQL-on-FHIR
/// statement may be in flight.
///
/// Dropping a `tokio_postgres` query future does not stop the backend on
/// PostgreSQL, and `deadpool_postgres` (`RecyclingMethod::Fast`) returns a
/// dropped still-busy client straight back to the pool, stalling the next
/// checkout behind the abandoned statement.
///
/// While armed, dropping this guard moves the pooled session into a
/// [`DetachingClient`] and spawns a bounded (5 s) background task that:
/// 1. Sends an out-of-band PostgreSQL `CancelRequest` via
///    [`tokio_postgres::CancelToken::cancel_query`] while holding the session
///    (so `pool.max_size` is not exceeded and `(pid, secret)` remains bound).
/// 2. Drops [`DetachingClient`], detaching the session from deadpool via
///    [`deadpool_postgres::Object::take`] and closing the TCP connection so a
///    late cancel can never reach a recycled session (#1826).
///
/// If no Tokio runtime is available or the runtime shuts down before the
/// cancel task runs, [`DetachingClient::drop`] still detaches and closes the
/// socket without sending a `CancelRequest` (a session `statement_timeout` or
/// `client_connection_check_interval` bounds unbudgeted server work in that
/// case). This guard intentionally does not register with
/// `backends::postgres::cleanup::CleanupTracker`: reindex waits on that
/// tracker and should not block on up-to-5 s SQL-on-FHIR cancels.
///
/// Call [`Self::disarm`] only after the transaction has rolled back cleanly
/// (or, outside a transaction, after PostgreSQL has finished the statement) so
/// clean idle sessions return normally to the pool.
pub(super) struct PgCancelGuard {
    client: Option<deadpool_postgres::Object>,
    tls: Option<PostgresTlsConnector>,
    armed: bool,
}

impl PgCancelGuard {
    /// Creates an armed guard owning `client`.
    pub(super) fn armed(
        client: deadpool_postgres::Object,
        tls: Option<PostgresTlsConnector>,
    ) -> Self {
        Self {
            client: Some(client),
            tls,
            armed: true,
        }
    }

    pub(super) fn client(&self) -> &deadpool_postgres::Object {
        self.client
            .as_ref()
            .expect("PgCancelGuard still owns pooled client")
    }

    pub(super) fn client_mut(&mut self) -> &mut deadpool_postgres::Object {
        self.client
            .as_mut()
            .expect("PgCancelGuard still owns pooled client")
    }

    /// Marks the session idle and safe to return to the pool on drop.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PgCancelGuard {
    fn drop(&mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        if !self.armed {
            drop(client);
            return;
        }
        let cancel_token = client.cancel_token();
        let tls = self.tls.take();
        let detaching = DetachingClient(Some(client));
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    let cancel_result = tokio::time::timeout(PG_CANCEL_TIMEOUT, async move {
                        match tls {
                            Some(connector) => cancel_token.cancel_query(connector).await,
                            None => cancel_token.cancel_query(tokio_postgres::NoTls).await,
                        }
                    })
                    .await;
                    match cancel_result {
                        Ok(Ok(())) => {
                            debug!(
                                runner = "postgres-indb",
                                "cancelled abandoned PostgreSQL statement"
                            );
                        }
                        Ok(Err(e)) => {
                            warn!(
                                runner = "postgres-indb",
                                error = %e,
                                "failed to cancel abandoned PostgreSQL statement"
                            );
                        }
                        Err(_) => {
                            warn!(
                                runner = "postgres-indb",
                                timeout_secs = PG_CANCEL_TIMEOUT.as_secs(),
                                "timed out cancelling abandoned PostgreSQL statement"
                            );
                        }
                    }
                    // Detach from deadpool and close the TCP connection now
                    // that the cancel request has finished or timed out.
                    drop(detaching);
                });
            }
            Err(_) => {
                warn!(
                    runner = "postgres-indb",
                    "no Tokio runtime for PostgreSQL statement cancel; closing detached session"
                );
                drop(detaching);
            }
        }
    }
}

/// Returns whether `e` is a non-fatal PostgreSQL `ErrorResponse`, meaning the
/// server finished the statement and returned `ReadyForQuery` so the session
/// can be rolled back and returned to the pool. `FATAL`/`PANIC` errors close
/// the backend connection, so callers keep the guard armed and detach instead.
pub(super) fn is_settled_db_error(e: &tokio_postgres::Error) -> bool {
    e.as_db_error()
        .is_some_and(|db| !matches!(db.severity(), "FATAL" | "PANIC"))
}

/// Whether a PostgreSQL streaming fetch left the session idle (`Settled`) or
/// stopped with a statement potentially still executing (`Abandoned`).
enum StreamOutcome {
    Settled,
    Abandoned,
}

/// Error from a streaming fetch together with whether PostgreSQL had already
/// finished the statement (so the session can be rolled back and re-pooled).
struct FetchError {
    error: SofError,
    settled: bool,
}

/// SQL-on-FHIR runner that compiles ViewDefinitions to PostgreSQL SQL.
pub struct PgInDbRunner {
    pool: Pool,
    fhir_version: FhirVersion,
    /// `Some(n)`: read the view in keyset pages of `n` resources over
    /// `id COLLATE "C"` (export mode). `None`: one statement (preview, run).
    export_page_size: Option<usize>,
    /// `Some(budget)`: every statement of a view runs in a transaction with
    /// `SET LOCAL statement_timeout` at this budget, in place of the pool's
    /// session value (see [`SofRunner::with_statement_timeout`]).
    statement_timeout: Option<Duration>,
    /// Whether a SQL Query may read stored copies of its ViewDefinitions, and
    /// how long it waits for a new one. Shared with the backend.
    stored_views: Arc<StoredViewsState>,
    /// TLS connector matching the pool's configuration, used by out-of-band
    /// `CancelRequest` connections when an executing statement is abandoned.
    /// `None` falls back to `tokio_postgres::NoTls` (plain test pools).
    tls_connector: Option<PostgresTlsConnector>,
}

impl PgInDbRunner {
    /// Creates a new runner backed by the given connection pool. Uses the
    /// default FHIR version (R4) for compile-time cardinality lookups; call
    /// [`Self::with_fhir_version`] to override.
    ///
    /// Out-of-band cancel connections default to `tokio_postgres::NoTls`; TLS
    /// pools (especially `sslmode=require` or `verify-*`) must chain
    /// [`Self::with_tls_connector`] so cancellations negotiate TLS with the
    /// pool's verifier and client credentials.
    pub fn new(pool: Pool) -> Self {
        Self {
            pool,
            fhir_version: FhirVersion::default_enabled(),
            export_page_size: None,
            statement_timeout: None,
            stored_views: Arc::default(),
            tls_connector: None,
        }
    }

    /// Configures the TLS connector used when opening out-of-band PostgreSQL
    /// cancel connections (`CancelToken::cancel_query`).
    pub fn with_tls_connector(mut self, tls: PostgresTlsConnector) -> Self {
        self.tls_connector = Some(tls);
        self
    }

    /// Lets SQL Queries read stored copies of ViewDefinitions whenever
    /// `state` is enabled at the time a query runs.
    pub(crate) fn with_stored_views(mut self, state: Arc<StoredViewsState>) -> Self {
        self.stored_views = state;
        self
    }

    /// Returns a runner that runs every statement of a view under `budget`
    /// (`SET LOCAL statement_timeout`, at least 1 ms) instead of the pool's
    /// session statement timeout. A statement the server stops at that budget
    /// ends the view as [`SofError::Timeout`].
    pub fn with_statement_timeout(mut self, budget: Duration) -> Self {
        self.statement_timeout = Some(budget);
        self
    }

    /// Returns a runner that consults the given FHIR version's field-type
    /// table when validating `collection: false` columns.
    pub fn with_fhir_version(mut self, version: FhirVersion) -> Self {
        self.fhir_version = version;
        self
    }

    /// Returns a runner that reads each view in keyset pages of `resources`
    /// resources (at least 1) instead of one statement. Rows come out in
    /// bytewise resource-id order; see [`SofRunner::for_export_job`].
    pub fn with_export_page_size(mut self, resources: usize) -> Self {
        self.export_page_size = Some(resources.max(1));
        self
    }
}

#[async_trait::async_trait]
impl SofRunner for PgInDbRunner {
    fn runner_name(&self) -> &'static str {
        "postgres-indb"
    }

    /// An export reads whole types, so its views are read in id-keyset pages:
    /// every statement is short and has its own statement timeout, where one
    /// `ORDER BY last_updated, id` over millions of rows would sort the whole
    /// type before its first row.
    fn for_export_job(&self) -> Option<Arc<dyn SofRunner>> {
        Some(Arc::new(PgInDbRunner {
            pool: self.pool.clone(),
            fhir_version: self.fhir_version,
            export_page_size: Some(self.export_page_size.unwrap_or(EXPORT_PAGE_RESOURCES)),
            statement_timeout: self.statement_timeout,
            stored_views: Arc::clone(&self.stored_views),
            tls_connector: self.tls_connector.clone(),
        }))
    }

    /// The same runner (same pool, FHIR version and paging) with every view
    /// statement bounded by `budget`; see [`PgInDbRunner::with_statement_timeout`].
    fn with_statement_timeout(&self, budget: Duration) -> Option<Arc<dyn SofRunner>> {
        Some(Arc::new(PgInDbRunner {
            pool: self.pool.clone(),
            fhir_version: self.fhir_version,
            export_page_size: self.export_page_size,
            statement_timeout: Some(budget),
            stored_views: Arc::clone(&self.stored_views),
            tls_connector: self.tls_connector.clone(),
        }))
    }

    fn native_sql_dialect(&self) -> Option<NativeDialect> {
        Some(NativeDialect::Postgres)
    }

    async fn run_sql_query(
        &self,
        tenant: &TenantContext,
        query: NativeSqlQuery,
    ) -> Result<QueryResult, SqlQueryError> {
        super::postgres_native::run_sql_query(
            &self.pool,
            self.tls_connector.as_ref(),
            self.fhir_version,
            tenant,
            query,
            &self.stored_views,
        )
        .await
    }

    async fn run_view(
        &self,
        tenant: &TenantContext,
        view_definition: Value,
        filters: ViewFilters,
    ) -> Result<RowStream, SofError> {
        let tenant_id = tenant.tenant_id().to_string();
        let group_pool = self.pool.clone();
        let group_tls = self.tls_connector.clone();
        let group_tenant = tenant_id.clone();
        let group_version = filters.fhir_version.map(|v| v.as_mime_param());
        let load_groups = move |refs: Vec<String>| async move {
            load_group_documents(
                &group_pool,
                group_tls.as_ref(),
                &group_tenant,
                group_version,
                &refs,
            )
            .await
        };
        let prepared = match self.export_page_size {
            Some(_) => {
                prepare_sql_export_page(
                    &view_definition,
                    SqlDialect::Postgres,
                    self.fhir_version,
                    &tenant_id,
                    filters,
                    load_groups,
                )
                .await?
            }
            None => {
                prepare_sql_run(
                    &view_definition,
                    SqlDialect::Postgres,
                    self.fhir_version,
                    &tenant_id,
                    filters,
                    load_groups,
                )
                .await?
            }
        };
        let Some(prepared) = prepared else {
            return Ok(Box::pin(futures::stream::empty()));
        };
        let compiled = prepared.query;
        debug!(runner = "postgres-indb", tenant = %tenant_id, "executing compiled ViewDefinition");
        trace!(
            runner = "postgres-indb", sql = %compiled.sql, columns = ?compiled.columns,
            constants = compiled.constants.len(), "compiled ViewDefinition SQL"
        );
        let params = prepared
            .params
            .into_iter()
            .map(PgParam::from_runtime)
            .collect();
        let pool = self.pool.clone();
        let tls = self.tls_connector.clone();
        let (tx, rx) = row_batch_channel();
        let guard_tx = tx.clone();
        let page_size = self.export_page_size;
        let budget = self.statement_timeout;
        let producer = tokio::spawn(async move {
            match page_size {
                Some(page_size) => {
                    stream_pg_pages(
                        pool,
                        tls,
                        budget,
                        compiled.sql,
                        params,
                        compiled.columns,
                        compiled.column_decodes,
                        prepared.client_limit,
                        page_size,
                        tx,
                    )
                    .await;
                }
                None => {
                    stream_pg_rows(
                        pool,
                        tls,
                        budget,
                        compiled.sql,
                        params,
                        compiled.columns,
                        compiled.column_decodes,
                        prepared.client_limit,
                        tx,
                    )
                    .await;
                }
            }
        });
        watch_row_producer(self.runner_name(), guard_tx, producer);
        Ok(row_stream(rx))
    }

    /// Columnar sibling of [`run_view`](Self::run_view): every column is text
    /// on the wire, so each cell is read as `&str` and appended straight to
    /// its Arrow builder. Columns whose type is only known per value are
    /// decoded to JSON as on the row path.
    ///
    /// Returns `Ok(None)` when two output columns share a name: the row path
    /// folds those into one JSON key, positional builders would keep both.
    async fn run_view_columnar(
        &self,
        tenant: &TenantContext,
        view_definition: Value,
        filters: ViewFilters,
    ) -> Result<Option<BatchStream>, SofError> {
        let tenant_id = tenant.tenant_id().to_string();
        let group_pool = self.pool.clone();
        let group_tls = self.tls_connector.clone();
        let group_tenant = tenant_id.clone();
        let group_version = filters.fhir_version.map(|v| v.as_mime_param());
        let Some(prepared) = prepare_sql_run(
            &view_definition,
            SqlDialect::Postgres,
            self.fhir_version,
            &tenant_id,
            filters,
            move |refs| async move {
                load_group_documents(
                    &group_pool,
                    group_tls.as_ref(),
                    &group_tenant,
                    group_version,
                    &refs,
                )
                .await
            },
        )
        .await?
        else {
            return Ok(Some(Box::pin(futures::stream::empty())));
        };
        let compiled = prepared.query;
        let mut seen = std::collections::HashSet::new();
        if !compiled.columns.iter().all(|c| seen.insert(c.as_str())) {
            return Ok(None);
        }
        let declared = declared_columns(&view_definition);
        debug!(runner = "postgres-indb", tenant = %tenant_id, "executing compiled ViewDefinition (columnar)");
        trace!(
            runner = "postgres-indb", sql = %compiled.sql, columns = ?compiled.columns,
            constants = compiled.constants.len(), "compiled ViewDefinition SQL"
        );
        let params = prepared
            .params
            .into_iter()
            .map(PgParam::from_runtime)
            .collect();
        let pool = self.pool.clone();
        let tls = self.tls_connector.clone();
        let budget = self.statement_timeout;
        let (tx, rx) =
            tokio::sync::mpsc::channel::<Result<RecordBatch, SofError>>(BATCH_CHANNEL_BUFFER);
        let guard_tx = tx.clone();
        let producer = tokio::spawn(async move {
            stream_pg_batches(
                pool,
                tls,
                budget,
                compiled.sql,
                params,
                compiled.columns,
                compiled.column_decodes,
                declared,
                prepared.client_limit,
                tx,
            )
            .await;
        });
        watch_row_producer(self.runner_name(), guard_tx, producer);
        Ok(Some(Box::pin(ReceiverStream::new(rx))))
    }
}

/// Backend-only tenant-scoped Group document loading. Shared runtime
/// preparation interprets and merges the membership of these documents. A
/// run restricted to one stored FHIR version (#2254) reads only Groups stored
/// under it (`stored_version`, the closed MIME form `"4.0"`, `"5.0"`, …).
pub(super) async fn load_group_documents(
    pool: &Pool,
    tls: Option<&PostgresTlsConnector>,
    tenant_id: &str,
    stored_version: Option<&'static str>,
    group_refs: &[String],
) -> Result<Vec<Value>, SofError> {
    if group_refs.is_empty() {
        return Ok(Vec::new());
    }
    let client = pool
        .get()
        .await
        .map_err(|e| SofError::Storage(format!("failed to get pg connection: {e}")))?;
    let mut guard = PgCancelGuard::armed(client, tls.cloned());
    let version_clause = stored_version
        .map(|v| format!(" AND fhir_version = '{v}'"))
        .unwrap_or_default();
    let stmt = match guard
        .client()
        .prepare(&format!(
            "SELECT data FROM resources \
             WHERE tenant_id = $1 \
               AND resource_type = 'Group' \
               AND id = $2 \
               AND is_deleted = false{version_clause}",
        ))
        .await
    {
        Ok(stmt) => stmt,
        Err(e) => {
            if is_settled_db_error(&e) {
                guard.disarm();
            }
            return Err(SofError::Storage(format!("prepare failed: {e}")));
        }
    };

    let mut groups = Vec::with_capacity(group_refs.len());
    for r in group_refs {
        let id = r.strip_prefix("Group/").unwrap_or(r);
        match guard.client().query_opt(&stmt, &[&tenant_id, &id]).await {
            Ok(Some(row)) => {
                let data: Value = row.get(0);
                groups.push(data);
            }
            Ok(None) => continue,
            Err(e) => {
                if is_settled_db_error(&e) {
                    guard.disarm();
                }
                return Err(SofError::Storage(format!(
                    "group lookup failed for {r}: {e}"
                )));
            }
        }
    }

    guard.disarm();
    Ok(groups)
}

// ============================================================================
// Typed parameter enum — avoids the self-referential borrow issues with
// `Vec<Box<dyn ToSql>>` + `Vec<&dyn ToSql>` that arise in async tasks.
// ============================================================================

#[derive(Clone)]
pub(super) enum PgParam {
    Text(String),
    /// One whole reference list, bound as `text[]`.
    TextArray(Vec<String>),
    Bool(bool),
    Int(i64),
    Decimal(String),
    Null,
    Timestamp(chrono::DateTime<chrono::Utc>),
}

impl PgParam {
    pub(super) fn from_runtime(value: RuntimeParam) -> Self {
        match value {
            RuntimeParam::Text(value) => Self::Text(value),
            RuntimeParam::Literal(value) => Self::from_lit(&value),
            RuntimeParam::TextList(value) => Self::TextArray(value),
            RuntimeParam::Timestamp(value) => Self::Timestamp(value),
        }
    }

    /// Lifts a [`super::ir::LitValue`] (used by `ViewDefinition.constant[]`)
    /// into the runtime parameter representation. Decimals bind as text and
    /// rely on PG's implicit cast to `numeric` at the call site.
    fn from_lit(v: &super::ir::LitValue) -> Self {
        match v {
            super::ir::LitValue::Null => PgParam::Null,
            super::ir::LitValue::Bool(b) => PgParam::Bool(*b),
            super::ir::LitValue::Int(n) => PgParam::Int(*n),
            super::ir::LitValue::Decimal(s) => PgParam::Decimal(s.clone()),
            super::ir::LitValue::Str(s) => PgParam::Text(s.clone()),
        }
    }
}

// ============================================================================
// Async fetch loop
// ============================================================================

#[allow(clippy::too_many_arguments)]
async fn stream_pg_rows(
    pool: Pool,
    tls: Option<PostgresTlsConnector>,
    budget: Option<Duration>,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    limit: Option<usize>,
    tx: RowBatchSender,
) {
    let mut batcher = RowBatcher::new(tx);
    match stream_pg_rows_inner(
        pool,
        tls,
        budget,
        sql,
        params,
        columns,
        decodes,
        limit,
        &mut batcher,
    )
    .await
    {
        Ok(()) => batcher.finish().await,
        Err(e) => batcher.error(e).await,
    }
}

/// Acquires a pooled connection for one view read.
async fn acquire(pool: &Pool) -> Result<deadpool_postgres::Object, SofError> {
    pool.get()
        .await
        .map_err(|e| SofError::Storage(format!("failed to acquire Postgres connection: {e}")))
}

/// Opens a transaction for a view read, applying `SET LOCAL statement_timeout`
/// (at least 1 ms: `0` would lift the limit) when `budget` is `Some`. The
/// pool's session value is untouched, so it applies again once the transaction
/// ends.
async fn begin_view_transaction(
    client: &mut tokio_postgres::Client,
    budget: Option<Duration>,
) -> Result<tokio_postgres::Transaction<'_>, SofError> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_statement_error("failed to begin view transaction", &e, e.to_string()))?;
    if let Some(budget) = budget {
        let ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX).max(1);
        tx.batch_execute(&format!("SET LOCAL statement_timeout = {ms}"))
            .await
            .map_err(|e| pg_statement_error("failed to set statement budget", &e, e.to_string()))?;
    }
    Ok(tx)
}

/// Rolls back a transaction whose statement has already settled on PostgreSQL,
/// without racing the consumer's channel-close signal. Returns `true` only once
/// PostgreSQL confirms the rollback so the caller may disarm [`PgCancelGuard`].
async fn rollback_settled(tx: tokio_postgres::Transaction<'_>) -> bool {
    matches!(
        tokio::time::timeout(PG_CANCEL_TIMEOUT, tx.rollback()).await,
        Ok(Ok(()))
    )
}

/// Returns a PostgreSQL portal `max_rows` cap when a client-side `limit` can
/// be bounded cleanly via `Bind` + `Execute(max_rows)` inside a transaction,
/// avoiding an early stream break and out-of-band cancel on limited runs.
fn portal_max_rows(limit: Option<usize>) -> Option<i32> {
    limit
        .filter(|&cap| cap > 0)
        .and_then(|cap| i32::try_from(cap).ok())
}

/// Either a bare pooled client or an open transaction for streaming view reads.
enum PgExec<'a> {
    Client(&'a tokio_postgres::Client),
    Tx(&'a tokio_postgres::Transaction<'a>),
}

impl PgExec<'_> {
    async fn prepare(&self, sql: &str) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
        match self {
            PgExec::Client(c) => c.prepare(sql).await,
            PgExec::Tx(tx) => tx.prepare(sql).await,
        }
    }

    async fn query_raw<P, I>(
        &self,
        stmt: &tokio_postgres::Statement,
        params: I,
    ) -> Result<tokio_postgres::RowStream, tokio_postgres::Error>
    where
        P: tokio_postgres::types::BorrowToSql,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
    {
        match self {
            PgExec::Client(c) => c.query_raw(stmt, params).await,
            PgExec::Tx(tx) => tx.query_raw(stmt, params).await,
        }
    }
}

/// Classifies a driver error from a view statement under `context`: a
/// statement PostgreSQL cancelled at its time limit (SQLSTATE `57014`, the
/// view's budget or the session `statement_timeout`) is a
/// [`SofError::Timeout`]; a `repeat` traversal the statement refused at a
/// limit is the [`SofError::InvalidViewDefinition`] the in-process engine
/// gives; anything else is a [`SofError::Backend`]. `text` is the error as
/// the caller renders it.
fn pg_statement_error(context: &str, e: &tokio_postgres::Error, text: String) -> SofError {
    if e.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED) {
        SofError::Timeout(text)
    } else if let Some(refusal) = e
        .as_db_error()
        .and_then(|db| repeat_limit_refusal(db.message()))
    {
        refusal
    } else {
        SofError::Backend(format!("{context}: {text}"))
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_pg_rows_inner(
    pool: Pool,
    tls: Option<PostgresTlsConnector>,
    budget: Option<Duration>,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    limit: Option<usize>,
    batcher: &mut RowBatcher,
) -> Result<(), SofError> {
    if limit == Some(0) {
        return Ok(());
    }
    let client = tokio::select! {
        biased;
        _ = batcher.closed() => return Ok(()),
        r = acquire(&pool) => r?,
    };
    let mut guard = PgCancelGuard::armed(client, tls);
    let portal_cap = portal_max_rows(limit);
    if budget.is_some() || portal_cap.is_some() {
        let tx = tokio::select! {
            biased;
            _ = batcher.closed() => return Ok(()),
            r = begin_view_transaction(guard.client_mut(), budget) => r?,
        };
        let result = fetch_rows(
            PgExec::Tx(&tx),
            &sql,
            params,
            &columns,
            &decodes,
            limit,
            portal_cap,
            batcher,
        )
        .await;
        match result {
            Ok(StreamOutcome::Settled) => {
                if rollback_settled(tx).await {
                    guard.disarm();
                }
                Ok(())
            }
            Ok(StreamOutcome::Abandoned) => {
                drop(tx);
                Ok(())
            }
            Err(err) => {
                if err.settled {
                    if rollback_settled(tx).await {
                        guard.disarm();
                    }
                } else {
                    drop(tx);
                }
                Err(err.error)
            }
        }
    } else {
        let result = fetch_rows(
            PgExec::Client(guard.client()),
            &sql,
            params,
            &columns,
            &decodes,
            limit,
            None,
            batcher,
        )
        .await;
        match result {
            Ok(StreamOutcome::Settled) => {
                guard.disarm();
                Ok(())
            }
            Ok(StreamOutcome::Abandoned) => Ok(()),
            Err(err) => {
                if err.settled {
                    guard.disarm();
                }
                Err(err.error)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_rows(
    exec: PgExec<'_>,
    sql: &str,
    params: Vec<PgParam>,
    columns: &[String],
    decodes: &[ColumnDecode],
    limit: Option<usize>,
    portal_cap: Option<i32>,
    batcher: &mut RowBatcher,
) -> Result<StreamOutcome, FetchError> {
    if std::env::var("PG_SOF_DEBUG_ALL").is_ok() {
        eprintln!("[PG_SOF_DEBUG_ALL] preparing\n--- SQL ---\n{sql}\n---");
    }
    let stmt = tokio::select! {
        biased;
        _ = batcher.closed() => return Ok(StreamOutcome::Abandoned),
        r = exec.prepare(sql) => r,
    }
    .map_err(|e| {
        if std::env::var("PG_SOF_DEBUG").is_ok() {
            eprintln!("[PG_SOF_DEBUG] prepare failed: {e}\n--- SQL ---\n{sql}\n---");
        }
        FetchError {
            settled: is_settled_db_error(&e),
            error: pg_statement_error("failed to prepare SQL", &e, e.to_string()),
        }
    })?;

    // Build boxed params for bind/query_raw; these are 'static + Send
    let boxed = box_params(params);

    // query_raw/bind need a slice of &dyn ToSql + Sync. Build references that
    // borrow from `boxed` — both live in this async block's stack frame.
    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = boxed
        .iter()
        .map(|b| b.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();

    // Keep `_portal` alive until after `raw` is dropped so Portal::drop's Close
    // message is never pipelined ahead of an active RowStream.
    let (_portal, raw) = match (exec, portal_cap) {
        (PgExec::Tx(tx), Some(max_rows)) => {
            let portal = tokio::select! {
                biased;
                _ = batcher.closed() => return Ok(StreamOutcome::Abandoned),
                r = tx.bind(&stmt, &param_refs) => r,
            }
            .map_err(|e| FetchError {
                settled: is_settled_db_error(&e),
                error: pg_statement_error("failed to bind portal", &e, e.to_string()),
            })?;
            let raw = tokio::select! {
                biased;
                _ = batcher.closed() => return Ok(StreamOutcome::Abandoned),
                r = tx.query_portal_raw(&portal, max_rows) => r,
            }
            .map_err(|e| {
                if std::env::var("PG_SOF_DEBUG").is_ok() {
                    eprintln!("[PG_SOF_DEBUG] query failed: {e}\n--- SQL ---\n{sql}\n---");
                }
                FetchError {
                    settled: is_settled_db_error(&e),
                    error: pg_statement_error("query execution failed", &e, e.to_string()),
                }
            })?;
            (Some(portal), raw)
        }
        (exec, _) => {
            let raw = tokio::select! {
                biased;
                _ = batcher.closed() => return Ok(StreamOutcome::Abandoned),
                r = exec.query_raw(&stmt, param_refs.iter().copied()) => r,
            }
            .map_err(|e| {
                if std::env::var("PG_SOF_DEBUG").is_ok() {
                    eprintln!("[PG_SOF_DEBUG] query failed: {e}\n--- SQL ---\n{sql}\n---");
                }
                FetchError {
                    settled: is_settled_db_error(&e),
                    error: pg_statement_error("query execution failed", &e, e.to_string()),
                }
            })?;
            (None, raw)
        }
    };

    // params no longer needed after Execute/Bind returns (data sent to DB)
    drop(param_refs);
    drop(boxed);

    futures::pin_mut!(raw);

    let mut count = 0usize;
    let mut outcome = StreamOutcome::Settled;
    loop {
        // Deliver the pending rows before waiting on the database, so a
        // slow or selective query still shows its first rows promptly.
        let next = match raw.next().now_or_never() {
            Some(next) => next,
            None => {
                if !batcher.try_flush() {
                    outcome = StreamOutcome::Abandoned;
                    break; // receiver dropped
                }
                tokio::select! {
                    biased;
                    _ = batcher.closed() => {
                        outcome = StreamOutcome::Abandoned;
                        break;
                    }
                    next = raw.next() => next,
                }
            }
        };
        let Some(row_result) = next else { break };
        match row_result {
            Ok(pg_row) => {
                if let Some(cap) = limit
                    && count >= cap
                {
                    outcome = StreamOutcome::Abandoned;
                    break;
                }
                count += 1;
                match row_to_json(&pg_row, columns, decodes) {
                    Ok(row) => {
                        if !batcher.push(row).await {
                            outcome = StreamOutcome::Abandoned;
                            break; // receiver dropped
                        }
                    }
                    Err(e) => {
                        batcher.error(e).await;
                        outcome = StreamOutcome::Abandoned;
                        break;
                    }
                }
                if portal_cap.is_some() && limit.is_some_and(|cap| count >= cap) {
                    // PostgreSQL stops executing after `portal_cap` rows; drain
                    // the terminal PortalSuspended/CommandComplete message so
                    // the transaction can roll back and reuse the session.
                    if !matches!(
                        tokio::time::timeout(PG_CANCEL_TIMEOUT, raw.next()).await,
                        Ok(None)
                    ) {
                        outcome = StreamOutcome::Abandoned;
                    }
                    break;
                }
            }
            Err(e) => {
                if std::env::var("PG_SOF_DEBUG").is_ok() {
                    eprintln!("[PG_SOF_DEBUG] row error: {e}\n--- SQL ---\n{sql}\n---");
                }
                if !is_settled_db_error(&e) {
                    outcome = StreamOutcome::Abandoned;
                }
                batcher
                    .error(pg_statement_error(
                        "row error",
                        &e,
                        pg_row_error_text(&e, columns, decodes),
                    ))
                    .await;
                break;
            }
        }
    }

    debug!(
        runner = "postgres-indb",
        rows = count,
        "in-DB view run complete"
    );
    Ok(outcome)
    // tx dropped here, closing the ReceiverStream
}

/// Boxes runtime parameters for `tokio_postgres`.
pub(super) fn box_params(
    params: Vec<PgParam>,
) -> Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> {
    params
        .into_iter()
        .map(|p| -> Box<dyn tokio_postgres::types::ToSql + Sync + Send> {
            match p {
                PgParam::Text(s) => Box::new(s),
                PgParam::TextArray(v) => Box::new(v),
                // Bind Bool/Int/Decimal constants as text so they compare
                // cleanly against `->>`/`#>>` JSON-text projections without
                // a per-call PG type-mismatch. Numeric contexts apply
                // explicit `::numeric` casts via `lower_binop_dialect`;
                // boolean contexts compare against `'true'`/`'false'`.
                PgParam::Bool(b) => Box::new(if b {
                    "true".to_string()
                } else {
                    "false".to_string()
                }),
                PgParam::Int(n) => Box::new(n.to_string()),
                PgParam::Decimal(s) => Box::new(s),
                PgParam::Null => Box::new(None::<String>),
                PgParam::Timestamp(dt) => Box::new(dt),
            }
        })
        .collect()
}

/// Error text that keeps what `Display` drops for a server error: it prints
/// only `db error`, hiding the SQLSTATE and message (`57014`, "canceling
/// statement due to statement timeout").
fn pg_error_text(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => format!(
            "{} (SQLSTATE {}): {}",
            db.severity(),
            db.code().code(),
            db.message()
        ),
        None => e.to_string(),
    }
}

/// [`pg_error_text`] for a failure while reading rows. The declared column
/// type is applied by a SQL cast, so a declared `integer` / `decimal` column
/// over a value that is not a number fails the whole query with a message that
/// quotes the value but not the column (`invalid input syntax for type
/// bigint: "Garcia"`). PostgreSQL does not say which expression failed, so for
/// those data-exception errors the declared numeric columns are listed.
fn pg_row_error_text(
    e: &tokio_postgres::Error,
    columns: &[String],
    decodes: &[ColumnDecode],
) -> String {
    let text = pg_error_text(e);
    let is_cast_failure = e.as_db_error().is_some_and(|db| {
        matches!(
            db.code().code(),
            "22P02" /* invalid_text_representation */ | "22003" /* numeric_value_out_of_range */
        )
    });
    if !is_cast_failure {
        return text;
    }
    let numeric: Vec<&str> = columns
        .iter()
        .zip(decodes)
        .filter(|(_, d)| matches!(d, ColumnDecode::Integer | ColumnDecode::Decimal))
        .map(|(c, _)| c.as_str())
        .collect();
    if numeric.is_empty() {
        text
    } else {
        format!(
            "{text} (a declared integer/decimal column received a value that is not a number or is out of range; declared numeric columns: {})",
            numeric.join(", ")
        )
    }
}

// ============================================================================
// Keyset-paged fetch loop (export)
// ============================================================================

/// The id that closes the next page: the last of the next `$4` live ids of the
/// tenant's type after `$3`, in the order `idx_resources_reindex_id` stores
/// them. No row means the type is exhausted. The scan stays on the index (no
/// heap access, no sort), so it costs one page of index entries.
fn export_bound_sql() -> &'static str {
    "SELECT id FROM (\n  SELECT id FROM resources\n  WHERE tenant_id = $1 AND resource_type = $2\n    AND is_deleted = FALSE AND id COLLATE \"C\" > $3\n  ORDER BY id COLLATE \"C\"\n  LIMIT $4\n) page\nORDER BY id COLLATE \"C\" DESC\nLIMIT 1"
}

#[allow(clippy::too_many_arguments)]
async fn stream_pg_pages(
    pool: Pool,
    tls: Option<PostgresTlsConnector>,
    budget: Option<Duration>,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    limit: Option<usize>,
    page_size: usize,
    tx: RowBatchSender,
) {
    let mut batcher = RowBatcher::new(tx);
    match stream_pg_pages_inner(
        pool,
        tls,
        budget,
        sql,
        params,
        columns,
        decodes,
        limit,
        page_size,
        &mut batcher,
    )
    .await
    {
        Ok(()) => batcher.finish().await,
        Err(e) => batcher.error(e).await,
    }
}

/// Reads the view page by page. A page is `(after, through]` in
/// `id COLLATE "C"` order, whole resources only, so a `forEach` never splits a
/// resource across pages. Each page is collected before it is sent: the
/// statement ends before the consumer's back-pressure can hold it open
/// against the statement timeout.
#[allow(clippy::too_many_arguments)]
async fn stream_pg_pages_inner(
    pool: Pool,
    tls: Option<PostgresTlsConnector>,
    budget: Option<Duration>,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    limit: Option<usize>,
    page_size: usize,
    batcher: &mut RowBatcher,
) -> Result<(), SofError> {
    let client = tokio::select! {
        biased;
        _ = batcher.closed() => return Ok(()),
        r = acquire(&pool) => r?,
    };
    let mut guard = PgCancelGuard::armed(client, tls);
    match budget {
        Some(budget) => {
            let tx = tokio::select! {
                biased;
                _ = batcher.closed() => return Ok(()),
                r = begin_view_transaction(guard.client_mut(), Some(budget)) => r?,
            };
            let result = fetch_pages(
                &tx, sql, params, columns, decodes, limit, page_size, batcher,
            )
            .await;
            match result {
                Ok(StreamOutcome::Settled) => {
                    if rollback_settled(tx).await {
                        guard.disarm();
                    }
                    Ok(())
                }
                Ok(StreamOutcome::Abandoned) => {
                    drop(tx);
                    Ok(())
                }
                Err(err) => {
                    if err.settled {
                        if rollback_settled(tx).await {
                            guard.disarm();
                        }
                    } else {
                        drop(tx);
                    }
                    Err(err.error)
                }
            }
        }
        None => {
            let result = fetch_pages(
                &***guard.client(),
                sql,
                params,
                columns,
                decodes,
                limit,
                page_size,
                batcher,
            )
            .await;
            match result {
                Ok(StreamOutcome::Settled) => {
                    guard.disarm();
                    Ok(())
                }
                Ok(StreamOutcome::Abandoned) => Ok(()),
                Err(err) => {
                    if err.settled {
                        guard.disarm();
                    }
                    Err(err.error)
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_pages<C: GenericClient>(
    exec: &C,
    sql: String,
    mut params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    limit: Option<usize>,
    page_size: usize,
    batcher: &mut RowBatcher,
) -> Result<StreamOutcome, FetchError> {
    // `$1`/`$2` are tenant and resource type; the range slots are the last two.
    let (Some(PgParam::Text(tenant)), Some(PgParam::Text(resource_type))) =
        (params.first().cloned(), params.get(1).cloned())
    else {
        return Err(FetchError {
            error: SofError::Backend("export page has no tenant binding".into()),
            settled: true,
        });
    };
    let range = params
        .len()
        .checked_sub(2)
        .filter(|i| *i >= 2)
        .ok_or_else(|| FetchError {
            error: SofError::Backend("export page has no id range binding".into()),
            settled: true,
        })?;
    if limit == Some(0) {
        return Ok(StreamOutcome::Settled);
    }

    let bound_stmt = tokio::select! {
        biased;
        _ = batcher.closed() => return Ok(StreamOutcome::Abandoned),
        r = exec.prepare(export_bound_sql()) => r,
    }
    .map_err(|e| FetchError {
        settled: is_settled_db_error(&e),
        error: pg_statement_error("failed to prepare SQL", &e, pg_error_text(&e)),
    })?;
    let page_stmt = tokio::select! {
        biased;
        _ = batcher.closed() => return Ok(StreamOutcome::Abandoned),
        r = exec.prepare(&sql) => r,
    }
    .map_err(|e| FetchError {
        settled: is_settled_db_error(&e),
        error: pg_statement_error("failed to prepare SQL", &e, pg_error_text(&e)),
    })?;
    let page_limit = i64::try_from(page_size).unwrap_or(i64::MAX);

    let mut after = String::new();
    let mut count = 0usize;
    let mut pages = 0usize;
    loop {
        if batcher.is_closed() {
            return Ok(StreamOutcome::Settled);
        }
        let bound_params: [&(dyn tokio_postgres::types::ToSql + Sync); 4] =
            [&tenant, &resource_type, &after, &page_limit];
        let bound = tokio::select! {
            biased;
            _ = batcher.closed() => return Ok(StreamOutcome::Abandoned),
            r = exec.query_opt(&bound_stmt, &bound_params) => r,
        }
        .map_err(|e| FetchError {
            settled: is_settled_db_error(&e),
            error: pg_statement_error("page bound error", &e, pg_error_text(&e)),
        })?;
        let Some(bound) = bound else { break };
        let through: String = bound.try_get(0).map_err(|e| FetchError {
            error: SofError::Backend(format!("failed to read page bound: {e}")),
            settled: true,
        })?;

        params[range] = PgParam::Text(after);
        params[range + 1] = PgParam::Text(through.clone());
        let boxed = box_params(params.clone());
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = boxed
            .iter()
            .map(|b| b.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = tokio::select! {
            biased;
            _ = batcher.closed() => return Ok(StreamOutcome::Abandoned),
            r = exec.query(&page_stmt, &param_refs) => r,
        }
        .map_err(|e| {
            if std::env::var("PG_SOF_DEBUG").is_ok() {
                eprintln!("[PG_SOF_DEBUG] page error: {e}\n--- SQL ---\n{sql}\n---");
            }
            FetchError {
                settled: is_settled_db_error(&e),
                error: pg_statement_error(
                    "row error",
                    &e,
                    pg_row_error_text(&e, &columns, &decodes),
                ),
            }
        })?;
        drop(param_refs);
        drop(boxed);

        pages += 1;
        for pg_row in &rows {
            if limit.is_some_and(|cap| count >= cap) {
                return Ok(StreamOutcome::Settled);
            }
            count += 1;
            let row = row_to_json(pg_row, &columns, &decodes).map_err(|error| FetchError {
                error,
                settled: true,
            })?;
            if !batcher.push(row).await {
                return Ok(StreamOutcome::Settled); // receiver dropped between pages
            }
        }
        // The next page starts a new statement; do not hold these rows for it.
        if !batcher.flush().await {
            return Ok(StreamOutcome::Settled);
        }
        if limit.is_some_and(|cap| count >= cap) {
            break;
        }
        after = through;
    }

    debug!(
        runner = "postgres-indb",
        rows = count,
        pages,
        "in-DB paged view run complete"
    );
    Ok(StreamOutcome::Settled)
}

// ============================================================================
// Columnar fetch loop
// ============================================================================

#[allow(clippy::too_many_arguments)]
async fn stream_pg_batches(
    pool: Pool,
    tls: Option<PostgresTlsConnector>,
    budget: Option<Duration>,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    declared: Vec<DeclaredColumn>,
    limit: Option<usize>,
    tx: BatchSender,
) {
    if let Err(e) = stream_pg_batches_inner(
        pool, tls, budget, sql, params, columns, decodes, &declared, limit, &tx,
    )
    .await
    {
        let _ = tx.send(Err(e)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_pg_batches_inner(
    pool: Pool,
    tls: Option<PostgresTlsConnector>,
    budget: Option<Duration>,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    declared: &[DeclaredColumn],
    limit: Option<usize>,
    tx: &BatchSender,
) -> Result<(), SofError> {
    if limit == Some(0) {
        return Ok(());
    }
    let client = tokio::select! {
        biased;
        _ = tx.closed() => return Ok(()),
        r = acquire(&pool) => r?,
    };
    let mut guard = PgCancelGuard::armed(client, tls);
    let portal_cap = portal_max_rows(limit);
    if budget.is_some() || portal_cap.is_some() {
        let pg_tx = tokio::select! {
            biased;
            _ = tx.closed() => return Ok(()),
            r = begin_view_transaction(guard.client_mut(), budget) => r?,
        };
        let result = fetch_batches(
            PgExec::Tx(&pg_tx),
            sql,
            params,
            columns,
            decodes,
            declared,
            limit,
            portal_cap,
            tx,
        )
        .await;
        match result {
            Ok(StreamOutcome::Settled) => {
                if rollback_settled(pg_tx).await {
                    guard.disarm();
                }
                Ok(())
            }
            Ok(StreamOutcome::Abandoned) => {
                drop(pg_tx);
                Ok(())
            }
            Err(err) => {
                if err.settled {
                    if rollback_settled(pg_tx).await {
                        guard.disarm();
                    }
                } else {
                    drop(pg_tx);
                }
                Err(err.error)
            }
        }
    } else {
        let result = fetch_batches(
            PgExec::Client(guard.client()),
            sql,
            params,
            columns,
            decodes,
            declared,
            limit,
            None,
            tx,
        )
        .await;
        match result {
            Ok(StreamOutcome::Settled) => {
                guard.disarm();
                Ok(())
            }
            Ok(StreamOutcome::Abandoned) => Ok(()),
            Err(err) => {
                if err.settled {
                    guard.disarm();
                }
                Err(err.error)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_batches(
    exec: PgExec<'_>,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    declared: &[DeclaredColumn],
    limit: Option<usize>,
    portal_cap: Option<i32>,
    tx: &BatchSender,
) -> Result<StreamOutcome, FetchError> {
    let stmt = tokio::select! {
        biased;
        _ = tx.closed() => return Ok(StreamOutcome::Abandoned),
        r = exec.prepare(&sql) => r,
    }
    .map_err(|e| FetchError {
        settled: is_settled_db_error(&e),
        error: pg_statement_error("failed to prepare SQL", &e, e.to_string()),
    })?;
    let boxed = box_params(params);
    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = boxed
        .iter()
        .map(|b| b.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    // Keep `_portal` alive until after `raw` is dropped so Portal::drop's Close
    // message is never pipelined ahead of an active RowStream.
    let (_portal, raw) = match (exec, portal_cap) {
        (PgExec::Tx(pg_tx), Some(max_rows)) => {
            let portal = tokio::select! {
                biased;
                _ = tx.closed() => return Ok(StreamOutcome::Abandoned),
                r = pg_tx.bind(&stmt, &param_refs) => r,
            }
            .map_err(|e| FetchError {
                settled: is_settled_db_error(&e),
                error: pg_statement_error("failed to bind portal", &e, e.to_string()),
            })?;
            let raw = tokio::select! {
                biased;
                _ = tx.closed() => return Ok(StreamOutcome::Abandoned),
                r = pg_tx.query_portal_raw(&portal, max_rows) => r,
            }
            .map_err(|e| FetchError {
                settled: is_settled_db_error(&e),
                error: pg_statement_error("query execution failed", &e, e.to_string()),
            })?;
            (Some(portal), raw)
        }
        (exec, _) => {
            let raw = tokio::select! {
                biased;
                _ = tx.closed() => return Ok(StreamOutcome::Abandoned),
                r = exec.query_raw(&stmt, param_refs.iter().copied()) => r,
            }
            .map_err(|e| FetchError {
                settled: is_settled_db_error(&e),
                error: pg_statement_error("query execution failed", &e, e.to_string()),
            })?;
            (None, raw)
        }
    };
    drop(param_refs);
    drop(boxed);
    futures::pin_mut!(raw);

    let kinds = (0..columns.len())
        .map(|i| decodes.get(i).copied().unwrap_or_default().column_kind())
        .collect();
    let mut builder = ColumnarBatchBuilder::new(columns.clone(), kinds, COLUMNAR_BATCH_ROWS)
        .map_err(|e| FetchError {
            error: SofError::Backend(format!("columnar builder: {e}")),
            settled: false,
        })?;
    builder
        .pin_declared_types(declared)
        .map_err(|e| FetchError {
            error: SofError::Backend(format!("columnar builder: {e}")),
            settled: false,
        })?;

    let mut count = 0usize;
    // False once the stream ended on an error or a closed receiver: the
    // partial batch is then dropped instead of flushed.
    let mut completed = true;
    let mut outcome = StreamOutcome::Settled;
    loop {
        let next = tokio::select! {
            biased;
            _ = tx.closed() => {
                completed = false;
                outcome = StreamOutcome::Abandoned;
                break;
            }
            next = raw.next() => next,
        };
        let Some(row_result) = next else { break };
        let pg_row = match row_result {
            Ok(r) => r,
            Err(e) => {
                if !is_settled_db_error(&e) {
                    outcome = StreamOutcome::Abandoned;
                }
                let _ = tx
                    .send(Err(pg_statement_error(
                        "row error",
                        &e,
                        pg_row_error_text(&e, &columns, &decodes),
                    )))
                    .await;
                completed = false;
                break;
            }
        };
        if let Some(cap) = limit
            && count >= cap
        {
            outcome = StreamOutcome::Abandoned;
            break;
        }
        count += 1;
        if let Err(e) = append_pg_row(&mut builder, &pg_row, &columns, &decodes) {
            let _ = tx.send(Err(e)).await;
            completed = false;
            outcome = StreamOutcome::Abandoned;
            break;
        }
        if builder.end_row() {
            match builder.flush() {
                Ok(Some(batch)) => {
                    if tx.send(Ok(batch)).await.is_err() {
                        completed = false;
                        outcome = StreamOutcome::Abandoned;
                        break; // receiver dropped
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = tx
                        .send(Err(SofError::Backend(format!("columnar flush: {e}"))))
                        .await;
                    completed = false;
                    outcome = StreamOutcome::Abandoned;
                    break;
                }
            }
        }
        if portal_cap.is_some() && limit.is_some_and(|cap| count >= cap) {
            // PostgreSQL stops executing after `portal_cap` rows; drain the
            // terminal PortalSuspended/CommandComplete message so the
            // transaction can roll back cleanly and reuse the session.
            if !matches!(
                tokio::time::timeout(PG_CANCEL_TIMEOUT, raw.next()).await,
                Ok(None)
            ) {
                outcome = StreamOutcome::Abandoned;
            }
            break;
        }
    }

    if completed {
        match builder.flush() {
            Ok(Some(batch)) => {
                let _ = tx.send(Ok(batch)).await;
            }
            Ok(None) => {}
            Err(e) => {
                let _ = tx
                    .send(Err(SofError::Backend(format!("columnar flush: {e}"))))
                    .await;
            }
        }
    }
    debug!(
        runner = "postgres-indb",
        rows = count,
        "in-DB columnar view run complete"
    );
    Ok(outcome)
}

/// Appends one `tokio_postgres::Row` to the builder.
///
/// Every projected column is text, so each cell is borrowed as `&str`. Typed
/// columns parse it in the builder; `Deferred` ones decode it to JSON exactly
/// as [`row_to_json`] does.
fn append_pg_row(
    builder: &mut ColumnarBatchBuilder,
    pg_row: &tokio_postgres::Row,
    columns: &[String],
    decodes: &[ColumnDecode],
) -> Result<(), SofError> {
    for (i, name) in columns.iter().enumerate() {
        let val: Option<&str> = pg_row
            .try_get(i)
            .map_err(|e| SofError::Backend(format!("failed to read column '{name}': {e}")))?;
        let decode = decodes.get(i).copied().unwrap_or_default();
        match val {
            None => builder.append_null(i),
            Some(s) => match decode.column_kind() {
                ColumnKind::Deferred => {
                    builder.append_deferred(i, decode_text(decode, s.to_owned()))
                }
                _ => builder.append_str(i, s),
            },
        }
    }
    Ok(())
}

// ============================================================================
// Row → JSON conversion
// ============================================================================

/// Converts a `tokio_postgres::Row` into a `serde_json::Value` object.
///
/// The compiled SQL projects all columns as text via `->>`/`#>>` operators, so
/// each text value is decoded according to its column's [`ColumnDecode`]. A
/// SQL `NULL` is written as an explicit JSON `null` so the key is never lost.
fn row_to_json(
    pg_row: &tokio_postgres::Row,
    columns: &[String],
    decodes: &[ColumnDecode],
) -> Result<ViewRow, SofError> {
    let mut map = Map::new();
    for (i, name) in columns.iter().enumerate() {
        let val: Option<String> = pg_row
            .try_get(i)
            .map_err(|e| SofError::Backend(format!("failed to read column '{name}': {e}")))?;

        let json_val = match val {
            Some(s) => decode_text(decodes.get(i).copied().unwrap_or_default(), s),
            None => Value::Null,
        };
        map.insert(name.clone(), json_val);
    }
    Ok(Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::super::compiler::compile_view_definition_dialect;
    use super::super::runtime::SqlRunPlan;
    use super::*;
    use serde_json::json;

    fn runtime_sql(view: &Value, filters: &ViewFilters) -> (String, Vec<String>) {
        let run = SqlRunPlan::compile(view, SqlDialect::Postgres, FhirVersion::default_enabled())
            .expect("compile test view")
            .finish("tenant", filters)
            .expect("runtime sql");
        let sql = run.query.sql;
        let params: Vec<_> = run.params.into_iter().map(PgParam::from_runtime).collect();
        let bindings = params
            .iter()
            .map(|param| match param {
                PgParam::Text(v) => format!("text:{v}"),
                PgParam::TextArray(v) => format!("text[]:{}", v.join(",")),
                PgParam::Bool(v) => format!("bool:{v}"),
                PgParam::Int(v) => format!("int:{v}"),
                PgParam::Decimal(v) => format!("decimal:{v}"),
                PgParam::Null => "null".into(),
                PgParam::Timestamp(v) => format!("timestamp:{v}"),
            })
            .collect();
        (sql, bindings)
    }

    fn flat_view() -> Value {
        json!({"resourceType":"ViewDefinition", "resource":"Patient",
            "select":[{"column":[{"path":"id","name":"id"}]}]})
    }

    #[test]
    fn test_pg_export_page_sql_is_ranged_and_id_ordered() {
        let view = flat_view();
        let plain = runtime_sql(&view, &ViewFilters::default()).0;
        assert!(plain.contains("ORDER BY res.last_updated, res.id COLLATE \"C\""));
        assert!(!plain.contains(".id COLLATE \"C\" >"));

        let paged =
            SqlRunPlan::compile(&view, SqlDialect::Postgres, FhirVersion::default_enabled())
                .unwrap()
                .finish_paged("tenant", &ViewFilters::default())
                .unwrap();
        assert!(paged.query.sql.contains("res.id COLLATE \"C\" > $3"));
        assert!(paged.query.sql.contains("res.id COLLATE \"C\" <= $4"));
        assert!(paged.query.sql.ends_with("ORDER BY res.id COLLATE \"C\""));
        // tenant, type, then the two range slots last.
        assert_eq!(paged.params.len(), 4);
    }

    #[test]
    fn test_pg_export_bound_sql_walks_the_reindex_id_index() {
        let sql = export_bound_sql();
        for needle in [
            "tenant_id = $1",
            "resource_type = $2",
            "is_deleted = FALSE",
            "id COLLATE \"C\" > $3",
            "ORDER BY id COLLATE \"C\"\n  LIMIT $4",
            "ORDER BY id COLLATE \"C\" DESC\nLIMIT 1",
        ] {
            assert!(sql.contains(needle), "missing {needle:?} in {sql}");
        }
        assert!(!sql.contains("last_updated"));
    }

    #[test]
    fn test_pg_export_page_size_is_at_least_one() {
        let mut config = deadpool_postgres::Config::new();
        config.dbname = Some("unused".into());
        let pool = config.create_pool(None, tokio_postgres::NoTls).unwrap();
        let runner = PgInDbRunner::new(pool.clone()).with_export_page_size(0);
        assert_eq!(runner.export_page_size, Some(1));
        assert_eq!(PgInDbRunner::new(pool).export_page_size, None);
    }

    #[test]
    fn test_pg_runtime_sql_appends_final_output_limit() {
        let view = flat_view();
        let compiled = compile_view_definition_dialect(
            &view,
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
        )
        .unwrap();
        let (unlimited, bindings) = runtime_sql(&view, &ViewFilters::default());
        assert_eq!(unlimited, compiled.sql);
        let mut limits = vec![0, 1, 50, 10_000];
        #[cfg(target_pointer_width = "64")]
        limits.push(i64::MAX as usize);
        for limit in limits {
            let (sql, limited_bindings) = runtime_sql(
                &view,
                &ViewFilters {
                    limit: Some(limit),
                    ..Default::default()
                },
            );
            assert_eq!(sql, format!("{unlimited}\nLIMIT {limit}"));
            assert_eq!(limited_bindings, bindings);
        }
    }

    #[test]
    fn test_pg_limit_preserves_constant_and_runtime_bindings() {
        let view = json!({"resourceType":"ViewDefinition", "resource":"Patient",
            "constant":[{"name":"g","valueString":"male"}],
            "where":[{"path":"gender = %g"}],
            "select":[{"column":[{"path":"id","name":"id"}]}]});
        let mut filters = ViewFilters {
            since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
            patient: vec!["Patient/p-eligible".into()],
            ..Default::default()
        };
        let (unlimited, bindings) = runtime_sql(&view, &filters);
        assert!(unlimited.contains("$3"), "{unlimited}");
        assert!(unlimited.contains("res.last_updated >= $4"), "{unlimited}");
        assert!(
            unlimited.contains("res.id = ANY($5::text[])"),
            "{unlimited}"
        );
        assert_eq!(bindings[2], "text:male");
        assert_eq!(bindings.last().unwrap(), "text[]:p-eligible");
        filters.limit = Some(50);
        let (limited, limited_bindings) = runtime_sql(&view, &filters);
        assert_eq!(limited, format!("{unlimited}\nLIMIT 50"));
        assert_eq!(limited_bindings, bindings);
    }

    #[test]
    fn test_pg_union_and_recursive_limits_keep_existing_sql() {
        let views = [
            json!({"resourceType":"ViewDefinition", "resource":"Patient",
            "select":[{"unionAll":[
                {"column":[{"path":"id","name":"id"}]},
                {"column":[{"path":"gender","name":"id"}]}
            ]}]}),
            json!({"resourceType":"ViewDefinition", "resource":"QuestionnaireResponse",
                "select":[{"repeat":["item"],
                    "column":[{"path":"linkId","name":"link_id"}]}]}),
        ];
        for view in views {
            let (unlimited, bindings) = runtime_sql(&view, &ViewFilters::default());
            let (limited, limited_bindings) = runtime_sql(
                &view,
                &ViewFilters {
                    limit: Some(50),
                    ..Default::default()
                },
            );
            assert_eq!(limited, unlimited);
            assert_eq!(limited_bindings, bindings);
        }
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn test_pg_unrepresentable_limit_keeps_existing_sql() {
        for view in [
            flat_view(),
            json!({"resourceType":"ViewDefinition","resource":"Patient",
            "select":[{"forEach":"name","column":[{"name":"family","path":"family"}]}]}),
        ] {
            let unlimited = runtime_sql(&view, &ViewFilters::default());
            for limit in [i64::MAX as usize + 1, usize::MAX] {
                assert_eq!(
                    runtime_sql(
                        &view,
                        &ViewFilters {
                            limit: Some(limit),
                            ..Default::default()
                        }
                    ),
                    unlimited
                );
            }
        }
    }

    #[test]
    fn test_pg_foreach_limit_preserves_filtered_sql_and_bindings() {
        let view = json!({"resourceType":"ViewDefinition", "resource":"Patient",
            "constant":[{"name":"g","valueString":"male"}],
            "where":[{"path":"gender = %g"}],
            "select":[{"forEach":"name","column":[{"path":"family","name":"family"}]}]});
        let mut filters = ViewFilters {
            since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
            patient: vec!["Patient/p-eligible".into()],
            ..Default::default()
        };
        let (unlimited, bindings) = runtime_sql(&view, &filters);
        assert!(unlimited.contains("res.last_updated >= $4"));
        assert!(unlimited.contains("res.id = ANY($5::text[])"));
        let mut limits = vec![0, 1, 50, 10_000];
        #[cfg(target_pointer_width = "64")]
        limits.push(i64::MAX as usize);
        for limit in limits {
            filters.limit = Some(limit);
            let (limited, limited_bindings) = runtime_sql(&view, &filters);
            assert_eq!(limited, format!("{unlimited}\nLIMIT {limit}"));
            assert_eq!(limited_bindings, bindings);
        }
    }

    #[test]
    fn test_pg_runtime_filters_reach_every_resources_scan() {
        let qr = |select: Value| {
            json!({"resourceType":"ViewDefinition", "resource":"QuestionnaireResponse",
                "status":"active", "select": select})
        };
        let patient = |select: Value| {
            json!({"resourceType":"ViewDefinition", "resource":"Patient",
                "status":"active", "select": select})
        };
        let id_col = json!({"column":[{"path":"id","name":"value"}]});
        let gender_col = json!({"column":[{"path":"gender","name":"value"}]});
        let repeat_item = json!({"repeat":["item"], "column":[{"path":"linkId","name":"link_id"}]});
        let repeat_value = json!({"repeat":["item"], "column":[{"path":"linkId","name":"value"}]});
        let views = vec![
            (
                patient(json!([{"unionAll":[id_col.clone(), gender_col.clone()]}])),
                2,
            ),
            (
                patient(json!([{"unionAll":[id_col.clone(), gender_col.clone(), id_col.clone()]}])),
                3,
            ),
            (qr(json!([repeat_item.clone()])), 1),
            (
                qr(json!([{"column":[{"path":"id","name":"qr"}]}, repeat_item.clone()])),
                2,
            ),
            (
                qr(json!([{"repeat":["item","answer.item"],
                    "column":[{"path":"linkId","name":"link_id"}]}])),
                2,
            ),
            (qr(json!([{"unionAll":[repeat_value, id_col.clone()]}])), 2),
            (qr(json!([{"unionAll":[repeat_item.clone()]}])), 1),
        ];
        let filters = ViewFilters {
            since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
            patient: vec!["Patient/p1".to_string()],
            ..Default::default()
        };
        for (view, scans) in views {
            let (sql, _) = runtime_sql(&view, &filters);
            assert!(!sql.contains("FROM rec_0 AND"), "{sql}");
            // Flat and `forEach` selects scan the table as `res`, `repeat`
            // seeds and rejoins as `r`: either way every scan is guarded.
            assert_eq!(sql.matches(".last_updated >= $3").count(), scans, "{sql}");
            let membership = if view["resource"] == "Patient" {
                ".id = ANY($4::text[])"
            } else {
                "si.value_reference = ANY("
            };
            assert_eq!(sql.matches(membership).count(), scans, "{sql}");
        }
    }

    #[test]
    fn test_pg_compartment_filter_binds_one_parameter_for_any_number_of_refs() {
        let version = FhirVersion::default_enabled();
        for resource in ["Patient", "Observation"] {
            let view = json!({"resourceType":"ViewDefinition", "resource":resource,
                "select":[{"column":[{"path":"id","name":"id"}]}]});
            let filters = ViewFilters {
                patient: (0..70_000).map(|i| format!("Patient/p{i}")).collect(),
                ..Default::default()
            };
            let run = SqlRunPlan::compile(&view, SqlDialect::Postgres, version)
                .unwrap()
                .finish("tenant", &filters)
                .unwrap();
            let sql = run.query.sql;
            let params: Vec<_> = run.params.into_iter().map(PgParam::from_runtime).collect();
            assert!(!sql.contains(" OR "), "{sql}");
            let (expected_params, first) = if resource == "Patient" {
                assert!(sql.contains("res.id = ANY($3::text[])"), "{sql}");
                (3, "p0")
            } else {
                assert!(sql.contains("si.value_reference = ANY($"), "{sql}");
                (
                    2 + helios_fhir::compartment_params(version, "Patient", resource).len() + 1,
                    "Patient/p0",
                )
            };
            assert_eq!(params.len(), expected_params, "{sql}");
            assert!(params.len() < 65_535);
            let Some(PgParam::TextArray(refs)) = params.last() else {
                panic!("last param must be the text[] list");
            };
            assert_eq!(refs.len(), 70_000);
            assert_eq!(refs[0], first);
        }
    }
}
