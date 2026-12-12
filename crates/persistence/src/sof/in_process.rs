//! Generic in-process SQL-on-FHIR runner.
//!
//! Unlike the SQLite and PostgreSQL runners — which compile a ViewDefinition to
//! native SQL and execute it inside the database — this runner streams the
//! resources of the view's target type out of a backend and evaluates the
//! ViewDefinition with the in-process `helios-sof` FHIRPath engine. It exists
//! for backends that have no query engine to push the computation into (S3
//! object storage, and S3-primary composites such as `s3-elasticsearch`).
//!
//! The heavy lifting is delegated to [`helios_sof::PreparedViewDefinition`],
//! the same engine that serves inline `resource:` runs and the `sof-cli`/`sof-server`
//! tools, so this runner introduces no new SQL-on-FHIR semantics. Resource
//! access is abstracted behind [`ResourceScan`] so the runner is
//! backend-agnostic.
//!
//! The chunk-processing loop runs in a `spawn_blocking` thread whose
//! `JoinHandle` is watched by [`watch_row_producer`](crate::core::sof_runner::watch_row_producer)
//! so a panic reaches the consumer as an `Err` item instead of a silent end
//! of stream.
//!
//! The engine runs under [`helios_sof::RunLimits`] (#3776). Dropping the row
//! stream cancels them, so a run whose request timed out or whose client went
//! away stops inside the chunk it is evaluating, not only between chunks. The
//! limits also bound the row combinations one resource may expand to.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use helios_fhir::FhirVersion;
use helios_sof::{
    CompartmentFilter, MAX_ROW_COMBINATIONS_PER_RESOURCE, PreparedViewDefinition, ResourceChunk,
    RunLimits, compartment_reference_ids, parse_view_definition_for_version, with_run_limits,
};
use serde_json::{Map, Value};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::debug;

use crate::core::sof_runner::{
    PageBound, ROW_BATCH_SIZE, ResolveGrant, RowStream, SofError, SofRunner, ViewFilters, ViewRow,
    ViewSlice, row_batch_channel, row_stream, watch_row_producer,
};
use crate::sof::reference_resolver::{StorageReferenceResolver, collect_missing_references_under};
use crate::tenant::TenantContext;

/// Number of resources handed to the engine per [`PreparedViewDefinition::process_chunk`]
/// call. Bounds peak memory when scanning large resource types.
const CHUNK_SIZE: usize = 1024;

/// Most resources [`JobScanCache`] keeps per resource type. A type larger than
/// this is streamed on every scan, so a job's memory stays bounded.
const JOB_SCAN_CACHE_MAX_RESOURCES: usize = 20_000;

/// Distinct references a storage-backed resolver may read for one scanned
/// batch of [`CHUNK_SIZE`] resources (#1858). A batch of Observations already
/// carries ~1,850 (subject and encounter), so the resolver's general
/// [`DEFAULT_MAX_FANOUT`](crate::sof::reference_resolver::StorageBackedResolver::DEFAULT_MAX_FANOUT)
/// of 1,000 silently left almost half of every batch unresolved.
pub const BATCH_REFERENCE_FANOUT: usize = 8 * CHUNK_SIZE;

/// Whether a ViewDefinition calls FHIRPath `resolve()` anywhere — a column,
/// a `forEach`, a `where` or a constant. Only such a view needs the scan to
/// pre-resolve the references in each batch; for every other view that is
/// one storage read per reference for nothing (#1858).
fn view_uses_resolve(view: &Value) -> bool {
    match view {
        Value::String(s) => s.contains("resolve("),
        Value::Array(items) => items.iter().any(view_uses_resolve),
        Value::Object(map) => map.values().any(view_uses_resolve),
        _ => false,
    }
}

/// Number of resource batches that can be queued between the async scan task
/// and the spawn_blocking engine task before the scan task applies backpressure.
///
/// The engine holds one batch back beyond this to compute `is_last`, so peak
/// residency is `(RESOURCE_CHANNEL_BUFFER + 1) * CHUNK_SIZE` resources plus the
/// batch the scan task is still filling. Together with [`CHUNK_SIZE`] this pair
/// sets the floor on the run's memory: measured on a 100k-Observation corpus,
/// 3/1024 peaks around 350 MiB and 1/256 around 175 MiB, for ~5% throughput.
const RESOURCE_CHANNEL_BUFFER: usize = 3;

/// A pinned, heap-allocated, `Send + 'static` stream of raw FHIR resource JSON.
///
/// Returned by [`ResourceScan::scan_resources`]; consumed by [`InProcessSofRunner`].
pub type ResourceStream = BoxStream<'static, Result<Value, SofError>>;

/// Streams the live resources of a single resource type for a tenant.
///
/// Implemented by backends that lack an in-DB SOF runner so they can reuse
/// [`InProcessSofRunner`]. Implementations must yield the raw FHIR resource
/// JSON (the `content()` of each stored resource, with server-populated
/// `meta.versionId`/`meta.lastUpdated`), excluding soft-deleted ones.
///
/// Resources are yielded one at a time; the runner accumulates them into
/// [`CHUNK_SIZE`]-sized batches internally.
#[async_trait]
pub trait ResourceScan: Send + Sync {
    /// Yields every live resource of `resource_type` visible to `tenant` as
    /// raw FHIR JSON, one at a time.
    async fn scan_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> Result<ResourceStream, SofError>;

    /// Reads the named resources of `resource_type` by id, as raw FHIR JSON
    /// in the same shape [`scan_resources`](Self::scan_resources) yields.
    ///
    /// Ids that name no live resource (absent or soft-deleted) are omitted
    /// rather than erroring, so the result holds at most `ids.len()` items in
    /// unspecified order. Implementations MUST fetch by id — the point of this
    /// method is to let the runner build a compartment filter without scanning
    /// the Patient/Group collections (#1453), so a scan-and-search fallback
    /// would defeat it.
    async fn read_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<Value>, SofError>;

    /// [`scan_resources`](Self::scan_resources) restricted to resources stored
    /// under `version` (#2254); `None` is the version-blind scan itself.
    ///
    /// The yielded JSON carries no stored version, so only the implementation
    /// can apply the restriction. The default serves `None` and refuses a
    /// version rather than silently returning resources of every version;
    /// a backend that records each resource's version overrides it.
    async fn scan_resources_of_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        version: Option<FhirVersion>,
    ) -> Result<ResourceStream, SofError> {
        match version {
            None => self.scan_resources(tenant, resource_type).await,
            Some(version) => Err(version_filter_unsupported(version)),
        }
    }

    /// [`read_resources`](Self::read_resources) restricted to resources stored
    /// under `version` (#2254): an id stored under another version is omitted
    /// like an absent one. `None` is the version-blind read itself; the
    /// default refuses a version, as
    /// [`scan_resources_of_version`](Self::scan_resources_of_version) does.
    async fn read_resources_of_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
        version: Option<FhirVersion>,
    ) -> Result<Vec<Value>, SofError> {
        match version {
            None => self.read_resources(tenant, resource_type, ids).await,
            Some(version) => Err(version_filter_unsupported(version)),
        }
    }

    /// Like [`read_resources_of_version`](Self::read_resources_of_version),
    /// carrying an optional time budget so backends with server-side timeouts
    /// (such as MongoDB `maxTimeMS`) bound supporting Patient/Group lookups.
    async fn read_resources_of_version_budgeted(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
        version: Option<FhirVersion>,
        _budget: Option<Duration>,
    ) -> Result<Vec<Value>, SofError> {
        self.read_resources_of_version(tenant, resource_type, ids, version)
            .await
    }

    /// Whether this scan supports bounded slice peeks via
    /// [`page_bound`](Self::page_bound) and [`scan_range`](Self::scan_range).
    ///
    /// Defaults to `false`. Implementations without a genuine bounded range
    /// scan MUST leave this `false` so callers never fall back to a silent
    /// full read.
    fn supports_slices(&self) -> bool {
        false
    }

    /// Returns the next page of up to `max` live resources of `resource_type`
    /// after cursor `after` (`""` starts from the beginning), in the backend's
    /// slice order, honouring `budget` when set.
    async fn page_bound(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
        _after: &str,
        _max: usize,
        _budget: Option<Duration>,
    ) -> Result<PageBound, SofError> {
        Err(SofError::Uncompilable {
            reason: "this resource scan does not support slice peeks".to_string(),
        })
    }

    /// Streams live resources of `resource_type` whose slice cursor lies in
    /// `(after, through]` in the backend's slice order, restricted to `version`
    /// when `Some` and honouring `budget` when set.
    async fn scan_range(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
        _version: Option<FhirVersion>,
        _after: &str,
        _through: &str,
        _budget: Option<Duration>,
    ) -> Result<ResourceStream, SofError> {
        Err(SofError::Uncompilable {
            reason: "this resource scan does not support slice peeks".to_string(),
        })
    }
}

/// The refusal of a [`ResourceScan`] that cannot restrict a read to one
/// stored FHIR version.
fn version_filter_unsupported(version: FhirVersion) -> SofError {
    SofError::Uncompilable {
        reason: format!(
            "this runner cannot restrict a run to resources stored as FHIR {}",
            version.as_mime_param()
        ),
    }
}

/// In-process SQL-on-FHIR runner backed by an arbitrary [`ResourceScan`].
pub struct InProcessSofRunner {
    scan: Arc<dyn ResourceScan>,
    fhir_version: FhirVersion,
    runner_name: &'static str,
    /// Optional storage-backed `resolve()` prefetch. When set, relative
    /// references in each scanned batch are dereferenced from storage
    /// (tenant-scoped) and folded into the FHIRPath resolution pool for that
    /// batch. When `None`, `resolve()` falls back to in-scope resolution only.
    resolver: Option<Arc<dyn StorageReferenceResolver>>,
    /// Optional per-run time budget installed by [`SofRunner::with_statement_timeout`].
    statement_timeout: Option<Duration>,
    /// Row combinations the engine may build for one resource (#3776).
    max_row_combinations: usize,
}

impl InProcessSofRunner {
    /// Creates a runner that scans resources via `scan` and evaluates views
    /// against `fhir_version`. `runner_name` is surfaced in logs/diagnostics
    /// (e.g. `"s3-in-process"`). No storage-backed `resolve()` is configured;
    /// use [`with_reference_resolver`](Self::with_reference_resolver) to enable it.
    pub fn new(
        scan: Arc<dyn ResourceScan>,
        fhir_version: FhirVersion,
        runner_name: &'static str,
    ) -> Self {
        Self {
            scan,
            fhir_version,
            runner_name,
            resolver: None,
            statement_timeout: None,
            max_row_combinations: MAX_ROW_COMBINATIONS_PER_RESOURCE,
        }
    }

