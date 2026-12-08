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
use std::time::{Duration, Instant};

use deadpool_postgres::Pool;
use futures::{FutureExt as _, StreamExt as _};
use helios_fhir::FhirVersion;
use helios_sof::columnar::{COLUMNAR_BATCH_ROWS, ColumnKind, ColumnarBatchBuilder};
use helios_sof::sqlquery::engine::{DeclaredColumn, declared_columns};
use helios_sof::sqlquery::{NativeDialect, QueryResult, SqlQueryError};
use serde_json::{Map, Value};
use tokio_postgres::GenericClient;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, trace};

use helios_sof::arrow::record_batch::RecordBatch;

use crate::core::sof_runner::{
    BatchSender, BatchStream, CohortSource, NativeSqlQuery, PageBound, RowBatchSender, RowBatcher,
    RowStream, SofError, SofRunner, ViewFilters, ViewRow, row_batch_channel, row_stream,
    watch_row_producer,
};
use crate::search::TenantSearchRegistries;
use crate::tenant::TenantContext;

use super::decode::{ColumnDecode, decode_text};
use super::emit::repeat_limit_refusal;

use super::compiler::SqlDialect;
use super::prefilter::{
    PrefilterContext, PrefilterOutcome, TokenPrefilterCandidate, resolve_pg_prefilter,
};
use super::runtime::{RuntimeParam, SqlRunPlan, prepare_sql_export_page, prepare_sql_run_plan};

/// Channel buffer depth for the columnar path (batches, not rows).
const BATCH_CHANNEL_BUFFER: usize = 2;

/// Resources read per page by the export reader.
const EXPORT_PAGE_RESOURCES: usize = 10_000;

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
    /// True when search indexing is offloaded to an external backend (e.g.
    /// `postgres-elasticsearch` composite), disabling cohort peeks.
    search_offloaded: bool,
    /// Per-tenant SearchParameter registries used to verify `search_index`
    /// parameter coverage before applying selective token prefiltering.
    registries: Option<Arc<TenantSearchRegistries>>,
}

