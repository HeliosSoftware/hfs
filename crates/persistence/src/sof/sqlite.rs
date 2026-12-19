//! SQLite in-DB SQL-on-FHIR runner.
//!
//! [`SqliteInDbRunner`] compiles a ViewDefinition to a parameterised SQLite
//! `SELECT` statement and executes it directly against the `resources` table,
//! bypassing in-process FHIRPath evaluation entirely.
//!
//! ## Streaming
//!
//! Rows are sent one-by-one through a bounded `tokio::sync::mpsc` channel
//! (buffer: 256) so the HTTP layer can begin flushing to the client before the
//! full result set is read.  The blocking SQLite iteration runs in a dedicated
//! `spawn_blocking` thread so it never stalls the async runtime. Its
//! `JoinHandle` is watched by [`watch_row_producer`](crate::core::sof_runner::watch_row_producer)
//! so a panic inside the blocking thread reaches the consumer as an `Err`
//! item instead of a silent end of stream.

use std::sync::Arc;
use std::time::{Duration, Instant};

use helios_fhir::FhirVersion;
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::types::ValueRef;
use serde_json::{Map, Value};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, trace};

use helios_sof::arrow::record_batch::RecordBatch;
use helios_sof::columnar::{COLUMNAR_BATCH_ROWS, ColumnarBatchBuilder};
use helios_sof::sqlquery::engine::declared_columns;
use helios_sof::sqlquery::{NativeDialect, QueryResult, SqlQueryError};

use crate::core::sof_runner::{
    BatchStream, CohortSource, NativeSqlQuery, PageBound, RowBatchSender, RowBatcher, RowStream,
    SofError, SofRunner, ViewFilters, row_batch_channel, row_stream, watch_row_producer,
};
use crate::search::TenantSearchRegistries;
use crate::tenant::TenantContext;

use super::compiler::SqlDialect;
use super::decode::{ColumnDecode, decode_text};
use super::emit::repeat_limit_refusal;
use super::prefilter::{
    PrefilterContext, PrefilterOutcome, TokenPrefilterCandidate, resolve_sqlite_prefilter,
};
use super::runtime::{RuntimeParam, SqlRunPlan, prepare_sql_run_plan};

/// Channel buffer depth of the columnar path, in batches. A batch holds up to
/// [`COLUMNAR_BATCH_ROWS`] rows, so a couple of them is plenty of read-ahead.
const BATCH_CHANNEL_BUFFER: usize = 2;

/// SQLite VM instructions between two checks of whether a statement's result
/// is still wanted.
const ABANDON_CHECK_OPS: std::ffi::c_int = 10_000;

/// A pooled connection that interrupts its running statement once nobody
/// reads the rows any more: the request timed out, the client went away, or
/// the export job was cancelled. The SQL-on-FHIR runner and
/// [`SqliteBackend`](crate::backends::sqlite::SqliteBackend)'s blocking reads
/// use it.
///
/// A statement that yields nothing for a long time, such as the sort before
/// the first row of a cross product of sibling `forEach` clauses, would
/// otherwise run to completion on the pool connection, past the request
/// timeout and past a disconnect. The progress handler is removed on drop, so
/// the connection goes back to the pool without it.
///
/// With a budget ([`SofRunner::with_statement_timeout`]) it also interrupts
/// the statement once the budget has passed, and [`Self::statement_error`]
/// reports that as [`SofError::Timeout`].
pub(crate) struct WatchedConnection {
    conn: r2d2::PooledConnection<SqliteConnectionManager>,
    deadline: Option<Instant>,
    in_read_tx: bool,
}

impl WatchedConnection {
    pub(crate) fn new(
        conn: r2d2::PooledConnection<SqliteConnectionManager>,
        abandoned: impl Fn() -> bool + Send + 'static,
        budget: Option<Duration>,
    ) -> Self {
        Self::with_deadline(conn, abandoned, budget.map(|b| Instant::now() + b))
    }

    fn with_deadline(
        mut conn: r2d2::PooledConnection<SqliteConnectionManager>,
        abandoned: impl Fn() -> bool + Send + 'static,
        deadline: Option<Instant>,
    ) -> Self {
        let stop = move || abandoned() || deadline.is_some_and(|at| Instant::now() >= at);
        if let Err(e) = conn.progress_handler(ABANDON_CHECK_OPS, Some(stop)) {
            tracing::warn!(error = %e, "could not watch a SQLite statement for abandonment");
        }
        Self {
            conn,
            deadline,
            in_read_tx: false,
        }
    }

    /// Starts a `BEGIN DEFERRED` read transaction that is automatically rolled
    /// back in [`Drop`] after removing the progress handler.
    fn begin_read_tx(&mut self) -> Result<(), SofError> {
        self.conn
            .execute_batch("BEGIN DEFERRED")
            .map_err(|e| self.statement_error("failed to begin read transaction", e))?;
        self.in_read_tx = true;
        Ok(())
    }

    /// An error of the running statement under `context`: the
    /// [`SofError::InvalidViewDefinition`] of a `repeat` traversal refused at
    /// a limit, a [`SofError::Timeout`] once the budget has passed (the
    /// handler interrupted it), else a [`SofError::Backend`].
    fn statement_error(&self, context: &str, e: impl std::fmt::Display) -> SofError {
        let text = e.to_string();
        if let Some(refusal) = repeat_limit_refusal(&text) {
            return refusal;
        }
        if self.deadline.is_some_and(|at| Instant::now() >= at) {
            SofError::Timeout(format!("{context}: the statement exceeded its time budget"))
        } else {
            SofError::Backend(format!("{context}: {text}"))
        }
    }
}