    #[cfg(test)]
    fn with_max_row_combinations(mut self, max_row_combinations: usize) -> Self {
        self.max_row_combinations = max_row_combinations;
        self
    }

    /// Enables storage-backed `resolve()`: relative `Type/id` references in the
    /// resources under evaluation are dereferenced from storage via `resolver`
    /// (tenant-scoped, version-matched) and made available to FHIRPath
    /// `resolve()`. See [`crate::sof::reference_resolver`].
    pub fn with_reference_resolver(mut self, resolver: Arc<dyn StorageReferenceResolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }
}

/// A [`ResourceScan`] that remembers each type's resources for the life of one
/// export job (see [`SofRunner::for_export_job`]).
///
/// The first scan of a type streams through to the inner scan and keeps what
/// it saw; only a scan that read the type to its end and stayed under
/// [`JOB_SCAN_CACHE_MAX_RESOURCES`] is kept, so one that was dropped part way
/// (cancelled, or capped by a row limit) or failed leaves nothing behind. Later
/// scans of the type replay the kept resources instead of reading storage.
struct JobScanCache {
    inner: Arc<dyn ResourceScan>,
    kept: KeptScans,
}

/// Resources kept per `(tenant id, resource type, stored-version filter)`.
type KeptScans = Arc<
    parking_lot::Mutex<
        std::collections::HashMap<(String, String, Option<FhirVersion>), Arc<Vec<Value>>>,
    >,
>;

#[async_trait]
impl ResourceScan for JobScanCache {
    async fn scan_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> Result<ResourceStream, SofError> {
        self.scan_resources_of_version(tenant, resource_type, None)
            .await
    }

    async fn read_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<Value>, SofError> {
        self.inner.read_resources(tenant, resource_type, ids).await
    }

    async fn scan_resources_of_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        version: Option<FhirVersion>,
    ) -> Result<ResourceStream, SofError> {
        // The version filter is part of the key: a version-blind scan of a
        // type and a filtered one hold different resources.
        let key = (
            tenant.tenant_id().as_str().to_string(),
            resource_type.to_string(),
            version,
        );
        let hit = self.kept.lock().get(&key).cloned();
        if let Some(resources) = hit {
            return Ok(
                futures::stream::unfold((resources, 0usize), |(all, at)| async move {
                    let next = all.get(at).cloned()?;
                    Some((Ok(next), (all, at + 1)))
                })
                .boxed(),
            );
        }

        let inner = self
            .inner
            .scan_resources_of_version(tenant, resource_type, version)
            .await?;
        let kept = Arc::clone(&self.kept);
        Ok(futures::stream::unfold(
            (inner, Some(Vec::<Value>::new()), kept, key),
            |(mut inner, mut buffer, kept, key)| async move {
                match inner.next().await {
                    Some(Ok(resource)) => {
                        if let Some(held) = buffer.as_mut() {
                            if held.len() < JOB_SCAN_CACHE_MAX_RESOURCES {
                                held.push(resource.clone());
                            } else {
                                buffer = None;
                            }
                        }
                        Some((Ok(resource), (inner, buffer, kept, key)))
                    }
                    Some(Err(e)) => Some((Err(e), (inner, None, kept, key))),
                    None => {
                        if let Some(held) = buffer {
                            kept.lock().insert(key, Arc::new(held));
                        }
                        None
                    }
                }
            },
        )
        .boxed())
    }

    async fn read_resources_of_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
        version: Option<FhirVersion>,
    ) -> Result<Vec<Value>, SofError> {
        self.inner
            .read_resources_of_version(tenant, resource_type, ids, version)
            .await
    }

    async fn read_resources_of_version_budgeted(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
        version: Option<FhirVersion>,
        budget: Option<Duration>,
    ) -> Result<Vec<Value>, SofError> {
        self.inner
            .read_resources_of_version_budgeted(tenant, resource_type, ids, version, budget)
            .await
    }

    fn supports_slices(&self) -> bool {
        false
    }

    async fn page_bound(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
        _after: &str,
        _max: usize,
        _budget: Option<Duration>,
    ) -> Result<PageBound, SofError> {
        Err(SofError::Uncompilable {
            reason: "export job scan cache does not support slice peeks".to_string(),
        })
    }

    async fn scan_range(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
        _version: Option<FhirVersion>,
        _after: &str,
        _through: &str,
        _budget: Option<Duration>,
    ) -> Result<ResourceStream, SofError> {
        Err(SofError::Uncompilable {
            reason: "export job scan cache does not support slice peeks".to_string(),
        })
    }
}

/// Maps a `helios_sof` engine error onto the persistence-layer [`SofError`].
///
/// Structural/validation problems and the spec's absent-target case become
/// `InvalidViewDefinition` (surfaced as a 4xx); cancellation caused by an
/// expired [`RunLimits`] deadline becomes [`SofError::Timeout`]; everything
/// else is a runtime backend error.
fn map_engine_error(e: helios_sof::SofError) -> SofError {
    map_engine_error_with_limits(e, None, "in-process")
}

fn map_engine_error_with_limits(
    e: helios_sof::SofError,
    limits: Option<&RunLimits>,
    runner_name: &str,
) -> SofError {
    use helios_sof::SofError as E;
    match e {
        E::InvalidViewDefinition(m) => SofError::InvalidViewDefinition(m),
        E::ReferencedResourceNotFound(m) => SofError::InvalidViewDefinition(m),
        // A path the view's author wrote that FHIRPath rejects is a problem with
        // the ViewDefinition, not a backend failure.
        E::FhirPathError(m) => SofError::InvalidViewDefinition(m),
        E::Cancelled => {
            if limits.is_some_and(RunLimits::is_timed_out) {
                SofError::Timeout(format!("{runner_name} view run timed out"))
            } else {
                SofError::Cancelled
            }
        }
        other => SofError::Backend(other.to_string()),
    }
}

/// Computes the remaining time until `deadline`, or returns [`SofError::Timeout`]
/// if the deadline has already elapsed.
fn remaining_budget(
    deadline: Option<Instant>,
    runner_name: &str,
) -> Result<Option<Duration>, SofError> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    match deadline.checked_duration_since(Instant::now()) {
        Some(rem) if !rem.is_zero() => Ok(Some(rem)),
        _ => Err(SofError::Timeout(format!(
            "{runner_name} view run timed out"
        ))),
    }
}

/// Awaits either `limits.is_cancelled()` (already true) or the next signal on
/// `notify`, registering the waiter before checking the flag so no wakeup can
/// be lost between the check and the await.
async fn wait_cancelled(limits: &RunLimits, notify: &Notify) {
    let mut notified = std::pin::pin!(notify.notified());
    notified.as_mut().enable();
    if limits.is_cancelled() {
        return;
    }
    notified.await;
}

/// Drop guard attached to the returned [`RowStream`]: dropping the stream
/// cancels [`RunLimits`], wakes the scan task so in-flight storage reads stop
/// immediately, and aborts the deadline timer task if one is running.
struct RunCancelGuard {
    limits: Arc<RunLimits>,
    notify: Arc<Notify>,
    timer: Option<JoinHandle<()>>,
}

impl Drop for RunCancelGuard {
    fn drop(&mut self) {
        self.limits.cancel();
        self.notify.notify_waiters();
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
    }
}

struct GuardedRowStream {
    inner: RowStream,
    _guard: RunCancelGuard,
}

impl futures::Stream for GuardedRowStream {
    type Item = Result<ViewRow, SofError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// Zips one engine row (`columns` × `values`) into a flat JSON object, the
/// same shape the SQL runners emit. Missing/`None` values become JSON `null`.
fn row_to_view_row(columns: &[String], values: &[Option<Value>]) -> ViewRow {
    let mut obj = Map::with_capacity(columns.len());
    for (i, column) in columns.iter().enumerate() {
        let value = values.get(i).and_then(|v| v.as_ref()).cloned();
        obj.insert(column.clone(), value.unwrap_or(Value::Null));
    }
    Value::Object(obj)
}

/// Pre-resolves references found in `resources` against `resolver` (if any),
/// including absolute references under `local_base_url`.
///
/// Called from the async scan task once per batch, before sending to the
/// blocking engine task. When `resolver` is `None` this is a no-op.
///
/// With a `grant`, only references to a resource type it permits reach the
/// resolver. The others are dropped before any read and before the resolver's
/// fan-out cap is applied, so they stay unresolved as a reference to a
/// missing resource does.
async fn resolve_batch_external(
    resolver: &Option<Arc<dyn StorageReferenceResolver>>,
    grant: Option<&ResolveGrant>,
    tenant: &TenantContext,
    fhir_version: FhirVersion,
    local_base_url: Option<&str>,
    resources: &[Value],
) -> Result<Vec<Value>, SofError> {
    let Some(r) = resolver else {
        return Ok(Vec::new());
    };
    let mut refs = collect_missing_references_under(resources, local_base_url);
    if let Some(grant) = grant {
        refs.retain(|(resource_type, _)| grant.permits(resource_type));
    }
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    r.resolve(tenant, fhir_version, &refs).await
}

#[async_trait]
impl SofRunner for InProcessSofRunner {
    fn runner_name(&self) -> &'static str {
        self.runner_name
    }

    fn for_export_job(&self) -> Option<Arc<dyn SofRunner>> {
        Some(Arc::new(InProcessSofRunner {
            scan: Arc::new(JobScanCache {
                inner: Arc::clone(&self.scan),
                kept: Arc::default(),
            }),
            fhir_version: self.fhir_version,
            runner_name: self.runner_name,
            resolver: self.resolver.clone(),
            statement_timeout: self.statement_timeout,
            max_row_combinations: self.max_row_combinations,
        }))
    }

    fn with_statement_timeout(&self, budget: Duration) -> Option<Arc<dyn SofRunner>> {
        Some(Arc::new(InProcessSofRunner {
            scan: Arc::clone(&self.scan),
            fhir_version: self.fhir_version,
            runner_name: self.runner_name,
            resolver: self.resolver.clone(),
            statement_timeout: Some(budget),
            max_row_combinations: self.max_row_combinations,
        }))
    }

    fn supports_slices(&self) -> bool {
        self.scan.supports_slices()
    }

    async fn peek_page_bound(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        after: &str,
        max: usize,
    ) -> Result<PageBound, SofError> {
        if !self.scan.supports_slices() {
            return Err(SofError::Uncompilable {
                reason: format!(
                    "the {} runner does not support slice peeks",
                    self.runner_name
                ),
            });
        }
        match self.statement_timeout {
            Some(budget) => tokio::time::timeout(
                budget,
                self.scan
                    .page_bound(tenant, resource_type, after, max, Some(budget)),
            )
            .await
            .map_err(|_| {
                SofError::Timeout(format!("{} peek_page_bound timed out", self.runner_name))
            })?,
            None => {
                self.scan
                    .page_bound(tenant, resource_type, after, max, None)
                    .await
            }
        }
    }