impl PgInDbRunner {
    /// Creates a new runner backed by the given connection pool. Uses the
    /// default FHIR version (R4) for compile-time cardinality lookups; call
    /// [`Self::with_fhir_version`] to override.
    pub fn new(pool: Pool) -> Self {
        Self {
            pool,
            fhir_version: FhirVersion::default_enabled(),
            export_page_size: None,
            statement_timeout: None,
            search_offloaded: false,
            registries: None,
        }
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

    /// Marks whether search indexing is offloaded away from PostgreSQL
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
            export_mode: self.export_page_size.is_some(),
            registries: self.registries.clone(),
        }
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
            search_offloaded: self.search_offloaded,
            registries: self.registries.clone(),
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
            search_offloaded: self.search_offloaded,
            registries: self.registries.clone(),
        }))
    }

    fn supports_slices(&self) -> bool {
        self.export_page_size.is_none()
    }

    fn supports_cohort(&self) -> bool {
        !self.search_offloaded && self.export_page_size.is_none()
    }

    async fn load_live_groups(
        &self,
        tenant: &TenantContext,
        stored_version: Option<FhirVersion>,
        group_refs: &[String],
    ) -> Result<Vec<Value>, SofError> {
        load_group_documents(
            &self.pool,
            tenant.tenant_id().as_str(),
            stored_version.map(|v| v.as_mime_param()),
            self.statement_timeout,
            group_refs,
        )
        .await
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
        if self.statement_timeout.is_some_and(|b| b.is_zero()) {
            return Err(SofError::Timeout(
                "postgres cohort_resource_ids time budget expired".to_string(),
            ));
        }

        let tenant_id = tenant.tenant_id().to_string();
        // The LIMIT probe binds as a native `int8` (`probe`), never through
        // `PgParam::Int`: `box_params` binds those as text for JSON
        // comparisons, and PostgreSQL types a `LIMIT $n` parameter as bigint.
        let (sql, params, probe, limit, context): (String, Vec<PgParam>, i64, usize, &'static str) =
            match source {
                CohortSource::FirstK {
                    k,
                    stored_version,
                    since,
                } => {
                    let limit = k.min(cap);
                    let probe = pg_probe_limit_i64(limit);
                    let mut sql = String::from(
                        "SELECT id FROM resources \
                         WHERE tenant_id = $1 \
                           AND resource_type = $2 \
                           AND is_deleted = FALSE",
                    );
                    let mut params = vec![
                        PgParam::Text(tenant_id),
                        PgParam::Text(resource_type.to_string()),
                    ];
                    if let Some(version) = stored_version {
                        params.push(PgParam::Text(version.as_mime_param().to_string()));
                        sql.push_str(&format!(" AND fhir_version = ${}", params.len()));
                    }
                    if let Some(since) = since {
                        params.push(PgParam::Timestamp(since));
                        sql.push_str(&format!(" AND last_updated >= ${}", params.len()));
                    }
                    sql.push_str(&format!(
                        " ORDER BY id COLLATE \"C\" LIMIT ${}",
                        params.len() + 1
                    ));
                    (sql, params, probe, limit, "cohort FirstK")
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
                        let sql = String::from(
                            "SELECT id FROM resources \
                             WHERE tenant_id = $1 \
                               AND resource_type = 'Patient' \
                               AND is_deleted = FALSE \
                               AND id = ANY($2::text[]) \
                             ORDER BY id COLLATE \"C\" \
                             LIMIT $3",
                        );
                        let params = vec![PgParam::Text(tenant_id), PgParam::TextArray(bare)];
                        (
                            sql,
                            params,
                            pg_probe_limit_i64(cap),
                            cap,
                            "cohort PatientIds",
                        )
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
                        let param_names: Vec<String> =
                            comp_params.iter().map(|s| (*s).to_string()).collect();
                        let params = vec![
                            PgParam::Text(tenant_id),
                            PgParam::Text(resource_type.to_string()),
                            PgParam::TextArray(param_names),
                            PgParam::TextArray(refs),
                        ];
                        (
                            pg_cohort_compartment_sql().to_string(),
                            params,
                            pg_probe_limit_i64(cap),
                            cap,
                            "cohort compartment",
                        )
                    }
                }
            };

        query_pg_ids_capped(
            &self.pool,
            self.statement_timeout,
            &sql,
            params,
            probe,
            limit,
            context,
        )
        .await
        .map(Some)
    }

    async fn peek_page_bound(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        after: &str,
        max: usize,
    ) -> Result<PageBound, SofError> {
        if self.export_page_size.is_some() {
            return Err(SofError::Uncompilable {
                reason: "cannot combine a peek slice with export paging".to_string(),
            });
        }
        if self.statement_timeout.is_some_and(|b| b.is_zero()) {
            return Err(SofError::Timeout(
                "postgres peek_page_bound time budget expired".to_string(),
            ));
        }
        let mut client = acquire(&self.pool).await?;
        let tx = begin_read_only_tx(&mut client, self.statement_timeout).await?;
        let max_i64 = i64::try_from(max).unwrap_or(i64::MAX - 1).min(i64::MAX - 1);
        let probe_limit = max_i64 + 1;
        let tenant_id = tenant.tenant_id().as_str();
        let result = async {
            let stmt = tx.prepare(pg_peek_bound_sql()).await.map_err(|e| {
                pg_statement_error("failed to prepare peek bound SQL", &e, pg_error_text(&e))
            })?;
            let row = tx
                .query_one(
                    &stmt,
                    &[&tenant_id, &resource_type, &after, &probe_limit, &max_i64],
                )
                .await
                .map_err(|e| pg_statement_error("peek page bound failed", &e, pg_error_text(&e)))?;
            let count: i64 = row
                .try_get(0)
                .map_err(|e| SofError::Backend(format!("failed to read peek bound count: {e}")))?;
            let through: Option<String> = row
                .try_get(1)
                .map_err(|e| SofError::Backend(format!("failed to read peek bound cursor: {e}")))?;
            let has_more: bool = row.try_get(2).map_err(|e| {
                SofError::Backend(format!("failed to read peek bound has_more: {e}"))
            })?;
            Ok(PageBound {
                count: usize::try_from(count).unwrap_or(0),
                through,
                has_more,
            })
        }
        .await;
        let _ = tx.rollback().await;
        result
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
            self.fhir_version,
            tenant,
            query,
            self.prefilter_context(),
        )
        .await
    }

    async fn run_view(
        &self,
        tenant: &TenantContext,
        view_definition: Value,
        filters: ViewFilters,
    ) -> Result<RowStream, SofError> {
        if self.export_page_size.is_some() && filters.slice.is_some() {
            return Err(SofError::Uncompilable {
                reason: "cannot combine a peek slice with export paging".to_string(),
            });
        }
        let is_slice = filters.slice.is_some();
        let tenant_id = tenant.tenant_id().to_string();
        let group_pool = self.pool.clone();
        let group_tenant = tenant_id.clone();
        let group_version = filters.fhir_version.map(|v| v.as_mime_param());
        let group_budget = self.statement_timeout;
        let load_groups = move |refs: Vec<String>| async move {
            load_group_documents(
                &group_pool,
                &group_tenant,
                group_version,
                group_budget,
                &refs,
            )
            .await
        };
        if let Some(page_size) = self.export_page_size {
            let Some(prepared) = prepare_sql_export_page(
                &view_definition,
                SqlDialect::Postgres,
                self.fhir_version,
                &tenant_id,
                filters,
                load_groups,
            )
            .await?
            else {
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
            let (tx, rx) = row_batch_channel();
            let guard_tx = tx.clone();
            let budget = self.statement_timeout;
            let producer = tokio::spawn(async move {
                stream_pg_pages(
                    pool,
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
            });
            watch_row_producer(self.runner_name(), guard_tx, producer);
            return Ok(row_stream(rx));
        }

        let Some((plan, filters)) = prepare_sql_run_plan(
            &view_definition,
            SqlDialect::Postgres,
            self.fhir_version,
            filters,
            load_groups,
        )
        .await?
        else {
            return Ok(Box::pin(futures::stream::empty()));
        };
        let candidate = (!is_slice)
            .then(|| plan.token_prefilter_candidate())
            .flatten();
        let pool = self.pool.clone();
        let (tx, rx) = row_batch_channel();
        let guard_tx = tx.clone();
        let budget = self.statement_timeout;
        if let Some(candidate) = candidate {
            let prefilter = self.prefilter_context();
            let producer = tokio::spawn(async move {
                stream_pg_rows_prefiltered(
                    pool, budget, plan, tenant_id, filters, prefilter, candidate, tx,
                )
                .await;
            });
            watch_row_producer(self.runner_name(), guard_tx, producer);
            return Ok(row_stream(rx));
        }
        let prepared = plan.finish(&tenant_id, &filters)?;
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
        let producer = tokio::spawn(async move {
            stream_pg_rows(
                pool,
                budget,
                is_slice,
                compiled.sql,
                params,
                compiled.columns,
                compiled.column_decodes,
                prepared.client_limit,
                tx,
            )
            .await;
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
        if self.export_page_size.is_some() && filters.slice.is_some() {
            return Err(SofError::Uncompilable {
                reason: "cannot combine a peek slice with export paging".to_string(),
            });
        }
        let is_slice = filters.slice.is_some();
        let tenant_id = tenant.tenant_id().to_string();
        let group_pool = self.pool.clone();
        let group_tenant = tenant_id.clone();
        let group_version = filters.fhir_version.map(|v| v.as_mime_param());
        let group_budget = self.statement_timeout;
        let Some((plan, filters)) = prepare_sql_run_plan(
            &view_definition,
            SqlDialect::Postgres,
            self.fhir_version,
            filters,
            move |refs| async move {
                load_group_documents(
                    &group_pool,
                    &group_tenant,
                    group_version,
                    group_budget,
                    &refs,
                )
                .await
            },
        )
        .await?
        else {
            return Ok(Some(Box::pin(futures::stream::empty())));
        };
        let mut seen = std::collections::HashSet::new();
        if !plan.columns().iter().all(|c| seen.insert(c.as_str())) {
            return Ok(None);
        }
        let declared = declared_columns(&view_definition);
        let candidate = (self.export_page_size.is_none() && !is_slice)
            .then(|| plan.token_prefilter_candidate())
            .flatten();
        let pool = self.pool.clone();
        let budget = self.statement_timeout;
        let (tx, rx) =
            tokio::sync::mpsc::channel::<Result<RecordBatch, SofError>>(BATCH_CHANNEL_BUFFER);
        let guard_tx = tx.clone();
        if let Some(candidate) = candidate {
            let prefilter = self.prefilter_context();
            let producer = tokio::spawn(async move {
                stream_pg_batches_prefiltered(
                    pool, budget, plan, tenant_id, filters, prefilter, candidate, declared, tx,
                )
                .await;
            });
            watch_row_producer(self.runner_name(), guard_tx, producer);
            return Ok(Some(Box::pin(ReceiverStream::new(rx))));
        }
        let prepared = plan.finish(&tenant_id, &filters)?;
        let compiled = prepared.query;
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
        let producer = tokio::spawn(async move {
            stream_pg_batches(
                pool,
                budget,
                is_slice,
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

/// SQL for [`PgInDbRunner::peek_page_bound`]: walks `idx_resources_reindex_id`
/// in `id COLLATE "C"` order for up to `max + 1` live resources after `after`,
/// returning `(count, through, has_more)` in one row.
fn pg_peek_bound_sql() -> &'static str {
    "SELECT\n  count(*) FILTER (WHERE rn <= $5) AS page_count,\n  max(id COLLATE \"C\") FILTER (WHERE rn <= $5) AS through_id,\n  (count(*) > $5) AS has_more\nFROM (\n  SELECT id, row_number() OVER (ORDER BY id COLLATE \"C\") AS rn\n  FROM (\n    SELECT id FROM resources\n    WHERE tenant_id = $1\n      AND resource_type = $2\n      AND is_deleted = FALSE\n      AND id COLLATE \"C\" > $3\n    ORDER BY id COLLATE \"C\"\n    LIMIT $4\n  ) s\n) p"
}

/// Computes `limit + 1` safely as `i64` for `LIMIT cap + 1` probes.
fn pg_probe_limit_i64(limit: usize) -> i64 {
    i64::try_from(limit)
        .unwrap_or(i64::MAX - 1)
        .min(i64::MAX - 1)
        + 1
}

/// Runs a `LIMIT (limit + 1)` single-column ID query inside a read-only
/// transaction with optional `statement_timeout`, returning
/// `(ids_truncated_to_limit, capped)`. `probe` is the last parameter, bound
/// as `int8` for the statement's `LIMIT`.
async fn query_pg_ids_capped(
    pool: &Pool,
    budget: Option<Duration>,
    sql: &str,
    params: Vec<PgParam>,
    probe: i64,
    limit: usize,
    context: &str,
) -> Result<(Vec<String>, bool), SofError> {
    let mut client = acquire(pool).await?;
    let tx = begin_read_only_tx(&mut client, budget).await?;
    let result = async {
        let stmt = tx.prepare(sql).await.map_err(|e| {
            pg_statement_error(
                &format!("failed to prepare {context} SQL"),
                &e,
                pg_error_text(&e),
            )
        })?;
        let mut boxed = box_params(params);
        boxed.push(Box::new(probe));
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = boxed
            .iter()
            .map(|p| &**p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = tx.query(&stmt, &refs).await.map_err(|e| {
            pg_statement_error(&format!("{context} query failed"), &e, pg_error_text(&e))
        })?;
        let mut ids = Vec::with_capacity(rows.len().min(limit));
        for row in rows.iter().take(limit) {
            ids.push(
                row.try_get::<_, String>(0)
                    .map_err(|e| SofError::Backend(format!("decode {context} id: {e}")))?,
            );
        }
        Ok((ids, rows.len() > limit))
    }
    .await;
    let _ = tx.rollback().await;
    result
}

/// SQL for [`PgInDbRunner::cohort_resource_ids`] on Patient-compartment types:
/// seeks `idx_search_reference_pattern` on
/// `(tenant_id, resource_type, param_name, value_reference)` with
/// `value_reference IS NOT NULL` and sorts distinct `resource_id COLLATE "C"`.
fn pg_cohort_compartment_sql() -> &'static str {
    "SELECT DISTINCT resource_id COLLATE \"C\" \
     FROM search_index \
     WHERE tenant_id = $1 \
       AND resource_type = $2 \
       AND param_name = ANY($3::text[]) \
       AND value_reference IS NOT NULL \
       AND value_reference = ANY($4::text[]) \
     ORDER BY resource_id COLLATE \"C\" \
     LIMIT $5"
}

/// Runs `EXPLAIN (FORMAT JSON)` (or `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)`
/// when `analyze` is `true`) on the production cohort compartment ID query
/// ([`pg_cohort_compartment_sql`]) with its bound parameters.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) async fn explain_cohort_resource_ids(
    pool: &Pool,
    fhir_version: FhirVersion,
    tenant: &TenantContext,
    resource_type: &str,
    patient_ids: &[String],
    cap: usize,
    analyze: bool,
) -> Result<Value, SofError> {
    let params = helios_fhir::compartment_params(fhir_version, "Patient", resource_type);
    if params.is_empty() {
        return Err(SofError::Uncompilable {
            reason: format!("resource type '{resource_type}' is not in the Patient compartment"),
        });
    }
    let param_names: Vec<String> = params.iter().map(|s| (*s).to_string()).collect();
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
    let probe = pg_probe_limit_i64(cap);
    let tenant_id = tenant.tenant_id().as_str();
    let explain_prefix = if analyze {
        "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)"
    } else {
        "EXPLAIN (FORMAT JSON)"
    };
    let explain_sql = format!("{explain_prefix}\n{}", pg_cohort_compartment_sql());
    let mut client = acquire(pool).await?;
    let tx = begin_read_only_tx(&mut client, None).await?;
    let result = async {
        let stmt = tx.prepare(&explain_sql).await.map_err(|e| {
            pg_statement_error(
                "failed to prepare EXPLAIN cohort SQL",
                &e,
                pg_error_text(&e),
            )
        })?;
        let row = tx
            .query_one(
                &stmt,
                &[&tenant_id, &resource_type, &param_names, &refs, &probe],
            )
            .await
            .map_err(|e| pg_statement_error("EXPLAIN cohort SQL failed", &e, pg_error_text(&e)))?;
        row.try_get::<_, Value>(0)
            .map_err(|e| SofError::Backend(format!("decode EXPLAIN JSON: {e}")))
    }
    .await;
    let _ = tx.rollback().await;
    result
}

/// Loads Group documents directly on an already-open client or transaction so
/// native SQL queries running inside a `REPEATABLE READ` snapshot share that
/// snapshot with group resolution.
pub(super) async fn load_group_documents_on_client<C: GenericClient>(
    exec: &C,
    tenant_id: &str,
    stored_version: Option<&'static str>,
    group_refs: &[String],
) -> Result<Vec<Value>, SofError> {
    if group_refs.is_empty() {
        return Ok(Vec::new());
    }
    let version_clause = stored_version
        .map(|v| format!(" AND fhir_version = '{v}'"))
        .unwrap_or_default();
    let sql = format!(
        "SELECT data FROM resources \
         WHERE tenant_id = $1 \
           AND resource_type = 'Group' \
           AND id = $2 \
           AND is_deleted = false{version_clause}",
    );
    query_group_documents(exec, &sql, tenant_id, group_refs).await
}

/// Backend-only tenant-scoped Group document loading. Shared runtime
/// preparation interprets and merges the membership of these documents. A
/// run restricted to one stored FHIR version (#2254) reads only Groups stored
/// under it (`stored_version`, the closed MIME form `"4.0"`, `"5.0"`, …).
pub(super) async fn load_group_documents(
    pool: &Pool,
    tenant_id: &str,
    stored_version: Option<&'static str>,
    budget: Option<Duration>,
    group_refs: &[String],
) -> Result<Vec<Value>, SofError> {
    if group_refs.is_empty() {
        return Ok(Vec::new());
    }
    let mut client = pool
        .get()
        .await
        .map_err(|e| SofError::Storage(format!("failed to get pg connection: {e}")))?;
    match budget {
        Some(budget) => {
            let tx = begin_read_only_tx(&mut client, Some(budget)).await?;
            let result =
                load_group_documents_on_client(&tx, tenant_id, stored_version, group_refs).await;
            let _ = tx.rollback().await;
            result
        }
        None => {
            load_group_documents_on_client(&**client, tenant_id, stored_version, group_refs).await
        }
    }
}

async fn query_group_documents<C: GenericClient>(
    exec: &C,
    sql: &str,
    tenant_id: &str,
    group_refs: &[String],
) -> Result<Vec<Value>, SofError> {
    let stmt = exec
        .prepare(sql)
        .await
        .map_err(|e| pg_statement_error("prepare failed", &e, pg_error_text(&e)))?;

    let mut groups = Vec::with_capacity(group_refs.len());
    for r in group_refs {
        let id = r.strip_prefix("Group/").unwrap_or(r);
        match exec.query_opt(&stmt, &[&tenant_id, &id]).await {
            Ok(Some(row)) => {
                let data: Value = row.get(0);
                groups.push(data);
            }
            Ok(None) => continue,
            Err(e) => {
                return Err(pg_statement_error(
                    &format!("group lookup failed for {r}"),
                    &e,
                    pg_error_text(&e),
                ));
            }
        }
    }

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
    budget: Option<Duration>,
    is_slice: bool,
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
        budget,
        is_slice,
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

/// Opens a `READ ONLY` transaction for a budgeted or sliced view read, setting
/// `statement_timeout` locally to `budget` (at least 1 ms: `0` would lift the
/// limit) when present. The pool's session value is untouched, so it applies
/// again once the transaction ends.
async fn begin_read_only_tx(
    client: &mut tokio_postgres::Client,
    budget: Option<Duration>,
) -> Result<tokio_postgres::Transaction<'_>, SofError> {
    let tx = client
        .build_transaction()
        .read_only(true)
        .start()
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

/// Opens a `REPEATABLE READ READ ONLY` transaction so selective `search_index`
/// completeness checks, candidate probing, and the subsequent view scan share
/// one atomic MVCC snapshot.
async fn begin_repeatable_read_only_tx(
    client: &mut tokio_postgres::Client,
    budget: Option<Duration>,
) -> Result<tokio_postgres::Transaction<'_>, SofError> {
    let tx = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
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

#[allow(clippy::too_many_arguments)]
async fn stream_pg_rows_prefiltered(
    pool: Pool,
    budget: Option<Duration>,
    plan: SqlRunPlan,
    tenant_id: String,
    filters: ViewFilters,
    prefilter: PrefilterContext,
    candidate: TokenPrefilterCandidate,
    tx: RowBatchSender,
) {
    let mut batcher = RowBatcher::new(tx);
    match stream_pg_rows_prefiltered_inner(
        pool,
        budget,
        plan,
        tenant_id,
        filters,
        prefilter,
        candidate,
        &mut batcher,
    )
    .await
    {
        Ok(()) => batcher.finish().await,
        Err(e) => batcher.error(e).await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_pg_rows_prefiltered_inner(
    pool: Pool,
    budget: Option<Duration>,
    plan: SqlRunPlan,
    tenant_id: String,
    filters: ViewFilters,
    prefilter: PrefilterContext,
    candidate: TokenPrefilterCandidate,
    batcher: &mut RowBatcher,
) -> Result<(), SofError> {
    let deadline = budget.map(|b| Instant::now() + b);
    let mut client = acquire(&pool).await?;
    let pg_tx = begin_repeatable_read_only_tx(&mut client, budget).await?;
    let prefilter_ids = match resolve_pg_prefilter(
        &pg_tx,
        &prefilter,
        &tenant_id,
        filters.fhir_version,
        &candidate,
    )
    .await
    {
        Ok(PrefilterOutcome::Applied { ids }) => Some(ids),
        Ok(PrefilterOutcome::Fallback { .. }) => None,
        Err(e) => {
            let _ = pg_tx.rollback().await;
            return Err(pg_statement_error(
                "SOF search_index prefilter failed",
                &e,
                e.to_string(),
            ));
        }
    };
    if let Some(deadline) = deadline {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let _ = pg_tx.rollback().await;
            return Err(SofError::Timeout(
                "ViewDefinition statement exceeded its time budget".to_string(),
            ));
        };
        let rem_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        if let Err(e) = pg_tx
            .batch_execute(&format!("SET LOCAL statement_timeout = {rem_ms}"))
            .await
        {
            let _ = pg_tx.rollback().await;
            return Err(pg_statement_error(
                "failed to refresh statement budget",
                &e,
                e.to_string(),
            ));
        }
    }
    let prepared = match plan.finish_with_prefilter(&tenant_id, &filters, prefilter_ids) {
        Ok(p) => p,
        Err(e) => {
            let _ = pg_tx.rollback().await;
            return Err(e);
        }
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
    let result = fetch_rows(
        &pg_tx,
        &compiled.sql,
        params,
        &compiled.columns,
        &compiled.column_decodes,
        prepared.client_limit,
        batcher,
    )
    .await;
    let _ = pg_tx.rollback().await;
    result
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
    budget: Option<Duration>,
    is_slice: bool,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    limit: Option<usize>,
    batcher: &mut RowBatcher,
) -> Result<(), SofError> {
    let mut client = acquire(&pool).await?;
    if budget.is_some() || is_slice {
        let tx = begin_read_only_tx(&mut client, budget).await?;
        let result = fetch_rows(&tx, &sql, params, &columns, &decodes, limit, batcher).await;
        let _ = tx.rollback().await;
        result
    } else {
        fetch_rows(&**client, &sql, params, &columns, &decodes, limit, batcher).await
    }
}

async fn fetch_rows<C: GenericClient>(
    exec: &C,
    sql: &str,
    params: Vec<PgParam>,
    columns: &[String],
    decodes: &[ColumnDecode],
    limit: Option<usize>,
    batcher: &mut RowBatcher,
) -> Result<(), SofError> {
    if std::env::var("PG_SOF_DEBUG_ALL").is_ok() {
        eprintln!("[PG_SOF_DEBUG_ALL] preparing\n--- SQL ---\n{sql}\n---");
    }
    let stmt = exec.prepare(sql).await.map_err(|e| {
        if std::env::var("PG_SOF_DEBUG").is_ok() {
            eprintln!("[PG_SOF_DEBUG] prepare failed: {e}\n--- SQL ---\n{sql}\n---");
        }
        pg_statement_error("failed to prepare SQL", &e, e.to_string())
    })?;

    // Build boxed params for query_raw; these are 'static + Send
    let boxed = box_params(params);

    // query_raw needs a slice of &dyn ToSql + Sync. Build references that borrow
    // from `boxed` — both live in this async block's stack frame, so no lifetime
    // issue (the future holds them until the stream is exhausted).
    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = boxed
        .iter()
        .map(|b| b.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();

    let raw = exec
        .query_raw(&stmt, param_refs.iter().copied())
        .await
        .map_err(|e| {
            if std::env::var("PG_SOF_DEBUG").is_ok() {
                eprintln!("[PG_SOF_DEBUG] query failed: {e}\n--- SQL ---\n{sql}\n---");
            }
            pg_statement_error("query execution failed", &e, e.to_string())
        })?;

    // params no longer needed after query_raw returns (data sent to DB)
    drop(param_refs);
    drop(boxed);

    futures::pin_mut!(raw);

    let mut count = 0usize;
    loop {
        // Deliver the pending rows before waiting on the database, so a
        // slow or selective query still shows its first rows promptly.
        let next = match raw.next().now_or_never() {
            Some(next) => next,
            None => {
                if !batcher.try_flush() {
                    break; // receiver dropped
                }
                raw.next().await
            }
        };
        let Some(row_result) = next else { break };
        match row_result {
            Ok(pg_row) => {
                if let Some(cap) = limit {
                    if count >= cap {
                        break;
                    }
                }
                count += 1;
                match row_to_json(&pg_row, columns, decodes) {
                    Ok(row) => {
                        if !batcher.push(row).await {
                            break; // receiver dropped
                        }
                    }
                    Err(e) => {
                        batcher.error(e).await;
                        break;
                    }
                }
            }
            Err(e) => {
                if std::env::var("PG_SOF_DEBUG").is_ok() {
                    eprintln!("[PG_SOF_DEBUG] row error: {e}\n--- SQL ---\n{sql}\n---");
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
    Ok(())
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
    budget: Option<Duration>,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    limit: Option<usize>,
    page_size: usize,
    batcher: &mut RowBatcher,
) -> Result<(), SofError> {
    let mut client = acquire(&pool).await?;
    match budget {
        Some(budget) => {
            let tx = begin_read_only_tx(&mut client, Some(budget)).await?;
            let result = fetch_pages(
                &tx, sql, params, columns, decodes, limit, page_size, batcher,
            )
            .await;
            let _ = tx.rollback().await;
            result
        }
        None => {
            fetch_pages(
                &**client, sql, params, columns, decodes, limit, page_size, batcher,
            )
            .await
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
) -> Result<(), SofError> {
    // `$1`/`$2` are tenant and resource type; the range slots are the last two.
    let (Some(PgParam::Text(tenant)), Some(PgParam::Text(resource_type))) =
        (params.first().cloned(), params.get(1).cloned())
    else {
        return Err(SofError::Backend(
            "export page has no tenant binding".into(),
        ));
    };
    let range = params
        .len()
        .checked_sub(2)
        .filter(|i| *i >= 2)
        .ok_or_else(|| SofError::Backend("export page has no id range binding".into()))?;
    if limit == Some(0) {
        return Ok(());
    }

    let bound_stmt = exec
        .prepare(export_bound_sql())
        .await
        .map_err(|e| pg_statement_error("failed to prepare SQL", &e, pg_error_text(&e)))?;
    let page_stmt = exec
        .prepare(&sql)
        .await
        .map_err(|e| pg_statement_error("failed to prepare SQL", &e, pg_error_text(&e)))?;
    let page_limit = i64::try_from(page_size).unwrap_or(i64::MAX);

    let mut after = String::new();
    let mut count = 0usize;
    let mut pages = 0usize;
    loop {
        if batcher.is_closed() {
            return Ok(());
        }
        let bound_params: [&(dyn tokio_postgres::types::ToSql + Sync); 4] =
            [&tenant, &resource_type, &after, &page_limit];
        let bound = tokio::select! {
            r = exec.query_opt(&bound_stmt, &bound_params) => r,
            _ = batcher.closed() => return Ok(()),
        }
        .map_err(|e| pg_statement_error("page bound error", &e, pg_error_text(&e)))?;
        let Some(bound) = bound else { break };
        let through: String = bound
            .try_get(0)
            .map_err(|e| SofError::Backend(format!("failed to read page bound: {e}")))?;

        params[range] = PgParam::Text(after);
        params[range + 1] = PgParam::Text(through.clone());
        let boxed = box_params(params.clone());
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = boxed
            .iter()
            .map(|b| b.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = tokio::select! {
            r = exec.query(&page_stmt, &param_refs) => r,
            _ = batcher.closed() => return Ok(()),
        }
        .map_err(|e| {
            if std::env::var("PG_SOF_DEBUG").is_ok() {
                eprintln!("[PG_SOF_DEBUG] page error: {e}\n--- SQL ---\n{sql}\n---");
            }
            pg_statement_error("row error", &e, pg_row_error_text(&e, &columns, &decodes))
        })?;
        drop(param_refs);
        drop(boxed);

        pages += 1;
        for pg_row in &rows {
            if limit.is_some_and(|cap| count >= cap) {
                return Ok(());
            }
            count += 1;
            let row = row_to_json(pg_row, &columns, &decodes)?;
            if !batcher.push(row).await {
                return Ok(()); // receiver dropped
            }
        }
        // The next page starts a new statement; do not hold these rows for it.
        if !batcher.flush().await {
            return Ok(());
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
    Ok(())
}

// ============================================================================
// Columnar fetch loop
// ============================================================================

#[allow(clippy::too_many_arguments)]
async fn stream_pg_batches_prefiltered(
    pool: Pool,
    budget: Option<Duration>,
    plan: SqlRunPlan,
    tenant_id: String,
    filters: ViewFilters,
    prefilter: PrefilterContext,
    candidate: TokenPrefilterCandidate,
    declared: Vec<DeclaredColumn>,
    tx: BatchSender,
) {
    if let Err(e) = stream_pg_batches_prefiltered_inner(
        pool, budget, plan, tenant_id, filters, prefilter, candidate, &declared, &tx,
    )
    .await
    {
        let _ = tx.send(Err(e)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_pg_batches_prefiltered_inner(
    pool: Pool,
    budget: Option<Duration>,
    plan: SqlRunPlan,
    tenant_id: String,
    filters: ViewFilters,
    prefilter: PrefilterContext,
    candidate: TokenPrefilterCandidate,
    declared: &[DeclaredColumn],
    tx: &BatchSender,
) -> Result<(), SofError> {
    let deadline = budget.map(|b| Instant::now() + b);
    let mut client = acquire(&pool).await?;
    let pg_tx = begin_repeatable_read_only_tx(&mut client, budget).await?;
    let prefilter_ids = match resolve_pg_prefilter(
        &pg_tx,
        &prefilter,
        &tenant_id,
        filters.fhir_version,
        &candidate,
    )
    .await
    {
        Ok(PrefilterOutcome::Applied { ids }) => Some(ids),
        Ok(PrefilterOutcome::Fallback { .. }) => None,
        Err(e) => {
            let _ = pg_tx.rollback().await;
            return Err(pg_statement_error(
                "SOF search_index prefilter failed",
                &e,
                e.to_string(),
            ));
        }
    };
    if let Some(deadline) = deadline {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let _ = pg_tx.rollback().await;
            return Err(SofError::Timeout(
                "ViewDefinition statement exceeded its time budget".to_string(),
            ));
        };
        let rem_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        if let Err(e) = pg_tx
            .batch_execute(&format!("SET LOCAL statement_timeout = {rem_ms}"))
            .await
        {
            let _ = pg_tx.rollback().await;
            return Err(pg_statement_error(
                "failed to refresh statement budget",
                &e,
                e.to_string(),
            ));
        }
    }
    let prepared = match plan.finish_with_prefilter(&tenant_id, &filters, prefilter_ids) {
        Ok(p) => p,
        Err(e) => {
            let _ = pg_tx.rollback().await;
            return Err(e);
        }
    };
    let compiled = prepared.query;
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
    let result = fetch_batches(
        &pg_tx,
        compiled.sql,
        params,
        compiled.columns,
        compiled.column_decodes,
        declared,
        prepared.client_limit,
        tx,
    )
    .await;
    let _ = pg_tx.rollback().await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn stream_pg_batches(
    pool: Pool,
    budget: Option<Duration>,
    is_slice: bool,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    declared: Vec<DeclaredColumn>,
    limit: Option<usize>,
    tx: BatchSender,
) {
    if let Err(e) = stream_pg_batches_inner(
        pool, budget, is_slice, sql, params, columns, decodes, &declared, limit, &tx,
    )
    .await
    {
        let _ = tx.send(Err(e)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_pg_batches_inner(
    pool: Pool,
    budget: Option<Duration>,
    is_slice: bool,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    declared: &[DeclaredColumn],
    limit: Option<usize>,
    tx: &BatchSender,
) -> Result<(), SofError> {
    let mut client = acquire(&pool).await?;
    if budget.is_some() || is_slice {
        let pg_tx = begin_read_only_tx(&mut client, budget).await?;
        let result =
            fetch_batches(&pg_tx, sql, params, columns, decodes, declared, limit, tx).await;
        let _ = pg_tx.rollback().await;
        result
    } else {
        fetch_batches(
            &**client, sql, params, columns, decodes, declared, limit, tx,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_batches<C: GenericClient>(
    exec: &C,
    sql: String,
    params: Vec<PgParam>,
    columns: Vec<String>,
    decodes: Vec<ColumnDecode>,
    declared: &[DeclaredColumn],
    limit: Option<usize>,
    tx: &BatchSender,
) -> Result<(), SofError> {
    let stmt = exec
        .prepare(&sql)
        .await
        .map_err(|e| pg_statement_error("failed to prepare SQL", &e, e.to_string()))?;
    let boxed = box_params(params);
    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = boxed
        .iter()
        .map(|b| b.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let raw = exec
        .query_raw(&stmt, param_refs.iter().copied())
        .await
        .map_err(|e| pg_statement_error("query execution failed", &e, e.to_string()))?;
    drop(param_refs);
    drop(boxed);
    futures::pin_mut!(raw);

    let kinds = (0..columns.len())
        .map(|i| decodes.get(i).copied().unwrap_or_default().column_kind())
        .collect();
    let mut builder = ColumnarBatchBuilder::new(columns.clone(), kinds, COLUMNAR_BATCH_ROWS)
        .map_err(|e| SofError::Backend(format!("columnar builder: {e}")))?;
    builder
        .pin_declared_types(declared)
        .map_err(|e| SofError::Backend(format!("columnar builder: {e}")))?;

    let mut count = 0usize;
    // False once the stream ended on an error or a closed receiver: the
    // partial batch is then dropped instead of flushed.
    let mut completed = true;
    while let Some(row_result) = raw.next().await {
        let pg_row = match row_result {
            Ok(r) => r,
            Err(e) => {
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
        if let Some(cap) = limit {
            if count >= cap {
                break;
            }
        }
        count += 1;
        if let Err(e) = append_pg_row(&mut builder, &pg_row, &columns, &decodes) {
            let _ = tx.send(Err(e)).await;
            completed = false;
            break;
        }
        if builder.end_row() {
            match builder.flush() {
                Ok(Some(batch)) => {
                    if tx.send(Ok(batch)).await.is_err() {
                        completed = false;
                        break; // receiver dropped
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = tx
                        .send(Err(SofError::Backend(format!("columnar flush: {e}"))))
                        .await;
                    completed = false;
                    break;
                }
            }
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
    Ok(())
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
        assert!(plain.contains("ORDER BY r.last_updated, r.id COLLATE \"C\""));
        assert!(!plain.contains(".id COLLATE \"C\" >"));

        let paged =
            SqlRunPlan::compile(&view, SqlDialect::Postgres, FhirVersion::default_enabled())
                .unwrap()
                .finish_paged("tenant", &ViewFilters::default())
                .unwrap();
        assert!(paged.query.sql.contains("r.id COLLATE \"C\" > $3"));
        assert!(paged.query.sql.contains("r.id COLLATE \"C\" <= $4"));
        assert!(paged.query.sql.ends_with("ORDER BY r.id COLLATE \"C\""));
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
        assert!(unlimited.contains("r.last_updated >= $4"), "{unlimited}");
        assert!(unlimited.contains("r.id = ANY($5::text[])"), "{unlimited}");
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
                assert!(sql.contains("r.id = ANY($3::text[])"), "{sql}");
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

    #[test]
    fn test_pg_peek_bound_sql_uses_reindex_id_index_and_probes_max_plus_one() {
        let sql = pg_peek_bound_sql();
        for needle in [
            "tenant_id = $1",
            "resource_type = $2",
            "is_deleted = FALSE",
            "id COLLATE \"C\" > $3",
            "ORDER BY id COLLATE \"C\"\n    LIMIT $4",
            "rn <= $5",
            "count(*) > $5",
        ] {
            assert!(sql.contains(needle), "missing {needle:?} in {sql}");
        }
        assert!(!sql.contains("last_updated"));
    }

    #[tokio::test]
    async fn test_pg_export_runner_disables_and_rejects_slices() {
        use crate::core::sof_runner::ViewSlice;
        use crate::tenant::{TenantId, TenantPermissions};

        let mut config = deadpool_postgres::Config::new();
        config.dbname = Some("unused".into());
        let pool = config.create_pool(None, tokio_postgres::NoTls).unwrap();

        let plain = PgInDbRunner::new(pool.clone());
        assert!(plain.supports_slices());

        let export = PgInDbRunner::new(pool).with_export_page_size(100);
        assert!(!export.supports_slices());

        let tenant = TenantContext::new(TenantId::new("t"), TenantPermissions::full_access());
        let bound_err = export
            .peek_page_bound(&tenant, "Patient", "", 10)
            .await
            .expect_err("export-paged PG runner must reject peek_page_bound");
        assert!(matches!(bound_err, SofError::Uncompilable { .. }));

        let filters = ViewFilters {
            slice: Some(ViewSlice::Range {
                after: String::new(),
                through: "z".to_string(),
            }),
            ..Default::default()
        };
        let run_err = match export.run_view(&tenant, flat_view(), filters).await {
            Err(e) => e,
            Ok(_) => panic!("export-paged PG runner must reject slice filters"),
        };
        assert!(matches!(run_err, SofError::Uncompilable { .. }));
    }
}