impl Drop for WatchedConnection {
    fn drop(&mut self) {
        let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        if self.in_read_tx {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

impl std::ops::Deref for WatchedConnection {
    type Target = rusqlite::Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

/// SQL-on-FHIR runner that compiles ViewDefinitions to SQLite SQL.
pub struct SqliteInDbRunner {
    pool: Pool<SqliteConnectionManager>,
    fhir_version: FhirVersion,
    /// `Some(budget)`: every view statement is interrupted once it has run
    /// for `budget` (see [`SofRunner::with_statement_timeout`]).
    statement_timeout: Option<Duration>,
    /// True when search indexing is offloaded to an external backend (e.g.
    /// `sqlite-elasticsearch` composite), so local `search_index` is empty
    /// and cohort peeks must not run.
    search_offloaded: bool,
    /// Per-tenant SearchParameter registries used to verify `search_index`
    /// parameter coverage before applying selective token prefiltering.
    registries: Option<Arc<TenantSearchRegistries>>,
    /// Opt-in flag (`HFS_SOF_MULTITABLE_PREFILTER`, default `false`) enabling
    /// multi-table / `IN` / `OR` clinical code `search_index` prefiltering with
    /// a 20,000-row candidate cap.
    multitable_prefilter: bool,
}

impl SqliteInDbRunner {
    /// Creates a new runner backed by the given connection pool. Uses the
    /// default FHIR version (R4) for compile-time cardinality lookups; call
    /// [`Self::with_fhir_version`] to override.
    pub fn new(pool: Pool<SqliteConnectionManager>) -> Self {
        Self {
            pool,
            fhir_version: FhirVersion::default_enabled(),
            statement_timeout: None,
            search_offloaded: false,
            registries: None,
            multitable_prefilter: super::DEFAULT_SOF_MULTITABLE_PREFILTER,
        }
    }

    /// Configures whether extended multi-table / `IN` / `OR` clinical code
    /// prefiltering is enabled (`HFS_SOF_MULTITABLE_PREFILTER`, default `false`).
    pub(crate) fn with_multitable_prefilter(mut self, enabled: bool) -> Self {
        self.multitable_prefilter = enabled;
        self
    }

    /// Returns a runner that consults the given FHIR version's field-type
    /// table when validating `collection: false` columns.
    pub fn with_fhir_version(mut self, version: FhirVersion) -> Self {
        self.fhir_version = version;
        self
    }

    /// Marks whether search indexing is offloaded away from local SQLite
    /// `search_index` (disables [`SofRunner::supports_cohort`]).
    pub fn with_search_offloaded(mut self, offloaded: bool) -> Self {
        self.search_offloaded = offloaded;
        self
    }

    /// Attaches the backend's SearchParameter registries so selective clinical
    /// code filters can prefilter via `search_index` when index completeness
    /// is verified.
    pub fn with_search_registries(mut self, registries: Arc<TenantSearchRegistries>) -> Self {
        self.registries = Some(registries);
        self
    }

    fn prefilter_context(&self) -> PrefilterContext {
        PrefilterContext {
            runner_fhir_version: self.fhir_version,
            search_offloaded: self.search_offloaded,
            export_mode: false,
            registries: self.registries.clone(),
            multitable_prefilter: self.multitable_prefilter,
        }
    }
}

#[async_trait::async_trait]
impl SofRunner for SqliteInDbRunner {
    fn runner_name(&self) -> &'static str {
        "sqlite-indb"
    }

    /// The same runner with every view statement interrupted once it has run
    /// for `budget`, which then ends the view as [`SofError::Timeout`].
    fn with_statement_timeout(&self, budget: Duration) -> Option<Arc<dyn SofRunner>> {
        Some(Arc::new(SqliteInDbRunner {
            pool: self.pool.clone(),
            fhir_version: self.fhir_version,
            statement_timeout: Some(budget),
            search_offloaded: self.search_offloaded,
            registries: self.registries.clone(),
            multitable_prefilter: self.multitable_prefilter,
        }))
    }

    fn supports_slices(&self) -> bool {
        true
    }

    fn supports_cohort(&self) -> bool {
        !self.search_offloaded
    }

    async fn load_live_groups(
        &self,
        tenant: &TenantContext,
        stored_version: Option<FhirVersion>,
        group_refs: &[String],
    ) -> Result<Vec<Value>, SofError> {
        if group_refs.is_empty() {
            return Ok(Vec::new());
        }
        match self.statement_timeout {
            Some(budget) => {
                load_group_documents_with_deadline(
                    self.pool.clone(),
                    tenant.tenant_id().to_string(),
                    stored_version.map(|v| v.as_mime_param()),
                    Instant::now() + budget,
                    group_refs.to_vec(),
                )
                .await
            }
            None => {
                load_group_documents(
                    self.pool.clone(),
                    tenant.tenant_id().to_string(),
                    stored_version.map(|v| v.as_mime_param()),
                    None,
                    group_refs.to_vec(),
                )
                .await
            }
        }
    }

    async fn cohort_resource_ids(
        &self,
        tenant: &TenantContext,
        fhir_version: FhirVersion,
        resource_type: &str,
        source: CohortSource<'_>,
        cap: usize,
    ) -> Result<Option<(Vec<String>, bool)>, SofError> {
        if !self.supports_cohort() {
            return Ok(None);
        }
        let deadline = self.statement_timeout.map(|b| Instant::now() + b);
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(SofError::Timeout(
                "sqlite cohort_resource_ids time budget expired".to_string(),
            ));
        }

        let tenant_id = tenant.tenant_id().to_string();
        let (sql, params, limit, context): (String, Vec<SqliteParam>, usize, &'static str) =
            match source {
                CohortSource::FirstK {
                    k,
                    stored_version,
                    since,
                } => {
                    let limit = k.min(cap);
                    let probe = probe_limit_i64(limit);
                    let mut sql = String::from(
                        "SELECT id FROM resources \
                         WHERE tenant_id = ?1 \
                           AND resource_type = ?2 \
                           AND is_deleted = 0",
                    );
                    let mut params = vec![
                        SqliteParam::Text(tenant_id),
                        SqliteParam::Text(resource_type.to_string()),
                    ];
                    if let Some(version) = stored_version {
                        params.push(SqliteParam::Text(version.as_mime_param().to_string()));
                        sql.push_str(&format!(" AND fhir_version = ?{}", params.len()));
                    }
                    if let Some(since) = since {
                        params.push(SqliteParam::Text(since.to_rfc3339()));
                        sql.push_str(&format!(" AND last_updated >= ?{}", params.len()));
                    }
                    params.push(SqliteParam::Int(probe));
                    sql.push_str(&format!(
                        " ORDER BY id COLLATE BINARY LIMIT ?{}",
                        params.len()
                    ));
                    (sql, params, limit, "cohort FirstK")
                }
                CohortSource::Patients(patient_ids) => {
                    if resource_type == "Patient" {
                        let mut bare: Vec<String> = patient_ids
                            .iter()
                            .map(|p| p.strip_prefix("Patient/").unwrap_or(p).to_string())
                            .collect();
                        bare.sort();
                        bare.dedup();
                        if bare.is_empty() {
                            return Ok(Some((Vec::new(), false)));
                        }
                        let ids_json = serde_json::to_string(&bare).map_err(|e| {
                            SofError::Backend(format!("encode cohort patient ids: {e}"))
                        })?;
                        let sql = String::from(
                            "SELECT id FROM resources \
                             WHERE tenant_id = ?1 \
                               AND resource_type = 'Patient' \
                               AND is_deleted = 0 \
                               AND id IN (SELECT value FROM json_each(?2)) \
                             ORDER BY id COLLATE BINARY \
                             LIMIT ?3",
                        );
                        let params = vec![
                            SqliteParam::Text(tenant_id),
                            SqliteParam::Text(ids_json),
                            SqliteParam::Int(probe_limit_i64(cap)),
                        ];
                        (sql, params, cap, "cohort PatientIds")
                    } else {
                        let comp_params =
                            helios_fhir::compartment_params(fhir_version, "Patient", resource_type);
                        if comp_params.is_empty() {
                            return Ok(None);
                        }
                        let mut refs: Vec<String> = patient_ids
                            .iter()
                            .map(|p| {
                                if p.starts_with("Patient/") {
                                    p.clone()
                                } else {
                                    format!("Patient/{p}")
                                }
                            })
                            .collect();
                        refs.sort();
                        refs.dedup();
                        if refs.is_empty() {
                            return Ok(Some((Vec::new(), false)));
                        }
                        let params_json = serde_json::to_string(comp_params).map_err(|e| {
                            SofError::Backend(format!("encode compartment params: {e}"))
                        })?;
                        let refs_json = serde_json::to_string(&refs).map_err(|e| {
                            SofError::Backend(format!("encode cohort patient refs: {e}"))
                        })?;
                        let sql = String::from(
                            "SELECT DISTINCT resource_id FROM search_index \
                             WHERE tenant_id = ?1 \
                               AND resource_type = ?2 \
                               AND param_name IN (SELECT value FROM json_each(?3)) \
                               AND value_reference IS NOT NULL \
                               AND value_reference IN (SELECT value FROM json_each(?4)) \
                             ORDER BY resource_id COLLATE BINARY \
                             LIMIT ?5",
                        );
                        let params = vec![
                            SqliteParam::Text(tenant_id),
                            SqliteParam::Text(resource_type.to_string()),
                            SqliteParam::Text(params_json),
                            SqliteParam::Text(refs_json),
                            SqliteParam::Int(probe_limit_i64(cap)),
                        ];
                        (sql, params, cap, "cohort compartment")
                    }
                }
            };

        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = acquire_sqlite_conn(&pool, deadline, context)?;
            let conn = WatchedConnection::with_deadline(conn, || false, deadline);
            query_sqlite_ids_capped(&conn, &sql, &params, limit, context).map(Some)
        })
        .await
        .map_err(|e| SofError::Backend(format!("sqlite cohort_resource_ids task failed: {e}")))?
    }

    async fn peek_page_bound(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        after: &str,
        max: usize,
    ) -> Result<PageBound, SofError> {
        let pool = self.pool.clone();
        let tenant_id = tenant.tenant_id().to_string();
        let resource_type = resource_type.to_string();
        let after = after.to_string();
        let deadline = self.statement_timeout.map(|b| Instant::now() + b);
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(SofError::Timeout(
                "sqlite peek_page_bound time budget expired".to_string(),
            ));
        }
        tokio::task::spawn_blocking(move || {
            let conn = acquire_sqlite_conn(&pool, deadline, "peek_page_bound")?;
            let conn = WatchedConnection::with_deadline(conn, || false, deadline);
            let max_i64 = i64::try_from(max).unwrap_or(i64::MAX - 1).min(i64::MAX - 1);
            let probe_limit = max_i64 + 1;
            let mut stmt = conn
                .prepare(sqlite_peek_bound_sql())
                .map_err(|e| conn.statement_error("failed to prepare peek bound SQL", e))?;
            let (count, through, has_more): (i64, Option<String>, bool) = stmt
                .query_row(
                    rusqlite::params![tenant_id, resource_type, after, probe_limit, max_i64],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(|e| conn.statement_error("peek page bound failed", e))?;
            Ok(PageBound {
                count: usize::try_from(count).unwrap_or(0),
                through,
                has_more,
            })
        })
        .await
        .map_err(|e| SofError::Backend(format!("sqlite peek bound task failed: {e}")))?
    }

    async fn run_view(
        &self,
        tenant: &TenantContext,
        view_definition: Value,
        filters: ViewFilters,
    ) -> Result<RowStream, SofError> {
        let is_slice = filters.slice.is_some();
        let tenant_id = tenant.tenant_id().to_string();
        let group_pool = self.pool.clone();
        let group_tenant = tenant_id.clone();
        let group_version = filters.fhir_version.map(|v| v.as_mime_param());
        let group_budget = self.statement_timeout;
        let Some((plan, filters)) = prepare_sql_run_plan(
            &view_definition,
            SqlDialect::Sqlite,
            self.fhir_version,
            filters,
            move |refs| {
                load_group_documents(group_pool, group_tenant, group_version, group_budget, refs)
            },
        )
        .await?
        else {
            return Ok(Box::pin(futures::stream::empty()));
        };
        let candidate = (!is_slice)
            .then(|| plan.token_prefilter_candidate(self.multitable_prefilter))
            .flatten();
        let pool = self.pool.clone();
        let budget = self.statement_timeout;
        let (tx, rx) = row_batch_channel();
        let guard_tx = tx.clone();
        if let Some(candidate) = candidate {
            let prefilter = self.prefilter_context();
            let producer = tokio::task::spawn_blocking(move || {
                stream_sqlite_rows_prefiltered(
                    &pool, plan, tenant_id, filters, prefilter, candidate, budget, tx,
                );
            });
            watch_row_producer(self.runner_name(), guard_tx, producer);
            return Ok(row_stream(rx));
        }
        let prepared = plan.finish(&tenant_id, &filters)?;
        let compiled = prepared.query;
        debug!(runner = "sqlite-indb", tenant = %tenant_id, "executing compiled ViewDefinition");
        trace!(
            runner = "sqlite-indb", sql = %compiled.sql, columns = ?compiled.columns,
            constants = compiled.constants.len(), "compiled ViewDefinition SQL"
        );
        let params = prepared
            .params
            .into_iter()
            .map(SqliteParam::from_runtime)
            .collect();
        let producer = tokio::task::spawn_blocking(move || {
            stream_sqlite_rows(
                &pool,
                &compiled.sql,
                params,
                &compiled.columns,
                &compiled.column_decodes,
                prepared.client_limit,
                budget,
                tx,
            );
        });
        watch_row_producer(self.runner_name(), guard_tx, producer);
        Ok(row_stream(rx))
    }

    fn native_sql_dialect(&self) -> Option<NativeDialect> {
        Some(NativeDialect::Sqlite)
    }

    async fn run_sql_query(
        &self,
        tenant: &TenantContext,
        query: NativeSqlQuery,
    ) -> Result<QueryResult, SqlQueryError> {
        super::sqlite_native::run_sql_query(
            &self.pool,
            self.fhir_version,
            tenant,
            query,
            self.prefilter_context(),
        )
        .await
    }

    async fn run_view_columnar(
        &self,
        tenant: &TenantContext,
        view_definition: Value,
        filters: ViewFilters,
    ) -> Result<Option<BatchStream>, SofError> {
        let is_slice = filters.slice.is_some();
        let tenant_id = tenant.tenant_id().to_string();
        let group_pool = self.pool.clone();
        let group_tenant = tenant_id.clone();
        let group_version = filters.fhir_version.map(|v| v.as_mime_param());
        let group_budget = self.statement_timeout;
        let Some((plan, filters)) = prepare_sql_run_plan(
            &view_definition,
            SqlDialect::Sqlite,
            self.fhir_version,
            filters,
            move |refs| {
                load_group_documents(group_pool, group_tenant, group_version, group_budget, refs)
            },
        )
        .await?
        else {
            return Ok(Some(Box::pin(futures::stream::empty())));
        };
        // The row path collapses duplicate column names into one JSON key;
        // positional builders would keep both, so leave those views to it.
        let mut seen = std::collections::HashSet::new();
        if !plan.columns().iter().all(|c| seen.insert(c.as_str())) {
            return Ok(None);
        }
        let kinds = plan
            .column_decodes()
            .iter()
            .map(|d| d.column_kind())
            .collect();
        let mut builder =
            ColumnarBatchBuilder::new(plan.columns().to_vec(), kinds, COLUMNAR_BATCH_ROWS)
                .map_err(|e| SofError::Backend(format!("columnar builder: {e}")))?;
        builder
            .pin_declared_types(&declared_columns(&view_definition))
            .map_err(|e| SofError::Backend(format!("columnar builder: {e}")))?;
        let candidate = (!is_slice)
            .then(|| plan.token_prefilter_candidate(self.multitable_prefilter))
            .flatten();
        let pool = self.pool.clone();
        let budget = self.statement_timeout;
        let (tx, rx) =
            tokio::sync::mpsc::channel::<Result<RecordBatch, SofError>>(BATCH_CHANNEL_BUFFER);
        let guard_tx = tx.clone();
        if let Some(candidate) = candidate {
            let prefilter = self.prefilter_context();
            let producer = tokio::task::spawn_blocking(move || {
                stream_sqlite_batches_prefiltered(
                    &pool, plan, tenant_id, filters, prefilter, candidate, budget, builder, tx,
                );
            });
            watch_row_producer(self.runner_name(), guard_tx, producer);
            return Ok(Some(Box::pin(ReceiverStream::new(rx))));
        }
        let prepared = plan.finish(&tenant_id, &filters)?;
        let compiled = prepared.query;
        debug!(runner = "sqlite-indb", tenant = %tenant_id, "executing compiled ViewDefinition (columnar)");
        let params = prepared
            .params
            .into_iter()
            .map(SqliteParam::from_runtime)
            .collect();
        let producer = tokio::task::spawn_blocking(move || {
            stream_sqlite_batches(
                &pool,
                &compiled.sql,
                params,
                &compiled.column_decodes,
                prepared.client_limit,
                budget,
                builder,
                tx,
            );
        });
        watch_row_producer(self.runner_name(), guard_tx, producer);
        Ok(Some(Box::pin(ReceiverStream::new(rx))))
    }
}

/// Computes `limit + 1` safely as `i64` for `LIMIT cap + 1` probes.
fn probe_limit_i64(limit: usize) -> i64 {
    i64::try_from(limit)
        .unwrap_or(i64::MAX - 1)
        .min(i64::MAX - 1)
        + 1
}

/// Acquires a pooled SQLite connection bounded by an optional absolute
/// `deadline`, checking the deadline both before and after `pool.get_timeout`
/// so a probe or peek statement that missed its budget never starts.
pub(super) fn acquire_sqlite_conn(
    pool: &Pool<SqliteConnectionManager>,
    deadline: Option<Instant>,
    context: &str,
) -> Result<r2d2::PooledConnection<SqliteConnectionManager>, SofError> {
    match deadline {
        Some(at) => {
            let Some(rem) = at
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return Err(SofError::Timeout(format!(
                    "{context}: time budget expired before acquiring connection"
                )));
            };
            let conn = pool.get_timeout(rem).map_err(|e| {
                if Instant::now() >= at {
                    SofError::Timeout(format!(
                        "{context}: timed out waiting for SQLite connection"
                    ))
                } else {
                    SofError::Storage(format!("failed to acquire SQLite connection: {e}"))
                }
            })?;
            if Instant::now() >= at {
                return Err(SofError::Timeout(format!(
                    "{context}: time budget expired after acquiring connection"
                )));
            }
            Ok(conn)
        }
        None => pool
            .get()
            .map_err(|e| SofError::Storage(format!("failed to acquire SQLite connection: {e}"))),
    }
}