    async fn run_view(
        &self,
        tenant: &TenantContext,
        view_definition: Value,
        filters: ViewFilters,
    ) -> Result<RowStream, SofError> {
        if let Some(ViewSlice::Ids(_)) = &filters.slice {
            return Err(SofError::Uncompilable {
                reason: format!(
                    "the {} runner does not support cohort ID slices",
                    self.runner_name
                ),
            });
        }
        if filters.slice.is_some() && !self.scan.supports_slices() {
            return Err(SofError::Uncompilable {
                reason: format!(
                    "the {} runner does not support slice peeks",
                    self.runner_name
                ),
            });
        }
        let deadline = self.statement_timeout.map(|b| Instant::now() + b);
        let uses_resolve = view_uses_resolve(&view_definition);
        // A client-named version (#2254) is both what the run reads — only
        // resources stored under it — and what it parses them, the view and
        // any resolved reference as. Without one the run keeps the runner's
        // own version and the version-blind scan.
        let read_version = filters.fhir_version;
        let run_version = read_version.unwrap_or(self.fhir_version);
        let view = parse_view_definition_for_version(view_definition, run_version)
            .map_err(map_engine_error)?;
        let mut prepared = PreparedViewDefinition::new(view).map_err(map_engine_error)?;
        if let Some(base_url) = filters.local_base_url.as_deref() {
            prepared = prepared.with_local_base_url(base_url);
        }
        let resource_type = prepared.target_resource_type().to_string();

        debug!(
            runner = self.runner_name,
            tenant = %tenant.tenant_id(),
            resource_type = %resource_type,
            "executing in-process ViewDefinition"
        );

        // Fetch the Patient/Group documents the compartment filter needs, by id.
        // `build` only ever looks at the resources its own references name —
        // absent-target validation is a point lookup per reference, and a
        // Group's members are read off that Group — so setup is proportional to
        // the number of filter references, not to the corpus. Scanning the two
        // types instead would be unbounded for a Patient-target view and would
        // read the target type twice (#1453).
        let compartment_filter: Option<CompartmentFilter> =
            if !filters.patient.is_empty() || !filters.group.is_empty() {
                let mut supporting: Vec<Value> = Vec::new();
                for (refs, supporting_type) in
                    [(&filters.patient, "Patient"), (&filters.group, "Group")]
                {
                    let ids = compartment_reference_ids(refs, supporting_type);
                    if !ids.is_empty() {
                        let rem = remaining_budget(deadline, self.runner_name)?;
                        let read_fut = self.scan.read_resources_of_version_budgeted(
                            tenant,
                            supporting_type,
                            &ids,
                            read_version,
                            rem,
                        );
                        let fetched = match rem {
                            Some(rem) => {
                                tokio::time::timeout(rem, read_fut).await.map_err(|_| {
                                    SofError::Timeout(format!(
                                        "{} view run timed out",
                                        self.runner_name
                                    ))
                                })??
                            }
                            None => read_fut.await?,
                        };
                        supporting.extend(fetched);
                    }
                }
                Some(
                    CompartmentFilter::build(
                        &filters.patient,
                        &filters.group,
                        &supporting,
                        run_version,
                    )
                    .map_err(map_engine_error)?,
                )
            } else {
                None
            };

        // An empty slice `(after, through]` with `after == through` or empty
        // `through` yields zero rows after validating the ViewDefinition and
        // compartment references.
        if let Some(ViewSlice::Range { after, through }) = &filters.slice
            && (after == through || through.is_empty())
        {
            return Ok(Box::pin(futures::stream::empty()));
        }

        let scan_rem = remaining_budget(deadline, self.runner_name)?;
        let scan_stream = match &filters.slice {
            Some(ViewSlice::Range { after, through }) => {
                let fut = self.scan.scan_range(
                    tenant,
                    &resource_type,
                    read_version,
                    after,
                    through,
                    scan_rem,
                );
                match scan_rem {
                    Some(rem) => tokio::time::timeout(rem, fut).await.map_err(|_| {
                        SofError::Timeout(format!("{} view run timed out", self.runner_name))
                    })??,
                    None => fut.await?,
                }
            }
            Some(ViewSlice::Ids(_)) => {
                return Err(SofError::Uncompilable {
                    reason: format!(
                        "the {} runner does not support cohort ID slices",
                        self.runner_name
                    ),
                });
            }
            None => {
                let fut = self
                    .scan
                    .scan_resources_of_version(tenant, &resource_type, read_version);
                match scan_rem {
                    Some(rem) => tokio::time::timeout(rem, fut).await.map_err(|_| {
                        SofError::Timeout(format!("{} view run timed out", self.runner_name))
                    })??,
                    None => fut.await?,
                }
            }
        };

        // Keep aggregate repeat-node accounting uncapped for in-process runs
        // (both full and sliced) so large corpora never regress against the
        // pre-peek runner: the run reads a whole stored type, so the `repeat`
        // node budget of one request does not apply. RunLimits is installed
        // for cancellation, deadline enforcement and the per-resource row
        // budget (#3776).
        let limits = Arc::new(
            match deadline {
                Some(d) => RunLimits::with_max_repeat_nodes_and_deadline(usize::MAX, d),
                None => RunLimits::with_max_repeat_nodes(usize::MAX),
            }
            .with_max_row_combinations(self.max_row_combinations),
        );
        let cancel_notify = Arc::new(Notify::new());
        let timer = deadline.map(|d| {
            let timer_limits = Arc::clone(&limits);
            let timer_notify = Arc::clone(&cancel_notify);
            tokio::spawn(async move {
                tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await;
                timer_limits.mark_timed_out();
                timer_notify.notify_waiters();
            })
        });

        let limit = filters.limit;
        let version = run_version;
        let since = filters.since;
        let local_base_url = filters.local_base_url.clone();
        let resolve_grant = filters.resolve_grant;
        let tenant_owned = tenant.clone();
        let runner_name = self.runner_name;
        let resolver = if uses_resolve {
            self.resolver.clone()
        } else {
            None
        };

        // Resource channel: batches of (resources, pre-resolved external refs)
        // from the async scan task to the blocking engine task.
        let (res_tx, mut res_rx) = tokio::sync::mpsc::channel::<
            Result<(Vec<Value>, Vec<Value>), SofError>,
        >(RESOURCE_CHANNEL_BUFFER);

        // Row channel: output rows from the blocking engine to the caller.
        let (row_tx, row_rx) = row_batch_channel();
        let guard_tx = row_tx.clone();

        let scan_limits = Arc::clone(&limits);
        let scan_notify = Arc::clone(&cancel_notify);

        // Cancels the engine when the caller drops the row stream (#3776). The
        // task ends with the engine (`engine_done` is dropped), so its sender
        // clone does not keep the stream open. The guard on the returned
        // stream cancels in the same way and also stops the deadline timer.
        let (engine_done, engine_ended) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn({
            let limits = Arc::clone(&limits);
            let notify = Arc::clone(&cancel_notify);
            let stream_tx = row_tx.clone();
            async move {
                let stream_dropped = std::pin::pin!(stream_tx.closed());
                if let futures::future::Either::Left(_) =
                    futures::future::select(stream_dropped, engine_ended).await
                {
                    limits.cancel();
                    notify.notify_waiters();
                }
            }
        });

        // Async scan task: drive the cursor, apply the `since` filter per resource,
        // accumulate batches of CHUNK_SIZE, pre-resolve external refs per batch,
        // and forward to the blocking engine via the resource channel.
        tokio::spawn(async move {
            let mut stream = scan_stream;
            // A run with a row cap (a preview) starts with a batch no larger
            // than the cap, so a simple view yields its rows after reading
            // about `limit` resources rather than a full CHUNK_SIZE. Each
            // flushed batch doubles the target up to CHUNK_SIZE, so a view
            // whose `where` drops most inputs still reaches its cap.
            let mut batch_target = limit.map_or(CHUNK_SIZE, |cap| cap.clamp(1, CHUNK_SIZE));
            let mut batch: Vec<Value> = Vec::with_capacity(batch_target);

            loop {
                let next_item = tokio::select! {
                    biased;
                    _ = wait_cancelled(&scan_limits, &scan_notify) => {
                        if scan_limits.is_timed_out() {
                            let _ = res_tx
                                .send(Err(SofError::Timeout(format!(
                                    "{runner_name} view run timed out"
                                ))))
                                .await;
                        }
                        return;
                    }
                    item = stream.next() => item,
                };
                let Some(item) = next_item else {
                    break;
                };
                // The engine is gone (the export was cancelled or failed): stop
                // reading storage now rather than at the next full batch.
                if res_tx.is_closed() {
                    return;
                }
                let resource = match item {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = res_tx.send(Err(e)).await;
                        return;
                    }
                };

                if let Some(cutoff) = since {
                    // `_since` is inclusive, as in the SQL runners and `_lastUpdated`;
                    // a resource with no parseable `meta.lastUpdated` is dropped.
                    let passes = resource
                        .get("meta")
                        .and_then(|m| m.get("lastUpdated"))
                        .and_then(|lu| lu.as_str())
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|t| t.with_timezone(&chrono::Utc) >= cutoff)
                        .unwrap_or(false);
                    if !passes {
                        continue;
                    }
                }

                batch.push(resource);

                if batch.len() >= batch_target {
                    let resolved = tokio::select! {
                        biased;
                        _ = wait_cancelled(&scan_limits, &scan_notify) => {
                            if scan_limits.is_timed_out() {
                                let _ = res_tx
                                    .send(Err(SofError::Timeout(format!(
                                        "{runner_name} view run timed out"
                                    ))))
                                    .await;
                            }
                            return;
                        }
                        res = resolve_batch_external(
                            &resolver,
                            resolve_grant.as_ref(),
                            &tenant_owned,
                            version,
                            local_base_url.as_deref(),
                            &batch,
                        ) => res,
                    };
                    let external = match resolved {
                        Ok(external) => external,
                        Err(e) => {
                            let _ = res_tx.send(Err(e)).await;
                            return;
                        }
                    };
                    if res_tx
                        .send(Ok((std::mem::take(&mut batch), external)))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    batch_target = (batch_target * 2).min(CHUNK_SIZE);
                }
            }

            if !batch.is_empty() {
                let resolved = tokio::select! {
                    biased;
                    _ = wait_cancelled(&scan_limits, &scan_notify) => {
                        if scan_limits.is_timed_out() {
                            let _ = res_tx
                                .send(Err(SofError::Timeout(format!(
                                    "{runner_name} view run timed out"
                                ))))
                                .await;
                        }
                        return;
                    }
                    res = resolve_batch_external(
                        &resolver,
                        resolve_grant.as_ref(),
                        &tenant_owned,
                        version,
                        local_base_url.as_deref(),
                        &batch,
                    ) => res,
                };
                let item = resolved.map(|external| (batch, external));
                let _ = res_tx.send(item).await;
            }
        });

        let engine_limits = Arc::clone(&limits);
        let engine_notify = Arc::clone(&cancel_notify);

        // Blocking engine task: apply the compartment filter (CPU-bound FHIRPath
        // evaluation) and drive PreparedViewDefinition::process_chunk_with_external.
        let producer = tokio::task::spawn_blocking(move || {
            let _engine_done = engine_done;
            with_run_limits(Arc::clone(&engine_limits), move || {
                let columns = prepared.columns().to_vec();
                let mut emitted = 0usize;
                let mut chunk_index = 0usize;

                // One-batch lookahead. `is_last` has to mean "no further batches
                // exist", which an `is_empty()` probe on the receiver cannot tell
                // you — under backpressure the channel is momentarily drained for
                // most batches whenever the engine outruns the scan. Holding the
                // next batch back is the only way to know the current one is final.
                let mut pending = res_rx.blocking_recv();

                while let Some(item) = pending.take() {
                    let (resources, external_json) = match item {
                        Err(e) => {
                            let _ = row_tx.blocking_send(Err(e));
                            return;
                        }
                        Ok(batch) => batch,
                    };
                    pending = res_rx.blocking_recv();
                    let is_last = pending.is_none();

                    if engine_limits.is_timed_out() {
                        let _ = row_tx.blocking_send(Err(SofError::Timeout(format!(
                            "{runner_name} view run timed out"
                        ))));
                        return;
                    }
                    if engine_limits.is_cancelled() {
                        return;
                    }

                    let resources: Vec<Value> = match &compartment_filter {
                        Some(cf) => {
                            let mut filtered = Vec::with_capacity(resources.len());
                            for r in resources {
                                if engine_limits.is_timed_out() {
                                    let _ = row_tx.blocking_send(Err(SofError::Timeout(format!(
                                        "{runner_name} view run timed out"
                                    ))));
                                    return;
                                }
                                if engine_limits.is_cancelled() {
                                    return;
                                }
                                match cf.apply(&r) {
                                    Ok(true) => filtered.push(r),
                                    Ok(false) => {}
                                    Err(e) => {
                                        let _ = row_tx.blocking_send(Err(
                                            map_engine_error_with_limits(
                                                e,
                                                Some(&engine_limits),
                                                runner_name,
                                            ),
                                        ));
                                        return;
                                    }
                                }
                            }
                            filtered
                        }
                        None => resources,
                    };

                    // An all-filtered-out batch produces no rows, but the final
                    // batch still has to reach the engine so `is_last` is actually
                    // delivered once per run.
                    if resources.is_empty() && !is_last {
                        continue;
                    }

                    let external: Vec<_> = external_json
                        .into_iter()
                        .filter_map(|json| {
                            helios_sof::parse_json_to_fhir_resource_pub(json, version).ok()
                        })
                        .collect();

                    let chunk = ResourceChunk {
                        resources,
                        chunk_index,
                        is_last,
                    };
                    chunk_index += 1;

                    let result = match prepared.process_chunk_with_external(chunk, external) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = row_tx.blocking_send(Err(map_engine_error_with_limits(
                                e,
                                Some(&engine_limits),
                                runner_name,
                            )));
                            return;
                        }
                    };

                    // The cap can end a chunk early.
                    let mut out: Vec<ViewRow> = Vec::with_capacity(result.rows.len());
                    let mut capped = false;
                    for row in &result.rows {
                        if let Some(cap) = limit {
                            if emitted >= cap {
                                capped = true;
                                break;
                            }
                        }
                        emitted += 1;
                        out.push(row_to_view_row(&columns, &row.values));
                    }
                    // Pieces of ROW_BATCH_SIZE, so one chunk with many rows per
                    // resource cannot become one huge message.
                    while !out.is_empty() {
                        let rest = out.split_off(out.len().min(ROW_BATCH_SIZE));
                        let piece = std::mem::replace(&mut out, rest);
                        if row_tx.blocking_send(Ok(piece)).is_err() {
                            engine_limits.cancel();
                            engine_notify.notify_waiters();
                            return;
                        }
                    }
                    if capped {
                        engine_limits.cancel();
                        engine_notify.notify_waiters();
                        return;
                    }
                }

                debug!(rows = emitted, "in-process view run complete");
            });
        });
        watch_row_producer(self.runner_name(), guard_tx, producer);

        Ok(Box::pin(GuardedRowStream {
            inner: row_stream(row_rx),
            _guard: RunCancelGuard {
                limits,
                notify: cancel_notify,
                timer,
            },
        }))
    }
}