/// Runs a `LIMIT (limit + 1)` single-column ID query on `conn` and returns
/// `(ids_truncated_to_limit, capped)`.
fn query_sqlite_ids_capped(
    conn: &WatchedConnection,
    sql: &str,
    params: &[SqliteParam],
    limit: usize,
    context: &str,
) -> Result<(Vec<String>, bool), SofError> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| conn.statement_error(&format!("prepare {context} SQL"), e))?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(|e| conn.statement_error(&format!("{context} query failed"), e))?;
    let mut ids = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| conn.statement_error(&format!("{context} row failed"), e))?
    {
        ids.push(
            row.get::<_, String>(0)
                .map_err(|e| SofError::Backend(format!("decode {context} id: {e}")))?,
        );
    }
    let capped = ids.len() > limit;
    ids.truncate(limit);
    Ok((ids, capped))
}

/// SQL for [`SqliteInDbRunner::peek_page_bound`]: walks the primary key
/// `(tenant_id, resource_type, id)` in `BINARY` order for up to `max + 1`
/// live resources after `after`, returning `(count, through, has_more)` in
/// one row.
fn sqlite_peek_bound_sql() -> &'static str {
    "SELECT\n  count(*) FILTER (WHERE rn <= ?5) AS page_count,\n  max(id COLLATE BINARY) FILTER (WHERE rn <= ?5) AS through_id,\n  (count(*) > ?5) AS has_more\nFROM (\n  SELECT id, row_number() OVER (ORDER BY id COLLATE BINARY) AS rn\n  FROM (\n    SELECT id FROM resources\n    WHERE tenant_id = ?1\n      AND resource_type = ?2\n      AND is_deleted = 0\n      AND id COLLATE BINARY > ?3\n    ORDER BY id COLLATE BINARY\n    LIMIT ?4\n  ) s\n) p"
}