/// The HL7/sql-on-fhir PR #410 example views shared with the in-DB runner
/// integration tests.
#[cfg(all(test, feature = "R4"))]
#[path = "../../tests/common/sof_pr410_views.rs"]
mod sof_pr410_views;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sof::reference_resolver::StorageReferenceResolver;
    use crate::tenant::{TenantId, TenantPermissions};
    use serde_json::json;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_stream::StreamExt;

    /// A `ResourceScan` that streams a fixed set of resources, filtered by
    /// type, counting how often each access path is taken.
    #[derive(Default)]
    struct StaticScan {
        resources: Vec<Value>,
        /// The resource type of every `scan_resources` call, in call order.
        scans: Mutex<Vec<String>>,
        /// Number of `read_resources` calls.
        reads: AtomicUsize,
    }

    impl StaticScan {
        fn of(resources: Vec<Value>) -> Arc<Self> {
            Arc::new(Self {
                resources,
                ..Default::default()
            })
        }

        /// The resource types handed to `scan_resources`, in call order.
        fn scanned_types(&self) -> Vec<String> {
            self.scans.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ResourceScan for StaticScan {
        async fn scan_resources(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
        ) -> Result<ResourceStream, SofError> {
            self.scans.lock().unwrap().push(resource_type.to_string());
            let items: Vec<Value> = self
                .resources
                .iter()
                .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some(resource_type))
                .cloned()
                .collect();
            Ok(Box::pin(futures::stream::iter(items.into_iter().map(Ok))))
        }

        async fn read_resources(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
            ids: &[String],
        ) -> Result<Vec<Value>, SofError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .resources
                .iter()
                .filter(|r| {
                    r.get("resourceType").and_then(Value::as_str) == Some(resource_type)
                        && r.get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| ids.iter().any(|want| want == id))
                })
                .cloned()
                .collect())
        }
    }

    /// A resolver that serves a fixed pool of resources by `(type, id)`.
    struct StaticResolver {
        pool: Vec<Value>,
    }

    #[async_trait]
    impl StorageReferenceResolver for StaticResolver {
        async fn resolve(
            &self,
            _tenant: &TenantContext,
            _fhir_version: FhirVersion,
            refs: &[(String, String)],
        ) -> Result<Vec<Value>, SofError> {
            Ok(refs
                .iter()
                .filter_map(|(rt, id)| {
                    self.pool.iter().find(|r| {
                        r.get("resourceType").and_then(Value::as_str) == Some(rt.as_str())
                            && r.get("id").and_then(Value::as_str) == Some(id.as_str())
                    })
                })
                .cloned()
                .collect())
        }
    }

    /// A resolver whose every call fails, as one over its fan-out cap does.
    struct LimitResolver;

    #[async_trait]
    impl StorageReferenceResolver for LimitResolver {
        async fn resolve(
            &self,
            _tenant: &TenantContext,
            _fhir_version: FhirVersion,
            _refs: &[(String, String)],
        ) -> Result<Vec<Value>, SofError> {
            Err(SofError::ResolutionLimit("over the cap".to_string()))
        }
    }

    /// #1870: a reference the resolver cannot resolve fails the run instead of
    /// yielding rows with the resolved columns silently empty.
    #[tokio::test]
    async fn a_failed_resolution_fails_the_run() {
        let runner =
            InProcessSofRunner::new(StaticScan::of(vec![observation()]), FhirVersion::R4, "test")
                .with_reference_resolver(Arc::new(LimitResolver));
        let mut stream = runner
            .run_view(&tenant(), resolve_view(), ViewFilters::default())
            .await
            .expect("run_view");
        let mut rows = 0;
        let mut error = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(_) => rows += 1,
                Err(e) => error = Some(e),
            }
        }
        assert_eq!(rows, 0, "no row may be emitted for an unresolved batch");
        assert!(
            matches!(error, Some(SofError::ResolutionLimit(_))),
            "got {error:?}"
        );
    }

    /// #640: a leading identifier that is neither a type nor an element fails
    /// the run as an invalid ViewDefinition (4xx), not a backend error (500).
    #[tokio::test]
    async fn unresolvable_leading_identifier_is_an_invalid_view_definition() {
        let runner =
            InProcessSofRunner::new(StaticScan::of(vec![patient()]), FhirVersion::R4, "test");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "x", "path": "Bogus.name.family"}]}]
        });
        let mut stream = runner
            .run_view(&tenant(), view, ViewFilters::default())
            .await
            .expect("run_view");
        let mut error = None;
        while let Some(item) = stream.next().await {
            if let Err(e) = item {
                error = Some(e);
            }
        }
        assert!(
            matches!(error, Some(SofError::InvalidViewDefinition(ref m)) if m.contains("Bogus")),
            "got {error:?}"
        );
    }

    fn tenant() -> TenantContext {
        TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access())
    }

    /// A Questionnaire with `items` top-level items.
    fn wide_questionnaire(id: usize, items: usize) -> Value {
        let mut questionnaire = json!({
            "resourceType": "Questionnaire",
            "id": format!("q{id}"),
            "status": "active"
        });
        if items > 0 {
            questionnaire["item"] = (0..items)
                .map(|i| json!({"linkId": format!("i{i}"), "type": "display"}))
                .collect();
        }
        questionnaire
    }

    /// `siblings` sibling `forEach` selects over a Questionnaire's items,
    /// followed by `last` when given.
    fn sibling_view(siblings: usize, last: Option<Value>) -> Value {
        let mut selects: Vec<Value> = (0..siblings)
            .map(|i| {
                json!({
                    "forEach": "item",
                    "column": [{"name": format!("c{i}"), "path": "linkId"}]
                })
            })
            .collect();
        selects.extend(last);
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Questionnaire",
            "status": "active",
            "select": selects
        })
    }

    /// #3776: sibling iterations over large arrays end the run as an invalid
    /// ViewDefinition once one resource passes its row combination budget,
    /// instead of expanding it to 30^5 rows.
    #[tokio::test]
    async fn a_resource_past_its_row_budget_fails_the_run() {
        let runner = InProcessSofRunner::new(
            StaticScan::of(vec![wide_questionnaire(0, 30)]),
            FhirVersion::R4,
            "test",
        )
        .with_max_row_combinations(5_000);
        let mut stream = runner
            .run_view(&tenant(), sibling_view(5, None), ViewFilters::default())
            .await
            .expect("run_view");
        let mut rows = 0;
        let mut error = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(_) => rows += 1,
                Err(e) => error = Some(e),
            }
        }
        assert_eq!(rows, 0);
        assert!(
            matches!(
                error,
                Some(SofError::InvalidViewDefinition(ref m))
                    if m.contains("more than 5000 row combinations")
            ),
            "got {error:?}"
        );

        // The same resource under a budget it fits still yields its rows.
        let rows = collect_view_rows(&runner, sibling_view(2, None), ViewFilters::default()).await;
        assert_eq!(rows.len(), 900);
    }

    /// Reports the drop of the stream it travels in.
    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    /// A scan of Questionnaires whose stream carries a [`DropSignal`].
    struct SignalScan {
        resources: Vec<Value>,
        signal: Mutex<Option<DropSignal>>,
    }

    #[async_trait]
    impl ResourceScan for SignalScan {
        async fn scan_resources(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
        ) -> Result<ResourceStream, SofError> {
            let signal = self.signal.lock().unwrap().take();
            let items = self.resources.clone();
            Ok(Box::pin(futures::StreamExt::map(
                futures::stream::iter(items),
                move |item| {
                    let _travels_with_the_stream = &signal;
                    Ok::<Value, SofError>(item)
                },
            )))
        }

        async fn read_resources(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _ids: &[String],
        ) -> Result<Vec<Value>, SofError> {
            Ok(Vec::new())
        }
    }

    /// #3776: dropping the row stream (a request that timed out, a client
    /// that went away) stops the engine inside the chunk it is evaluating.
    ///
    /// The first chunk holds resources that each stay under the row budget
    /// but together take long to expand. The scan has more chunks than the
    /// resource channel holds, so its task stays parked on the channel, with
    /// the scan stream, until the engine ends and drops the receiver.
    #[tokio::test]
    async fn dropping_the_row_stream_stops_the_engine_inside_a_chunk() {
        const HEAVY: usize = 48;
        let mut resources: Vec<Value> = (0..HEAVY).map(|id| wide_questionnaire(id, 900)).collect();
        resources.extend(
            (HEAVY..(RESOURCE_CHANNEL_BUFFER + 4) * CHUNK_SIZE).map(|id| wide_questionnaire(id, 0)),
        );
        let (engine_gone, engine_ended) = tokio::sync::oneshot::channel::<()>();
        let scan = Arc::new(SignalScan {
            resources,
            signal: Mutex::new(Some(DropSignal(Some(engine_gone)))),
        });
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test");

        // Each heavy resource builds 900 + 810,000 combinations and the last
        // select drops them all, so the run holds no rows.
        let view = sibling_view(
            2,
            Some(json!({
                "forEach": "item.where(linkId = 'none')",
                "column": [{"name": "none", "path": "linkId"}]
            })),
        );
        let stream = runner
            .run_view(&tenant(), view, ViewFilters::default())
            .await
            .expect("run_view");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(stream);

        tokio::time::timeout(std::time::Duration::from_secs(3), engine_ended)
            .await
            .expect("the engine should stop soon after its row stream is dropped")
            .expect("the scan stream was dropped");
    }

    /// The PR #410 example views (and the in-DB runners' corner cases) give
    /// the same rows through the in-process runner as through `sof-cli`.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn pr410_example_views_match_the_reference_rows() {
        use super::sof_pr410_views as pr410;
        let resources = pr410::resources().into_iter().map(|(_, r)| r).collect();
        let runner = InProcessSofRunner::new(StaticScan::of(resources), FhirVersion::R4, "test");
        let sorted = |mut rows: Vec<Value>| {
            rows.sort_by_key(|r| r.to_string());
            rows
        };
        for case in pr410::pr410_cases().into_iter().chain(pr410::extra_cases()) {
            if pr410::IN_DB_ONLY.contains(&case.name) {
                continue;
            }
            let mut stream = runner
                .run_view(&tenant(), case.view, ViewFilters::default())
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", case.name));
            let mut rows = Vec::new();
            while let Some(row) = stream.next().await {
                rows.push(row.unwrap_or_else(|e| panic!("{}: {e}", case.name)));
            }
            assert_eq!(sorted(rows), sorted(case.expected), "{}", case.name);
        }
    }

    /// A resolver that counts how many times the runner asks it for anything.
    struct CountingResolver {
        inner: StaticResolver,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl StorageReferenceResolver for CountingResolver {
        async fn resolve(
            &self,
            tenant: &TenantContext,
            fhir_version: FhirVersion,
            refs: &[(String, String)],
        ) -> Result<Vec<Value>, SofError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.resolve(tenant, fhir_version, refs).await
        }
    }

    /// #1858: a view that never calls `resolve()` does not pre-resolve the
    /// references in its batches; one that does still gets them.
    #[tokio::test]
    async fn references_are_pre_resolved_only_for_a_view_that_resolves() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runner =
            InProcessSofRunner::new(StaticScan::of(vec![observation()]), FhirVersion::R4, "test")
                .with_reference_resolver(Arc::new(CountingResolver {
                    inner: StaticResolver {
                        pool: vec![patient()],
                    },
                    calls: Arc::clone(&calls),
                }));

        let ids = observation_ids(&runner, ViewFilters::default()).await;
        assert_eq!(ids, ["o1"]);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a view without resolve() reads no referenced resources"
        );

        let rows = collect_rows(&runner).await;
        assert_eq!(rows[0]["patient_family"], "Smith");
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) > 0);
    }

    #[test]
    fn view_uses_resolve_finds_it_anywhere_in_the_view() {
        assert!(view_uses_resolve(&resolve_view()));
        assert!(!view_uses_resolve(&observation_ids_view()));
        assert!(view_uses_resolve(
            &json!({"select": [{"forEach": "subject.resolve()"}]})
        ));
        assert!(view_uses_resolve(
            &json!({"where": [{"path": "encounter.resolve().exists()"}]})
        ));
        assert!(!view_uses_resolve(&json!({"select": [{"column": [
            {"name": "patient_id", "path": "subject.getReferenceKey(Patient)"}
        ]}]})));
    }

    /// A view whose column dereferences `Observation.subject` to a Patient that
    /// is *not* in the scanned set — it can only come from the resolver.
    fn resolve_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "obs_id", "path": "id"},
                {"name": "patient_family",
                 "path": "subject.resolve().ofType(Patient).name.family.first()"}
            ]}]
        })
    }

    fn observation() -> Value {
        json!({
            "resourceType": "Observation",
            "id": "o1",
            "status": "final",
            "code": {"text": "test"},
            "subject": {"reference": "Patient/123"}
        })
    }

    fn patient() -> Value {
        json!({
            "resourceType": "Patient",
            "id": "123",
            "name": [{"family": "Smith", "given": ["Ann"]}]
        })
    }

    async fn collect_rows(runner: &InProcessSofRunner) -> Vec<Value> {
        collect_view_rows(runner, resolve_view(), ViewFilters::default()).await
    }

    async fn collect_view_rows(
        runner: &InProcessSofRunner,
        view: Value,
        filters: ViewFilters,
    ) -> Vec<Value> {
        let mut stream = runner
            .run_view(&tenant(), view, filters)
            .await
            .expect("run_view");
        let mut rows = Vec::new();
        while let Some(row) = stream.next().await {
            rows.push(row.expect("row"));
        }
        rows
    }

    /// The `(type, id)` references a [`RecordingResolver`] was asked for.
    type AskedReferences = Arc<Mutex<Vec<(String, String)>>>;

    /// A resolver that serves a fixed pool and records every reference the
    /// runner asks it for.
    struct RecordingResolver {
        inner: StaticResolver,
        asked: AskedReferences,
    }

    #[async_trait]
    impl StorageReferenceResolver for RecordingResolver {
        async fn resolve(
            &self,
            tenant: &TenantContext,
            fhir_version: FhirVersion,
            refs: &[(String, String)],
        ) -> Result<Vec<Value>, SofError> {
            self.asked.lock().unwrap().extend(refs.iter().cloned());
            self.inner.resolve(tenant, fhir_version, refs).await
        }
    }

    /// An Observation that references a Patient and a Practitioner, neither
    /// of them in the scanned set.
    fn observation_with_performer() -> Value {
        json!({
            "resourceType": "Observation",
            "id": "o1",
            "status": "final",
            "code": {"text": "test"},
            "subject": {"reference": "Patient/123"},
            "performer": [{"reference": "Practitioner/p1"}]
        })
    }

    fn practitioner() -> Value {
        json!({
            "resourceType": "Practitioner",
            "id": "p1",
            "name": [{"family": "Jones"}]
        })
    }

    /// A view that dereferences both references of
    /// [`observation_with_performer`].
    fn two_reference_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "obs_id", "path": "id"},
                {"name": "patient_family",
                 "path": "subject.resolve().ofType(Patient).name.family.first()"},
                {"name": "performer_family",
                 "path": "performer.resolve().ofType(Practitioner).name.family.first()"}
            ]}]
        })
    }

    /// A runner over [`observation_with_performer`] whose resolver holds both
    /// referenced resources, and the references that resolver was asked for.
    fn two_reference_runner() -> (InProcessSofRunner, AskedReferences) {
        let asked = AskedReferences::default();
        let runner = InProcessSofRunner::new(
            StaticScan::of(vec![observation_with_performer()]),
            FhirVersion::R4,
            "test",
        )
        .with_reference_resolver(Arc::new(RecordingResolver {
            inner: StaticResolver {
                pool: vec![patient(), practitioner()],
            },
            asked: Arc::clone(&asked),
        }));
        (runner, asked)
    }

    fn granting(types: &'static [&'static str]) -> ViewFilters {
        ViewFilters {
            resolve_grant: Some(ResolveGrant::new(move |resource_type| {
                types.contains(&resource_type)
            })),
            ..Default::default()
        }
    }

    /// A run with a resolve grant reads through `resolve()` only the types
    /// the grant permits: a reference to another type never reaches the
    /// resolver and its columns are null, as for a missing resource.
    #[tokio::test]
    async fn a_resolve_grant_limits_the_types_read_through_resolve() {
        let (runner, asked) = two_reference_runner();

        let rows =
            collect_view_rows(&runner, two_reference_view(), granting(&["Practitioner"])).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["obs_id"], "o1");
        assert_eq!(
            rows[0]["patient_family"],
            Value::Null,
            "a Patient must not resolve without a grant on Patient: {:?}",
            rows[0]
        );
        assert_eq!(rows[0]["performer_family"], "Jones", "{:?}", rows[0]);
        assert_eq!(
            *asked.lock().unwrap(),
            [("Practitioner".to_string(), "p1".to_string())],
            "only the permitted type may be read"
        );
    }

    /// A grant that permits none of the referenced types reads nothing.
    #[tokio::test]
    async fn a_resolve_grant_on_no_referenced_type_reads_nothing() {
        let (runner, asked) = two_reference_runner();

        let rows =
            collect_view_rows(&runner, two_reference_view(), granting(&["Observation"])).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["patient_family"], Value::Null, "{:?}", rows[0]);
        assert_eq!(rows[0]["performer_family"], Value::Null, "{:?}", rows[0]);
        let asked = asked.lock().unwrap().clone();
        assert!(
            asked.is_empty(),
            "no referenced resource may be read: {asked:?}"
        );
    }

    /// A run without a resolve grant reads every referenced type.
    #[tokio::test]
    async fn a_run_without_a_resolve_grant_resolves_every_type() {
        let (runner, asked) = two_reference_runner();

        let rows = collect_view_rows(&runner, two_reference_view(), ViewFilters::default()).await;
        assert_eq!(rows[0]["patient_family"], "Smith", "{:?}", rows[0]);
        assert_eq!(rows[0]["performer_family"], "Jones", "{:?}", rows[0]);
        assert_eq!(asked.lock().unwrap().len(), 2);
    }

    /// References the grant refuses do not count toward the resolver's
    /// fan-out cap: they are dropped before the resolver sees the batch.
    #[tokio::test]
    async fn refused_references_never_reach_a_failing_resolver() {
        let runner =
            InProcessSofRunner::new(StaticScan::of(vec![observation()]), FhirVersion::R4, "test")
                .with_reference_resolver(Arc::new(LimitResolver));

        let rows = collect_view_rows(&runner, resolve_view(), granting(&["Observation"])).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["patient_family"], Value::Null, "{:?}", rows[0]);
    }

    /// With a resolver, `resolve()` dereferences the stored Patient and the
    /// view column projects its family name.
    #[tokio::test]
    async fn resolves_stored_reference_during_view_run() {
        let scan = StaticScan::of(vec![observation()]);
        let resolver = Arc::new(StaticResolver {
            pool: vec![patient()],
        });
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test")
            .with_reference_resolver(resolver);

        let rows = collect_rows(&runner).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["obs_id"], "o1");
        assert_eq!(
            rows[0]["patient_family"], "Smith",
            "resolve() should dereference the stored Patient: {:?}",
            rows[0]
        );
    }

    /// Without a resolver, behavior is unchanged: `resolve()` yields a typed
    /// stub (no `name`), so the projected family is null.
    #[tokio::test]
    async fn without_resolver_reference_is_not_dereferenced() {
        let scan = StaticScan::of(vec![observation()]);
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test");

        let rows = collect_rows(&runner).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["obs_id"], "o1");
        assert_eq!(
            rows[0]["patient_family"],
            Value::Null,
            "without a resolver the Patient must not resolve: {:?}",
            rows[0]
        );
    }

    /// #3214: an absolute reference under the base URL the request carries is
    /// read from storage and resolves; one to another server does not, even
    /// though a stored Patient has the same `Type/id`.
    #[tokio::test]
    async fn an_absolute_reference_resolves_only_under_the_local_base() {
        let observation_about = |id: &str, subject: &str| {
            json!({
                "resourceType": "Observation", "id": id, "status": "final",
                "code": {"text": "test"},
                "subject": {"reference": subject}
            })
        };
        let scan = StaticScan::of(vec![
            observation_about("own", "https://hfs.example/fhir/Patient/123"),
            observation_about("other", "https://other.example/fhir/Patient/123"),
        ]);
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test")
            .with_reference_resolver(Arc::new(StaticResolver {
                pool: vec![patient()],
            }));

        let family_by_id = |filters: ViewFilters| {
            let runner = &runner;
            async move {
                let mut stream = runner
                    .run_view(&tenant(), resolve_view(), filters)
                    .await
                    .expect("run_view");
                let mut rows = std::collections::BTreeMap::new();
                while let Some(row) = stream.next().await {
                    let row = row.expect("row");
                    rows.insert(
                        row["obs_id"].as_str().unwrap_or_default().to_string(),
                        row["patient_family"].clone(),
                    );
                }
                rows
            }
        };

        let with_base = family_by_id(ViewFilters {
            local_base_url: Some("https://hfs.example/fhir".to_string()),
            ..ViewFilters::default()
        })
        .await;
        assert_eq!(with_base["own"], "Smith", "{with_base:?}");
        assert_eq!(with_base["other"], Value::Null, "{with_base:?}");

        let without_base = family_by_id(ViewFilters::default()).await;
        assert_eq!(without_base["own"], Value::Null, "{without_base:?}");
        assert_eq!(without_base["other"], Value::Null, "{without_base:?}");
    }

    fn compartment_pool() -> Vec<Value> {
        vec![
            json!({ "resourceType": "Patient", "id": "p1" }),
            json!({ "resourceType": "Patient", "id": "p2" }),
            json!({
                "resourceType": "Group",
                "id": "g1",
                "type": "person",
                "actual": true,
                "member": [{ "entity": { "reference": "Patient/p1" } }]
            }),
            json!({
                "resourceType": "Observation",
                "id": "o1",
                "status": "final",
                "code": { "text": "x" },
                "subject": { "reference": "Patient/p1" }
            }),
            json!({
                "resourceType": "Observation",
                "id": "o2",
                "status": "final",
                "code": { "text": "x" },
                "subject": { "reference": "Patient/p2" }
            }),
        ]
    }

    fn observation_ids_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{ "column": [{ "path": "id", "name": "obs_id" }] }]
        })
    }

    async fn observation_ids(runner: &dyn SofRunner, filters: ViewFilters) -> Vec<String> {
        let mut stream = runner
            .run_view(&tenant(), observation_ids_view(), filters)
            .await
            .expect("run_view");
        let mut ids = Vec::new();
        while let Some(row) = stream.next().await {
            ids.push(row.expect("row")["obs_id"].as_str().unwrap().to_string());
        }
        ids.sort();
        ids
    }

    /// A `patient` filter on a view whose target type is not Patient: the
    /// scan only yields Observations, so the referenced Patients have to be
    /// pulled in for the compartment filter to recognise them — by id, not by
    /// scanning the Patient collection (#1453).
    #[tokio::test]
    async fn patient_filter_reads_the_referenced_patients_by_id() {
        let scan = StaticScan::of(compartment_pool());
        let runner = InProcessSofRunner::new(scan.clone(), FhirVersion::R4, "test");

        let ids = observation_ids(
            &runner,
            ViewFilters {
                patient: vec!["Patient/p2".to_string()],
                ..Default::default()
            },
        )
        .await;
        assert_eq!(ids, vec!["o2"]);
        assert_eq!(
            scan.scanned_types(),
            vec!["Observation"],
            "only the target type may be scanned; supporting resources are read by id"
        );
        assert_eq!(scan.reads.load(Ordering::SeqCst), 1);
    }

    /// A `group` filter: the Group named by the filter is read by id, its
    /// members' compartment decides the rows, and neither the Group nor the
    /// Patients leak into the view's output. A group-only filter needs no
    /// Patient documents at all — members are read off the Group.
    #[tokio::test]
    async fn group_filter_reads_the_group_by_id() {
        let scan = StaticScan::of(compartment_pool());
        let runner = InProcessSofRunner::new(scan.clone(), FhirVersion::R4, "test");

        let ids = observation_ids(
            &runner,
            ViewFilters {
                group: vec!["Group/g1".to_string()],
                ..Default::default()
            },
        )
        .await;
        assert_eq!(ids, vec!["o1"]);
        assert_eq!(
            scan.scanned_types(),
            vec!["Observation"],
            "a group filter must not scan the Patient or Group collections"
        );
        assert_eq!(
            scan.reads.load(Ordering::SeqCst),
            1,
            "only the Group is fetched; nothing in the filter consumes Patient documents"
        );
    }

    /// A `Patient`-target view under a `patient` filter: the Patient
    /// collection is the corpus, so it must be streamed exactly once as the
    /// target type and never materialised as a supporting prefetch (#1453).
    #[tokio::test]
    async fn patient_target_view_scans_the_patient_collection_once() {
        let scan = StaticScan::of(compartment_pool());
        let runner = InProcessSofRunner::new(scan.clone(), FhirVersion::R4, "test");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{ "column": [{ "path": "id", "name": "pid" }] }]
        });
        let mut stream = runner
            .run_view(
                &tenant(),
                view,
                ViewFilters {
                    patient: vec!["Patient/p2".to_string()],
                    ..Default::default()
                },
            )
            .await
            .expect("run_view");
        let mut ids = Vec::new();
        while let Some(row) = stream.next().await {
            ids.push(row.expect("row")["pid"].as_str().unwrap().to_string());
        }
        assert_eq!(ids, vec!["p2"]);
        assert_eq!(
            scan.scanned_types(),
            vec!["Patient"],
            "the target type must be scanned exactly once, with no second pass for the filter"
        );
    }

    /// A `group` reference that resolves to no stored Group is still the
    /// spec's absent-target error, not an empty result.
    #[tokio::test]
    async fn absent_group_is_an_error() {
        let scan = StaticScan::of(compartment_pool());
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test");

        let err = runner
            .run_view(
                &tenant(),
                observation_ids_view(),
                ViewFilters {
                    group: vec!["Group/nope".to_string()],
                    ..Default::default()
                },
            )
            .await
            .err()
            .expect("an absent Group is refused");
        assert!(
            matches!(err, SofError::InvalidViewDefinition(ref m) if m.contains("Group/nope")),
            "{err:?}"
        );
    }

    /// `_since` is inclusive (#1707): a resource updated exactly at the cutoff is
    /// kept, as in the SQL runners (`last_updated >= ?`) and the Mongo runner
    /// (`$gte`). One with no `meta.lastUpdated` stays excluded, as everywhere.
    #[tokio::test]
    async fn since_keeps_a_resource_updated_exactly_at_the_cutoff() {
        fn obs(id: &str, last_updated: Option<&str>) -> Value {
            let mut r = json!({
                "resourceType": "Observation",
                "id": id,
                "status": "final",
                "code": {"text": "x"}
            });
            if let Some(lu) = last_updated {
                r["meta"] = json!({"lastUpdated": lu});
            }
            r
        }

        let scan = StaticScan::of(vec![
            obs("before", Some("2024-05-01T11:59:59.999Z")),
            obs("at", Some("2024-05-01T12:00:00Z")),
            // Same instant as the cutoff, written with a UTC offset.
            obs("at-offset", Some("2024-05-01T14:00:00+02:00")),
            obs("after", Some("2024-05-01T12:00:00.001Z")),
            obs("none", None),
        ]);
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test");

        let ids = observation_ids(
            &runner,
            ViewFilters {
                since: Some("2024-05-01T12:00:00Z".parse().unwrap()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(ids, ["after", "at", "at-offset"]);
    }

    /// The runner an export job gets reads each type from storage once: later
    /// views over it replay what the first read. A row-capped run never leaves
    /// a partial type behind: the view that follows it still sees every row.
    #[tokio::test]
    async fn an_export_job_scans_each_type_once() {
        let resources: Vec<Value> = (0..30)
            .map(|i| {
                json!({
                    "resourceType": "Observation",
                    "id": format!("o{i}"),
                    "status": "final",
                    "code": {"text": "x"}
                })
            })
            .collect();
        let scan = StaticScan::of(resources);
        let runner = InProcessSofRunner::new(scan.clone(), FhirVersion::R4, "test");
        let job = runner.for_export_job().expect("in-process job runner");

        for _ in 0..3 {
            let ids = observation_ids(job.as_ref(), ViewFilters::default()).await;
            assert_eq!(ids.len(), 30);
        }
        assert_eq!(scan.scanned_types(), ["Observation"]);

        // A capped run must not poison the cache with a partial type.
        let capped = runner.for_export_job().expect("in-process job runner");
        let ids = observation_ids(
            capped.as_ref(),
            ViewFilters {
                limit: Some(1),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(ids.len(), 1);
        let ids = observation_ids(capped.as_ref(), ViewFilters::default()).await;
        assert_eq!(ids.len(), 30);
    }

    /// #2254: a scan that cannot tell stored versions apart refuses a
    /// version-filtered run rather than returning every version's rows.
    #[tokio::test]
    async fn a_scan_without_version_support_refuses_a_named_version() {
        let runner =
            InProcessSofRunner::new(StaticScan::of(compartment_pool()), FhirVersion::R4, "test");
        let outcome = runner
            .run_view(
                &tenant(),
                observation_ids_view(),
                ViewFilters {
                    fhir_version: Some(FhirVersion::R4),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(outcome, Err(SofError::Uncompilable { .. })),
            "a version the scan cannot filter on must be refused"
        );
        // Version-blind runs are unaffected.
        assert_eq!(
            observation_ids(&runner, ViewFilters::default()).await,
            ["o1", "o2"]
        );
    }

    /// A `ResourceScan` over resources tagged with their stored version, the
    /// way a backend that records versions answers the `_of_version` reads.
    #[cfg(feature = "R5")]
    struct VersionedScan {
        resources: Vec<(Value, FhirVersion)>,
        /// The `(type, version)` of every scan, in call order.
        scans: Mutex<Vec<(String, Option<FhirVersion>)>>,
    }

    #[cfg(feature = "R5")]
    #[async_trait]
    impl ResourceScan for VersionedScan {
        async fn scan_resources(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
        ) -> Result<ResourceStream, SofError> {
            self.scan_resources_of_version(tenant, resource_type, None)
                .await
        }

        async fn read_resources(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            ids: &[String],
        ) -> Result<Vec<Value>, SofError> {
            self.read_resources_of_version(tenant, resource_type, ids, None)
                .await
        }

        async fn scan_resources_of_version(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
            version: Option<FhirVersion>,
        ) -> Result<ResourceStream, SofError> {
            self.scans
                .lock()
                .unwrap()
                .push((resource_type.to_string(), version));
            let items: Vec<Value> = self
                .resources
                .iter()
                .filter(|(r, stored)| {
                    r["resourceType"] == resource_type && version.is_none_or(|v| v == *stored)
                })
                .map(|(r, _)| r.clone())
                .collect();
            Ok(Box::pin(futures::stream::iter(items.into_iter().map(Ok))))
        }

        async fn read_resources_of_version(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
            ids: &[String],
            version: Option<FhirVersion>,
        ) -> Result<Vec<Value>, SofError> {
            Ok(self
                .resources
                .iter()
                .filter(|(r, stored)| {
                    r["resourceType"] == resource_type
                        && version.is_none_or(|v| v == *stored)
                        && r["id"]
                            .as_str()
                            .is_some_and(|id| ids.iter().any(|w| w == id))
                })
                .map(|(r, _)| r.clone())
                .collect())
        }
    }

    /// Observations `r4-o*` stored as R4 and `r5-o*` as R5, with a Patient of
    /// each version they reference.
    #[cfg(feature = "R5")]
    fn two_version_pool() -> Arc<VersionedScan> {
        let mut resources = Vec::new();
        for (version, tag) in [(FhirVersion::R4, "r4"), (FhirVersion::R5, "r5")] {
            resources.push((
                json!({ "resourceType": "Patient", "id": format!("{tag}-p") }),
                version,
            ));
            for i in 0..2 {
                resources.push((
                    json!({
                        "resourceType": "Observation",
                        "id": format!("{tag}-o{i}"),
                        "status": "final",
                        "code": { "text": "x" },
                        "subject": { "reference": format!("Patient/{tag}-p") }
                    }),
                    version,
                ));
            }
        }
        Arc::new(VersionedScan {
            resources,
            scans: Mutex::default(),
        })
    }

    /// #2254: a version-filtered run reads only that version's rows — the
    /// target scan and the compartment's Patient alike — and parses under it,
    /// even when it is not the runner's own version; none reads every row.
    #[cfg(feature = "R5")]
    #[tokio::test]
    async fn a_named_version_reads_only_that_versions_rows() {
        let scan = two_version_pool();
        let runner = InProcessSofRunner::new(scan.clone(), FhirVersion::R4, "test");
        let named = |version| ViewFilters {
            fhir_version: Some(version),
            ..Default::default()
        };

        assert_eq!(
            observation_ids(&runner, ViewFilters::default()).await,
            ["r4-o0", "r4-o1", "r5-o0", "r5-o1"]
        );
        assert_eq!(
            observation_ids(&runner, named(FhirVersion::R4)).await,
            ["r4-o0", "r4-o1"]
        );
        assert_eq!(
            observation_ids(&runner, named(FhirVersion::R5)).await,
            ["r5-o0", "r5-o1"]
        );

        // The compartment's Patient is read under the run's version: an R5
        // run naming the R4 Patient finds no such Patient.
        let r5_patient = ViewFilters {
            patient: vec!["Patient/r5-p".to_string()],
            ..named(FhirVersion::R5)
        };
        assert_eq!(
            observation_ids(&runner, r5_patient).await,
            ["r5-o0", "r5-o1"]
        );
        let cross_version = runner
            .run_view(
                &tenant(),
                observation_ids_view(),
                ViewFilters {
                    patient: vec!["Patient/r4-p".to_string()],
                    ..named(FhirVersion::R5)
                },
            )
            .await;
        assert!(
            cross_version.is_err(),
            "a Patient stored under another version is absent from the run"
        );
    }

    /// #2254: an export job's scan cache keeps each version filter apart, so
    /// a filtered scan never replays a version-blind one (or another
    /// version's).
    #[cfg(feature = "R5")]
    #[tokio::test]
    async fn an_export_jobs_scan_cache_is_keyed_by_version() {
        let scan = two_version_pool();
        let runner = InProcessSofRunner::new(scan.clone(), FhirVersion::R4, "test");
        let job = runner.for_export_job().expect("in-process job runner");
        let named = |version| ViewFilters {
            fhir_version: Some(version),
            ..Default::default()
        };

        for _ in 0..2 {
            assert_eq!(
                observation_ids(job.as_ref(), ViewFilters::default())
                    .await
                    .len(),
                4
            );
            assert_eq!(
                observation_ids(job.as_ref(), named(FhirVersion::R4)).await,
                ["r4-o0", "r4-o1"]
            );
            assert_eq!(
                observation_ids(job.as_ref(), named(FhirVersion::R5)).await,
                ["r5-o0", "r5-o1"]
            );
        }
        assert_eq!(
            *scan.scans.lock().unwrap(),
            [
                ("Observation".to_string(), None),
                ("Observation".to_string(), Some(FhirVersion::R4)),
                ("Observation".to_string(), Some(FhirVersion::R5)),
            ],
            "each (type, version) is read once and then replayed"
        );
    }

    /// A row cap shrinks the first scan batch, but later batches still grow,
    /// so a cap larger than one batch is reached and one smaller than a
    /// batch returns exactly that many rows.
    #[tokio::test]
    async fn limit_caps_rows_across_growing_batches() {
        let resources: Vec<Value> = (0..3000)
            .map(|i| {
                json!({
                    "resourceType": "Observation",
                    "id": format!("o{i}"),
                    "status": "final",
                    "code": {"text": "x"}
                })
            })
            .collect();
        let runner = InProcessSofRunner::new(StaticScan::of(resources), FhirVersion::R4, "test");

        for cap in [1usize, 50, 1500] {
            let ids = observation_ids(
                &runner,
                ViewFilters {
                    limit: Some(cap),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(ids.len(), cap, "limit {cap}");
        }
    }

    /// An invalid `ansi/type` tag is rejected up front, naming the column.
    #[tokio::test]
    async fn invalid_ansi_type_tag_is_rejected_naming_the_column() {
        let runner =
            InProcessSofRunner::new(StaticScan::of(vec![patient()]), FhirVersion::R4, "test");
        for (col, ty, tag) in [
            ("unknown_tag", "string", json!("NOT_A_TYPE")),
            ("incompat_tag", "decimal", json!("INT")),
            ("nonstring_tag", "string", json!(42)),
        ] {
            let view = json!({
                "resourceType": "ViewDefinition",
                "resource": "Patient",
                "status": "active",
                "select": [{"column": [{"name": col, "path": "id", "type": ty,
                    "tag": [{"name": "ansi/type", "value": tag}]}]}]
            });
            let err = match runner
                .run_view(&tenant(), view, ViewFilters::default())
                .await
            {
                Err(e) => e,
                Ok(_) => panic!("{col}: invalid tag accepted"),
            };
            // A non-string tag value fails in serde before the column is known.
            if col != "nonstring_tag" {
                assert!(err.to_string().contains(col), "{col}: {err}");
            }
        }
    }

    #[tokio::test]
    async fn in_process_runner_rejects_slice_and_reports_unsupported() {
        use crate::core::sof_runner::ViewSlice;

        let runner =
            InProcessSofRunner::new(StaticScan::of(vec![patient()]), FhirVersion::R4, "test");
        assert!(!runner.supports_slices());
        let bound_err = runner
            .peek_page_bound(&tenant(), "Patient", "", 10)
            .await
            .expect_err("peek_page_bound must error when slices are unsupported");
        assert!(matches!(bound_err, SofError::Uncompilable { .. }));

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let filters = ViewFilters {
            slice: Some(ViewSlice::Range {
                after: String::new(),
                through: "z".to_string(),
            }),
            ..Default::default()
        };
        let err = match runner.run_view(&tenant(), view.clone(), filters).await {
            Err(e) => e,
            Ok(_) => panic!("in-process runner must reject slice filters"),
        };
        assert!(matches!(err, SofError::Uncompilable { .. }));

        // Even a slice-capable in-process runner never supports cohort ID slices.
        let sliced_runner = InProcessSofRunner::new(
            SlicedStaticScan::of(vec![patient()]),
            FhirVersion::R4,
            "sliced-test",
        );
        assert!(sliced_runner.supports_slices());
        assert!(!sliced_runner.supports_cohort());
        assert_eq!(
            sliced_runner
                .cohort_resource_ids(
                    &tenant(),
                    FhirVersion::R4,
                    "Patient",
                    crate::core::sof_runner::CohortSource::FirstK {
                        k: 5,
                        stored_version: None,
                        since: None,
                    },
                    5,
                )
                .await
                .unwrap(),
            None
        );
        let ids_err = match sliced_runner
            .run_view(
                &tenant(),
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Ids(Arc::from(["p1".to_string()]))),
                    ..Default::default()
                },
            )
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("in-process runner must reject ViewSlice::Ids"),
        };
        assert!(matches!(ids_err, SofError::Uncompilable { .. }));
    }

    struct SlicedStaticScan {
        resources: Vec<Value>,
        delay_per_item: Option<Duration>,
        yielded: Arc<AtomicUsize>,
    }

    impl SlicedStaticScan {
        fn of(resources: Vec<Value>) -> Arc<Self> {
            Arc::new(Self {
                resources,
                delay_per_item: None,
                yielded: Arc::new(AtomicUsize::new(0)),
            })
        }

        fn with_delay(resources: Vec<Value>, delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                resources,
                delay_per_item: Some(delay),
                yielded: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    #[async_trait]
    impl ResourceScan for SlicedStaticScan {
        async fn scan_resources(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
        ) -> Result<ResourceStream, SofError> {
            let mut items: Vec<Value> = self
                .resources
                .iter()
                .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some(resource_type))
                .cloned()
                .collect();
            items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
            Ok(Box::pin(futures::stream::iter(items.into_iter().map(Ok))))
        }

        async fn read_resources(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
            ids: &[String],
        ) -> Result<Vec<Value>, SofError> {
            Ok(self
                .resources
                .iter()
                .filter(|r| {
                    r.get("resourceType").and_then(Value::as_str) == Some(resource_type)
                        && r.get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| ids.iter().any(|x| x == id))
                })
                .cloned()
                .collect())
        }

        fn supports_slices(&self) -> bool {
            true
        }

        async fn page_bound(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
            after: &str,
            max: usize,
            _budget: Option<Duration>,
        ) -> Result<PageBound, SofError> {
            let mut ids: Vec<String> = self
                .resources
                .iter()
                .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some(resource_type))
                .filter_map(|r| r.get("id").and_then(Value::as_str).map(String::from))
                .filter(|id| after.is_empty() || id.as_str() > after)
                .collect();
            ids.sort();
            let count = ids.len().min(max);
            let through = if count > 0 {
                Some(ids[count - 1].clone())
            } else {
                None
            };
            let has_more = ids.len() > max;
            Ok(PageBound {
                count,
                through,
                has_more,
            })
        }

        async fn scan_range(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
            _version: Option<FhirVersion>,
            after: &str,
            through: &str,
            _budget: Option<Duration>,
        ) -> Result<ResourceStream, SofError> {
            let mut items: Vec<Value> = self
                .resources
                .iter()
                .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some(resource_type))
                .filter(|r| {
                    r.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| (after.is_empty() || id > after) && id <= through)
                })
                .cloned()
                .collect();
            items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
            let delay = self.delay_per_item;
            let yielded = Arc::clone(&self.yielded);
            Ok(Box::pin(futures::stream::unfold(
                items.into_iter(),
                move |mut iter| {
                    let yielded = Arc::clone(&yielded);
                    async move {
                        let next = iter.next()?;
                        if let Some(d) = delay {
                            tokio::time::sleep(d).await;
                        }
                        yielded.fetch_add(1, Ordering::SeqCst);
                        Some((Ok(next), iter))
                    }
                },
            )))
        }
    }

    #[tokio::test]
    async fn in_process_runner_forwards_slices_and_job_cache_rejects_them() {
        let resources = vec![
            json!({"resourceType": "Patient", "id": "p1"}),
            json!({"resourceType": "Patient", "id": "p2"}),
            json!({"resourceType": "Patient", "id": "p3"}),
        ];
        let runner =
            InProcessSofRunner::new(SlicedStaticScan::of(resources), FhirVersion::R4, "test");
        assert!(runner.supports_slices());

        let b1 = runner
            .peek_page_bound(&tenant(), "Patient", "", 2)
            .await
            .expect("page 1");
        assert_eq!(
            b1,
            PageBound {
                count: 2,
                through: Some("p2".to_string()),
                has_more: true
            }
        );

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let rows: Vec<Value> = runner
            .run_view(
                &tenant(),
                view.clone(),
                ViewFilters {
                    slice: Some(ViewSlice::Range {
                        after: String::new(),
                        through: "p2".to_string(),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("slice run")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows, vec![json!({"id": "p1"}), json!({"id": "p2"})]);

        // Export job cache wraps the scan and must NOT advertise or accept slices.
        let export_runner = runner.for_export_job().expect("export runner");
        assert!(!export_runner.supports_slices());
        assert!(matches!(
            export_runner
                .peek_page_bound(&tenant(), "Patient", "", 2)
                .await,
            Err(SofError::Uncompilable { .. })
        ));
        let err = match export_runner
            .run_view(
                &tenant(),
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Range {
                        after: String::new(),
                        through: "p2".to_string(),
                    }),
                    ..Default::default()
                },
            )
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("export runner must reject slice filters"),
        };
        assert!(matches!(err, SofError::Uncompilable { .. }));
    }

    #[tokio::test]
    async fn in_process_statement_timeout_maps_deadline_to_timeout_error() {
        let resources: Vec<Value> = (0..20)
            .map(|i| json!({"resourceType": "Patient", "id": format!("p{i:02}")}))
            .collect();
        let scan = SlicedStaticScan::with_delay(resources, Duration::from_millis(25));
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test");
        let budgeted = runner
            .with_statement_timeout(Duration::from_millis(60))
            .expect("supports statement timeout");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let mut stream = budgeted
            .run_view(
                &tenant(),
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Range {
                        after: String::new(),
                        through: "p99".to_string(),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("stream opened");

        let mut saw_timeout = false;
        while let Some(item) = stream.next().await {
            if let Err(SofError::Timeout(_)) = item {
                saw_timeout = true;
                break;
            }
        }
        assert!(
            saw_timeout,
            "expected SofError::Timeout from expired budget"
        );
    }

    #[tokio::test]
    async fn dropping_in_process_stream_cancels_scan_task() {
        let resources: Vec<Value> = (0..50)
            .map(|i| json!({"resourceType": "Patient", "id": format!("p{i:02}")}))
            .collect();
        let scan = SlicedStaticScan::with_delay(resources, Duration::from_millis(20));
        let yielded = Arc::clone(&scan.yielded);
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let stream = runner
            .run_view(
                &tenant(),
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Range {
                        after: String::new(),
                        through: "p99".to_string(),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("stream opened");
        // Drop immediately before draining.
        drop(stream);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let count_after_drop = yielded.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            yielded.load(Ordering::SeqCst),
            count_after_drop,
            "scan task must stop polling after RowStream is dropped"
        );
        assert!(
            count_after_drop < 5,
            "expected scan to stop early, got {count_after_drop} yielded items"
        );
    }

    /// Regression test (F1): `InProcessSofRunner` must NOT impose the default
    /// `MAX_REPEAT_NODES_PER_RUN` (1,000,000) aggregate cap on non-sliced (or
    /// sliced) runs; `RunLimits` is installed only for cancellation/deadline.
    #[tokio::test]
    async fn repeat_view_exceeding_default_run_limits_node_cap_succeeds() {
        struct RepeatingTemplateScan {
            template: Value,
            copies: usize,
        }

        #[async_trait]
        impl ResourceScan for RepeatingTemplateScan {
            async fn scan_resources(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
            ) -> Result<ResourceStream, SofError> {
                let template = self.template.clone();
                let copies = self.copies;
                Ok(Box::pin(futures::stream::iter(
                    (0..copies).map(move |_| Ok(template.clone())),
                )))
            }

            async fn read_resources(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _ids: &[String],
            ) -> Result<Vec<Value>, SofError> {
                Ok(Vec::new())
            }
        }

        // 101 resources x 10,000 repeat nodes = 1,010,000 > MAX_REPEAT_NODES_PER_RUN (1,000,000).
        // Each resource stays within the per-traversal MAX_REPEAT_NODES (10,000)
        // limit, and only the last item carries an `answer` so output stays at
        // 101 rows while every item still charges `charge_repeat_node()`.
        let per_resource = helios_sof::MAX_REPEAT_NODES;
        let copies = (helios_sof::MAX_REPEAT_NODES_PER_RUN / per_resource) + 1;
        assert!(copies * per_resource > helios_sof::MAX_REPEAT_NODES_PER_RUN);

        let mut items = Vec::with_capacity(per_resource);
        for _ in 0..(per_resource - 1) {
            items.push(json!({"linkId": "x"}));
        }
        items.push(json!({"linkId": "last", "answer": [{"valueString": "ok"}]}));
        let template = json!({
            "resourceType": "QuestionnaireResponse",
            "id": "qr",
            "status": "completed",
            "item": items,
        });

        let scan = Arc::new(RepeatingTemplateScan { template, copies });
        let runner = InProcessSofRunner::new(scan, FhirVersion::R4, "test");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "QuestionnaireResponse",
            "status": "active",
            "select": [{
                "repeat": ["item"],
                "select": [{
                    "forEach": "answer",
                    "column": [{"name": "v", "path": "valueString"}]
                }]
            }]
        });

        let rows: Vec<Value> = runner
            .run_view(&tenant(), view, ViewFilters::default())
            .await
            .expect("stream opened")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.expect("repeat view over >1M aggregate nodes must succeed"))
            .collect();
        assert_eq!(rows.len(), copies);
    }
}