/// Backend-only Group document loading for ordinary (non-peek) reads: uses the
/// standard pool checkout and a relative statement budget that starts *after*
/// checkout (C7). Acquisition, query preparation, reads and JSON decoding all
/// run outside the async runtime. A run restricted to one stored FHIR version
/// (#2254) reads only Groups stored under it (`stored_version`, the closed
/// MIME form `"4.0"`, `"5.0"`, …).
pub(super) async fn load_group_documents(
    pool: Pool<SqliteConnectionManager>,
    tenant_id: String,
    stored_version: Option<&'static str>,
    budget: Option<Duration>,
    group_refs: Vec<String>,
) -> Result<Vec<Value>, SofError> {
    tokio::task::spawn_blocking(move || {
        let conn = pool
            .get()
            .map_err(|e| SofError::Storage(format!("failed to get sqlite connection: {e}")))?;
        let conn = WatchedConnection::new(conn, || false, budget);
        query_group_documents(&conn, &tenant_id, stored_version, None, &group_refs)
    })
    .await
    .map_err(|e| SofError::Storage(format!("sqlite group lookup task failed: {e}")))?
}

/// Deadline-bounded variant of [`load_group_documents`] for peek cohort setup
/// and native peek execution (B3/C7): bounds `pool.get_timeout` by remaining
/// time and rechecks the absolute `deadline` after checkout and between rows.
pub(super) async fn load_group_documents_with_deadline(
    pool: Pool<SqliteConnectionManager>,
    tenant_id: String,
    stored_version: Option<&'static str>,
    deadline: Instant,
    group_refs: Vec<String>,
) -> Result<Vec<Value>, SofError> {
    if Instant::now() >= deadline {
        return Err(SofError::Timeout(
            "sqlite group lookup time budget expired".to_string(),
        ));
    }
    tokio::task::spawn_blocking(move || {
        let conn = acquire_sqlite_conn(&pool, Some(deadline), "group lookup")?;
        let conn = WatchedConnection::with_deadline(conn, || false, Some(deadline));
        query_group_documents(
            &conn,
            &tenant_id,
            stored_version,
            Some(deadline),
            &group_refs,
        )
    })
    .await
    .map_err(|e| SofError::Storage(format!("sqlite group lookup task failed: {e}")))?
}

/// Loads Group documents directly on an already-open SQLite connection so
/// native SQL queries running inside a `BEGIN DEFERRED` read transaction share
/// one snapshot with group resolution.
pub(super) fn query_group_documents_on_conn(
    conn: &rusqlite::Connection,
    tenant_id: &str,
    stored_version: Option<&'static str>,
    deadline: Option<Instant>,
    group_refs: &[String],
) -> Result<Vec<Value>, SofError> {
    if group_refs.is_empty() {
        return Ok(Vec::new());
    }
    let version_clause = stored_version
        .map(|v| format!(" AND fhir_version = '{v}'"))
        .unwrap_or_default();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT data FROM resources \
             WHERE tenant_id = ?1 \
               AND resource_type = 'Group' \
               AND id = ?2 \
               AND is_deleted = 0{version_clause}",
        ))
        .map_err(|e| SofError::Backend(format!("prepare failed: {e}")))?;
    let mut groups = Vec::with_capacity(group_refs.len());
    for reference in group_refs {
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(SofError::Timeout(
                "sqlite group lookup time budget expired".to_string(),
            ));
        }
        let id = reference.strip_prefix("Group/").unwrap_or(reference);
        let res: rusqlite::Result<Vec<u8>> = stmt.query_row([tenant_id, id], |row| row.get(0));
        match res {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => groups.push(value),
                Err(_) => continue,
            },
            Err(rusqlite::Error::QueryReturnedNoRows) => continue,
            Err(e) => {
                if deadline.is_some_and(|at| Instant::now() >= at) {
                    return Err(SofError::Timeout(
                        "sqlite group lookup time budget expired".to_string(),
                    ));
                }
                return Err(SofError::Backend(format!(
                    "group lookup failed for {reference}: {e}"
                )));
            }
        }
    }
    Ok(groups)
}

fn query_group_documents(
    conn: &WatchedConnection,
    tenant_id: &str,
    stored_version: Option<&'static str>,
    deadline: Option<Instant>,
    group_refs: &[String],
) -> Result<Vec<Value>, SofError> {
    let version_clause = stored_version
        .map(|v| format!(" AND fhir_version = '{v}'"))
        .unwrap_or_default();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT data FROM resources \
             WHERE tenant_id = ?1 \
               AND resource_type = 'Group' \
               AND id = ?2 \
               AND is_deleted = 0{version_clause}",
        ))
        .map_err(|e| conn.statement_error("prepare failed", e))?;
    let mut groups = Vec::with_capacity(group_refs.len());
    for reference in group_refs {
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(SofError::Timeout(
                "sqlite group lookup time budget expired".to_string(),
            ));
        }
        let id = reference.strip_prefix("Group/").unwrap_or(reference);
        let res: rusqlite::Result<Vec<u8>> = stmt.query_row([tenant_id, id], |row| row.get(0));
        match res {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => groups.push(value),
                Err(_) => continue,
            },
            Err(rusqlite::Error::QueryReturnedNoRows) => continue,
            Err(e) => {
                return Err(
                    conn.statement_error(&format!("group lookup failed for {reference}"), e)
                );
            }
        }
    }
    Ok(groups)
}

#[derive(Clone, Debug)]
pub(super) enum SqliteParam {
    Text(String),
    Bool(bool),
    Int(i64),
    /// Decimal preserved as text — SQLite is dynamic-typed and accepts text
    /// for numeric comparisons.
    Decimal(String),
    Null,
}

impl SqliteParam {
    pub(super) fn from_runtime(value: RuntimeParam) -> Self {
        match value {
            RuntimeParam::Text(value) => Self::Text(value),
            RuntimeParam::Literal(value) => Self::from_lit(&value),
            RuntimeParam::Timestamp(value) => Self::Text(value.to_rfc3339()),
            RuntimeParam::TextList(values) => Self::Text(
                serde_json::to_string(&values).expect("a list of strings always serialises"),
            ),
        }
    }

    fn from_lit(v: &super::ir::LitValue) -> Self {
        match v {
            super::ir::LitValue::Null => SqliteParam::Null,
            super::ir::LitValue::Bool(b) => SqliteParam::Bool(*b),
            super::ir::LitValue::Int(n) => SqliteParam::Int(*n),
            super::ir::LitValue::Decimal(s) => SqliteParam::Decimal(s.clone()),
            super::ir::LitValue::Str(s) => SqliteParam::Text(s.clone()),
        }
    }
}

impl rusqlite::ToSql for SqliteParam {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput, Value};
        Ok(match self {
            SqliteParam::Text(s) => ToSqlOutput::Borrowed(s.as_str().into()),
            SqliteParam::Bool(b) => ToSqlOutput::Owned(Value::Integer(if *b { 1 } else { 0 })),
            SqliteParam::Int(n) => ToSqlOutput::Owned(Value::Integer(*n)),
            // Bind as REAL so SQLite's type-affinity rules let the value
            // compare numerically against `json_extract` results (which are
            // INTEGER/REAL for JSON numbers). Binding as TEXT puts the
            // value in a different storage class and SQLite ranks any TEXT
            // as greater than any numeric value, breaking `<` / `>`.
            SqliteParam::Decimal(s) => match s.parse::<f64>() {
                Ok(n) => ToSqlOutput::Owned(Value::Real(n)),
                Err(_) => ToSqlOutput::Owned(Value::Text(s.clone())),
            },
            SqliteParam::Null => ToSqlOutput::Owned(Value::Null),
        })
    }
}

// ============================================================================
// Blocking row iterator → channel
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn stream_sqlite_rows_prefiltered(
    pool: &Pool<SqliteConnectionManager>,
    plan: SqlRunPlan,
    tenant_id: String,
    filters: ViewFilters,
    prefilter: PrefilterContext,
    candidate: TokenPrefilterCandidate,
    budget: Option<Duration>,
    tx: RowBatchSender,
) {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.blocking_send(Err(SofError::Storage(format!(
                "failed to acquire SQLite connection: {e}"
            ))));
            return;
        }
    };
    let watch = tx.clone();
    let mut conn = WatchedConnection::new(conn, move || watch.is_closed(), budget);
    if let Err(e) = conn.begin_read_tx() {
        let _ = tx.blocking_send(Err(e));
        return;
    }
    let prefilter_ids = match resolve_sqlite_prefilter(
        &conn,
        &prefilter,
        &tenant_id,
        filters.fhir_version,
        &candidate,
    ) {
        Ok(PrefilterOutcome::Applied { ids }) => Some(ids),
        Ok(PrefilterOutcome::Fallback { .. }) => None,
        Err(e) => {
            if !tx.is_closed() {
                let _ = tx.blocking_send(Err(
                    conn.statement_error("SOF search_index prefilter failed", e)
                ));
            }
            return;
        }
    };
    let prepared = match plan.finish_with_prefilter(&tenant_id, &filters, prefilter_ids) {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.blocking_send(Err(e));
            return;
        }
    };
    let compiled = prepared.query;
    debug!(runner = "sqlite-indb", tenant = %tenant_id, "executing compiled ViewDefinition");
    trace!(
        runner = "sqlite-indb", sql = %compiled.sql, columns = ?compiled.columns,
        constants = compiled.constants.len(), "compiled ViewDefinition SQL"
    );
    let params = prepared
        .params
        .into_iter()
        .map(SqliteParam::from_runtime)
        .collect();
    stream_sqlite_rows_on_conn(
        &conn,
        &compiled.sql,
        params,
        &compiled.columns,
        &compiled.column_decodes,
        prepared.client_limit,
        tx,
    );
}

#[allow(clippy::too_many_arguments)]
fn stream_sqlite_rows(
    pool: &Pool<SqliteConnectionManager>,
    sql: &str,
    params: Vec<SqliteParam>,
    columns: &[String],
    decodes: &[ColumnDecode],
    limit: Option<usize>,
    budget: Option<Duration>,
    tx: RowBatchSender,
) {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.blocking_send(Err(SofError::Storage(format!(
                "failed to acquire SQLite connection: {e}"
            ))));
            return;
        }
    };
    let watch = tx.clone();
    let conn = WatchedConnection::new(conn, move || watch.is_closed(), budget);
    stream_sqlite_rows_on_conn(&conn, sql, params, columns, decodes, limit, tx);
}

#[allow(clippy::too_many_arguments)]
fn stream_sqlite_rows_on_conn(
    conn: &WatchedConnection,
    sql: &str,
    params: Vec<SqliteParam>,
    columns: &[String],
    decodes: &[ColumnDecode],
    limit: Option<usize>,
    tx: RowBatchSender,
) {
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.blocking_send(Err(SofError::Backend(format!(
                "failed to prepare SQL: {e}"
            ))));
            return;
        }
    };

    let row_iter = {
        match stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            map_sqlite_row(row, columns, decodes)
        }) {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.blocking_send(Err(conn.statement_error("query execution failed", e)));
                return;
            }
        }
    };

    let mut batcher = RowBatcher::new(tx);
    let mut count = 0usize;
    for row_result in row_iter {
        if let Some(cap) = limit {
            if count >= cap {
                break;
            }
        }
        count += 1;

        match row_result {
            Ok(map) => {
                if !batcher.blocking_push(Value::Object(map)) {
                    // Receiver dropped (client disconnected) — stop iterating
                    return;
                }
            }
            Err(e) => {
                batcher.blocking_error(conn.statement_error("row error", e));
                return;
            }
        }
    }
    batcher.blocking_finish();

    debug!(
        runner = "sqlite-indb",
        rows = count,
        "in-DB view run complete"
    );
    // tx is dropped here, closing the ReceiverStream on the consumer side
}

/// One result row as the flat JSON object every runner emits: every
/// compiled column is present, a SQL NULL as JSON `null`. A row must not
/// drop its NULL columns — the formatters take the column list from the
/// first row, so a first row without `gender` would cut the header and
/// every later row down to its own non-null keys (#1569).
///
/// TEXT and BLOB values are decoded per column through [`decode_text`], so a
/// string column keeps `"44054006"`, `"true"` and `"null"` as strings (#1769).
/// Native INTEGER and REAL values pass through unchanged.
fn map_sqlite_row(
    row: &rusqlite::Row<'_>,
    columns: &[String],
    decodes: &[ColumnDecode],
) -> rusqlite::Result<Map<String, Value>> {
    let mut map = Map::new();
    for (i, name) in columns.iter().enumerate() {
        let val = match row.get_ref(i)? {
            ValueRef::Null => Value::Null,
            // SQLite has no boolean type: `json_extract` yields INTEGER 1/0
            // for a JSON boolean, which a boolean column must report as one.
            ValueRef::Integer(n @ (0 | 1))
                if decodes.get(i).copied() == Some(ColumnDecode::Boolean) =>
            {
                Value::Bool(n == 1)
            }
            ValueRef::Integer(n) => Value::from(n),
            ValueRef::Real(f) => {
                Value::from(serde_json::Number::from_f64(f).unwrap_or(serde_json::Number::from(0)))
            }
            ValueRef::Text(b) => {
                let s = String::from_utf8_lossy(b).into_owned();
                decode_text(decodes.get(i).copied().unwrap_or_default(), s)
            }
            ValueRef::Blob(b) => {
                let s = String::from_utf8_lossy(b).into_owned();
                decode_text(decodes.get(i).copied().unwrap_or_default(), s)
            }
        };
        map.insert(name.clone(), val);
    }
    Ok(map)
}

/// Columnar sibling of [`stream_sqlite_rows`]: appends each cell straight to
/// the Arrow builders and sends one [`RecordBatch`] per full batch.
///
/// Applies the same per-row `limit` and mirrors [`map_sqlite_row`]'s value
/// handling (0/1 as boolean in boolean columns, NaN/Inf REAL as 0, lossy
/// UTF-8). A row error ends the stream after reporting it.
#[allow(clippy::too_many_arguments)]
fn stream_sqlite_batches_prefiltered(
    pool: &Pool<SqliteConnectionManager>,
    plan: SqlRunPlan,
    tenant_id: String,
    filters: ViewFilters,
    prefilter: PrefilterContext,
    candidate: TokenPrefilterCandidate,
    budget: Option<Duration>,
    builder: ColumnarBatchBuilder,
    tx: tokio::sync::mpsc::Sender<Result<RecordBatch, SofError>>,
) {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.blocking_send(Err(SofError::Storage(format!(
                "failed to acquire SQLite connection: {e}"
            ))));
            return;
        }
    };
    let watch = tx.clone();
    let mut conn = WatchedConnection::new(conn, move || watch.is_closed(), budget);
    if let Err(e) = conn.begin_read_tx() {
        let _ = tx.blocking_send(Err(e));
        return;
    }
    let prefilter_ids = match resolve_sqlite_prefilter(
        &conn,
        &prefilter,
        &tenant_id,
        filters.fhir_version,
        &candidate,
    ) {
        Ok(PrefilterOutcome::Applied { ids }) => Some(ids),
        Ok(PrefilterOutcome::Fallback { .. }) => None,
        Err(e) => {
            if !tx.is_closed() {
                let _ = tx.blocking_send(Err(
                    conn.statement_error("SOF search_index prefilter failed", e)
                ));
            }
            return;
        }
    };
    let prepared = match plan.finish_with_prefilter(&tenant_id, &filters, prefilter_ids) {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.blocking_send(Err(e));
            return;
        }
    };
    let compiled = prepared.query;
    debug!(runner = "sqlite-indb", tenant = %tenant_id, "executing compiled ViewDefinition (columnar)");
    let params = prepared
        .params
        .into_iter()
        .map(SqliteParam::from_runtime)
        .collect();
    stream_sqlite_batches_on_conn(
        &conn,
        &compiled.sql,
        params,
        &compiled.column_decodes,
        prepared.client_limit,
        builder,
        tx,
    );
}

#[allow(clippy::too_many_arguments)]
fn stream_sqlite_batches(
    pool: &Pool<SqliteConnectionManager>,
    sql: &str,
    params: Vec<SqliteParam>,
    decodes: &[ColumnDecode],
    limit: Option<usize>,
    budget: Option<Duration>,
    builder: ColumnarBatchBuilder,
    tx: tokio::sync::mpsc::Sender<Result<RecordBatch, SofError>>,
) {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.blocking_send(Err(SofError::Storage(format!(
                "failed to acquire SQLite connection: {e}"
            ))));
            return;
        }
    };
    let watch = tx.clone();
    let conn = WatchedConnection::new(conn, move || watch.is_closed(), budget);
    stream_sqlite_batches_on_conn(&conn, sql, params, decodes, limit, builder, tx);
}

#[allow(clippy::too_many_arguments)]
fn stream_sqlite_batches_on_conn(
    conn: &WatchedConnection,
    sql: &str,
    params: Vec<SqliteParam>,
    decodes: &[ColumnDecode],
    limit: Option<usize>,
    mut builder: ColumnarBatchBuilder,
    tx: tokio::sync::mpsc::Sender<Result<RecordBatch, SofError>>,
) {
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.blocking_send(Err(SofError::Backend(format!(
                "failed to prepare SQL: {e}"
            ))));
            return;
        }
    };
    let mut rows = match stmt.query(rusqlite::params_from_iter(params.iter())) {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.blocking_send(Err(conn.statement_error("query execution failed", e)));
            return;
        }
    };

    let mut count = 0usize;
    loop {
        if limit.is_some_and(|cap| count >= cap) {
            break;
        }
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(e) => {
                let _ = tx.blocking_send(Err(conn.statement_error("row error", e)));
                return;
            }
        };
        count += 1;
        if let Err(e) = append_sqlite_row(row, decodes, &mut builder) {
            let _ = tx.blocking_send(Err(SofError::Backend(format!("row error: {e}"))));
            return;
        }
        if builder.end_row() && !send_batch(&mut builder, &tx) {
            return;
        }
    }
    if !send_batch(&mut builder, &tx) {
        return;
    }
    debug!(
        runner = "sqlite-indb",
        rows = count,
        "in-DB columnar view run complete"
    );
}

/// Flushes the builder and sends the batch. Returns `false` when the stream
/// should stop (flush failed, or the receiver was dropped).
fn send_batch(
    builder: &mut ColumnarBatchBuilder,
    tx: &tokio::sync::mpsc::Sender<Result<RecordBatch, SofError>>,
) -> bool {
    match builder.flush() {
        Ok(Some(batch)) => tx.blocking_send(Ok(batch)).is_ok(),
        Ok(None) => true,
        Err(e) => {
            let _ = tx.blocking_send(Err(SofError::Backend(format!(
                "failed to build record batch: {e}"
            ))));
            false
        }
    }
}

/// Appends one result row to the builder, cell by cell, like
/// [`map_sqlite_row`] but without the intermediate JSON object.
fn append_sqlite_row(
    row: &rusqlite::Row<'_>,
    decodes: &[ColumnDecode],
    builder: &mut ColumnarBatchBuilder,
) -> rusqlite::Result<()> {
    for i in 0..builder.column_count() {
        match row.get_ref(i)? {
            ValueRef::Null => builder.append_null(i),
            ValueRef::Integer(n) => builder.append_i64(i, n),
            ValueRef::Real(f) if f.is_finite() => builder.append_f64(i, f),
            // Matches the row path: NaN and +/-Inf are reported as 0.
            ValueRef::Real(_) => builder.append_i64(i, 0),
            ValueRef::Text(b) | ValueRef::Blob(b) => {
                let text = String::from_utf8_lossy(b);
                let decode = decodes.get(i).copied().unwrap_or_default();
                match decode {
                    ColumnDecode::Json | ColumnDecode::Auto => {
                        builder.append_deferred(i, decode_text(decode, text.into_owned()));
                    }
                    _ => builder.append_str(i, &text),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::compiler::compile_view_definition_dialect;
    use super::super::runtime::SqlRunPlan;
    use super::*;
    use serde_json::json;

    fn runtime_sql(view: &Value, filters: &ViewFilters) -> (String, Vec<String>) {
        let run = SqlRunPlan::compile(view, SqlDialect::Sqlite, FhirVersion::default_enabled())
            .expect("compile test view")
            .finish("tenant", filters)
            .expect("runtime sql");
        let sql = run.query.sql;
        let params: Vec<_> = run
            .params
            .into_iter()
            .skip(2)
            .map(SqliteParam::from_runtime)
            .collect();
        let bindings = params
            .iter()
            .map(|param| match param {
                SqliteParam::Text(v) => format!("text:{v}"),
                SqliteParam::Bool(v) => format!("bool:{v}"),
                SqliteParam::Int(v) => format!("int:{v}"),
                SqliteParam::Decimal(v) => format!("decimal:{v}"),
                SqliteParam::Null => "null".into(),
            })
            .collect();
        (sql, bindings)
    }

    fn flat_view() -> Value {
        json!({"resourceType":"ViewDefinition", "resource":"Patient",
            "select":[{"column":[{"path":"id","name":"id"}]}]})
    }

    #[test]
    fn test_sqlite_runtime_sql_appends_final_output_limit() {
        let view = flat_view();
        let compiled = compile_view_definition_dialect(
            &view,
            SqlDialect::Sqlite,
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
    fn test_sqlite_limit_preserves_constant_and_runtime_bindings() {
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
        assert!(unlimited.contains("?3"), "{unlimited}");
        assert!(unlimited.contains("r.last_updated >= ?4"), "{unlimited}");
        assert!(
            unlimited.contains("r.id IN (SELECT value FROM json_each(?5))"),
            "{unlimited}"
        );
        assert_eq!(bindings[0], "text:male");
        assert_eq!(bindings.last().unwrap(), r#"text:["p-eligible"]"#);
        filters.limit = Some(50);
        let (limited, limited_bindings) = runtime_sql(&view, &filters);
        assert_eq!(limited, format!("{unlimited}\nLIMIT 50"));
        assert_eq!(limited_bindings, bindings);
    }

    #[test]
    fn test_sqlite_limit_is_global_for_union_and_recursive_sql() {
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
            assert_eq!(limited, format!("{unlimited}\nLIMIT 50"));
            assert_eq!(limited_bindings, bindings);
        }
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn test_sqlite_unrepresentable_limit_keeps_existing_sql() {
        let view = flat_view();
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

    #[test]
    fn test_sqlite_runtime_filters_reach_every_resources_scan() {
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
            assert_eq!(sql.matches("r.last_updated >= ?3").count(), scans, "{sql}");
            let membership = if view["resource"] == "Patient" {
                "r.id IN (SELECT value FROM json_each(?4))"
            } else {
                "si.value_reference IN (SELECT value FROM json_each("
            };
            assert_eq!(sql.matches(membership).count(), scans, "{sql}");
        }
    }

    #[test]
    fn test_sqlite_compartment_filter_binds_one_parameter_for_any_number_of_refs() {
        let version = FhirVersion::default_enabled();
        for resource in ["Patient", "Observation"] {
            let view = json!({"resourceType":"ViewDefinition", "resource":resource,
                "select":[{"column":[{"path":"id","name":"id"}]}]});
            let filters = ViewFilters {
                patient: (0..5_000).map(|i| format!("Patient/p{i}")).collect(),
                ..Default::default()
            };
            let run = SqlRunPlan::compile(&view, SqlDialect::Sqlite, version)
                .unwrap()
                .finish("tenant", &filters)
                .unwrap();
            let sql = run.query.sql;
            let params: Vec<_> = run
                .params
                .into_iter()
                .skip(2)
                .map(SqliteParam::from_runtime)
                .collect();
            assert!(!sql.contains(" OR "), "{sql}");
            let (expected_params, first) = if resource == "Patient" {
                assert!(
                    sql.contains("r.id IN (SELECT value FROM json_each(?3))"),
                    "{sql}"
                );
                (1, "p0")
            } else {
                assert!(
                    sql.contains("si.value_reference IN (SELECT value FROM json_each(?"),
                    "{sql}"
                );
                (
                    helios_fhir::compartment_params(version, "Patient", resource).len() + 1,
                    "Patient/p0",
                )
            };
            assert_eq!(params.len(), expected_params, "{sql}");
            let Some(SqliteParam::Text(json)) = params.last() else {
                panic!("last param must be the JSON array: {params:?}");
            };
            let refs: Vec<String> = serde_json::from_str(json).unwrap();
            assert_eq!(refs.len(), 5_000);
            assert_eq!(refs[0], first);
        }
    }

    fn group_test_pool() -> Pool<SqliteConnectionManager> {
        let pool = Pool::builder()
            .max_size(1)
            .connection_timeout(std::time::Duration::from_secs(1))
            .build(SqliteConnectionManager::memory())
            .unwrap();
        pool.get()
            .unwrap()
            .execute_batch(
                "CREATE TABLE resources (
                tenant_id TEXT NOT NULL, resource_type TEXT NOT NULL, id TEXT NOT NULL,
                data BLOB NOT NULL, last_updated TEXT NOT NULL, is_deleted INTEGER NOT NULL
            )",
            )
            .unwrap();
        pool
    }

    /// A statement whose rows nobody reads any more is interrupted, and its
    /// connection goes back to the pool without the progress handler. This
    /// one never yields a row (an aggregate over an endless recursion), so
    /// only the handler can notice that the receiver is gone.
    #[tokio::test]
    async fn an_abandoned_statement_is_interrupted_and_its_connection_returned() {
        let pool = group_test_pool();
        let (tx, rx) = row_batch_channel();
        let producer = tokio::task::spawn_blocking({
            let pool = pool.clone();
            move || {
                stream_sqlite_rows(
                    &pool,
                    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                     SELECT count(*) AS n FROM c",
                    Vec::new(),
                    &["n".to_string()],
                    &[ColumnDecode::Integer],
                    None,
                    None,
                    tx,
                )
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(10), producer)
            .await
            .expect("the abandoned statement is interrupted")
            .unwrap();

        let conn = pool.get().unwrap();
        let one: i64 = conn.query_row("SELECT 1", [], |row| row.get(0)).unwrap();
        assert_eq!(one, 1, "the returned connection runs statements normally");
    }

    /// The same once the statement has delivered rows: its first row is read,
    /// then it works without yielding another (an aggregate over an endless
    /// recursion) and the receiver goes away (#3778).
    #[tokio::test]
    async fn a_statement_abandoned_after_its_first_row_is_interrupted() {
        let pool = group_test_pool();
        let (tx, mut rx) = row_batch_channel();
        let producer = tokio::task::spawn_blocking({
            let pool = pool.clone();
            move || {
                stream_sqlite_rows(
                    &pool,
                    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c)                      SELECT 1 AS n UNION ALL SELECT count(*) FROM c",
                    Vec::new(),
                    &["n".to_string()],
                    &[ColumnDecode::Integer],
                    None,
                    None,
                    tx,
                )
            }
        });
        let first = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the first row is delivered while the statement works");
        assert!(
            matches!(&first, Some(Ok(rows)) if rows.len() == 1),
            "{first:?}"
        );
        drop(rx);
        tokio::time::timeout(Duration::from_secs(10), producer)
            .await
            .expect("the abandoned statement is interrupted")
            .unwrap();

        let conn = pool.get().unwrap();
        let one: i64 = conn.query_row("SELECT 1", [], |row| row.get(0)).unwrap();
        assert_eq!(one, 1, "the returned connection runs statements normally");
    }

    /// With a budget, a statement still running when it passes is interrupted
    /// and reported as a timeout, as the PostgreSQL runner reports a statement
    /// the server cancelled (#2577).
    #[tokio::test]
    async fn a_statement_past_its_budget_ends_as_a_timeout() {
        let pool = group_test_pool();
        let (tx, mut rx) = row_batch_channel();
        let producer = tokio::task::spawn_blocking({
            let pool = pool.clone();
            move || {
                stream_sqlite_rows(
                    &pool,
                    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                     SELECT count(*) AS n FROM c",
                    Vec::new(),
                    &["n".to_string()],
                    &[ColumnDecode::Integer],
                    None,
                    Some(Duration::from_millis(200)),
                    tx,
                )
            }
        });
        let first = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the statement stops at its budget");
        assert!(
            matches!(first, Some(Err(SofError::Timeout(_)))),
            "{first:?}"
        );
        producer.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn group_pool_acquisition_does_not_block_the_async_runtime() {
        use futures::StreamExt;

        let pool = group_test_pool();
        let connection = pool.get().unwrap();
        for resource in [
            json!({"resourceType":"Patient","id":"p1"}),
            json!({"resourceType":"Group","id":"g1","member":[{"entity":{"reference":"Patient/p1"}}]}),
        ] {
            connection
                .execute(
                    "INSERT INTO resources VALUES (?1,?2,?3,?4,?5,0)",
                    rusqlite::params![
                        "tenant",
                        resource["resourceType"].as_str().unwrap(),
                        resource["id"].as_str().unwrap(),
                        serde_json::to_vec(&resource).unwrap(),
                        "2024-01-01T00:00:00+00:00"
                    ],
                )
                .unwrap();
        }
        let runner = SqliteInDbRunner::new(pool);
        let task = tokio::spawn(async move {
            let tenant = TenantContext::new(
                crate::tenant::TenantId::new("tenant"),
                crate::tenant::TenantPermissions::full_access(),
            );
            runner
                .run_view(
                    &tenant,
                    flat_view(),
                    ViewFilters {
                        group: vec!["Group/g1".into()],
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await
        });
        // Let run_view reach group acquisition while this test owns the pool's
        // only connection. A synchronous pool.get would exhaust its timeout
        // before the current-thread runtime could execute this timer.
        tokio::task::yield_now().await;
        let started = std::time::Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
        assert!(
            !task.is_finished(),
            "group lookup is waiting for our connection"
        );
        drop(connection);
        let rows = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].as_ref().unwrap(), &json!({"id":"p1"}));
    }

    #[tokio::test]
    async fn group_documents_are_tenant_scoped_and_deleted_groups_are_ignored() {
        let pool = group_test_pool();
        {
            let connection = pool.get().unwrap();
            for (tenant, id, deleted) in [
                ("tenant", "live", 0),
                ("other", "foreign", 0),
                ("tenant", "deleted", 1),
            ] {
                let group = json!({"resourceType":"Group","id":id,"member":[{"entity":{"reference":"Patient/p1"}}]});
                connection
                    .execute(
                        "INSERT INTO resources VALUES (?1,'Group',?2,?3,'2024-01-01',?4)",
                        rusqlite::params![tenant, id, serde_json::to_vec(&group).unwrap(), deleted],
                    )
                    .unwrap();
            }
        }
        let groups = load_group_documents(
            pool,
            "tenant".into(),
            None,
            None,
            vec![
                "live".into(),
                "Group/foreign".into(),
                "Group/deleted".into(),
                "Group/missing".into(),
            ],
        )
        .await
        .unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["id"], "live");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cohort_setup_bounds_pool_checkout_and_rejects_expired_deadline() {
        let pool = group_test_pool();
        let runner = SqliteInDbRunner::new(pool.clone())
            .with_statement_timeout(Duration::from_millis(40))
            .unwrap();
        let tenant = crate::tenant::TenantContext::new(
            crate::tenant::TenantId::new("tenant"),
            crate::tenant::TenantPermissions::full_access(),
        );

        // Hold the pool's only connection so bounded pool.get_timeout must fire
        // instead of blocking for r2d2's default 30 s checkout timeout.
        let held = pool.get().unwrap();

        let started = Instant::now();
        let cohort_err = runner
            .cohort_resource_ids(
                &tenant,
                FhirVersion::R4,
                "Patient",
                CohortSource::FirstK {
                    k: 5,
                    stored_version: None,
                    since: None,
                },
                5,
            )
            .await
            .expect_err("held pool must time out under statement budget");
        assert!(
            matches!(cohort_err, SofError::Timeout(_)),
            "expected Timeout, got {cohort_err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "bounded pool checkout took too long: {:?}",
            started.elapsed()
        );

        let started = Instant::now();
        let group_err = runner
            .load_live_groups(&tenant, None, &["Group/g1".to_string()])
            .await
            .expect_err("held pool must time out load_live_groups under statement budget");
        assert!(
            matches!(group_err, SofError::Timeout(_)),
            "expected Timeout, got {group_err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "bounded group pool checkout took too long: {:?}",
            started.elapsed()
        );

        drop(held);

        // An already-expired deadline must never acquire or start a probe.
        let past = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        let err = acquire_sqlite_conn(&pool, Some(past), "expired-probe")
            .expect_err("expired deadline must fail before checkout");
        assert!(matches!(err, SofError::Timeout(_)), "{err:?}");
    }

    /// C9 / B6: Always-on (works even in R4-only builds) test confirming
    /// `FirstK` applies `stored_version` BEFORE `LIMIT`.
    #[tokio::test]
    async fn first_k_filters_by_stored_version_before_limit() {
        let pool = Pool::builder()
            .max_size(1)
            .build(SqliteConnectionManager::memory())
            .unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE resources (
                    tenant_id TEXT NOT NULL,
                    resource_type TEXT NOT NULL,
                    id TEXT NOT NULL,
                    data BLOB NOT NULL,
                    last_updated TEXT NOT NULL,
                    is_deleted INTEGER NOT NULL,
                    fhir_version TEXT NOT NULL
                )",
            )
            .unwrap();
            // `p-0` is stored under '5.0' and sorts BEFORE '4.0' patients `p-1` and `p-2`.
            for (id, ver) in [("p-0", "5.0"), ("p-1", "4.0"), ("p-2", "4.0")] {
                let doc = json!({"resourceType": "Patient", "id": id});
                conn.execute(
                    "INSERT INTO resources VALUES ('t1', 'Patient', ?1, ?2, '2025-01-01T00:00:00Z', 0, ?3)",
                    rusqlite::params![id, serde_json::to_vec(&doc).unwrap(), ver],
                )
                .unwrap();
            }
        }
        let runner = SqliteInDbRunner::new(pool);
        let tenant = crate::tenant::TenantContext::new(
            crate::tenant::TenantId::new("t1"),
            crate::tenant::TenantPermissions::full_access(),
        );

        let (all, capped_all) = runner
            .cohort_resource_ids(
                &tenant,
                FhirVersion::R4,
                "Patient",
                CohortSource::FirstK {
                    k: 2,
                    stored_version: None,
                    since: None,
                },
                2,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(all, vec!["p-0", "p-1"]);
        assert!(capped_all);

        let (r4_only, capped_r4) = runner
            .cohort_resource_ids(
                &tenant,
                FhirVersion::R4,
                "Patient",
                CohortSource::FirstK {
                    k: 2,
                    stored_version: Some(FhirVersion::R4),
                    since: None,
                },
                2,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r4_only, vec!["p-1", "p-2"]);
        assert!(!capped_r4);
    }
}
