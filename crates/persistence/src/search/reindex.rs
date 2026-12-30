//! $reindex Operation Implementation.
//!
//! Provides the ability to rebuild search indexes for existing resources
//! when new SearchParameters are added or when indexes need to be repaired.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, oneshot, watch};
use uuid::Uuid;

use crate::core::DeferredReindexContext;
use crate::core::bulk_submit_worker::ResumedRebuilds;
use crate::error::StorageResult;
use crate::tenant::TenantContext;
use crate::types::StoredResource;

use super::errors::ReindexError;
use super::reindex_checkpoint::{
    CheckpointProgress, CheckpointScope, CheckpointWalk, IndexState, IndexStates,
    ReindexCheckpoint, StreamCheckpoint, checkpoint_fingerprint,
};
use super::reindex_stats::{
    JobSummary, OUTCOME_CANCELLED, OUTCOME_COMPLETED, OUTCOME_FAILED, PageRecord, PhaseMillis,
    ProgressSnapshot, RecordedPage, ReindexRunStats, TypeStarted, TypeSummary, millis, per_second,
};

/// Audit event helpers for reindex operations.
pub mod audit {
    use helios_audit::{AuditAction, AuditEventBuilder, AuditSink};

    /// Record an audit event for a reindex lifecycle event.
    ///
    /// Call this at reindex start, completion, or cancellation.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_reindex_event(
        sink: &dyn AuditSink,
        source_observer: &str,
        agent: Option<&str>,
        tenant: Option<&str>,
        job_id: &str,
        phase: &str,
        resource_types: &[String],
        resources_processed: u64,
        outcome: &str,
    ) {
        let mut builder = AuditEventBuilder::new(source_observer)
            .event_type(
                "http://terminology.hl7.org/CodeSystem/audit-event-type",
                "object",
            )
            .action(AuditAction::Execute)
            .outcome(outcome)
            .detail("audit-operation", "reindex")
            .detail("job-id", job_id)
            .detail("phase", phase)
            .detail("resources-processed", resources_processed.to_string());
        if !resource_types.is_empty() {
            builder = builder.detail("resource-types", resource_types.join(","));
        }
        if let Some(a) = agent {
            builder = builder.agent(a, None, true);
        }
        if let Some(t) = tenant {
            builder = builder.tenant(t);
        }
        sink.record(builder.build()).await;
    }

    #[cfg(test)]
    mod tests {
        use helios_audit::{AuditAction, AuditEventBuilder};

        #[test]
        fn test_reindex_event_includes_resources_processed() {
            let event = AuditEventBuilder::new("Device/hfs")
                .event_type(
                    "http://terminology.hl7.org/CodeSystem/audit-event-type",
                    "object",
                )
                .action(AuditAction::Execute)
                .outcome("0")
                .detail("audit-operation", "reindex")
                .detail("job-id", "reindex-1")
                .detail("phase", "complete")
                .detail("resources-processed", "500")
                .build();
            let details = event.entity.as_ref().unwrap()[0].detail.as_ref().unwrap();
            assert_eq!(details.len(), 4);
            assert_eq!(
                details[3].r#type.value.as_deref(),
                Some("resources-processed")
            );
        }
    }
}

/// A page of resources for reindexing.
#[derive(Debug, Default)]
pub struct ResourcePage {
    /// The resources in this page.
    pub resources: Vec<StoredResource>,
    /// Cursor for the next page (None if this is the last page).
    ///
    /// A source must derive it from the rows it *scanned*, not from the
    /// resources it managed to decode: a row reported in [`Self::skipped`]
    /// still advances the cursor, so one unreadable row never ends the
    /// pagination of its type.
    pub next_cursor: Option<String>,
    /// Rows the source read but could not turn into a [`StoredResource`]
    /// (unparseable content or timestamp). The reindex records each one as a
    /// permanent per-resource error instead of dropping it silently (#1125).
    pub skipped: Vec<SkippedResource>,
}

/// A stored row a [`ReindexSource`] read but could not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedResource {
    /// The logical id of the row that could not be decoded.
    pub resource_id: String,
    /// Why it could not be decoded.
    pub reason: String,
}

/// What one writer measured while rebuilding one page, reported through
/// [`ReindexTarget::write_search_entries_page_timed`] (#1403). A writer adds to
/// it as each phase completes, so a page that fails part-way still reports the
/// phases it finished. A writer that does not measure leaves it zero; the driver
/// still times the whole call itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReindexPageStats {
    /// Search-parameter extraction and building the page's index entries.
    pub extract: Duration,
    /// Removing the page's stale entries (every delete command of the page,
    /// including a failed one). MongoDB also books here its read of the rows
    /// the page replaces, and deletes them after the page's inserts (#2424).
    pub delete: Duration,
    /// Writing the page's new entries (every insert command of the page,
    /// including a failed one).
    pub insert: Duration,
    /// Stale entries the successful deletes removed.
    pub deleted_entries: u64,
    /// Entries handed to insert commands that were issued, including any the
    /// backend then rejected.
    pub inserted_entries: u64,
    /// Insert commands issued, including any that failed.
    pub insert_commands: u64,
    /// Time the page's own thread spent blocked on database work: the
    /// overlapped path's join waits, or the serial path's awaited delete plus
    /// awaited insert. `None` means the writer did not measure it separately
    /// (#1403).
    pub db_wait: Option<Duration>,
    /// Extraction units the page ran; 1 on MongoDB's serial path (#1403).
    pub sub_batches: u64,
    /// Of `sub_batches`, how many ran on the rayon pool rather than inline (#1403).
    pub pool_sub_batches: u64,
    /// Inspecting leftover IDs, checking the written page and cleaning known
    /// stale rows. Concurrent-writer conflicts are reported, not guessed away.
    pub verify: Duration,
    /// Rows identified for cleanup or reported as unresolved during verification.
    /// Includes leftovers, superseded page rows and ambiguous concurrent rows.
    pub stale_rows_found: u64,
    /// Of `stale_rows_found`, rows left unresolved, including concurrent rows
    /// that cleanup cannot safely delete. Their resources are reported as failed.
    /// Missing expected IDs and changed versions are reported as errors, not rows.
    pub stale_rows_remaining: u64,
    /// Per-resource metadata writes the writer left out because the stored
    /// value already matched; MongoDB's `missing_params` (#2005). Zero for a
    /// writer that keeps no such metadata.
    pub metadata_updates_skipped: u64,
    /// Per-parameter extraction failures of the page's resources (#2002).
    pub parameter_failures: BTreeMap<String, ParameterFailureTally>,
}

impl ReindexPageStats {
    /// Time the page's thread waited on the database: the measured wait, or,
    /// for a writer that does not measure it, its busy delete + insert +
    /// verify time (the serial case) (#1403).
    pub fn db_wait_or_busy(&self) -> Duration {
        self.db_wait
            .unwrap_or(self.delete + self.insert + self.verify)
    }

    /// Adds every duration and count of `other` to this one.
    pub fn accumulate(&mut self, other: &ReindexPageStats) {
        let db_wait = match (self.db_wait, other.db_wait) {
            (None, None) => None,
            _ => Some(self.db_wait_or_busy() + other.db_wait_or_busy()),
        };
        self.extract += other.extract;
        self.delete += other.delete;
        self.insert += other.insert;
        self.deleted_entries += other.deleted_entries;
        self.inserted_entries += other.inserted_entries;
        self.insert_commands += other.insert_commands;
        self.sub_batches += other.sub_batches;
        self.pool_sub_batches += other.pool_sub_batches;
        self.verify += other.verify;
        self.stale_rows_found += other.stale_rows_found;
        self.stale_rows_remaining += other.stale_rows_remaining;
        self.metadata_updates_skipped += other.metadata_updates_skipped;
        merge_parameter_tallies(&mut self.parameter_failures, &other.parameter_failures);
        self.db_wait = db_wait;
    }

    /// Tallies one page's per-parameter extraction failures (#2002).
    pub fn record_parameter_failures(
        &mut self,
        failures: impl IntoIterator<Item = super::ExtractionFailure>,
    ) {
        tally_parameter_failures(&mut self.parameter_failures, failures);
    }
}

/// Identifies one resource of one type, for a reindex scoped to specific
/// resources rather than whole types (see [`ReindexRequest::resource_ids`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResourceRef {
    /// Resource type, e.g. `Provenance`.
    pub resource_type: String,
    /// Logical id.
    pub resource_id: String,
}

impl ResourceRef {
    /// Creates a reference to `resource_type/resource_id`.
    pub fn new(resource_type: impl Into<String>, resource_id: impl Into<String>) -> Self {
        Self {
            resource_type: resource_type.into(),
            resource_id: resource_id.into(),
        }
    }
}

/// Page size [`ReindexSource::fetch_resources_by_ids`]'s default
/// implementation scans with.
const FETCH_BY_IDS_SCAN_PAGE: u32 = 1000;

/// Resource ids `start <= id < end` of one type (#1739): `start` is included,
/// `end` is not. `None` leaves that side open. Ids compare as strings, byte
/// by byte, in every source that supports ranges: SQLite's `BINARY`
/// collation, MongoDB's simple collation and PostgreSQL's `COLLATE "C"`
/// (#1767) all order ids as [`Self::contains`] and
/// [`ReindexRequest::validate`] do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReindexIdRange {
    /// First id of the range (included), or `None` for no lower bound.
    pub start: Option<String>,
    /// Where the range stops (not included), or `None` for no upper bound.
    pub end: Option<String>,
}

impl ReindexIdRange {
    /// Whether `id` is in the range.
    pub fn contains(&self, id: &str) -> bool {
        self.start.as_deref().is_none_or(|start| id >= start)
            && self.end.as_deref().is_none_or(|end| id < end)
    }
}

/// A backend that can enumerate stored resources so they can be reindexed.
///
/// This is the *read* half of reindexing: where the resources come from. It is
/// split from [`ReindexTarget`] because the two capabilities do not line up
/// across our backends. S3 holds resources but has no search index of its own
/// (it is always paired with Elasticsearch), so it can be a source but never a
/// writer. Welding the two together is what previously forced `$reindex` to be
/// a SQL-only operation.
#[async_trait]
pub trait ReindexSource: Send + Sync {
    /// Lists all resource types that have resources in the tenant.
    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>>;

    /// Counts resources of a specific type.
    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64>;

    /// Estimates how many resources of `resource_type` this source will walk,
    /// when it can tell without reading them.
    ///
    /// Only an operation that opted into estimated totals asks
    /// ([`ReindexOperation::with_estimate_total`]). Its time-scoped
    /// (`updated_since`) runs then ask for one per type before their first
    /// page, so the job reports a total from the start without waiting on
    /// [`Self::count_resources`]: right after a large load an exact count of
    /// the window can outlast the rebuild it announces. The figure only sizes
    /// progress, and the run replaces it with what it processed when it
    /// completes, so it may be off in either direction.
    ///
    /// `Ok(None)`, the default, says the source has no cheap estimate; the
    /// driver then counts. An `Err` is logged and leaves the type's size
    /// unknown (`0`); unlike a failed count, it does not fail the run.
    async fn estimate_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<Option<u64>> {
        let _ = (tenant, resource_type);
        Ok(None)
    }

    /// Fetches a page of resources for reindexing.
    ///
    /// `cursor` is an opaque, backend-defined continuation token from the
    /// previous page; `None` starts from the beginning. The returned
    /// [`ResourcePage::next_cursor`] is `None` on the last page.
    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage>;

    /// Fetches a page bounded by resource count **and** by bytes of stored
    /// content, so a page of large resources is not one oversized read
    /// (`max_bytes` of `0` means no byte cap, #1125).
    ///
    /// The default ignores the cap, which is what every source did before it
    /// existed; a source that honours it must still return at least one
    /// resource, or the page loop cannot advance.
    async fn fetch_resources_page_capped(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ResourcePage> {
        let _ = max_bytes;
        self.fetch_resources_page(tenant, resource_type, cursor, limit)
            .await
    }

    /// Whether the reindex driver may fetch the page at `cursor` — the
    /// `next_cursor` of the page it is about to write — while it writes that
    /// page (#1403). Pages are still written one at a time, in fetch order,
    /// and a prefetched page a run no longer needs (cancellation, failure) is
    /// dropped unwritten. A source answers `false` for a cursor whose fetch
    /// must observe the previous page's writes (for example one that starts a
    /// catch-up round). `false` (the default) keeps the strictly serial
    /// fetch → write loop.
    fn may_prefetch_page(&self, cursor: &str) -> bool {
        let _ = cursor;
        false
    }

    /// [`Self::may_prefetch_page`] for an operation that opted into
    /// time-scoped parallelism (`HFS_REINDEX_TIME_SCOPED_PARALLEL`): the
    /// driver asks this method instead, and only then.
    ///
    /// The default gives the same answer, so a source prefetches alike with
    /// and without the opt-in. A source overrides it to allow prefetch only
    /// under the opt-in: PostgreSQL's time-scoped view does, and leaves its
    /// `may_prefetch_page` at `false`. MongoDB's time-scoped view, whose
    /// `may_prefetch_page` already allows a whole-type window, does not.
    fn may_prefetch_time_scoped_page(&self, cursor: &str) -> bool {
        self.may_prefetch_page(cursor)
    }

    /// Fetches the page at `cursor` ahead of time, while the driver is still
    /// writing the page whose `next_cursor` it is (#1403). The driver calls
    /// it only for a cursor that [`Self::may_prefetch_page`] accepted.
    /// `Ok(Some(page))` is that page. `Ok(None)` means the source will not run
    /// this fetch ahead of the write, because it would end a walk phase (for
    /// example an empty continuation query): the driver then fetches the same
    /// cursor with [`Self::fetch_resources_page_capped`] after the in-flight
    /// write has finished. A source must not log or change any state when it
    /// returns `Ok(None)`. The default runs the ordinary capped fetch.
    async fn fetch_resources_page_ahead(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: &str,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<Option<ResourcePage>> {
        self.fetch_resources_page_capped(tenant, resource_type, Some(cursor), limit, max_bytes)
            .await
            .map(Some)
    }

    /// Fetches the current, non-deleted resources of `resource_type` whose
    /// ids are in `ids`.
    ///
    /// Ids that no longer exist (deleted since they were recorded) are simply
    /// absent from the result; order is unspecified. The default scans the
    /// type with [`Self::fetch_resources_page`] and filters, stopping once
    /// every id has been found — correct for every source, but linear in the
    /// size of the type. Sources that can look resources up by id should
    /// override it.
    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        let mut wanted: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut found = Vec::with_capacity(wanted.len());
        let mut cursor: Option<String> = None;
        while !wanted.is_empty() {
            let page = self
                .fetch_resources_page(
                    tenant,
                    resource_type,
                    cursor.as_deref(),
                    FETCH_BY_IDS_SCAN_PAGE,
                )
                .await?;
            for resource in page.resources {
                if wanted.remove(resource.id()) {
                    found.push(resource);
                }
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(found)
    }

    /// Returns a view of this source that reads only ids in `range`, for
    /// every count, page, prefetched page and catch-up read (#1739). The
    /// default refuses, so a source without range support fails the request
    /// rather than reindexing the whole type.
    fn with_id_range(
        self: Arc<Self>,
        range: ReindexIdRange,
    ) -> StorageResult<Arc<dyn ReindexSource>> {
        let _ = range;
        Err(crate::error::BackendError::UnsupportedCapability {
            backend_name: "reindex source".to_string(),
            capability: "id-range reindex".to_string(),
        }
        .into())
    }

    /// Up to `streams − 1` distinct ids, in ascending byte order, that split
    /// `resource_type` into `streams` id ranges of roughly equal size, for a
    /// run that rebuilds one type on several page streams at once
    /// ([`ReindexRequest::streams`]). The driver turns them into
    /// `[None, b₁)`, `[b₁, b₂)`, …, `[bₙ, None)` and reads each through
    /// [`Self::with_id_range`]. An empty vector keeps the type on one
    /// stream: what a source without range support returns (the default),
    /// and what a splitting source returns for a type of fewer than
    /// `streams × min_per_stream` live resources, where the split would cost
    /// more than it saves. Only balance is at stake — any boundaries give
    /// the same index, since every live resource of the type falls in
    /// exactly one range.
    async fn id_range_boundaries(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        streams: usize,
        min_per_stream: u64,
    ) -> StorageResult<Vec<String>> {
        let _ = (tenant, resource_type, streams, min_per_stream);
        Ok(Vec::new())
    }

    /// Returns a view of this source that reads only resources whose
    /// `last_updated` is at or after `since`, for every count and page
    /// (#945 L3: the deferred rebuild after a manifest walks what the
    /// manifest wrote, not its whole types). The default refuses, so a
    /// source without a time index (S3) fails the request rather than
    /// silently paging the whole type; the automatic coordinator catches
    /// that refusal and widens its own run to the whole types.
    fn with_updated_since(
        self: Arc<Self>,
        since: DateTime<Utc>,
    ) -> StorageResult<Arc<dyn ReindexSource>> {
        let _ = since;
        Err(crate::error::BackendError::UnsupportedCapability {
            backend_name: "reindex source".to_string(),
            capability: "time-scoped reindex".to_string(),
        }
        .into())
    }

    /// Splits `resource_type` into up to `streams` disjoint sub-sources that
    /// partition every live resource this source would yield for
    /// `resource_type`, each runnable concurrently on its own page stream.
    ///
    /// An empty vector tells the driver to fall back to
    /// [`Self::id_range_boundaries`] (or a single stream when that is also
    /// empty). Sources that page in `last_updated` order — such as time-scoped
    /// views — override this to partition by disjoint half-open timestamp
    /// windows, preserving sequential heap locality while enabling multi-stream
    /// parallelism.
    async fn stream_partitions(
        self: Arc<Self>,
        tenant: &TenantContext,
        resource_type: &str,
        streams: usize,
        min_per_stream: u64,
    ) -> StorageResult<Vec<Arc<dyn ReindexSource>>> {
        let _ = (tenant, resource_type, streams, min_per_stream);
        Ok(Vec::new())
    }

    /// Reports whether every live resource of `resource_type` has
    /// `last_updated >= since`, enabling O(1) detection of whole-type coverage
    /// on time-scoped runs (e.g., an initial corpus load). Returns `Ok(None)`
    /// when the source does not expose a cheap time-index probe.
    async fn covers_all_since(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> StorageResult<Option<bool>> {
        let _ = (tenant, resource_type, since);
        Ok(None)
    }

    /// Reports whether `(tenant, resource_types, since)` covers every live
    /// resource across EVERY resource type and EVERY tenant in the store,
    /// enabling safe global bulk index drop/rebuild on time-scoped initial
    /// loads. Returns `Ok(None)` when the source cannot prove whole-store
    /// coverage cheaply.
    async fn covers_all_store_since(
        &self,
        tenant: &TenantContext,
        resource_types: &[String],
        since: DateTime<Utc>,
    ) -> StorageResult<Option<bool>> {
        let _ = (tenant, resource_types, since);
        Ok(None)
    }

    /// Refreshes the statistics the store plans searches with, once a rebuild
    /// is over: of whole types when the run ends, of named resources when the
    /// automatic driver has no more of them queued. Best-effort: a failure is
    /// logged and does not fail the rebuild. The default does nothing.
    ///
    /// Without `force` the store may keep statistics it finds usable, because
    /// refreshing those of a large store takes far longer than a small rebuild.
    /// It cannot tell every stale one, so a large rebuild forces it, and so does the
    /// last of those a restarted server resumes.
    ///
    /// On the source because it is the primary, which still answers part of a
    /// search when only Elasticsearch is a [`ReindexTarget`]. A source that
    /// wraps another has to forward it.
    async fn refresh_planner_statistics(&self, force: bool) {
        let _ = force;
    }
}

/// A backend that maintains a search index which can be rebuilt.
///
/// This is the *write* half of reindexing: where the extracted search-parameter
/// values go. A composite deployment has more than one — the SQL primary's
/// `search_index` table *and* the Elasticsearch index — which is why
/// [`ReindexOperation`] holds a `Vec` of these rather than a single storage
/// handle. Rebuilding only the primary's index on a deployment where
/// Elasticsearch serves search would leave search untouched by `$reindex`.
#[async_trait]
pub trait ReindexTarget: Send + Sync {
    /// Deletes this writer's search index entries for a single resource, and
    /// returns how many were removed.
    ///
    /// This is a real delete in every writer, Elasticsearch included: it is
    /// what a run named by resource IDs with `clearExisting` uses to clear its
    /// scope, and there a named resource may be gone from the source (so the
    /// rebuild never overwrites it) or may have dropped a `contained[]` entry
    /// (#1629). A writer whose page rebuild replaces documents wholesale need
    /// not call this from [`Self::write_search_entries_page`].
    async fn delete_search_entries(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource_id: &str,
    ) -> StorageResult<u64>;

    /// Deletes this writer's search index entries for each of `resource_ids`
    /// of one type, and returns how many were removed in total — the clear of a
    /// run named by resource IDs with `clearExisting` (#1624).
    ///
    /// The default calls [`Self::delete_search_entries`] once per ID and stops
    /// at the first error. A writer that can delete many resources in one
    /// request (Elasticsearch) overrides it.
    async fn delete_search_entries_for_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource_ids: &[String],
    ) -> StorageResult<u64> {
        let mut total = 0;
        for id in resource_ids {
            total += self
                .delete_search_entries(tenant, resource_type, id)
                .await?;
        }
        Ok(total)
    }

    /// Writes this writer's search index entries for a single resource, and
    /// returns how many entries were written.
    ///
    /// Takes the whole [`StoredResource`] rather than just the JSON body
    /// because Elasticsearch's indexed document carries `version_id` and
    /// `fhir_version`, neither of which is reliably recoverable from the raw
    /// resource JSON.
    ///
    /// PostgreSQL treats the supplied resource as an identity only. It locks
    /// that identity, reads the current stored row and current SearchParameter
    /// definitions, then atomically replaces its search and FTS entries. A
    /// deleted or absent identity clears stale entries and returns zero. Code
    /// that needs to append arbitrary extracted rows must use the low-level
    /// writer under its own transaction, locking, and freshness guarantees.
    async fn write_search_entries(
        &self,
        tenant: &TenantContext,
        resource: &StoredResource,
    ) -> StorageResult<usize>;

    /// Clears every search index entry this writer holds for a tenant, and
    /// returns how many were removed.
    ///
    /// Implementations MUST scope the deletion to `tenant` and nothing else.
    async fn clear_search_index(&self, tenant: &TenantContext) -> StorageResult<u64>;

    /// Clears only the requested resource types, or the whole tenant for `None`.
    /// An empty list clears nothing. A writer without scoped clearing refuses a
    /// scoped request rather than erasing types the run will not rebuild.
    async fn clear_search_index_for_types(
        &self,
        tenant: &TenantContext,
        resource_types: Option<&[String]>,
    ) -> StorageResult<u64> {
        if resource_types.is_some_and(|types| types.is_empty()) {
            return Ok(0);
        }
        if resource_types.is_some() {
            return Err(crate::error::BackendError::UnsupportedCapability {
                backend_name: "reindex target".to_string(),
                capability: "type-scoped search-index clearing".to_string(),
            }
            .into());
        }
        self.clear_search_index(tenant).await
    }

    /// How many page streams this writer accepts at once from one run
    /// ([`ReindexRequest::streams`]): the driver runs at most the smallest
    /// answer over a run's writers. `1` (the default) keeps pages strictly
    /// serial, which is what a writer that serialises on one lock needs
    /// (SQLite's `IMMEDIATE` transactions). A writer whose own concurrency is
    /// bounded elsewhere answers that bound (PostgreSQL its admission width);
    /// one that no-ops because search is offloaded answers `usize::MAX`, so
    /// it never caps the writer that does the work.
    fn max_streams(&self) -> usize {
        1
    }

    /// Whether the driver should stand back for a few milliseconds between
    /// two page writes so a foreground writer parked on this writer's lock
    /// can run (#1185). `true` (the default) keeps that gap for every writer
    /// that has not said otherwise; only SQLite's single `IMMEDIATE` writer
    /// needs it, and PostgreSQL, MongoDB and Elasticsearch — whose writes
    /// hold no process-wide lock — answer `false`. The driver yields when any
    /// writer of the run asks.
    fn wants_page_yield(&self) -> bool {
        true
    }

    /// Called once when a run rebuilt every resource of `coverage` with no
    /// error, just before the job is reported `Completed`. Not called for a
    /// run that recorded an error, or whose scope leaves resources of its
    /// types out (named resources, an id range, named parameters,
    /// `clearOnly`, `metadataOnly`). A writer whose index rows depend on a
    /// complete rebuild (the MongoDB `tuple_code` of token+quantity
    /// composites) records it here. Failures are the writer's to log.
    /// Default: nothing.
    async fn reindex_run_completed(&self, _tenant: &TenantContext, _coverage: ReindexCoverage<'_>) {
    }

    /// Captures the committed `search_index_dirty` marker IDs that a clean
    /// completion of this reindex run is eligible to clear.
    ///
    /// Called **before** listing resource types or scanning page 1 so any
    /// unindexed write that commits concurrently with or after the scan is
    /// excluded from the snapshot and survives [`Self::clear_dirty_index_snapshot`].
    async fn capture_dirty_index_snapshot(
        &self,
        _tenant: &TenantContext,
        _coverage: ReindexCoverage<'_>,
        _updated_since: Option<DateTime<Utc>>,
    ) -> Vec<i64> {
        Vec::new()
    }

    /// Removes only the `search_index_dirty` marker IDs returned by
    /// [`Self::capture_dirty_index_snapshot`], called only when the run
    /// completes cleanly with zero errors.
    async fn clear_dirty_index_snapshot(&self, _tenant: &TenantContext, _ids: &[i64]) {}

    /// Lists one page of the resource ids this writer holds index entries for,
    /// within one type: the ids of top-level entries and the ids of the
    /// containers of contained entries (those are indexed under the container's
    /// type and id). Returns the ids and the cursor of the next page, `None`
    /// when this was the last.
    ///
    /// The cursor is opaque: pass back what the previous call returned. This is
    /// how a `clearExisting` run finds orphans — index entries of resources no
    /// longer in the source — once the rebuild has completed (#2278), without
    /// having emptied the index before it. A writer that cannot list its index
    /// keeps the default, and the run skips its orphan sweep with a warning.
    async fn list_indexed_resource_ids_page(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
        _cursor: Option<&str>,
        _limit: u32,
    ) -> StorageResult<(Vec<String>, Option<String>)> {
        Err(crate::error::BackendError::UnsupportedCapability {
            backend_name: "reindex target".to_string(),
            capability: "listing indexed resource ids".to_string(),
        }
        .into())
    }

    /// Whether [`Self::write_search_entries_page`] replaces *all* of a
    /// resource's existing entries (including its contained entries). A
    /// `clearExisting` run no longer empties the index first (#2278), so for a
    /// writer that answers `false` the driver calls
    /// [`Self::clear_stale_entries_for_live_resources`] before writing the page.
    /// Elasticsearch answers `false`: it upserts documents by `_id` and would
    /// keep the document of a dropped `contained[]` entry.
    fn page_write_replaces_all_entries(&self) -> bool {
        true
    }

    /// Removes stale entries belonging to live `resources` that
    /// [`Self::write_search_entries_page`] would leave behind during a
    /// `clearExisting` run (such as dropped `contained[]` documents), without
    /// deleting the resources' own live documents when the page write upserts
    /// them in place.
    ///
    /// The default delegates to [`Self::delete_search_entries_for_resources`]
    /// when [`Self::page_write_replaces_all_entries`] is `false` and is a no-op
    /// otherwise.
    async fn clear_stale_entries_for_live_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resources: &[StoredResource],
    ) -> StorageResult<u64> {
        if self.page_write_replaces_all_entries() || resources.is_empty() {
            return Ok(0);
        }
        let ids: Vec<String> = resources.iter().map(|r| r.id().to_string()).collect();
        self.delete_search_entries_for_resources(tenant, resource_type, &ids)
            .await
    }

    /// Which physical index this writer keeps `resource_type` in and how far it
    /// was written, if that index can be lost, replaced or set back without the
    /// store that keeps the rebuild's checkpoint taking part (#4342). Every write
    /// acknowledged before the call is counted. A writer that creates the index
    /// on demand creates it here, so that the answer holds for the pages written
    /// next.
    ///
    /// `None`, the default, is for an index next to the checkpoint: they are lost
    /// and restored together.
    async fn index_state(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
    ) -> StorageResult<Option<IndexState>> {
        Ok(None)
    }

    /// Enters bulk index rebuild mode for a run that asked for it
    /// (`ReindexRequest::bulk_index_rebuild`): a writer that maintains
    /// secondary indexes row by row may drop them here and build them in
    /// [`Self::end_bulk_index_rebuild`], which the driver calls on every exit
    /// path of the run — completion, failure and cancellation alike. Nested
    /// runs are the writer's business (SQLite reference-counts). The default
    /// does nothing, which is right for a writer whose index *is* the
    /// document (Elasticsearch).
    async fn begin_bulk_index_rebuild(&self) -> StorageResult<()> {
        Ok(())
    }

    /// Leaves bulk index rebuild mode; see [`Self::begin_bulk_index_rebuild`].
    async fn end_bulk_index_rebuild(&self) -> StorageResult<()> {
        Ok(())
    }

    /// Builds the indexes an earlier run dropped and could not build again,
    /// without dropping any. For a run that asked for bulk index rebuild mode
    /// and does not enter it: the retry of a run whose
    /// [`Self::end_bulk_index_rebuild`] failed has no page left to write, and
    /// must not complete over missing indexes (#4342).
    async fn restore_bulk_indexes(&self) -> StorageResult<()> {
        Ok(())
    }

    /// Rebuilds a whole page of resources — delete each one's stale entries,
    /// write fresh ones — returning a per-resource result of entries written,
    /// in input order.
    ///
    /// The default loops the per-resource methods and is what every writer
    /// got before pages existed. Backends whose per-resource writes each pay
    /// an autocommit (SQLite: 15–30 index rows *and* an FTS row per resource,
    /// each its own implicit transaction) override this to wrap the page in
    /// one transaction — the reindex-side counterpart of the #815 batch
    /// ingest, and what keeps the fast-load rebuild (#903) from giving back
    /// the throughput the deferred ingest won.
    /// PostgreSQL may split this input into bounded concurrent write groups;
    /// its result vector still has exactly one slot per input occurrence in
    /// input order. Pages are still written one at a time, in fetch order;
    /// the next page may already be fetching while this call is still
    /// running, when the source's `may_prefetch_page` allows it (#1403).
    ///
    /// The reindex driver calls [`Self::write_search_entries_page_timed`], whose
    /// default delegates here.
    async fn write_search_entries_page(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
    ) -> Vec<StorageResult<usize>> {
        let mut results = Vec::with_capacity(resources.len());
        for resource in resources {
            let deleted = self
                .delete_search_entries(tenant, resource.resource_type(), resource.id())
                .await;
            match deleted {
                Ok(_) => results.push(self.write_search_entries(tenant, resource).await),
                Err(e) => results.push(Err(e)),
            }
        }
        results
    }

    /// Like [`Self::write_search_entries_page`], also reporting where the
    /// writer's time went (#1403). The reindex driver calls this one; `stats`
    /// arrives zeroed and the writer adds to it as each phase completes. The
    /// default measures nothing and delegates, so a writer that does not
    /// override it behaves exactly as before. A writer that overrides this
    /// MUST implement `write_search_entries_page` as a delegate to it (with a
    /// throwaway `ReindexPageStats`), so the driver's path and direct callers
    /// (the composite ingest sink) can never diverge.
    async fn write_search_entries_page_timed(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        stats: &mut ReindexPageStats,
    ) -> Vec<StorageResult<usize>> {
        let _ = stats;
        self.write_search_entries_page(tenant, resources).await
    }

    /// Writes a page the primary just stored, for composite secondary sync
    /// rather than a rebuild. The default delegates to
    /// [`Self::write_search_entries_page`]. Elasticsearch overrides it so the
    /// page goes out under the ordinary write refresh policy, not the
    /// rebuild's: `HFS_ELASTICSEARCH_REINDEX_REFRESH=false` must not cost a
    /// transaction bundle its read-your-writes search.
    async fn write_synced_entries_page(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
    ) -> Vec<StorageResult<usize>> {
        self.write_search_entries_page(tenant, resources).await
    }

    /// Whether this writer keeps per-resource search metadata that a
    /// metadata-only run can rewrite on its own
    /// ([`ReindexRequest::metadata_only`], #2008). MongoDB's `missing_params`
    /// is the only such metadata today; the default is `false`, and a
    /// metadata-only run skips a writer that says so.
    fn supports_search_metadata(&self) -> bool {
        false
    }

    /// Recomputes and writes only the per-resource search metadata of a page,
    /// leaving the search index itself untouched (#2008). Returns one result
    /// per resource, in input order, and how many resources had their
    /// metadata written. A resource whose stored version is no longer the one
    /// in `resources` is left alone: the write that superseded it wrote its
    /// own metadata. With `skip_existing`, a resource whose metadata is
    /// already current is left alone too.
    ///
    /// Called only on a writer whose [`Self::supports_search_metadata`] is
    /// `true`; the default refuses every resource.
    async fn write_search_metadata_page(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        skip_existing: bool,
    ) -> (Vec<StorageResult<()>>, u64, Vec<super::ExtractionFailure>) {
        let _ = (tenant, skip_existing);
        let results = resources
            .iter()
            .map(|_| {
                Err(crate::error::BackendError::UnsupportedCapability {
                    backend_name: "reindex target".to_string(),
                    capability: "metadata-only reindex".to_string(),
                }
                .into())
            })
            .collect();
        (results, 0, Vec::new())
    }
}

/// A backend that is both a [`ReindexSource`] and a [`ReindexTarget`] —
/// i.e. one that can reindex itself standalone (SQLite, PostgreSQL, MongoDB).
///
/// Blanket-implemented, so backends implement the two halves and get this for
/// free. It exists so `ReindexOperation::new` can take a single handle for the
/// common standalone case.
pub trait ReindexableStorage: ReindexSource + ReindexTarget {}

impl<T: ReindexSource + ReindexTarget> ReindexableStorage for T {}

/// What a completed `$reindex` rebuilt in full, every resource and every
/// parameter, with no error ([`ReindexTarget::reindex_run_completed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReindexCoverage<'a> {
    /// Every type of the tenant.
    Tenant,
    /// Every resource of these types.
    Types(&'a [String]),
}

/// Request to start a reindex operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReindexRequest {
    /// Target resource types (None = all types).
    pub resource_types: Option<Vec<String>>,

    /// Specific SearchParameter URLs to reindex (None = all active).
    pub search_param_urls: Option<Vec<String>>,

    /// Batch size for processing resources.
    #[serde(default = "default_batch_size")]
    pub batch_size: u32,

    /// Whether to drop the index entries of resources that no longer exist.
    ///
    /// The index is NOT emptied first (#2278): each resource's entries are
    /// replaced as its page is rebuilt, and when the run completes a final
    /// sweep removes the entries of resources the source no longer holds. A
    /// run that crashes, is cancelled or fails therefore leaves the old index
    /// in place (at worst with stale rows for deleted resources) instead of an
    /// empty scope. A run named by resource ids removes the entries of the
    /// named ids the source no longer holds as it goes.
    #[serde(default)]
    pub clear_existing: bool,

    /// Empty the run's scope and complete without rebuilding it (#1739).
    ///
    /// Destructive by design: the scope is empty until a later rebuild (for
    /// example by id ranges) refills it, and a failure part-way through
    /// clearing several writers leaves the earlier ones cleared. The failure
    /// message and log name the writers already cleared.
    #[serde(default)]
    pub clear_only: bool,

    /// Recompute and write only each resource's search metadata (MongoDB's
    /// `missing_params`), with the same extraction and version guard as a
    /// rebuild, and leave the search index untouched (#2008). Runs only on
    /// writers whose [`ReindexTarget::supports_search_metadata`] is `true`.
    #[serde(default)]
    pub metadata_only: bool,

    /// With [`Self::metadata_only`], leave alone the resources whose metadata
    /// is already current, so only missing, unstamped or stale metadata is
    /// written (#2008). Every resource in scope is still read and extracted.
    #[serde(default)]
    pub skip_existing_metadata: bool,

    /// First resource id to reindex (included). Requires exactly one
    /// resource type (#1739).
    #[serde(default)]
    pub id_start: Option<String>,

    /// Resource id where the run stops (not included). Requires exactly one
    /// resource type (#1739).
    #[serde(default)]
    pub id_end: Option<String>,

    /// Bulk index rebuild: writers that support it drop their value indexes
    /// for the duration of the run and build them once, sorted, at the end
    /// (see [`ReindexTarget::begin_bulk_index_rebuild`]). Much faster for a
    /// large load; search on the affected store is unindexed meanwhile.
    #[serde(default)]
    pub bulk_index_rebuild: bool,

    /// Specific resources to reindex (None = every resource of the selected
    /// types). When set, the run fetches exactly these resources instead of
    /// paging whole types, so a retry covers only what failed (#1125).
    #[serde(default)]
    pub resource_ids: Option<Vec<ResourceRef>>,

    /// Upper bound, in bytes of stored content, on one page of resources
    /// (`0` = no cap, only [`Self::batch_size`]).
    ///
    /// A page of 1,000 Synthea `Provenance` resources of ~108 KB each is
    /// ~108 MB held in memory before a single document goes on the wire.
    /// SQLite may exceed the cap by one resource; PostgreSQL and MongoDB
    /// never exceed it unless the page holds a single resource; every
    /// source returns at least one resource per page (#1125).
    #[serde(default)]
    pub batch_bytes: u64,

    /// Page streams per resource type: how many id ranges of a type the run
    /// fetches and writes at once. `0` (the default) lets the driver choose
    /// — half the machine's cores, at most [`MAX_AUTO_REINDEX_STREAMS`] — and
    /// any value is capped by the smallest [`ReindexTarget::max_streams`] of
    /// the run's writers, so SQLite's single writer always runs one stream.
    /// Types are still rebuilt one after another; a type too small to split
    /// (see [`ReindexSource::id_range_boundaries`]), a run with
    /// `idStart`/`idEnd`, and a run named by resource ids run one stream.
    /// Memory per run grows with the streams: each holds its page and the
    /// one it prefetches (both bounded by [`Self::batch_bytes`]).
    #[serde(default)]
    pub streams: u32,

    /// Rebuild only resources stored or updated at or after this instant
    /// (#945 L3). The deferred rebuild after a bulk-submit manifest sets it
    /// to the manifest's registration time less a safety margin, so it walks
    /// what that manifest wrote instead of its whole types, tenant-wide: a
    /// resource stamped earlier was indexed by its own write or by an
    /// earlier rebuild, so the index ends up identical and the run costs the
    /// manifest's size rather than the tenant's. The source scopes every
    /// page by `last_updated` (SQLite and PostgreSQL already page in that
    /// order; MongoDB starts its walk at a catch-up round floor), and its
    /// count too, which sizes the job unless the operation opted into an
    /// estimate ([`ReindexOperation::with_estimate_total`]). A source without a
    /// time index refuses the request ([`ReindexError::Unsupported`]); the
    /// automatic coordinator then falls back to the whole types. Cannot be
    /// combined with clearing, named resources, an id range or (unless the
    /// operation opts in via [`ReindexOperation::with_bulk_index_rebuild_since`])
    /// a bulk index rebuild.
    #[serde(default)]
    pub updated_since: Option<DateTime<Utc>>,
}

fn default_batch_size() -> u32 {
    100
}

impl Default for ReindexRequest {
    fn default() -> Self {
        Self {
            resource_types: None,
            search_param_urls: None,
            batch_size: default_batch_size(),
            clear_existing: false,
            clear_only: false,
            metadata_only: false,
            skip_existing_metadata: false,
            id_start: None,
            id_end: None,
            bulk_index_rebuild: false,
            resource_ids: None,
            batch_bytes: 0,
            streams: 0,
            updated_since: None,
        }
    }
}

impl ReindexRequest {
    /// Creates a new reindex request for all resources.
    pub fn all() -> Self {
        Self::default()
    }

    /// Creates a reindex request for specific resource types.
    pub fn for_types<I, S>(types: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            resource_types: Some(types.into_iter().map(Into::into).collect()),
            ..Self::default()
        }
    }

    /// Creates a reindex request for specific resources (see
    /// [`ReindexRequest::resource_ids`]). `resource_types` is set to the
    /// distinct types of `resources`, sorted.
    pub fn for_resources<I>(resources: I) -> Self
    where
        I: IntoIterator<Item = ResourceRef>,
    {
        let resources: Vec<ResourceRef> = resources.into_iter().collect();
        let types: BTreeSet<String> = resources.iter().map(|r| r.resource_type.clone()).collect();
        Self {
            resource_types: Some(types.into_iter().collect()),
            resource_ids: Some(resources),
            ..Self::default()
        }
    }

    /// Creates a reindex request for specific parameters.
    pub fn for_params<I, S>(urls: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            search_param_urls: Some(urls.into_iter().map(Into::into).collect()),
            ..Self::default()
        }
    }

    /// Sets the batch size.
    pub fn with_batch_size(mut self, size: u32) -> Self {
        self.batch_size = size;
        self
    }

    /// Enables clearing existing indexes.
    pub fn clear_existing(mut self) -> Self {
        self.clear_existing = true;
        self
    }

    /// Clears the run's scope without rebuilding it (see the field).
    pub fn clear_only(mut self) -> Self {
        self.clear_only = true;
        self
    }

    /// Writes only search metadata, not the search index (see the field).
    pub fn metadata_only(mut self) -> Self {
        self.metadata_only = true;
        self
    }

    /// With [`Self::metadata_only`], skips resources whose metadata is
    /// already current (see the field).
    pub fn skip_existing_metadata(mut self) -> Self {
        self.skip_existing_metadata = true;
        self
    }

    /// The id range this request selects, or `None` when it has no bounds.
    pub fn id_range(&self) -> Option<ReindexIdRange> {
        (self.id_start.is_some() || self.id_end.is_some()).then(|| ReindexIdRange {
            start: self.id_start.clone(),
            end: self.id_end.clone(),
        })
    }

    /// Rejects option combinations that cannot run as asked (#1739).
    /// [`ReindexOperation::start`] calls it before a job id is issued.
    pub fn validate(&self) -> Result<(), ReindexError> {
        self.validate_with_bulk_index_rebuild_since(false)
    }

    fn validate_with_bulk_index_rebuild_since(
        &self,
        allow_bulk_index_rebuild_since: bool,
    ) -> Result<(), ReindexError> {
        let invalid = |message: &str| {
            Err(ReindexError::InvalidRequest {
                message: message.to_string(),
            })
        };
        // `*` is not a resource type. In `search_index_dirty` it marks the
        // whole tenant, and a run over a list of types must never clear that.
        if self
            .resource_types
            .as_ref()
            .is_some_and(|types| types.iter().any(|t| t == "*"))
        {
            return invalid("'*' is not a resource type; omit the types to reindex every type");
        }
        if self.clear_only && self.resource_ids.is_some() {
            return invalid("clearOnly cannot be combined with named resources");
        }
        if self.clear_only && self.bulk_index_rebuild {
            return invalid("clearOnly cannot be combined with a bulk index rebuild");
        }
        if self.updated_since.is_some() {
            // Clearing a type and then rebuilding only part of it would lose
            // the rest; named resources and id ranges are scopes of their own;
            // dropping every value index for a slice of a type costs a pass
            // over the whole index (#945 L3) unless the operator explicitly
            // opts into `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE` (and the
            // run then finds its window covers the whole store).
            if self.clear_existing || self.clear_only {
                return invalid("updatedSince cannot be combined with clearExisting or clearOnly");
            }
            if self.resource_ids.is_some() {
                return invalid("updatedSince cannot be combined with named resources");
            }
            if self.id_range().is_some() {
                return invalid("updatedSince cannot be combined with idStart/idEnd");
            }
            if self.bulk_index_rebuild && !allow_bulk_index_rebuild_since {
                return invalid("updatedSince cannot be combined with a bulk index rebuild");
            }
        }
        if self.skip_existing_metadata && !self.metadata_only {
            return invalid("skipExistingMetadata requires metadataOnly");
        }
        if self.metadata_only {
            if self.clear_existing {
                return invalid("metadataOnly cannot be combined with clearExisting");
            }
            if self.clear_only {
                return invalid("metadataOnly cannot be combined with clearOnly");
            }
            if self.bulk_index_rebuild {
                return invalid("metadataOnly cannot be combined with a bulk index rebuild");
            }
        }
        if self.id_range().is_none() {
            return Ok(());
        }
        if self.clear_existing {
            return invalid("idStart/idEnd cannot be combined with clearExisting");
        }
        if self.clear_only {
            return invalid("idStart/idEnd cannot be combined with clearOnly");
        }
        if self.resource_ids.is_some() {
            return invalid("idStart/idEnd cannot be combined with named resources");
        }
        if self.bulk_index_rebuild {
            return invalid("idStart/idEnd cannot be combined with a bulk index rebuild");
        }
        if self.resource_types.as_ref().map(Vec::len) != Some(1) {
            return invalid("idStart/idEnd require exactly one resource type");
        }
        if self.id_start.as_deref() == Some("") || self.id_end.as_deref() == Some("") {
            return invalid("idStart/idEnd cannot be empty");
        }
        if let (Some(start), Some(end)) = (&self.id_start, &self.id_end)
            && start >= end
        {
            return invalid("idStart must be less than idEnd");
        }
        Ok(())
    }

    /// Sets the bulk index rebuild mode (see the field).
    pub fn with_bulk_index_rebuild(mut self, on: bool) -> Self {
        self.bulk_index_rebuild = on;
        self
    }

    /// Sets the byte cap of one page (see [`Self::batch_bytes`]).
    pub fn with_batch_bytes(mut self, bytes: u64) -> Self {
        self.batch_bytes = bytes;
        self
    }

    /// Sets the page streams per type (see [`Self::streams`]; `0` = auto).
    pub fn with_streams(mut self, streams: u32) -> Self {
        self.streams = streams;
        self
    }

    /// Scopes the run to resources stored or updated at or after `since`
    /// (see [`Self::updated_since`]); `None` keeps the whole types.
    pub fn with_updated_since(mut self, since: Option<DateTime<Utc>>) -> Self {
        self.updated_since = since;
        self
    }
}

/// Status of a reindex operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReindexStatus {
    /// Reindex is queued but not started.
    Queued,
    /// Reindex is currently running.
    InProgress,
    /// Reindex completed successfully.
    Completed,
    /// Reindex failed with an error.
    Failed,
    /// Reindex was cancelled.
    Cancelled,
}

impl ReindexStatus {
    /// Returns true if the job is still running.
    pub fn is_running(&self) -> bool {
        matches!(self, ReindexStatus::Queued | ReindexStatus::InProgress)
    }

    /// Returns true if the job has finished (success, failure, or cancelled).
    pub fn is_finished(&self) -> bool {
        matches!(
            self,
            ReindexStatus::Completed | ReindexStatus::Failed | ReindexStatus::Cancelled
        )
    }
}

/// Progress information for a reindex job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReindexProgress {
    /// Unique job identifier.
    pub job_id: String,

    /// The tenant the job rebuilds, so a per-tenant view (the dashboard's
    /// rebuild banner, #1065) can pick out its own jobs. `None` only on
    /// progress built without a tenant, such as one deserialized from before
    /// the field existed.
    #[serde(default)]
    pub tenant_id: Option<String>,

    /// Current status.
    pub status: ReindexStatus,

    /// Total number of resources to process.
    pub total_resources: u64,

    /// Number of resources processed so far.
    pub processed_resources: u64,

    /// Number of index entries created.
    pub entries_created: u64,

    /// Errors encountered during processing: the first
    /// [`MAX_REPORTED_RESOURCE_ERRORS`] failing resources, in full. Later
    /// failures are only counted ([`Self::errors_omitted`]), so the list does
    /// not grow with the number of failed resources. Use [`Self::error_count`]
    /// for the total.
    pub errors: Vec<ReindexProgressError>,

    /// Failures past the first [`MAX_REPORTED_RESOURCE_ERRORS`], which have no
    /// entry in [`Self::errors`].
    #[serde(default)]
    pub errors_omitted: u64,

    /// How many of [`Self::errors_omitted`] were permanent.
    #[serde(default)]
    pub omitted_permanent: u64,

    /// The resources behind the transient failures counted in
    /// [`Self::errors_omitted`], so the automatic retry can still name them.
    /// Holds at most [`MAX_RETRY_RESOURCES`] + 1 distinct entries: one past the
    /// limit is enough to know the retry has to widen to whole types. A
    /// resource that failed in two writers is kept once.
    #[serde(default)]
    pub omitted_retry_ids: BTreeSet<ResourceRef>,

    /// Types with at least one transient failure, listed or omitted.
    #[serde(default)]
    pub retry_types: BTreeSet<String>,

    /// When the job was started.
    pub started_at: Option<String>,

    /// When the job completed.
    pub completed_at: Option<String>,

    /// Error message if status is Failed.
    pub error_message: Option<String>,

    /// Current resource type being processed.
    pub current_resource_type: Option<String>,

    /// Whether the job rebuilt named resources
    /// ([`ReindexRequest::resource_ids`]) rather than whole types — the retry of
    /// an earlier job's transient failures. A clean resource-scoped job says
    /// nothing about the earlier job's permanent failures, so a per-tenant view
    /// must not let it clear them (#1125).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resource_scoped: bool,

    /// The `updatedSince` floor the job was scoped to, as RFC 3339, when it
    /// rebuilt only resources stored since then rather than its whole types
    /// (#945 L3) — the deferred rebuild after a manifest. Like a
    /// resource-scoped job, a clean time-scoped job says nothing about
    /// resources outside its scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_since: Option<String>,

    /// Whether the job wrote only search metadata
    /// ([`ReindexRequest::metadata_only`], #2008).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub metadata_only: bool,

    /// Resources whose search metadata a metadata-only job wrote.
    #[serde(default)]
    pub metadata_updated: u64,

    /// Index entries a `clearExisting` run's final sweep removed because their
    /// resource no longer exists in the source (#2278), summed over writers.
    #[serde(default)]
    pub orphans_removed: u64,
    /// Per-parameter extraction-failure warnings, keyed by parameter code
    /// (#2002). Warnings, not errors: the other parameters' rows were
    /// written and the resource is reported OK.
    #[serde(default)]
    pub parameter_warnings: BTreeMap<String, ParameterFailureTally>,
}

/// An error encountered during reindexing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReindexProgressError {
    /// Resource type.
    pub resource_type: String,
    /// Resource ID.
    pub resource_id: String,
    /// Error message.
    ///
    /// Only the first [`MAX_REPORTED_RESOURCE_ERRORS`] errors of a job are
    /// kept (see [`ReindexProgress::errors`]); `$reindex-status` lists them,
    /// and the log carries a rate-limited sample per type.
    pub error: String,
    /// Whether the failure was transient — the writer was unavailable, timed
    /// out, or asked to back off — so running the same work again may succeed.
    /// A permanent failure (a document the search backend rejects outright,
    /// such as one over Elasticsearch's nested-object limit, #1050) fails the
    /// same way on every rerun.
    #[serde(default = "retryable_by_default")]
    pub retryable: bool,
}

/// An error recorded without a classification keeps the retry it always had.
fn retryable_by_default() -> bool {
    true
}

/// Per-resource errors listed in [`ReindexProgress::to_parameters`]. The
/// status response stays bounded however many resources fail; `errorCount`
/// is always the full total.
const MAX_REPORTED_RESOURCE_ERRORS: usize = 100;

/// Pages in a row on which every resource failed transiently, after which a
/// run stops as failed instead of working through the rest of the store.
const MAX_CONSECUTIVE_FAILED_PAGES: u32 = 3;

/// Failing `Type/id`s named in the closing log line of an automatic generation
/// that ended with resource errors, permanent or transient.
const MAX_LOGGED_RESOURCE_ERRORS: usize = 5;

/// Per-resource failures logged at `warn` for one resource type of one run;
/// the rest are only counted, and summarized when the type ends.
const MAX_WARNED_RESOURCE_FAILURES_PER_TYPE: u64 = 20;

/// Logs a run's per-resource failures: each one by `Type/id` up to
/// [`MAX_WARNED_RESOURCE_FAILURES_PER_TYPE`] per type, then one summary per
/// type. Transient failures are named exactly like permanent ones, so a
/// transport outage is as diagnosable from the log as a rejected document.
struct ResourceFailureLog {
    job_id: String,
    tenant_id: String,
    resource_type: Option<String>,
    failed: u64,
    transient: u64,
}

impl ResourceFailureLog {
    fn new(job_id: &str, tenant: &TenantContext) -> Self {
        Self {
            job_id: job_id.to_string(),
            tenant_id: tenant.tenant_id().to_string(),
            resource_type: None,
            failed: 0,
            transient: 0,
        }
    }

    /// Closes the previous type's summary and starts counting `resource_type`.
    fn start_type(&mut self, resource_type: &str) {
        self.finish_type();
        self.resource_type = Some(resource_type.to_string());
    }

    fn record(&mut self, resource_type: &str, resource_id: &str, error: &str, retryable: bool) {
        self.failed += 1;
        if retryable {
            self.transient += 1;
        }
        if self.failed <= MAX_WARNED_RESOURCE_FAILURES_PER_TYPE {
            tracing::warn!(
                tenant = %self.tenant_id,
                job_id = %self.job_id,
                resource_type,
                resource_id,
                retryable,
                error,
                "reindex could not index a resource"
            );
        }
    }

    /// Emits the summary of the type being counted, if it had failures.
    fn finish_type(&mut self) {
        if let Some(resource_type) = self.resource_type.take()
            && self.failed > 0
        {
            tracing::warn!(
                tenant = %self.tenant_id,
                job_id = %self.job_id,
                resource_type = %resource_type,
                failed = self.failed,
                transient = self.transient,
                permanent = self.failed - self.transient,
                not_logged = self.failed.saturating_sub(MAX_WARNED_RESOURCE_FAILURES_PER_TYPE),
                "reindex left resources of this type unindexed (every failure is listed by $reindex-status for this job)"
            );
        }
        self.failed = 0;
        self.transient = 0;
    }
}

/// Whether a writer's error is transient: the conditions the REST layer answers
/// with `503` or `504`, where the backend never judged the resource itself.
fn is_transient_error(error: &crate::error::StorageError) -> bool {
    use crate::error::{BackendError, StorageError};
    matches!(
        error,
        StorageError::Backend(
            BackendError::Unavailable { .. }
                | BackendError::ConnectionFailed { .. }
                | BackendError::PoolExhausted { .. }
                | BackendError::Timeout { .. }
        )
    )
}

impl ReindexProgress {
    /// Creates a new progress tracker for a job.
    pub fn new(job_id: impl Into<String>) -> Self {
        Self {
            job_id: job_id.into(),
            tenant_id: None,
            status: ReindexStatus::Queued,
            total_resources: 0,
            processed_resources: 0,
            entries_created: 0,
            errors: Vec::new(),
            errors_omitted: 0,
            omitted_permanent: 0,
            omitted_retry_ids: BTreeSet::new(),
            retry_types: BTreeSet::new(),
            started_at: None,
            completed_at: None,
            error_message: None,
            current_resource_type: None,
            resource_scoped: false,
            updated_since: None,
            metadata_only: false,
            metadata_updated: 0,
            orphans_removed: 0,
            parameter_warnings: BTreeMap::new(),
        }
    }

    /// Returns the progress percentage (0-100).
    pub fn percentage(&self) -> f64 {
        if self.total_resources == 0 {
            0.0
        } else {
            (self.processed_resources as f64 / self.total_resources as f64) * 100.0
        }
    }

    /// Total per-resource failures, listed in [`Self::errors`] or only counted.
    pub fn error_count(&self) -> u64 {
        self.errors.len() as u64 + self.errors_omitted
    }

    /// Per-resource failures that are permanent, listed or only counted.
    pub fn permanent_error_count(&self) -> u64 {
        self.errors.iter().filter(|error| !error.retryable).count() as u64 + self.omitted_permanent
    }

    /// Returns true if any errors occurred.
    pub fn has_errors(&self) -> bool {
        self.error_count() > 0 || self.error_message.is_some()
    }

    /// Returns true if the job recorded per-resource errors, every one of them
    /// permanent, and did not fail as a whole.
    pub fn has_only_permanent_errors(&self) -> bool {
        let total = self.error_count();
        self.error_message.is_none() && total > 0 && self.permanent_error_count() == total
    }

    /// Converts to FHIR Parameters resource.
    ///
    /// Besides the counters, lists the job's failure message and the first
    /// [`MAX_REPORTED_RESOURCE_ERRORS`] failing resources, each with its error
    /// and whether it is retryable, so an operator can find the resources that
    /// are stored but not searchable without reading server logs.
    /// `startedAt` and `completedAt` appear once set; their difference is how
    /// long the rebuild took.
    pub fn to_parameters(&self) -> serde_json::Value {
        let mut parameter = vec![
            serde_json::json!({"name": "jobId", "valueString": self.job_id}),
            serde_json::json!({"name": "status", "valueCode": format!("{:?}", self.status).to_lowercase()}),
            serde_json::json!({"name": "total", "valueInteger": self.total_resources}),
            serde_json::json!({"name": "processed", "valueInteger": self.processed_resources}),
            serde_json::json!({"name": "entriesCreated", "valueInteger": self.entries_created}),
            serde_json::json!({"name": "errorCount", "valueInteger": self.error_count()}),
            serde_json::json!({"name": "percentage", "valueDecimal": self.percentage()}),
        ];
        if self.metadata_only {
            parameter.push(serde_json::json!({"name": "metadataOnly", "valueBoolean": true}));
            parameter.push(
                serde_json::json!({"name": "metadataUpdated", "valueInteger": self.metadata_updated}),
            );
        }
        if self.orphans_removed > 0 {
            parameter.push(
                serde_json::json!({"name": "orphansRemoved", "valueInteger": self.orphans_removed}),
            );
        }
        if let Some(started_at) = &self.started_at {
            parameter.push(serde_json::json!({"name": "startedAt", "valueDateTime": started_at}));
        }
        if let Some(completed_at) = &self.completed_at {
            parameter
                .push(serde_json::json!({"name": "completedAt", "valueDateTime": completed_at}));
        }
        if let Some(message) = &self.error_message {
            parameter.push(serde_json::json!({"name": "errorMessage", "valueString": message}));
        }
        if let Some(since) = &self.updated_since {
            parameter.push(serde_json::json!({"name": "updatedSince", "valueDateTime": since}));
        }
        for error in self.errors.iter().take(MAX_REPORTED_RESOURCE_ERRORS) {
            parameter.push(serde_json::json!({
                "name": "error",
                "part": [
                    {"name": "resourceType", "valueCode": error.resource_type},
                    {"name": "resourceId", "valueId": error.resource_id},
                    {"name": "message", "valueString": error.error},
                    {"name": "retryable", "valueBoolean": error.retryable}
                ]
            }));
        }
        let omitted =
            self.error_count() - self.errors.len().min(MAX_REPORTED_RESOURCE_ERRORS) as u64;
        if omitted > 0 {
            parameter.push(serde_json::json!({"name": "errorsOmitted", "valueInteger": omitted}));
        }
        for (parameter_code, warning) in &self.parameter_warnings {
            parameter.push(serde_json::json!({
                "name": "parameterWarning",
                "part": [
                    {"name": "parameter", "valueCode": parameter_code},
                    {"name": "resources", "valueInteger": warning.resources},
                    {"name": "sampleError", "valueString": warning.sample_error}
                ]
            }));
        }
        serde_json::json!({"resourceType": "Parameters", "parameter": parameter})
    }
}

/// How many resources one parameter failed extraction on, with one example
/// error (#2002).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterFailureTally {
    /// Resources the parameter failed on.
    pub resources: u64,
    /// The first error seen, as an example.
    pub sample_error: String,
}

pub(crate) fn tally_parameter_failures(
    into: &mut BTreeMap<String, ParameterFailureTally>,
    failures: impl IntoIterator<Item = super::ExtractionFailure>,
) {
    for failure in failures {
        let tally = into.entry(failure.code).or_default();
        tally.resources += 1;
        if tally.sample_error.is_empty() {
            tally.sample_error = failure.error;
        }
    }
}

pub(crate) fn merge_parameter_tallies(
    into: &mut BTreeMap<String, ParameterFailureTally>,
    from: &BTreeMap<String, ParameterFailureTally>,
) {
    for (code, other) in from {
        let tally = into.entry(code.clone()).or_default();
        tally.resources += other.resources;
        if tally.sample_error.is_empty() {
            tally.sample_error = other.sample_error.clone();
        }
    }
}

/// Where reindex lifecycle `AuditEvent`s are sent.
#[derive(Clone)]
struct ReindexAudit {
    sink: Arc<dyn helios_audit::AuditSink>,
    source_observer: String,
}

// Terminal status is a polling window, not a permanent in-memory job archive.
const REINDEX_STATUS_RETENTION_SECONDS: i64 = 24 * 60 * 60;
const MAX_RETAINED_REINDEX_STATUSES: usize = 1024;
const REINDEX_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_AUTOMATIC_REINDEX_CONCURRENCY: usize = 1;

type ReindexJobs = RwLock<HashMap<String, ReindexProgress>>;
/// One cancellation flag per running job: `cancel()` flips it and every page
/// stream of the run sees it at its next page boundary.
type ReindexChannels = RwLock<HashMap<String, watch::Sender<bool>>>;

#[derive(Clone)]
struct AutomaticReindexLimits {
    max_concurrency: usize,
    resident_tenants: Arc<Semaphore>,
    running_generations: Arc<Semaphore>,
}

impl AutomaticReindexLimits {
    fn new(max_concurrency: usize) -> Self {
        let max_concurrency = max_concurrency.clamp(1, Semaphore::MAX_PERMITS);
        let resident_capacity = max_concurrency
            .saturating_mul(2)
            .min(Semaphore::MAX_PERMITS);
        Self {
            max_concurrency,
            resident_tenants: Arc::new(Semaphore::new(resident_capacity)),
            running_generations: Arc::new(Semaphore::new(max_concurrency)),
        }
    }
}

/// Where the record of an outstanding deferred rebuild lives, so a restart
/// mid-rebuild can find it instead of losing it with the in-process job map
/// (#1125). Implemented by the bulk-submit storage; a backend that does not
/// record it simply never resumes, as before.
#[async_trait]
pub trait DeferredReindexLedger: Send + Sync {
    /// The rebuild this manifest owed has run: drop the marker. Returns
    /// whether the marker is gone.
    async fn rebuild_finished(&self, tenant: &TenantContext, manifest_id: &str) -> bool;

    /// The stored progress of the tenant's automatic rebuild (#4342). The
    /// checkpoint methods default to storing nothing, which makes an
    /// interrupted rebuild start over; [`super::reindex_checkpoint`] says what
    /// an implementation has to guarantee.
    async fn load_checkpoint(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<Option<ReindexCheckpoint>> {
        let _ = tenant;
        Ok(None)
    }

    /// Replaces the tenant's checkpoint, or with `continues` only the one that
    /// run still owns. Returns whether it was stored.
    async fn begin_checkpoint(
        &self,
        tenant: &TenantContext,
        checkpoint: &ReindexCheckpoint,
        continues: Option<&str>,
    ) -> StorageResult<bool> {
        let (_, _, _) = (tenant, checkpoint, continues);
        Ok(false)
    }

    /// Overwrites the progress if `run_id` still owns the checkpoint, and
    /// returns whether it did.
    async fn save_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
        progress: &CheckpointProgress,
    ) -> StorageResult<bool> {
        let (_, _, _) = (tenant, run_id, progress);
        Ok(false)
    }

    /// Deletes the checkpoint if `run_id` still owns it.
    async fn clear_checkpoint(&self, tenant: &TenantContext, run_id: &str) -> StorageResult<()> {
        let (_, _) = (tenant, run_id);
        Ok(())
    }
}

/// How often a running rebuild stores its progress (#4342). A hard stop costs
/// at most this much repeated work per run; the first page and the end of
/// every stream are stored at once.
const CHECKPOINT_SAVE_INTERVAL: Duration = Duration::from_secs(2);

/// What a checkpointed generation hands to its run.
struct CheckpointPlan {
    ledger: Arc<dyn DeferredReindexLedger>,
    /// Every manifest the generation covers.
    manifests: BTreeSet<String>,
    fingerprint: String,
    /// The stored checkpoint to continue from, already checked against the
    /// generation. Its floor is the generation's.
    resume: Option<ReindexCheckpoint>,
}

impl CheckpointPlan {
    /// Takes the checkpoint to continue from over for the run `run_id`, or drops
    /// it from the plan if it no longer holds: it was read before the run counted
    /// its types, and something may have invalidated it since; or an index it
    /// describes no longer holds what it counts. An error leaves the stored checkpoint
    /// usable for the next attempt.
    async fn take_over(
        &mut self,
        tenant: &TenantContext,
        run_id: &str,
        writers: &[Arc<dyn ReindexTarget>],
    ) -> StorageResult<()> {
        let Some(mut checkpoint) = self.resume.take() else {
            return Ok(());
        };
        let mut replaced = false;
        for resource_type in checkpoint.progress.types() {
            let indexes = index_states(writers, tenant, resource_type).await?;
            if !checkpoint.progress.is_held_by(resource_type, &indexes) {
                replaced = true;
                break;
            }
        }
        let reason = if replaced {
            "a search index was replaced or lost writes the checkpoint counts"
        } else {
            let previous = std::mem::replace(&mut checkpoint.run_id, run_id.to_string());
            if self
                .ledger
                .begin_checkpoint(tenant, &checkpoint, Some(&previous))
                .await?
            {
                self.resume = Some(checkpoint);
                return Ok(());
            }
            "it was removed or taken over after it was read"
        };
        tracing::info!(
            tenant = %tenant.tenant_id(),
            job_id = %run_id,
            reason,
            "search index rebuild checkpoint discarded; starting over"
        );
        Ok(())
    }
}

/// The state of the index each of `writers` keeps `resource_type` in, for those
/// that report one ([`ReindexTarget::index_state`]).
async fn index_states(
    writers: &[Arc<dyn ReindexTarget>],
    tenant: &TenantContext,
    resource_type: &str,
) -> StorageResult<IndexStates> {
    let mut states = IndexStates::new();
    for (position, writer) in writers.iter().enumerate() {
        if let Some(state) = writer.index_state(tenant, resource_type).await? {
            states.insert(position, state);
        }
    }
    Ok(states)
}

/// How often the stored checkpoint is read before a rebuild starts without it.
const CHECKPOINT_READ_ATTEMPTS: u32 = 4;

/// Pause before attempt `n + 1` to read the checkpoint is `n` times this.
#[cfg(not(test))]
const CHECKPOINT_READ_BACKOFF: Duration = Duration::from_secs(1);
#[cfg(test)]
const CHECKPOINT_READ_BACKOFF: Duration = Duration::from_millis(1);

/// Reads the tenant's stored checkpoint. Without it the rebuild starts over, and
/// after a power cut the store may not be up yet, so any error is retried: a
/// checkpoint this build cannot read is `None`, not an error.
async fn load_checkpoint_with_retry(
    ledger: &Arc<dyn DeferredReindexLedger>,
    tenant: &TenantContext,
) -> StorageResult<Option<ReindexCheckpoint>> {
    let mut attempt = 1;
    loop {
        match ledger.load_checkpoint(tenant).await {
            Err(error) if attempt < CHECKPOINT_READ_ATTEMPTS => {
                tracing::warn!(
                    tenant = %tenant.tenant_id(),
                    attempt,
                    error = %error,
                    "could not read the search index rebuild checkpoint; retrying"
                );
                tokio::time::sleep(CHECKPOINT_READ_BACKOFF * attempt).await;
                attempt += 1;
            }
            read => return read,
        }
    }
}

/// Reads the tenant's stored checkpoint and decides whether a generation over
/// `manifests` from `since` can continue from it.
async fn plan_checkpoint(
    ledger: &Arc<dyn DeferredReindexLedger>,
    op: &ReindexOperation,
    tenant: &TenantContext,
    manifests: BTreeSet<String>,
    since: Option<DateTime<Utc>>,
) -> CheckpointPlan {
    let fingerprint = op.checkpoint_fingerprint(tenant);
    let resume = match load_checkpoint_with_retry(ledger, tenant).await {
        Ok(Some(checkpoint)) => match checkpoint.discard_reason(&manifests, &fingerprint, since) {
            None => Some(checkpoint),
            Some(reason) => {
                tracing::info!(
                    tenant = %tenant.tenant_id(),
                    reason,
                    "search index rebuild checkpoint discarded; starting over"
                );
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                tenant = %tenant.tenant_id(),
                error = %error,
                "could not read the search index rebuild checkpoint; starting over"
            );
            None
        }
    };
    CheckpointPlan {
        ledger: ledger.clone(),
        manifests,
        fingerprint,
        resume,
    }
}

/// Deletes the tenant's checkpoint, whoever owns it, because index entries it
/// counts as written are being cleared. A target does this itself when it keeps
/// the checkpoint next to its index; an Elasticsearch secondary cannot, since
/// the checkpoint is on the primary (#4342).
async fn discard_checkpoint(
    ledger: &Arc<dyn DeferredReindexLedger>,
    tenant: &TenantContext,
) -> StorageResult<()> {
    // `clear` is fenced, so another run taking the checkpoint over between the
    // two calls leaves it in place: look again.
    for _ in 0..5 {
        let Some(checkpoint) = ledger.load_checkpoint(tenant).await? else {
            return Ok(());
        };
        ledger.clear_checkpoint(tenant, &checkpoint.run_id).await?;
    }
    match ledger.load_checkpoint(tenant).await? {
        None => Ok(()),
        Some(_) => Err(crate::error::StorageError::Backend(
            crate::error::BackendError::Internal {
                backend_name: "reindex".to_string(),
                message: "the search index rebuild checkpoint keeps being taken over".to_string(),
                source: None,
            },
        )),
    }
}

/// Notes that the markers of `finished` are cleared, and deletes the tenant's
/// checkpoint once no manifest it names still owes a rebuild. Until then it
/// stays, so the generation of the remaining manifests skips what is done.
async fn retire_checkpoint(
    ledger: &Arc<dyn DeferredReindexLedger>,
    tenant: &TenantContext,
    finished: &BTreeSet<String>,
) {
    let retired: StorageResult<()> = async {
        let Some(mut checkpoint) = ledger.load_checkpoint(tenant).await? else {
            return Ok(());
        };
        let covered = &checkpoint.scope.manifest_ids;
        if covered.is_disjoint(finished) {
            return Ok(());
        }
        checkpoint
            .progress
            .finished_manifests
            .extend(covered.intersection(finished).cloned());
        if covered.is_subset(&checkpoint.progress.finished_manifests) {
            ledger.clear_checkpoint(tenant, &checkpoint.run_id).await
        } else {
            ledger
                .save_checkpoint(tenant, &checkpoint.run_id, &checkpoint.progress)
                .await
                .map(|_| ())
        }
    }
    .await;
    if let Err(error) = retired {
        tracing::warn!(
            tenant = %tenant.tenant_id(),
            error = %error,
            "could not remove the checkpoint of a finished search index rebuild"
        );
    }
}

/// The progress of a run as its page streams advance it, and its copy in the
/// ledger. Saves are serialized by the state's lock, so an older snapshot never
/// overwrites a newer one.
struct CheckpointRecorder {
    ledger: Arc<dyn DeferredReindexLedger>,
    tenant: TenantContext,
    run_id: String,
    scope: CheckpointScope,
    save_every: Duration,
    writers: Vec<Arc<dyn ReindexTarget>>,
    state: AsyncMutex<RecorderState>,
}

struct RecorderState {
    progress: CheckpointProgress,
    /// Types that advanced since the state of their indexes was last read.
    advanced: BTreeSet<String>,
    /// Types whose index could not be asked before their first page. Nothing
    /// could tell later that it is still the same one, so they are not stored: a
    /// restart repeats them, and only them.
    unidentified: BTreeSet<String>,
    last_saved: Option<Instant>,
    /// Whether the ledger still keeps this run's checkpoint. The progress is
    /// tracked either way: the run itself skips and closes types by it.
    stored: bool,
}

impl CheckpointRecorder {
    /// Records the run `run_id`: over a new checkpoint, or over the one it
    /// continues, which [`CheckpointPlan::take_over`] already made its own. The
    /// floor and the dirty snapshot of a continued rebuild are the original ones.
    async fn begin(
        plan: CheckpointPlan,
        tenant: &TenantContext,
        run_id: &str,
        fresh_scope: impl FnOnce(BTreeSet<String>, String) -> CheckpointScope,
        save_every: Duration,
        writers: &[Arc<dyn ReindexTarget>],
    ) -> Self {
        let (checkpoint, stored) = if let Some(checkpoint) = plan.resume {
            (checkpoint, true)
        } else {
            let checkpoint = ReindexCheckpoint {
                run_id: run_id.to_string(),
                scope: fresh_scope(plan.manifests, plan.fingerprint),
                progress: CheckpointProgress::default(),
            };
            let begun = plan
                .ledger
                .begin_checkpoint(tenant, &checkpoint, None)
                .await;
            let stored = begun.unwrap_or_else(|error| {
                tracing::warn!(
                    tenant = %tenant.tenant_id(),
                    job_id = %run_id,
                    error = %error,
                    "could not store a search index rebuild checkpoint; a restart during this rebuild repeats it"
                );
                false
            });
            (checkpoint, stored)
        };
        Self {
            ledger: plan.ledger,
            tenant: tenant.clone(),
            run_id: checkpoint.run_id,
            scope: checkpoint.scope,
            save_every,
            writers: writers.to_vec(),
            state: AsyncMutex::new(RecorderState {
                progress: checkpoint.progress,
                advanced: BTreeSet::new(),
                unidentified: BTreeSet::new(),
                last_saved: None,
                stored,
            }),
        }
    }

    async fn is_type_done(&self, resource_type: &str) -> bool {
        self.state.lock().await.progress.is_type_done(resource_type)
    }

    async fn resumable_streams(&self, resource_type: &str) -> Option<Vec<StreamCheckpoint>> {
        self.state
            .lock()
            .await
            .progress
            .resumable_streams(resource_type)
    }

    /// Starts `resource_type` over on streams that walk `walks` and write to
    /// `indexes`, `None` if they could not be asked.
    async fn restart_type(
        &self,
        resource_type: &str,
        indexes: Option<IndexStates>,
        walks: impl IntoIterator<Item = CheckpointWalk>,
    ) {
        let streams = walks
            .into_iter()
            .enumerate()
            .map(|(stream, walk)| StreamCheckpoint::new(resource_type, stream as u32, walk))
            .collect();
        let mut state = self.state.lock().await;
        if indexes.is_none() {
            state.unidentified.insert(resource_type.to_string());
        }
        let progress = &mut state.progress;
        progress.set_indexes(resource_type, indexes.unwrap_or_default());
        progress.set_streams(resource_type, streams);
    }

    /// Starts one stream over and returns what it had recorded.
    async fn restart_stream(&self, resource_type: &str, stream: u32) -> Option<StreamCheckpoint> {
        let mut state = self.state.lock().await;
        let row = state.progress.stream_mut(resource_type, stream)?;
        let fresh = StreamCheckpoint::new(resource_type, stream, row.walk.clone());
        Some(std::mem::replace(row, fresh))
    }

    /// Records a page that is in the index: the stream continues at `next`, or
    /// ends there when it is `None`.
    async fn advance(
        &self,
        resource_type: &str,
        stream: u32,
        next: Option<&str>,
        processed: u64,
        failed: u64,
    ) {
        let mut guard = self.state.lock().await;
        let state = &mut *guard;
        let Some(row) = state.progress.stream_mut(resource_type, stream) else {
            return;
        };
        row.processed += processed;
        row.failed += failed;
        row.cursor = next
            .filter(|_| row.walk != CheckpointWalk::Opaque)
            .map(str::to_string);
        row.done = next.is_none();
        let due = row.done
            || state
                .last_saved
                .is_none_or(|saved| saved.elapsed() >= self.save_every);
        if !state.advanced.contains(resource_type) && !state.unidentified.contains(resource_type) {
            state.advanced.insert(resource_type.to_string());
        }
        if !state.stored || !due {
            return;
        }
        let saved = match self.read_indexes(state).await {
            Ok(true) => {
                let mut progress = state.progress.clone();
                for resource_type in &state.unidentified {
                    progress.set_streams(resource_type, Vec::new());
                }
                self.ledger
                    .save_checkpoint(&self.tenant, &self.run_id, &progress)
                    .await
            }
            // This run goes on, but its progress must not outlive it.
            Ok(false) => {
                tracing::warn!(
                    tenant = %self.tenant.tenant_id(),
                    job_id = %self.run_id,
                    "a search index was replaced or lost writes during its rebuild; discarding the rebuild's checkpoint"
                );
                self.ledger
                    .clear_checkpoint(&self.tenant, &self.run_id)
                    .await
                    .map(|()| false)
            }
            Err(error) => Err(error),
        };
        match saved {
            Ok(true) => {}
            Ok(false) => {
                state.stored = false;
                tracing::info!(
                    tenant = %self.tenant.tenant_id(),
                    job_id = %self.run_id,
                    "the search index rebuild checkpoint was removed or taken over; continuing without it"
                );
            }
            Err(error) => tracing::warn!(
                tenant = %self.tenant.tenant_id(),
                job_id = %self.run_id,
                error = %error,
                "could not save the search index rebuild checkpoint"
            ),
        }
        // A failed save waits for the next interval too.
        state.last_saved = Some(Instant::now());
    }

    /// Reads how far the indexes of every type that advanced were written, now
    /// that its pages are there. `false` if one no longer holds what it did.
    async fn read_indexes(&self, state: &mut RecorderState) -> StorageResult<bool> {
        while let Some(resource_type) = state.advanced.first() {
            let indexes = index_states(&self.writers, &self.tenant, resource_type).await?;
            if !state.progress.is_held_by(resource_type, &indexes) {
                return Ok(false);
            }
            state.progress.set_indexes(resource_type, indexes);
            state.advanced.pop_first();
        }
        Ok(true)
    }

    /// Whether everything the scope's dirty snapshot stands for was rebuilt
    /// without a failure, over all the runs that shared the checkpoint.
    async fn covers_dirty_snapshot(&self) -> bool {
        let state = self.state.lock().await;
        self.scope
            .resource_types
            .iter()
            .all(|resource_type| state.progress.is_type_done(resource_type))
            && state.progress.streams.iter().all(|s| s.failed == 0)
    }
}

/// What [`AutomaticReindexCoordinator::enqueue`] needs to start, or merge
/// into, a tenant's pending generation.
struct EnqueueGeneration {
    op: Arc<ReindexOperation>,
    tenant: TenantContext,
    resource_types: Vec<String>,
    /// Individual resources to rebuild, next to (or instead of) whole types:
    /// what an ingest-time index sink could not index (#939). A whole type
    /// pending for the same tenant covers its resources here.
    resources: Vec<ResourceRef>,
    context: DeferredReindexContext,
    options: AutomaticRunOptions,
    max_concurrency: usize,
    /// Where the "still owes a rebuild" marker is cleared (#1125).
    ledger: Option<Arc<dyn DeferredReindexLedger>>,
}

/// Shape of the `ReindexRequest` an automatic generation starts with.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AutomaticRunOptions {
    /// Resources per rebuild transaction.
    pub(crate) batch_size: u32,
    /// `ReindexRequest::bulk_index_rebuild` for the runs the hook starts.
    pub(crate) bulk_index_rebuild: bool,
    /// Opt-in (`HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE`, default `false`):
    /// allow `bulk_index_rebuild` on time-scoped (`updated_since`) type
    /// generations. When off, time-scoped generations keep value indexes live.
    pub(crate) bulk_index_rebuild_since: bool,
    /// `ReindexRequest::batch_bytes` for the runs the hook starts.
    pub(crate) batch_bytes: u64,
    /// `ReindexRequest::streams` for the runs the hook starts (`0` = auto).
    pub(crate) streams: u32,
    /// Resources one generation takes from the manifests that named theirs. A
    /// single manifest with more is still taken whole.
    pub(crate) max_resources: usize,
}

/// As many as one manifest names at most by default
/// (`HFS_BULK_SUBMIT_REINDEX_IDS_MAX`).
const DEFAULT_MAX_GENERATION_RESOURCES: usize = 50_000;

/// How many named resources may be queued before a restarted server waits with
/// the next pending manifest, so that it does not hold every id in memory.
const MAX_QUEUED_RESOURCES: usize = 1_000_000;

impl Default for AutomaticRunOptions {
    fn default() -> Self {
        Self {
            batch_size: DEFERRED_REINDEX_BATCH_SIZE,
            bulk_index_rebuild: false,
            bulk_index_rebuild_since: false,
            batch_bytes: 0,
            streams: 0,
            max_resources: DEFAULT_MAX_GENERATION_RESOURCES,
        }
    }
}

/// The `last_updated` floor of a tenant's pending whole-type generation
/// (#945 L3): what every type request merged into it allows the rebuild to
/// start from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PendingSince {
    /// No whole-type work is queued.
    #[default]
    Empty,
    /// Every queued type request named a floor: the earliest of them, so the
    /// generation covers everything each of those manifests wrote.
    Since(DateTime<Utc>),
    /// A queued type request named no floor (an older context, or a request
    /// whose manifest start is unknown), so the generation walks its types
    /// whole, as it always did.
    Unbounded,
}

impl PendingSince {
    /// Folds one more type request's floor in: no floor wins over any floor,
    /// and two floors keep the earlier one.
    fn merge(self, floor: Option<DateTime<Utc>>) -> Self {
        match (self, floor) {
            (Self::Unbounded, _) | (_, None) => Self::Unbounded,
            (Self::Empty, Some(floor)) => Self::Since(floor),
            (Self::Since(current), Some(floor)) => Self::Since(current.min(floor)),
        }
    }

    /// The floor the generation runs with: `None` for a whole-type walk.
    fn floor(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Since(floor) => Some(floor),
            Self::Empty | Self::Unbounded => None,
        }
    }
}

/// The whole types one manifest asked for.
#[derive(Default)]
struct TypeRequest {
    types: BTreeSet<String>,
    /// How far back they are read (#945 L3).
    since: PendingSince,
}

/// Pending whole types by the manifest that owes them; `None` collects the
/// requests that named no manifest.
type TypeRequests = BTreeMap<Option<String>, TypeRequest>;

/// Whether a rebuild of types is no larger than one that names its resources:
/// what a small submission gets if it keeps no receipts
/// (`HFS_BULK_SUBMIT_RECEIPT_MODE=errors_only`). Its planner statistics are then
/// refreshed as after those, not on every submission.
fn rebuilds_little(since: Option<DateTime<Utc>>, processed: u64) -> bool {
    since.is_some() && processed <= DEFAULT_MAX_GENERATION_RESOURCES as u64
}

/// What a generation over all of `requests` rebuilds: every type, from the
/// earliest floor ([`PendingSince::merge`]).
fn merged_type_request(requests: &TypeRequests) -> TypeRequest {
    let mut merged = TypeRequest::default();
    for request in requests.values() {
        merged.types.extend(request.types.iter().cloned());
        merged.since = merged.since.merge(request.since.floor());
    }
    merged
}

/// Resources to rebuild one by one: what a manifest's receipts named for its
/// deferred rebuild (#945 L3), or what a finished generation failed on
/// transiently (#1125).
struct ResourceRequest {
    /// The manifests that are not rebuilt until these resources are.
    manifests: BTreeSet<String>,
    resources: BTreeSet<ResourceRef>,
    /// A manifest named these, so the generation gets the same one retry a
    /// whole-type generation gets. A pure retry is not retried again.
    first_attempt: bool,
}

#[derive(Default)]
struct AutomaticTenantState {
    /// Merged into one generation when the driver takes them, not replaced like
    /// `context`. They are kept apart until then because a generation that
    /// continues a checkpoint takes only the manifests it names (#4342).
    type_requests: TypeRequests,
    /// Individual resources, queued per manifest so that a generation takes
    /// whole manifests, no more than [`AutomaticRunOptions::max_resources`],
    /// and clears their markers when it ends: a stop then repeats one
    /// generation, not every manifest that was pending (#4342).
    resource_requests: VecDeque<ResourceRequest>,
    next_generation: u64,
    consecutive_failures: u8,
    /// The most recent request merged into the pending generation. Only its
    /// submission and manifest are logged; which markers a generation clears
    /// is [`Self::owed_manifests`], because merged requests each owe one.
    context: DeferredReindexContext,
    /// Every manifest whose "still owes a rebuild" marker the pending
    /// generation clears when it ends (#1213). A merge adds to it, like
    /// `type_requests`, instead of replacing it the way `context` is.
    owed_manifests: BTreeSet<String>,
    options: AutomaticRunOptions,
    /// One entry per manifest merged so far that a restarted server resumes.
    resumed: Vec<ResumedRebuilds>,
    waiting_for_generation: bool,
    /// Where to clear the "still owes a rebuild" marker once a generation
    /// finishes (#1125).
    ledger: Option<Arc<dyn DeferredReindexLedger>>,
}

impl AutomaticTenantState {
    /// Records that the pending generation owes `context`'s manifest its
    /// rebuild. A request without a manifest owes no marker.
    fn owe_manifest(&mut self, context: &DeferredReindexContext) {
        if let Some(manifest_id) = &context.manifest_id {
            self.owed_manifests.insert(manifest_id.clone());
        }
    }

    /// Merges one request into the pending generation: its whole types with
    /// the floor its context allows (#945 L3), its named resources, and the
    /// marker its manifest owes. A request that names no type leaves the
    /// generation's floor alone.
    fn merge_request(
        &mut self,
        types: BTreeSet<String>,
        resources: BTreeSet<ResourceRef>,
        context: &DeferredReindexContext,
    ) {
        if !types.is_empty() {
            self.request_types(context.manifest_id.clone(), types, context.ingested_since);
        }
        if !resources.is_empty() {
            let manifests: BTreeSet<String> = context.manifest_id.iter().cloned().collect();
            match self
                .resource_requests
                .iter_mut()
                .find(|request| request.first_attempt && request.manifests == manifests)
            {
                Some(request) => request.resources.extend(resources),
                None => self.resource_requests.push_back(ResourceRequest {
                    manifests,
                    resources,
                    first_attempt: true,
                }),
            }
        }
        self.owe_manifest(context);
        self.resumed.extend(context.resumed.clone());
    }

    fn queued_resources(&self) -> usize {
        self.resource_requests
            .iter()
            .map(|request| request.resources.len())
            .sum()
    }

    /// Takes the resources of the next generation: whole requests, oldest
    /// first, up to `max` resources, but at least one request. Retries are not
    /// mixed with first attempts.
    fn take_resource_requests(&mut self, max: usize) -> Option<ResourceRequest> {
        let mut taken = self.resource_requests.pop_front()?;
        while let Some(next) = self.resource_requests.pop_front_if(|next| {
            next.first_attempt == taken.first_attempt
                && taken.resources.len() + next.resources.len() <= max
        }) {
            taken.manifests.extend(next.manifests);
            taken.resources.extend(next.resources);
        }
        Some(taken)
    }

    /// Queues the retry of `resources`, which a generation over `manifests`
    /// failed on. It goes first, so that those manifests finish before others
    /// begin.
    fn retry_resources(&mut self, manifests: BTreeSet<String>, resources: Vec<ResourceRef>) {
        self.resource_requests.push_front(ResourceRequest {
            manifests,
            resources: resources.into_iter().collect(),
            first_attempt: false,
        });
    }

    /// Takes the markers the generation about to start clears when it ends:
    /// those of the manifests that have nothing else queued.
    fn take_finishing_manifests(&mut self) -> BTreeSet<String> {
        let owed = std::mem::take(&mut self.owed_manifests);
        let (queued, finishing) = owed.into_iter().partition(|manifest| {
            self.type_requests.contains_key(&Some(manifest.clone()))
                || self
                    .resource_requests
                    .iter()
                    .any(|request| request.manifests.contains(manifest))
        });
        self.owed_manifests = queued;
        finishing
    }

    fn request_types(
        &mut self,
        manifest: Option<String>,
        types: impl IntoIterator<Item = String>,
        since: Option<DateTime<Utc>>,
    ) {
        let request = self.type_requests.entry(manifest).or_default();
        request.types.extend(types);
        request.since = request.since.merge(since);
    }

    /// Takes the type requests of the next generation: all of them, or only
    /// those of the manifests `checkpoint` names if anything else is pending
    /// next to them. The others' resources may be behind its cursors, so one
    /// generation over everything would have to start over. The flag says that
    /// it is the latter.
    fn take_type_requests(
        &mut self,
        checkpoint: Option<&ReindexCheckpoint>,
    ) -> (TypeRequests, bool) {
        let requests = std::mem::take(&mut self.type_requests);
        let Some(checkpoint) = checkpoint else {
            return (requests, false);
        };
        let (named, others): (TypeRequests, TypeRequests) =
            requests.into_iter().partition(|(manifest, _)| {
                manifest
                    .as_ref()
                    .is_some_and(|id| checkpoint.names_manifest(id))
            });
        let alone = others.is_empty()
            && self
                .owed_manifests
                .is_subset(&checkpoint.scope.manifest_ids);
        let manifests = named.keys().flatten().cloned().collect();
        let continues = !named.is_empty()
            && checkpoint
                .discard_reason(
                    &manifests,
                    &checkpoint.scope.fingerprint,
                    merged_type_request(&named).since.floor(),
                )
                .is_none();
        if continues && !alone {
            self.type_requests = others;
            return (named, true);
        }
        let mut requests = named;
        requests.extend(others);
        (requests, false)
    }
}

#[derive(Default)]
struct AutomaticReindexCoordinator {
    limits: OnceLock<AutomaticReindexLimits>,
    tenants: AsyncMutex<HashMap<String, AutomaticTenantState>>,
    tenant_changed: tokio::sync::Notify,
    /// Held while the planner statistics are refreshed.
    statistics: AsyncMutex<()>,
    #[cfg(test)]
    terminal_barrier: AsyncMutex<Option<Arc<AutomaticTerminalBarrier>>>,
}

#[cfg(test)]
struct AutomaticTerminalBarrier {
    removed: tokio::sync::Notify,
    resume: Semaphore,
}

struct ReindexTaskExit(Option<oneshot::Sender<()>>);

impl ReindexTaskExit {
    fn signal(mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for ReindexTaskExit {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

/// Only tasks that have exited are eligible, including after cancellation was
/// already reported to the client. All paths acquire jobs before channels and
/// release their guards before awaiting or calling external code.
fn cleanup_reindex_jobs(jobs: &ReindexJobs, channels: &ReindexChannels, max_age_seconds: i64) {
    let cutoff = chrono::Utc::now() - chrono::Duration::seconds(max_age_seconds);
    let mut jobs = jobs.write();
    let channels = channels.read();
    jobs.retain(|id, progress| {
        channels.contains_key(id)
            || !progress.status.is_finished()
            || progress
                .completed_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .is_none_or(|at| at >= cutoff)
    });
    let eligible = jobs
        .iter()
        .filter(|(id, p)| p.status.is_finished() && !channels.contains_key(*id))
        .count();
    if eligible > MAX_RETAINED_REINDEX_STATUSES {
        let mut oldest: Vec<_> = jobs
            .iter()
            .filter(|(id, p)| p.status.is_finished() && !channels.contains_key(*id))
            .map(|(id, p)| {
                (
                    p.completed_at
                        .as_deref()
                        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                        .map(|at| at.timestamp_micros())
                        .unwrap_or(i64::MIN),
                    id.clone(),
                )
            })
            .collect();
        oldest.sort_unstable();
        for (_, id) in oldest
            .into_iter()
            .take(eligible - MAX_RETAINED_REINDEX_STATUSES)
        {
            jobs.remove(&id);
        }
    }
    // A large burst of active jobs must not leave empty buckets resident forever.
    if jobs.capacity()
        > jobs
            .len()
            .saturating_mul(2)
            .max(MAX_RETAINED_REINDEX_STATUSES)
    {
        jobs.shrink_to_fit();
    }
}

/// Lives from insertion (before kickoff audit awaits) until the spawned task is
/// dropped. Drop also runs when kickoff is aborted or the worker unwinds.
struct ReindexJobGuard {
    job_id: String,
    jobs: Arc<ReindexJobs>,
    channels: Arc<ReindexChannels>,
}

impl Drop for ReindexJobGuard {
    fn drop(&mut self) {
        {
            let mut jobs = self.jobs.write();
            let mut channels = self.channels.write();
            if let Some(progress) = jobs.get_mut(&self.job_id)
                && progress.status.is_running()
            {
                progress.status = ReindexStatus::Failed;
                progress.error_message = Some("Reindex task ended before completing".to_string());
                progress.completed_at = Some(chrono::Utc::now().to_rfc3339());
            }
            channels.remove(&self.job_id);
            if channels.capacity() > channels.len().saturating_mul(2).max(16) {
                channels.shrink_to_fit();
            }
        }
        cleanup_reindex_jobs(&self.jobs, &self.channels, REINDEX_STATUS_RETENTION_SECONDS);
    }
}

/// Manages reindex operations.
///
/// Deliberately **not** generic over a storage type. A composite deployment
/// reads resources from one backend (the primary) and must rewrite search
/// entries into several (the primary's index table *and* the Elasticsearch
/// index), so the source and the writers are separate, dynamically-dispatched
/// handles. A type parameter could only ever name one writer.
///
/// # Job state is per-process
///
/// Jobs live in an in-memory map, so `$reindex-status` for a job started on one
/// node is not visible from another. In a multi-node deployment, poll the node
/// that accepted the kick-off. Terminal states are retained for up to 24 hours,
/// subject to a limit of the most recent 1024 states whose tasks have exited.
/// Expiration is swept every minute; an evicted status is no longer available.
/// Active tasks (including cancellation still unwinding) are never evicted.
pub struct ReindexOperation {
    /// Where resources are read from — the primary.
    source: Arc<dyn ReindexSource>,
    /// Every search index that must be rebuilt. More than one on a composite.
    writers: Vec<Arc<dyn ReindexTarget>>,
    /// The per-tenant search parameter registries; the extractor is built from
    /// the reindexed tenant's registry so a tenant's stored params are honored.
    registries: Arc<crate::search::TenantSearchRegistries>,
    /// Active and recently finished jobs.
    jobs: Arc<RwLock<HashMap<String, ReindexProgress>>>,
    /// Cancellation flags, one per running job.
    cancel_channels: Arc<ReindexChannels>,
    /// Coordinates only the automatic reindex requests emitted by bulk submit.
    automatic: Arc<AutomaticReindexCoordinator>,
    /// Lazily started by the first job, so construction needs no Tokio runtime.
    cleanup_started: AtomicBool,
    /// Optional audit sink for reindex lifecycle events.
    audit: Option<ReindexAudit>,
    /// Cadence of `reindex progress` lines (#1403); [`REINDEX_PROGRESS_INTERVAL`]
    /// outside tests.
    progress_interval: Duration,
    /// Whether a run may fetch a page ahead of the write in flight
    /// (`HFS_REINDEX_PREFETCH`, #1250). The source keeps the last word
    /// through [`ReindexSource::may_prefetch_page`]; this only turns the
    /// overlap off for every source at once.
    prefetch: bool,
    /// Page byte cap for runs whose request sets none (`batch_bytes == 0`),
    /// which is every manual `$reindex`. 0 leaves such runs uncapped.
    default_batch_bytes: u64,
    /// Whether a time-scoped run may size its job from its source's estimate
    /// instead of counting before the first page
    /// (`HFS_REINDEX_ESTIMATE_TOTAL`). Off by default: every run then counts,
    /// and its total is exact from the start.
    estimate_total: bool,
    /// Opt-in (`HFS_REINDEX_TIME_SCOPED_PARALLEL`, default `false`): allow
    /// time-scoped (`updated_since`) runs to use multi-stream splitting
    /// (`stream_partitions`) and the page prefetching of
    /// `may_prefetch_time_scoped_page`. When off, time-scoped runs stay on one
    /// stream and prefetch only where `may_prefetch_page` allows, so their
    /// connections, memory and write order are what they were without the
    /// setting.
    time_scoped_parallel: bool,
    /// Opt-in (`HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE`, default `false`):
    /// allow `bulk_index_rebuild` on time-scoped (`updated_since`) runs. When
    /// off, a request that combines `updated_since` and `bulk_index_rebuild`
    /// is rejected, as [`ReindexRequest::validate`] always rejects it.
    bulk_index_rebuild_since: bool,
    /// [`CHECKPOINT_SAVE_INTERVAL`] outside tests.
    checkpoint_interval: Duration,
    /// Identifies the build that extracts the index entries; part of the
    /// checkpoint fingerprint (see [`Self::with_build_id`]).
    build_id: String,
    /// Where automatic rebuilds keep their checkpoint, set by
    /// [`ReindexOnFinish::with_ledger`]. A `clearOnly` run discards the
    /// tenant's through it.
    checkpoints: OnceLock<Arc<dyn DeferredReindexLedger>>,
}

impl ReindexOperation {
    /// Creates a reindex manager for a backend that indexes itself — the
    /// standalone case (SQLite, PostgreSQL, MongoDB), where the resources and
    /// the search index live in the same place.
    pub fn new<S: ReindexableStorage + 'static>(
        storage: Arc<S>,
        registries: Arc<crate::search::TenantSearchRegistries>,
    ) -> Self {
        Self::with_parts(storage.clone(), vec![storage], registries)
    }

    /// Creates a reindex manager that reads from `source` and rebuilds every
    /// index in `writers`.
    ///
    /// This is the composite case: `source` is the primary (SQLite, PostgreSQL,
    /// MongoDB, or S3) and `writers` holds both the primary's own index — when
    /// it has one — and the Elasticsearch secondary that actually serves search.
    /// Passing only the primary here is the bug this split exists to prevent:
    /// `$reindex` would rebuild an index nothing queries.
    pub fn with_parts(
        source: Arc<dyn ReindexSource>,
        writers: Vec<Arc<dyn ReindexTarget>>,
        registries: Arc<crate::search::TenantSearchRegistries>,
    ) -> Self {
        Self {
            source,
            writers,
            registries,
            jobs: Arc::new(RwLock::new(HashMap::new())),
            cancel_channels: Arc::new(RwLock::new(HashMap::new())),
            automatic: Arc::new(AutomaticReindexCoordinator::default()),
            cleanup_started: AtomicBool::new(false),
            audit: None,
            progress_interval: REINDEX_PROGRESS_INTERVAL,
            prefetch: true,
            default_batch_bytes: 0,
            estimate_total: false,
            time_scoped_parallel: false,
            bulk_index_rebuild_since: false,
            checkpoint_interval: CHECKPOINT_SAVE_INTERVAL,
            build_id: env!("CARGO_PKG_VERSION").to_string(),
            checkpoints: OnceLock::new(),
        }
    }

    /// Names the build this server runs, by default the crate version. An
    /// interrupted automatic rebuild is continued only by the same build,
    /// because another one may extract other index entries (#4342). Pass the
    /// commit too: unreleased builds share a version.
    pub fn with_build_id(mut self, build_id: impl Into<String>) -> Self {
        self.build_id = build_id.into();
        self
    }

    /// See [`checkpoint_fingerprint`].
    fn checkpoint_fingerprint(&self, tenant: &TenantContext) -> String {
        let registry = self.registries.for_tenant(tenant.tenant_id().as_str());
        let registry = registry.read();
        checkpoint_fingerprint(&registry, self.writers.len(), &self.build_id)
    }

    /// Overrides how often a run stores its checkpoint; tests only.
    #[cfg(test)]
    pub(crate) fn with_checkpoint_interval(mut self, every: Duration) -> Self {
        self.checkpoint_interval = every;
        self
    }

    /// Opts into allowing `bulk_index_rebuild` on time-scoped (`updated_since`)
    /// runs (`HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE`, default `false`).
    pub fn with_bulk_index_rebuild_since(mut self, on: bool) -> Self {
        self.bulk_index_rebuild_since = on;
        self
    }

    /// Whether time-scoped (`updated_since`) runs may use `bulk_index_rebuild`
    /// (see [`Self::with_bulk_index_rebuild_since`]).
    pub fn bulk_index_rebuild_since(&self) -> bool {
        self.bulk_index_rebuild_since
    }

    /// Opts into multi-stream splitting and page prefetching on time-scoped
    /// (`updated_since`) runs (`HFS_REINDEX_TIME_SCOPED_PARALLEL`, default
    /// `false`). When off, time-scoped runs stay on one stream and prefetch
    /// only where [`ReindexSource::may_prefetch_page`] allows, within the
    /// connection, memory and write-order bounds they had without the setting.
    pub fn with_time_scoped_parallel(mut self, on: bool) -> Self {
        self.time_scoped_parallel = on;
        self
    }

    /// Whether time-scoped (`updated_since`) runs may use multi-stream
    /// splitting and page prefetching (see [`Self::with_time_scoped_parallel`]).
    pub fn time_scoped_parallel(&self) -> bool {
        self.time_scoped_parallel
    }

    /// Lets a time-scoped (`updated_since`) run size its job from what its
    /// source estimates ([`ReindexSource::estimate_resources`]) instead of
    /// counting its window before the first page
    /// (`HFS_REINDEX_ESTIMATE_TOTAL`). The job's total is then approximate: it
    /// rises with the run once more has been processed than was estimated,
    /// and becomes what the run processed when it completes.
    ///
    /// Off by default: every run counts before its first page, so `total`
    /// and `percentage` are exact from the start.
    pub fn with_estimate_total(mut self, on: bool) -> Self {
        self.estimate_total = on;
        self
    }

    /// Whether time-scoped runs may size their job from an estimate (see
    /// [`Self::with_estimate_total`]).
    pub fn estimate_total(&self) -> bool {
        self.estimate_total
    }

    /// Sets the page byte cap that applies to a run whose request carries no
    /// [`ReindexRequest::batch_bytes`] of its own, so a manual `$reindex`
    /// pages by bytes like the automatic rebuild (`HFS_REINDEX_BATCH_BYTES`).
    pub fn with_default_batch_bytes(mut self, bytes: u64) -> Self {
        self.default_batch_bytes = bytes;
        self
    }

    /// Overrides the progress-line cadence; tests only.
    #[cfg(test)]
    pub(crate) fn with_progress_interval(mut self, every: Duration) -> Self {
        self.progress_interval = every;
        self
    }

    /// Turns the page prefetch on (`true`, the default) or off for every run
    /// this manager starts, `POST $reindex` and the automatic rebuild alike
    /// (`HFS_REINDEX_PREFETCH`, #1250). On, the driver fetches the next page
    /// of a type while the current one is written whenever the source allows
    /// it ([`ReindexSource::may_prefetch_page`]); off restores the strictly
    /// serial fetch → write loop on every backend.
    pub fn with_prefetch(mut self, on: bool) -> Self {
        self.prefetch = on;
        self
    }

    /// Whether runs may fetch a page ahead of the write in flight (see
    /// [`Self::with_prefetch`]).
    pub fn prefetch(&self) -> bool {
        self.prefetch
    }

    fn ensure_cleanup_task(&self) {
        if self.cleanup_started.swap(true, Ordering::Relaxed) {
            return;
        }
        let jobs = Arc::downgrade(&self.jobs);
        let channels = Arc::downgrade(&self.cancel_channels);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(REINDEX_CLEANUP_INTERVAL).await;
                // Upgrades are dropped at the end of this iteration, before
                // sleeping; an idle cleanup task does not keep the maps alive.
                let (Some(jobs), Some(channels)) = (jobs.upgrade(), channels.upgrade()) else {
                    break;
                };
                cleanup_reindex_jobs(&jobs, &channels, REINDEX_STATUS_RETENTION_SECONDS);
            }
        });
    }

    /// Emits a BALP `AuditEvent` at each reindex lifecycle transition.
    pub fn with_audit(
        mut self,
        sink: Arc<dyn helios_audit::AuditSink>,
        source_observer: impl Into<String>,
    ) -> Self {
        self.audit = Some(ReindexAudit {
            sink,
            source_observer: source_observer.into(),
        });
        self
    }

    /// Returns true when this manager has at least one search index to rebuild.
    ///
    /// False for an S3-standalone deployment, which stores resources but has no
    /// search index of any kind; `$reindex` there has nothing to do and the
    /// REST layer reports that rather than pretending to have done work.
    pub fn has_writers(&self) -> bool {
        !self.writers.is_empty()
    }

    /// Starts a reindex operation.
    ///
    /// Returns immediately with a job ID; the reindex runs in the background.
    /// `agent` is the authenticated principal that requested it and is carried
    /// into the audit events — a destructive index rebuild that cannot be
    /// attributed to anyone is not much of an audit trail.
    pub async fn start(
        &self,
        tenant: TenantContext,
        request: ReindexRequest,
        agent: Option<String>,
    ) -> Result<String, ReindexError> {
        let (job_id, _task_exit) = self.start_tracked(tenant, request, agent).await?;
        Ok(job_id)
    }

    /// Starts a job and returns a signal sent after index work has stopped.
    ///
    /// The automatic bulk-submit coordinator uses the signal instead of the
    /// public terminal status. Cancellation marks that status before the task
    /// has necessarily returned, and terminal audit writes may block after the
    /// index scan itself is done.
    async fn start_tracked(
        &self,
        tenant: TenantContext,
        request: ReindexRequest,
        agent: Option<String>,
    ) -> Result<(String, oneshot::Receiver<()>), ReindexError> {
        self.start_checkpointed(tenant, request, agent, None, true)
            .await
    }

    /// [`Self::start_tracked`] for a run that stores its progress, and may
    /// continue an earlier run's (#4342). Only automatic generations do, and
    /// their driver refreshes the planner statistics itself.
    async fn start_checkpointed(
        &self,
        tenant: TenantContext,
        request: ReindexRequest,
        agent: Option<String>,
        checkpoint: Option<CheckpointPlan>,
        refresh_statistics: bool,
    ) -> Result<(String, oneshot::Receiver<()>), ReindexError> {
        let mut request = request;
        request.validate_with_bulk_index_rebuild_since(self.bulk_index_rebuild_since)?;
        if request.batch_bytes == 0 {
            request.batch_bytes = self.default_batch_bytes;
        }
        if request.metadata_only && !self.writers.iter().any(|w| w.supports_search_metadata()) {
            return Err(ReindexError::Unsupported {
                capability: "metadata-only reindex".to_string(),
            });
        }
        let source = match request.id_range() {
            Some(range) => self
                .source
                .clone()
                .with_id_range(range)
                .map_err(scope_error)?,
            None => self.source.clone(),
        };
        // A time floor narrows the source the same way an id range does
        // (#945 L3); `validate` rejected the combination of the two.
        let source = match request.updated_since {
            Some(since) => source.with_updated_since(since).map_err(scope_error)?,
            None => source,
        };
        self.ensure_cleanup_task();
        self.cleanup_old_jobs(REINDEX_STATUS_RETENTION_SECONDS);
        let job_id = Uuid::new_v4().to_string();
        let mut progress = ReindexProgress::new(&job_id);
        progress.tenant_id = Some(tenant.tenant_id().as_str().to_string());
        progress.resource_scoped = request.resource_ids.is_some();
        progress.updated_since = request.updated_since.map(|since| since.to_rfc3339());
        progress.metadata_only = request.metadata_only;

        // Store the job
        self.jobs.write().insert(job_id.clone(), progress);

        // Create the cancellation flag
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.cancel_channels
            .write()
            .insert(job_id.clone(), cancel_tx);

        let lifecycle = ReindexJobGuard {
            job_id: job_id.clone(),
            jobs: self.jobs.clone(),
            channels: self.cancel_channels.clone(),
        };

        let requested_types = request.resource_types.clone().unwrap_or_default();

        // Emitted before the spawn so the start event can never be ordered
        // after a terminal event from the background task.
        if let Some(audit) = &self.audit {
            audit::record_reindex_event(
                audit.sink.as_ref(),
                &audit.source_observer,
                agent.as_deref(),
                Some(tenant.tenant_id().as_str()),
                &job_id,
                "start",
                &requested_types,
                0,
                "0",
            )
            .await;
        }

        // Clone references for the background task
        let writers = self.writers.clone();
        let registries = self.registries.clone();
        let jobs = self.jobs.clone();
        let audit = self.audit.clone();
        let progress_interval = self.progress_interval;
        let prefetch = self.prefetch;
        let estimate_total = self.estimate_total;
        let time_scoped_parallel = self.time_scoped_parallel;
        let checkpoint_interval = self.checkpoint_interval;
        let checkpoints = self.checkpoints.get().cloned();
        let job_id_clone = job_id.clone();
        let audit_tenant = tenant.tenant_id().as_str().to_string();
        let (task_exit_tx, task_exit_rx) = oneshot::channel();

        // Spawn background task
        tokio::spawn(async move {
            // Declare this before the lifecycle guard. If the task is aborted,
            // the lifecycle guard marks the job failed before this signal wakes
            // the automatic coordinator.
            let task_exit = ReindexTaskExit(Some(task_exit_tx));
            let _lifecycle = lifecycle;
            let outcome = AssertUnwindSafe(run_reindex(
                job_id_clone.clone(),
                tenant,
                request,
                source,
                writers,
                registries,
                jobs.clone(),
                cancel_rx,
                progress_interval,
                prefetch,
                estimate_total,
                time_scoped_parallel,
                checkpoint,
                checkpoint_interval,
                checkpoints,
                refresh_statistics,
            ))
            .catch_unwind()
            .await;
            if outcome.is_err() {
                mark_failed(
                    &jobs,
                    &job_id_clone,
                    "Reindex task panicked before completing".to_string(),
                );
                tracing::error!(job_id = %job_id_clone, "reindex task panicked");
            }
            task_exit.signal();

            // Terminal audit event, read back from whatever state the run left
            // the job in.
            if let Some(audit) = audit {
                let (status, processed, has_errors) = {
                    let guard = jobs.read();
                    let progress = guard.get(&job_id_clone);
                    (
                        progress.map(|p| p.status).unwrap_or(ReindexStatus::Failed),
                        progress.map(|p| p.processed_resources).unwrap_or(0),
                        progress.is_some_and(ReindexProgress::has_errors),
                    )
                };
                let (phase, outcome) = match status {
                    // Completed means the traversal finished, not that every
                    // resource was indexed: resource errors make it a minor
                    // failure.
                    ReindexStatus::Completed if has_errors => ("complete", "4"),
                    ReindexStatus::Completed => ("complete", "0"),
                    ReindexStatus::Cancelled => ("cancel", "4"),
                    // Queued/InProgress are not reachable once the driver has
                    // returned; record them as failures rather than dropping
                    // the event entirely.
                    ReindexStatus::Failed | ReindexStatus::Queued | ReindexStatus::InProgress => {
                        ("fail", "8")
                    }
                };
                audit::record_reindex_event(
                    audit.sink.as_ref(),
                    &audit.source_observer,
                    agent.as_deref(),
                    Some(&audit_tenant),
                    &job_id_clone,
                    phase,
                    &requested_types,
                    processed,
                    outcome,
                )
                .await;
            }
        });

        Ok((job_id, task_exit_rx))
    }

    /// Gets the progress of a reindex job by id alone, whatever its tenant.
    ///
    /// Internal: for code that started the job itself. Code answering a
    /// request must use [`Self::get_progress_for_tenant`] (#2281).
    pub async fn get_progress(&self, job_id: &str) -> Option<ReindexProgress> {
        self.jobs.read().get(job_id).cloned()
    }

    /// Gets the progress of a job owned by `tenant_id`.
    ///
    /// A job of another tenant, and a job with no recorded tenant, is `None`,
    /// exactly like an unknown id, so its existence is not disclosed (#2281).
    pub async fn get_progress_for_tenant(
        &self,
        tenant_id: &str,
        job_id: &str,
    ) -> Option<ReindexProgress> {
        self.jobs
            .read()
            .get(job_id)
            .filter(|p| p.tenant_id.as_deref() == Some(tenant_id))
            .cloned()
    }

    /// Cancels a running job owned by `tenant_id`.
    ///
    /// A job of another tenant, and a job with no recorded tenant, is
    /// [`ReindexError::JobNotFound`], exactly like an unknown id; no
    /// cancellation signal is sent and the job is left untouched (#2281).
    pub async fn cancel_for_tenant(
        &self,
        tenant_id: &str,
        job_id: &str,
    ) -> Result<(), ReindexError> {
        if self
            .get_progress_for_tenant(tenant_id, job_id)
            .await
            .is_none()
        {
            return Err(ReindexError::JobNotFound {
                job_id: job_id.to_string(),
            });
        }
        self.cancel(job_id).await
    }

    /// Cancels a running reindex job by id alone, whatever its tenant.
    ///
    /// Internal: code answering a request must use
    /// [`Self::cancel_for_tenant`] (#2281).
    pub async fn cancel(&self, job_id: &str) -> Result<(), ReindexError> {
        // Check if job exists and is running
        {
            let jobs = self.jobs.read();
            let progress = jobs.get(job_id).ok_or_else(|| ReindexError::JobNotFound {
                job_id: job_id.to_string(),
            })?;

            if !progress.status.is_running() {
                return Ok(()); // Already finished
            }
        }

        // Raise the cancellation flag; the run sees it at its next page
        // boundary (every stream of it, when the type runs several).
        if let Some(tx) = self.cancel_channels.read().get(job_id) {
            tx.send_replace(true);
        }

        // Update status
        {
            let mut jobs = self.jobs.write();
            if let Some(progress) = jobs.get_mut(job_id)
                && progress.status.is_running()
            {
                progress.status = ReindexStatus::Cancelled;
                progress.completed_at = Some(chrono::Utc::now().to_rfc3339());
            }
        }

        Ok(())
    }

    /// Lists all jobs (active and recent).
    pub fn list_jobs(&self) -> Vec<ReindexProgress> {
        self.jobs.read().values().cloned().collect()
    }

    /// Removes terminal states older than the supplied age and limits retained
    /// terminal states to 1024. A task still owning its cancellation sender is
    /// protected even if cancellation has already marked its status terminal.
    pub fn cleanup_old_jobs(&self, max_age_seconds: i64) {
        cleanup_reindex_jobs(&self.jobs, &self.cancel_channels, max_age_seconds);
    }
}

impl std::fmt::Debug for ReindexOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReindexOperation")
            .field("active_jobs", &self.jobs.read().len())
            .field("writers", &self.writers.len())
            .finish()
    }
}

#[derive(Debug)]
enum AutomaticGenerationOutcome {
    Clean,
    Cancelled,
    /// The job completed, but every resource error it recorded is permanent.
    /// A rerun would be rejected the same way, so it is reported, not retried.
    PermanentErrors {
        count: usize,
        resources: String,
        first_error: String,
    },
    Failed {
        /// Status, error count and job-level error message.
        summary: String,
        /// Up to [`MAX_LOGGED_RESOURCE_ERRORS`] failing `Type/id`s, permanent
        /// or transient; empty when the job failed before any resource.
        resources: String,
        /// What a retry has to cover.
        retry: RetryScope,
    },
}

/// What the retry of a failed automatic generation covers.
#[derive(Debug, PartialEq, Eq)]
enum RetryScope {
    /// The job completed, and these resources failed transiently: only they
    /// are retried, not every resource of their types (#1125).
    Resources(Vec<ResourceRef>),
    /// Too many resources failed transiently to hold and fetch them one by
    /// one (more than [`MAX_RETRY_RESOURCES`]): every resource of the types
    /// that failed is retried, not the generation's other types.
    Types(Vec<String>),
    /// The job failed as a whole (start, count, fetch, panic), so which
    /// resources are missing is unknown: the generation is retried as it was.
    Generation,
}

/// Most transiently failed resources a retry names one by one. Past it the
/// retry rebuilds the failing types instead: a source without an indexed
/// by-id fetch pages its whole type for every batch of ids, and each named
/// resource is held in memory until the retry runs.
const MAX_RETRY_RESOURCES: usize = 50_000;

/// The work of one automatic generation.
#[derive(Debug, Clone)]
enum GenerationScope {
    /// Every resource of these types — or, with a floor, every resource of
    /// these types stored or updated since then (#945 L3).
    Types {
        types: Vec<String>,
        since: Option<DateTime<Utc>>,
    },
    /// Exactly these resources — the retry of a generation's transient
    /// resource failures, or what a manifest's receipts named.
    Resources(Vec<ResourceRef>),
}

impl GenerationScope {
    fn request(&self, options: AutomaticRunOptions) -> ReindexRequest {
        match self {
            Self::Types { types, since } => ReindexRequest::for_types(types.clone())
                // A time-scoped rebuild does not drop the value indexes:
                // building them again costs a pass over the whole index, out
                // of proportion for one manifest's rows, and search on the
                // store would be unindexed for everyone meanwhile (#945 L3).
                // `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE` lets it ask; the
                // run then drops them only if its window covers every live
                // row of the store (see `run_reindex`).
                .with_bulk_index_rebuild(
                    options.bulk_index_rebuild
                        && (since.is_none() || options.bulk_index_rebuild_since),
                )
                .with_updated_since(*since),
            // Dropping and rebuilding a writer's value indexes costs a pass
            // over its whole index: out of proportion for a handful of ids.
            Self::Resources(resources) => ReindexRequest::for_resources(resources.clone()),
        }
        .with_batch_size(options.batch_size)
        .with_batch_bytes(options.batch_bytes)
        .with_streams(options.streams)
    }

    /// The same scope without its time floor: what a source that cannot
    /// scope by time runs instead (#945 L3).
    fn unbounded(&self) -> Self {
        match self {
            Self::Types { types, .. } => Self::Types {
                types: types.clone(),
                since: None,
            },
            Self::Resources(resources) => Self::Resources(resources.clone()),
        }
    }

    /// The same types walked from `floor`: a generation that continues a
    /// checkpoint keeps the walk its cursors belong to (#4342).
    fn with_floor(self, floor: Option<DateTime<Utc>>) -> Self {
        match self {
            Self::Types { types, .. } => Self::Types {
                types,
                since: floor,
            },
            Self::Resources(resources) => Self::Resources(resources),
        }
    }

    /// The floor of a time-scoped type generation.
    fn since(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Types { since, .. } => *since,
            Self::Resources(_) => None,
        }
    }

    /// The distinct resource types the generation touches, sorted.
    fn types(&self) -> Vec<String> {
        match self {
            Self::Types { types, .. } => types.clone(),
            Self::Resources(resources) => resources
                .iter()
                .map(|r| r.resource_type.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        }
    }

    /// How many resources were named, for a resource generation.
    fn resource_count(&self) -> Option<usize> {
        match self {
            Self::Types { .. } => None,
            Self::Resources(resources) => Some(resources.len()),
        }
    }
}

/// `Type/id` of the first [`MAX_LOGGED_RESOURCE_ERRORS`] distinct failing
/// resources, joined for a log field.
fn logged_resources(errors: &[ReindexProgressError]) -> String {
    let mut seen = BTreeSet::new();
    errors
        .iter()
        .map(|error| format!("{}/{}", error.resource_type, error.resource_id))
        .filter(|name| seen.insert(name.clone()))
        .take(MAX_LOGGED_RESOURCE_ERRORS)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Decides what an automatic generation's finished job means for retry policy.
fn automatic_outcome(progress: Option<ReindexProgress>) -> AutomaticGenerationOutcome {
    match progress {
        Some(progress) if progress.status == ReindexStatus::Completed && !progress.has_errors() => {
            AutomaticGenerationOutcome::Clean
        }
        Some(progress) if progress.status == ReindexStatus::Cancelled => {
            AutomaticGenerationOutcome::Cancelled
        }
        Some(progress)
            if progress.status == ReindexStatus::Completed
                && progress.has_only_permanent_errors() =>
        {
            AutomaticGenerationOutcome::PermanentErrors {
                count: progress.error_count() as usize,
                resources: logged_resources(&progress.errors),
                first_error: progress
                    .errors
                    .first()
                    .map(|error| error.error.clone())
                    .unwrap_or_default(),
            }
        }
        Some(progress) => {
            // A completed job knows exactly which resources failed; the ones
            // that failed transiently are the retry. A job that failed as a
            // whole may have stopped before reaching most of its resources.
            let mut retryable: BTreeSet<ResourceRef> = progress
                .errors
                .iter()
                .filter(|error| error.retryable)
                .map(|error| ResourceRef::new(&error.resource_type, &error.resource_id))
                .collect();
            // Failures past the listed ones are only counted; their ids were
            // kept up to the retry limit, so the retry stays as precise.
            retryable.extend(progress.omitted_retry_ids.iter().cloned());
            let retry = if progress.status == ReindexStatus::Completed
                && progress.error_message.is_none()
                && !retryable.is_empty()
            {
                if retryable.len() > MAX_RETRY_RESOURCES {
                    RetryScope::Types(
                        retryable
                            .iter()
                            .map(|resource| resource.resource_type.clone())
                            .chain(progress.retry_types.iter().cloned())
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect(),
                    )
                } else {
                    RetryScope::Resources(retryable.into_iter().collect())
                }
            } else {
                RetryScope::Generation
            };
            AutomaticGenerationOutcome::Failed {
                summary: format!(
                    "status {:?}, {} resource errors{}",
                    progress.status,
                    progress.error_count(),
                    progress
                        .error_message
                        .as_deref()
                        .map(|message| format!(", error: {message}"))
                        .unwrap_or_default()
                ),
                resources: logged_resources(&progress.errors),
                retry,
            }
        }
        None => AutomaticGenerationOutcome::Failed {
            summary: "job status disappeared after task exit".to_string(),
            resources: String::new(),
            retry: RetryScope::Generation,
        },
    }
}

impl AutomaticReindexCoordinator {
    fn limits(&self, requested: usize) -> AutomaticReindexLimits {
        let requested = requested.max(1);
        let limits = self
            .limits
            .get_or_init(|| AutomaticReindexLimits::new(requested));
        if limits.max_concurrency != requested {
            tracing::warn!(
                configured = limits.max_concurrency,
                ignored = requested,
                "automatic reindex concurrency was already fixed for this operation"
            );
        }
        limits.clone()
    }

    async fn enqueue(self: Arc<Self>, request: EnqueueGeneration) {
        let EnqueueGeneration {
            op,
            tenant,
            resource_types,
            resources,
            context,
            options,
            max_concurrency,
            ledger,
        } = request;
        let requested_types: BTreeSet<_> = resource_types.into_iter().collect();
        let requested_resources: BTreeSet<ResourceRef> = resources.into_iter().collect();
        if requested_types.is_empty() && requested_resources.is_empty() {
            return;
        }
        let tenant_id = tenant.tenant_id().to_string();
        let limits = self.limits(max_concurrency);

        // Same-tenant callbacks never wait for admission. They only add to the
        // one pending set already owned by that tenant's driver.
        {
            let mut tenants = self.tenants.lock().await;
            if let Some(state) = tenants.get_mut(&tenant_id) {
                state.merge_request(requested_types, requested_resources, &context);
                state.context = context.clone();
                state.options = options;
                state.ledger = ledger.clone();
                tracing::info!(
                    tenant = %tenant_id,
                    submission = ?context.submission_id,
                    manifest = ?context.manifest_id,
                    types = ?merged_type_request(&state.type_requests).types,
                    since = ?merged_type_request(&state.type_requests).since.floor(),
                    resources = state.queued_resources(),
                    "merged deferred reindex work into the pending generation"
                );
                return;
            }
        }

        // A waiter must also wake when another callback inserts this tenant.
        // Otherwise two simultaneous first callbacks can both observe an
        // absent entry and the loser can wait for admission until the winner's
        // whole scan has drained instead of merging into its pending set.
        let resident_permit = loop {
            let changed = self.tenant_changed.notified();
            {
                let mut tenants = self.tenants.lock().await;
                if let Some(state) = tenants.get_mut(&tenant_id) {
                    state.merge_request(
                        requested_types.clone(),
                        requested_resources.clone(),
                        &context,
                    );
                    state.context = context.clone();
                    state.options = options;
                    state.ledger = ledger.clone();
                    return;
                }
            }
            tokio::select! {
                biased;
                permit = limits.resident_tenants.clone().acquire_owned() => {
                    let Ok(permit) = permit else {
                        tracing::warn!(
                            tenant = %tenant_id,
                            "deferred reindex coordinator closed before admission; run $reindex manually"
                        );
                        return;
                    };
                    break permit;
                }
                _ = changed => {}
            }
        };

        // Another callback for the same tenant may have won admission while we
        // waited. Merge into it and release this redundant permit.
        {
            let mut tenants = self.tenants.lock().await;
            if let Some(state) = tenants.get_mut(&tenant_id) {
                state.merge_request(requested_types, requested_resources, &context);
                state.context = context;
                state.options = options;
                state.ledger = ledger;
                return;
            }
            let mut state = AutomaticTenantState {
                options,
                ledger,
                ..Default::default()
            };
            state.merge_request(requested_types, requested_resources, &context);
            state.context = context;
            tenants.insert(tenant_id.clone(), state);
        }
        self.tenant_changed.notify_waiters();

        tokio::spawn(self.run_tenant(op, tenant, tenant_id, limits, resident_permit));
    }

    /// Refreshes the planner statistics after a tenant's work. Without `force`
    /// not next to another refresh, which covers the same tables.
    async fn refresh_statistics(&self, source: &dyn ReindexSource, force: bool) {
        let _refreshing = if force {
            self.statistics.lock().await
        } else {
            let Ok(free) = self.statistics.try_lock() else {
                return;
            };
            free
        };
        source.refresh_planner_statistics(force).await;
    }

    /// Waits until fewer than [`MAX_QUEUED_RESOURCES`] named resources are
    /// queued over all tenants.
    async fn wait_for_room(&self) {
        loop {
            // Created before the count, so a generation that ends in between
            // still wakes it.
            let changed = self.tenant_changed.notified();
            let queued: usize = self
                .tenants
                .lock()
                .await
                .values()
                .map(AutomaticTenantState::queued_resources)
                .sum();
            if queued < MAX_QUEUED_RESOURCES {
                return;
            }
            changed.await;
        }
    }

    async fn run_tenant(
        self: Arc<Self>,
        op: Arc<ReindexOperation>,
        tenant: TenantContext,
        tenant_id: String,
        limits: AutomaticReindexLimits,
        resident_permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        let mut resident_permit = Some(resident_permit);
        let mut rebuilt_much = false;
        loop {
            // Read before the requests are taken: it decides which of them the
            // generation takes. `plan_checkpoint` has the last word.
            let ledger = self
                .tenants
                .lock()
                .await
                .get(&tenant_id)
                .filter(|state| !state.type_requests.is_empty())
                .and_then(|state| state.ledger.clone());
            let resumable = match ledger {
                Some(ledger) => {
                    let fingerprint = op.checkpoint_fingerprint(&tenant);
                    load_checkpoint_with_retry(&ledger, &tenant)
                        .await
                        .ok()
                        .flatten()
                        .filter(|checkpoint| checkpoint.scope.fingerprint == fingerprint)
                }
                None => None,
            };
            let (
                mut scope,
                requesters,
                first_attempt,
                generation,
                context,
                covered_manifests,
                owed_manifests,
                worked,
                options,
                ledger,
            ) = {
                let mut tenants = self.tenants.lock().await;
                let Some(state) = tenants.get_mut(&tenant_id) else {
                    return;
                };
                // Whole types first. A queued resource retry whose type is
                // about to be rebuilt in full is covered by that rebuild. A
                // time-scoped rebuild covers nothing but its window — the
                // queued resources may well predate its floor — so they stay
                // queued for a resource generation of their own (#945 L3).
                let mut first_attempt = false;
                // Whose work this generation does, all of it or a part.
                let mut worked: BTreeSet<String> = BTreeSet::new();
                let mut requesters: BTreeSet<Option<String>> = BTreeSet::new();
                let mut continues_first = false;
                let scope = if !state.type_requests.is_empty() {
                    let requests;
                    (requests, continues_first) = state.take_type_requests(resumable.as_ref());
                    let TypeRequest { types, since } = merged_type_request(&requests);
                    let since = since.floor();
                    requesters = requests.into_keys().collect();
                    if continues_first {
                        tracing::info!(
                            tenant = %tenant_id,
                            manifests = ?requesters.iter().flatten().collect::<Vec<_>>(),
                            "continuing the interrupted search index rebuild first; the other pending manifests are rebuilt after it"
                        );
                    } else if since.is_none() {
                        state.resource_requests.retain_mut(|request| {
                            let queued = request.resources.len();
                            request
                                .resources
                                .retain(|resource| !types.contains(&resource.resource_type));
                            if request.resources.len() < queued {
                                worked.extend(request.manifests.iter().cloned());
                            }
                            !request.resources.is_empty()
                        });
                    }
                    worked.extend(requesters.iter().flatten().cloned());
                    GenerationScope::Types {
                        types: types.into_iter().collect(),
                        since,
                    }
                } else if let Some(request) =
                    state.take_resource_requests(state.options.max_resources)
                {
                    first_attempt = request.first_attempt;
                    worked = request.manifests;
                    GenerationScope::Resources(request.resources.into_iter().collect())
                } else {
                    tenants.remove(&tenant_id);
                    return;
                };
                let generation = state.next_generation;
                state.next_generation += 1;
                state.waiting_for_generation = true;
                let continued: BTreeSet<String> = requesters.iter().flatten().cloned().collect();
                (
                    scope,
                    requesters,
                    first_attempt,
                    generation,
                    state.context.clone(),
                    // Every manifest merged so far was fully stored before
                    // this generation starts, whether or not its marker is
                    // this generation's to clear. One that continues a
                    // checkpoint covers only the manifests it took.
                    if continues_first {
                        continued.clone()
                    } else {
                        state.owed_manifests.clone()
                    },
                    // A manifest that stays queued in part (a time-scoped
                    // generation leaves named resources, #945 L3) keeps its
                    // marker until the generation that does the rest: a
                    // restart in between must still resume it.
                    state.take_finishing_manifests(),
                    worked,
                    state.options,
                    state.ledger.clone(),
                )
            };
            let resource_types = scope.types();
            let resource_count = scope.resource_count();

            // Acquire for each generation, then release before a follow-up.
            // Tokio's fair semaphore lets another resident tenant run first.
            let Ok(running_permit) = limits.running_generations.clone().acquire_owned().await
            else {
                tracing::warn!(
                    tenant = %tenant_id,
                    generation,
                    "deferred reindex coordinator closed; run $reindex manually"
                );
                self.tenants.lock().await.remove(&tenant_id);
                return;
            };
            if let Some(state) = self.tenants.lock().await.get_mut(&tenant_id) {
                state.waiting_for_generation = false;
            }

            // A generation of whole types stores its progress and continues
            // an interrupted one's (#4342). Named resources have no cursor, and
            // a generation takes few enough of them to repeat it; one that owes
            // no marker would never be resumed.
            let checkpoint = match (&ledger, &scope) {
                (Some(ledger), GenerationScope::Types { since, .. })
                    if !covered_manifests.is_empty() =>
                {
                    let plan =
                        plan_checkpoint(ledger, &op, &tenant, covered_manifests.clone(), *since)
                            .await;
                    if let Some(resume) = &plan.resume {
                        scope = scope.with_floor(resume.scope.since);
                    }
                    Some(plan)
                }
                _ => None,
            };
            let mut started = op
                .start_checkpointed(
                    tenant.clone(),
                    scope.request(options),
                    None,
                    checkpoint,
                    false,
                )
                .await;
            // A source without a time index (S3) refuses a floor (#945 L3):
            // the generation then walks its types whole, as it did before
            // floors existed, rather than failing and leaving the manifest's
            // resources unsearchable.
            if let (Err(ReindexError::Unsupported { capability }), Some(since)) =
                (&started, scope.since())
            {
                tracing::info!(
                    tenant = %tenant_id,
                    generation,
                    types = ?resource_types,
                    since = %since.to_rfc3339(),
                    capability = %capability,
                    "the reindex source cannot scope a rebuild by time; rebuilding the whole types"
                );
                let checkpoint = match &ledger {
                    Some(ledger) if !covered_manifests.is_empty() => Some(
                        plan_checkpoint(ledger, &op, &tenant, covered_manifests.clone(), None)
                            .await,
                    ),
                    _ => None,
                };
                started = op
                    .start_checkpointed(
                        tenant.clone(),
                        scope.unbounded().request(options),
                        None,
                        checkpoint,
                        false,
                    )
                    .await;
            }
            let (job_id, outcome) = match started {
                Ok((job_id, task_exit)) => {
                    tracing::info!(
                        tenant = %tenant_id,
                        generation,
                        job_id = %job_id,
                        submission = ?context.submission_id,
                        manifest = ?context.manifest_id,
                        manifests = ?owed_manifests,
                        types = ?resource_types,
                        since = ?scope.since().map(|since| since.to_rfc3339()),
                        resources = ?resource_count,
                        "deferred reindex generation started"
                    );
                    let _ = task_exit.await;
                    let outcome = automatic_outcome(op.get_progress(&job_id).await);
                    (Some(job_id), outcome)
                }
                Err(error) => (
                    None,
                    AutomaticGenerationOutcome::Failed {
                        summary: format!("failed to start reindex job: {error}"),
                        resources: String::new(),
                        retry: RetryScope::Generation,
                    },
                ),
            };
            drop(running_permit);

            // `Some(n)`: this generation's retry was queued, covering `n`
            // resources, or every resource of its types when `None`.
            let mut retry: Option<Option<usize>> = None;
            let (continue_driver, resumed) = {
                let mut tenants = self.tenants.lock().await;
                let Some(state) = tenants.get_mut(&tenant_id) else {
                    return;
                };
                match &outcome {
                    AutomaticGenerationOutcome::Clean => {
                        state.consecutive_failures = 0;
                    }
                    AutomaticGenerationOutcome::Cancelled => {
                        state.consecutive_failures = 0;
                    }
                    AutomaticGenerationOutcome::PermanentErrors { .. } => {
                        state.consecutive_failures = 0;
                    }
                    AutomaticGenerationOutcome::Failed {
                        retry: scope_retry, ..
                    } => {
                        match (&scope, scope_retry) {
                            // A resource generation that a manifest's
                            // receipts named is a first attempt: it gets one
                            // retry, as a whole-type generation does. One
                            // that only retried earlier failures is not
                            // retried again.
                            (GenerationScope::Resources(resources), scope_retry) => {
                                if first_attempt {
                                    let retry_resources: Vec<ResourceRef> = match scope_retry {
                                        RetryScope::Resources(failed) => failed.clone(),
                                        RetryScope::Types(failing) => resources
                                            .iter()
                                            .filter(|r| failing.contains(&r.resource_type))
                                            .cloned()
                                            .collect(),
                                        RetryScope::Generation => resources.clone(),
                                    };
                                    if !retry_resources.is_empty() {
                                        retry = Some(Some(retry_resources.len()));
                                        state.retry_resources(worked.clone(), retry_resources);
                                    }
                                }
                                state.consecutive_failures = 0;
                            }
                            // Only the resources that failed transiently are
                            // retried. That retry is bounded by being a
                            // resource generation, so the types' budget resets
                            // — unless this generation already was the retry.
                            (GenerationScope::Types { .. }, RetryScope::Resources(resources)) => {
                                if state.consecutive_failures == 0 {
                                    state.retry_resources(worked.clone(), resources.clone());
                                    retry = Some(Some(resources.len()));
                                }
                                state.consecutive_failures = 0;
                            }
                            (GenerationScope::Types { types, since }, scope_retry) => {
                                let retry_types = match scope_retry {
                                    RetryScope::Types(failing) => failing,
                                    _ => types,
                                };
                                state.consecutive_failures += 1;
                                if state.consecutive_failures == 1 {
                                    // The retry keeps this generation's floor
                                    // (#945 L3), merged with whatever a later
                                    // callback queued meanwhile.
                                    // It is also owed to the manifests whose
                                    // named resources this generation took.
                                    let taken = worked.iter().cloned().map(Some);
                                    for manifest in requesters.iter().cloned().chain(taken) {
                                        state.request_types(
                                            manifest,
                                            retry_types.iter().cloned(),
                                            *since,
                                        );
                                    }
                                    retry = Some(None);
                                } else {
                                    // This generation exhausted its retry, but
                                    // callbacks may have queued independent work
                                    // while it ran. Give that later batch its own
                                    // retry budget instead of removing the whole
                                    // tenant entry below.
                                    state.consecutive_failures = 0;
                                }
                            }
                        }
                    }
                }
                // A queued retry finishes this generation's work, so the markers
                // it owed go with the retry and are cleared when that ends. A
                // failure that is not retried leaves them set for a restart to
                // resume, as does a cancellation.
                // Then no later generation may clear them either, if the manifest
                // had more work queued.
                if retry.is_some() {
                    state.owed_manifests.extend(owed_manifests.iter().cloned());
                } else if matches!(
                    outcome,
                    AutomaticGenerationOutcome::Failed { .. }
                        | AutomaticGenerationOutcome::Cancelled
                ) {
                    state.owed_manifests.retain(|id| !worked.contains(id));
                }
                if state.type_requests.is_empty() && state.resource_requests.is_empty() {
                    let state = tenants.remove(&tenant_id);
                    (false, state.map(|state| state.resumed).unwrap_or_default())
                } else {
                    (true, Vec::new())
                }
            };
            self.tenant_changed.notify_waiters();

            if let (GenerationScope::Types { since, .. }, Some(id)) = (&scope, &job_id) {
                rebuilt_much |= op
                    .jobs
                    .read()
                    .get(id)
                    .is_some_and(|job| !rebuilds_little(*since, job.processed_resources));
            }
            // Once for all the generations, and before the last markers go, so a
            // restart in between repeats it. Resumed work leaves the forced one
            // to the last tenant that has any, whose markers then still say so.
            if !continue_driver {
                // Another tenant does not have to wait for it.
                resident_permit.take();
                let last_resumed = resumed.iter().filter(|all| all.finish_one()).count() > 0;
                let force = last_resumed || (rebuilt_much && resumed.is_empty());
                self.refresh_statistics(op.source.as_ref(), force).await;
            }

            // The rebuild these manifests owed has run — cleanly, or with
            // resources the backend rejects on every attempt. Either way there
            // is nothing left for a restart to resume, so the markers go
            // (#1125) — every one the generation covered, not only the last
            // merged request's (#1213). A failure keeps them: the work is
            // still outstanding.
            if matches!(
                outcome,
                AutomaticGenerationOutcome::Clean
                    | AutomaticGenerationOutcome::PermanentErrors { .. }
            ) && let Some(ledger) = &ledger
            {
                // The checkpoint outlives the markers, never the reverse: if
                // a marker's clear fails or is lost, the next start finds the
                // rebuild done and only clears the marker (#4342).
                let mut finished = BTreeSet::new();
                for manifest_id in &owed_manifests {
                    if ledger.rebuild_finished(&tenant, manifest_id).await {
                        finished.insert(manifest_id.clone());
                    }
                }
                if !finished.is_empty() {
                    retire_checkpoint(ledger, &tenant, &finished).await;
                }
            }

            #[cfg(test)]
            if !continue_driver && let Some(barrier) = self.terminal_barrier.lock().await.take() {
                barrier.removed.notify_one();
                let permit = barrier
                    .resume
                    .acquire()
                    .await
                    .expect("terminal test barrier remains open");
                permit.forget();
            }

            match outcome {
                AutomaticGenerationOutcome::Clean => tracing::info!(
                    tenant = %tenant_id,
                    generation,
                    job_id = ?job_id,
                    types = ?resource_types,
                    "deferred reindex generation completed"
                ),
                AutomaticGenerationOutcome::Cancelled => tracing::warn!(
                    tenant = %tenant_id,
                    generation,
                    job_id = ?job_id,
                    types = ?resource_types,
                    "deferred reindex generation was cancelled"
                ),
                AutomaticGenerationOutcome::PermanentErrors {
                    count,
                    resources,
                    first_error,
                } => tracing::error!(
                    tenant = %tenant_id,
                    generation,
                    job_id = ?job_id,
                    types = ?resource_types,
                    errors = count,
                    resources = %resources,
                    first_error = %first_error,
                    "deferred reindex completed, but resources were rejected permanently and are stored but not searchable; not retrying because a rerun fails the same way (every failure is listed by $reindex-status for this job)"
                ),
                AutomaticGenerationOutcome::Failed {
                    summary, resources, ..
                } => match retry {
                    Some(retried) => tracing::warn!(
                        tenant = %tenant_id,
                        generation,
                        job_id = ?job_id,
                        error = %summary,
                        types = ?resource_types,
                        resources = %resources,
                        retry_resources = ?retried,
                        retry_scope = if retried.is_some() {
                            "failed resources only"
                        } else {
                            "whole types"
                        },
                        "deferred reindex generation failed; retrying once"
                    ),
                    None => tracing::error!(
                        tenant = %tenant_id,
                        generation,
                        job_id = ?job_id,
                        error = %summary,
                        types = ?resource_types,
                        generation_resources = ?resource_count,
                        resources = %resources,
                        "deferred reindex failed twice; run $reindex manually (every failure is listed by $reindex-status for this job)"
                    ),
                },
            }

            if !continue_driver {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
}

/// The error a source's refusal to narrow itself (`with_id_range`,
/// `with_updated_since`) becomes before a job id is issued: a capability the
/// source lacks is [`ReindexError::Unsupported`], anything else a storage
/// error.
fn scope_error(error: crate::error::StorageError) -> ReindexError {
    match error {
        crate::error::StorageError::Backend(
            crate::error::BackendError::UnsupportedCapability { capability, .. },
        ) => ReindexError::Unsupported { capability },
        error => ReindexError::StorageError {
            message: error.to_string(),
        },
    }
}

/// Marks a job as failed.
fn mark_failed(jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>, job_id: &str, error: String) {
    let mut jobs_guard = jobs.write();
    if let Some(progress) = jobs_guard.get_mut(job_id)
        && progress.status.is_running()
    {
        progress.status = ReindexStatus::Failed;
        progress.error_message = Some(error);
        progress.completed_at = Some(chrono::Utc::now().to_rfc3339());
    }
}

/// How the page loop of a run ended, short of completion.
enum RunExit {
    Cancelled,
    Failed(String),
}

/// Marks a job as cancelled.
fn mark_cancelled(jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>, job_id: &str) {
    let mut jobs_guard = jobs.write();
    if let Some(progress) = jobs_guard.get_mut(job_id)
        && progress.status.is_running()
    {
        progress.status = ReindexStatus::Cancelled;
        progress.completed_at = Some(chrono::Utc::now().to_rfc3339());
    }
}

/// Records a per-resource error against the job without aborting the run.
///
/// Only the first [`MAX_REPORTED_RESOURCE_ERRORS`] errors are kept in full.
/// Later ones are counted, and a transient one also keeps its id (up to
/// [`MAX_RETRY_RESOURCES`] + 1 of them) so the automatic retry can name it, so
/// the job's memory does not grow with the number of failed resources.
fn push_error(
    jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>,
    job_id: &str,
    resource_type: &str,
    resource_id: &str,
    error: String,
    retryable: bool,
) {
    let mut jobs_guard = jobs.write();
    if let Some(progress) = jobs_guard.get_mut(job_id) {
        if retryable && !progress.retry_types.contains(resource_type) {
            progress.retry_types.insert(resource_type.to_string());
        }
        if progress.errors.len() < MAX_REPORTED_RESOURCE_ERRORS {
            progress.errors.push(ReindexProgressError {
                resource_type: resource_type.to_string(),
                resource_id: resource_id.to_string(),
                error,
                retryable,
            });
        } else {
            progress.errors_omitted += 1;
            if !retryable {
                progress.omitted_permanent += 1;
            } else if progress.omitted_retry_ids.len() <= MAX_RETRY_RESOURCES {
                progress
                    .omitted_retry_ids
                    .insert(ResourceRef::new(resource_type, resource_id));
            }
        }
    }
}

/// Records a per-resource error against the job and in the log. The log is
/// shared by every page stream of the run, so it sits behind a mutex that is
/// held only for the record itself.
#[allow(clippy::too_many_arguments)]
fn record_resource_failure(
    jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>,
    job_id: &str,
    failures: &parking_lot::Mutex<ResourceFailureLog>,
    resource_type: &str,
    resource_id: &str,
    error: String,
    retryable: bool,
) {
    failures
        .lock()
        .record(resource_type, resource_id, &error, retryable);
    push_error(jobs, job_id, resource_type, resource_id, error, retryable);
}

/// What one batch cost and produced, for the run's accounting (#1403).
#[derive(Debug, Default)]
struct BatchOutcome {
    /// Sum of entries over resources at least one writer wrote (what
    /// `entries_created` advanced by).
    entries: u64,
    /// Writer `Err`s recorded for this batch, over all writers.
    failed: u64,
    /// Time inside `write_search_entries_page_timed`, summed over writers.
    write: Duration,
    /// What the writers measured, accumulated over writers.
    writer: ReindexPageStats,
    /// Resources the page tried to write.
    page_resources: usize,
    /// Whether every resource of the page failed transiently in at least one
    /// writer: a writer that is down, as opposed to a bad document.
    page_failed: bool,
    /// The last transient failure of the page, for the stop message.
    last_error: Option<String>,
}

/// A page failed when every resource failed and at least one of them failed
/// transiently: a resource that cannot be indexed at all (an extraction error)
/// does not hide a store that is down.
fn page_failed(failed_any: &[bool], failed_transiently: &[bool]) -> bool {
    !failed_any.is_empty()
        && failed_any.iter().all(|failed| *failed)
        && failed_transiently.iter().any(|failed| *failed)
}

/// Counts pages that failed transiently end to end, in a row, and says when to
/// give up: a store that fails page after page will not recover by being asked
/// again, and the run would only pile up one error per resource.
fn track_failed_pages(consecutive: &mut u32, batch: &BatchOutcome) -> Result<(), RunExit> {
    if batch.page_resources == 0 {
        return Ok(());
    }
    if !batch.page_failed {
        *consecutive = 0;
        return Ok(());
    }
    *consecutive += 1;
    if *consecutive >= MAX_CONSECUTIVE_FAILED_PAGES {
        return Err(RunExit::Failed(format!(
            "stopped after {} consecutive failed pages; last error: {}",
            *consecutive,
            batch.last_error.as_deref().unwrap_or("unknown")
        )));
    }
    Ok(())
}

/// Rewrites one batch of resources through every writer and advances the
/// job's counters by `resources.len() + extra_processed`.
///
/// Page-at-a-time so a writer can wrap it in one transaction; each writer
/// reports a per-resource outcome for error attribution. The entry count for
/// progress comes from the writers' own extraction — the driver no longer
/// extracts a second time just to count. `extra_processed` accounts for rows
/// of the batch that were read but not written (skipped, or deleted since
/// they were named), and returns the batch's accounting for the run's log
/// lines (#1403).
#[allow(clippy::too_many_arguments)]
async fn write_resource_batch(
    tenant: &TenantContext,
    writers: &[Arc<dyn ReindexTarget>],
    jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>,
    job_id: &str,
    failures: &parking_lot::Mutex<ResourceFailureLog>,
    resource_type: &str,
    resources: &[StoredResource],
    extra_processed: u64,
    metadata: Option<MetadataOnly>,
    total_is_estimated: bool,
) -> BatchOutcome {
    if let Some(metadata) = metadata {
        return write_metadata_batch(
            tenant,
            writers,
            jobs,
            job_id,
            failures,
            resource_type,
            resources,
            extra_processed,
            metadata,
            total_is_estimated,
        )
        .await;
    }
    let mut wrote_any: Vec<bool> = vec![false; resources.len()];
    let mut entry_counts: Vec<u64> = vec![0; resources.len()];
    let mut batch = BatchOutcome {
        page_resources: resources.len(),
        ..BatchOutcome::default()
    };
    let mut failed_transiently: Vec<bool> = vec![false; resources.len()];
    let mut failed_any: Vec<bool> = vec![false; resources.len()];
    if !resources.is_empty() {
        for writer in writers {
            let mut page_stats = ReindexPageStats::default();
            let started = Instant::now();
            let outcomes = writer
                .write_search_entries_page_timed(tenant, resources, &mut page_stats)
                .await;
            batch.write += started.elapsed();
            batch.writer.accumulate(&page_stats);
            for (i, outcome) in outcomes.into_iter().enumerate() {
                match outcome {
                    Ok(written) => {
                        wrote_any[i] = true;
                        entry_counts[i] = entry_counts[i].max(written as u64);
                    }
                    Err(e) => {
                        batch.failed += 1;
                        let transient = is_transient_error(&e);
                        failed_any[i] = true;
                        let message = format!("Failed to rebuild index entries: {e}");
                        if transient {
                            failed_transiently[i] = true;
                            batch.last_error = Some(message.clone());
                        }
                        record_resource_failure(
                            jobs,
                            job_id,
                            failures,
                            resource_type,
                            resources[i].id(),
                            message,
                            transient,
                        )
                    }
                }
            }
        }
    }

    let entries: u64 = wrote_any
        .iter()
        .zip(&entry_counts)
        .filter(|(w, _)| **w)
        .map(|(_, e)| e)
        .sum();
    batch.entries = entries;
    batch.page_failed = page_failed(&failed_any, &failed_transiently);

    let mut jobs_guard = jobs.write();
    if let Some(progress) = jobs_guard.get_mut(job_id) {
        progress.processed_resources += resources.len() as u64 + extra_processed;
        // A run sized by an estimate raises its total once it has processed
        // more than that, so `percentage()` stays at or below 100 and a run
        // that stops early never reports more processed than its total. A
        // counted total is left as it is.
        if total_is_estimated {
            progress.total_resources = progress.total_resources.max(progress.processed_resources);
        }
        progress.entries_created += entries;
        merge_parameter_tallies(
            &mut progress.parameter_warnings,
            &batch.writer.parameter_failures,
        );
    }
    drop(jobs_guard);

    batch
}

/// A metadata-only run's options (#2008); see
/// [`ReindexRequest::metadata_only`].
#[derive(Clone, Copy)]
struct MetadataOnly {
    skip_existing: bool,
}

/// The metadata-only counterpart of [`write_resource_batch`] (#2008): writes
/// each resource's search metadata through every writer, and advances
/// `metadata_updated` instead of `entries_created`. `writers` holds only those
/// that support it.
#[allow(clippy::too_many_arguments)]
async fn write_metadata_batch(
    tenant: &TenantContext,
    writers: &[Arc<dyn ReindexTarget>],
    jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>,
    job_id: &str,
    failures: &parking_lot::Mutex<ResourceFailureLog>,
    resource_type: &str,
    resources: &[StoredResource],
    extra_processed: u64,
    metadata: MetadataOnly,
    total_is_estimated: bool,
) -> BatchOutcome {
    let mut batch = BatchOutcome {
        page_resources: resources.len(),
        ..BatchOutcome::default()
    };
    let mut failed_transiently: Vec<bool> = vec![false; resources.len()];
    let mut failed_any: Vec<bool> = vec![false; resources.len()];
    let mut updated = 0;
    if !resources.is_empty() {
        for writer in writers {
            let started = Instant::now();
            let (outcomes, written, page_parameter_failures) = writer
                .write_search_metadata_page(tenant, resources, metadata.skip_existing)
                .await;
            tally_parameter_failures(
                &mut batch.writer.parameter_failures,
                page_parameter_failures,
            );
            batch.write += started.elapsed();
            updated = updated.max(written);
            for (i, outcome) in outcomes.into_iter().enumerate() {
                if let Err(e) = outcome {
                    batch.failed += 1;
                    let transient = is_transient_error(&e);
                    failed_any[i] = true;
                    let message = format!("Failed to write search metadata: {e}");
                    if transient {
                        failed_transiently[i] = true;
                        batch.last_error = Some(message.clone());
                    }
                    record_resource_failure(
                        jobs,
                        job_id,
                        failures,
                        resource_type,
                        resources[i].id(),
                        message,
                        transient,
                    )
                }
            }
        }
    }

    batch.page_failed = page_failed(&failed_any, &failed_transiently);
    let mut jobs_guard = jobs.write();
    if let Some(progress) = jobs_guard.get_mut(job_id) {
        progress.processed_resources += resources.len() as u64 + extra_processed;
        if total_is_estimated {
            progress.total_resources = progress.total_resources.max(progress.processed_resources);
        }
        progress.metadata_updated += updated;
        merge_parameter_tallies(
            &mut progress.parameter_warnings,
            &batch.writer.parameter_failures,
        );
    }
    drop(jobs_guard);

    batch
}

/// How long the driver stands back between two page writes.
///
/// Pages are written back-to-back, and on the SQLite backend each one is an
/// `IMMEDIATE` transaction: without a gap the rebuild re-takes the write lock
/// before any foreground writer that is parked on it gets to run, so a single
/// small insert can wait out the whole `busy_timeout` and fail with "database
/// is locked" (#1185). See [`DEFERRED_REINDEX_BATCH_SIZE`] for the other half
/// of this trade-off — page size sets how long each lock hold lasts, this sets
/// how long the gap between them is.
///
/// Milliseconds, not microseconds: SQLite's busy handler backs off on a
/// millisecond granularity, so a shorter window would close again before a
/// waiting writer is retried. At the deferred page size of 1,000 resources a
/// page takes roughly half a second to write, so this costs about 1% of the
/// rebuild's wall clock.
const REINDEX_PAGE_YIELD: Duration = Duration::from_millis(5);

/// How often, at most, a running reindex logs `reindex progress` (#1403).
/// Checked at page boundaries, so a page that outlasts it shows up as a
/// longer `interval_ms`.
const REINDEX_PROGRESS_INTERVAL: Duration = Duration::from_secs(60);

/// Yields the runtime and the storage write lock between two page writes.
///
/// [`tokio::task::yield_now`] alone only returns the tokio worker to the
/// scheduler; the SQLite write lock is released by the `COMMIT` that already
/// happened, so what a parked foreground writer actually needs is wall-clock
/// time in which this task is not asking for the lock again. Hence the sleep.
async fn yield_between_pages() {
    tokio::task::yield_now().await;
    tokio::time::sleep(REINDEX_PAGE_YIELD).await;
}

/// Attempts a read of the source makes before a transient error ends the run
/// (the first try plus retries, #2278).
const READ_ATTEMPTS: u32 = 3;

/// Pause before retry `n` of a read is `n` times this.
#[cfg(not(test))]
const READ_RETRY_BACKOFF: Duration = Duration::from_millis(250);
#[cfg(test)]
const READ_RETRY_BACKOFF: Duration = Duration::from_millis(1);

/// Retries `op` while the result is a transient error (see
/// [`is_transient_error`]), up to [`READ_ATTEMPTS`] attempts in all, `first`
/// being the first. A permanent error, or success, is returned at once.
async fn retry_transient_read<T, F, Fut>(first: StorageResult<T>, mut op: F) -> StorageResult<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = StorageResult<T>>,
{
    let mut result = first;
    for attempt in 1..READ_ATTEMPTS {
        match &result {
            Err(error) if is_transient_error(error) => {
                tracing::warn!(attempt, error = %error, "transient reindex read error; retrying");
            }
            _ => return result,
        }
        tokio::time::sleep(READ_RETRY_BACKOFF * attempt).await;
        result = op().await;
    }
    result
}

/// Ids in `requested` that `found` does not contain, in `requested` order.
fn ids_missing_from(requested: &[String], found: &[StoredResource]) -> Vec<String> {
    let present: std::collections::HashSet<&str> = found.iter().map(|r| r.id()).collect();
    requested
        .iter()
        .filter(|id| !present.contains(id.as_str()))
        .cloned()
        .collect()
}

/// Deletes `ids` (resources gone from the source) from the index of every
/// writer in `writers`, returning how many entries went.
async fn delete_ids_from_writers(
    writers: &[Arc<dyn ReindexTarget>],
    tenant: &TenantContext,
    resource_type: &str,
    ids: &[String],
) -> StorageResult<u64> {
    let mut removed = 0;
    if ids.is_empty() {
        return Ok(removed);
    }
    for writer in writers {
        removed += writer
            .delete_search_entries_for_resources(tenant, resource_type, ids)
            .await?;
    }
    Ok(removed)
}

/// Removes stale entries of live `resources` from writers whose page write does
/// not replace all entries (e.g. Elasticsearch's dropped `contained[]` docs).
async fn clear_stale_entries_from_writers(
    writers: &[Arc<dyn ReindexTarget>],
    tenant: &TenantContext,
    resource_type: &str,
    resources: &[StoredResource],
) -> StorageResult<u64> {
    let mut removed = 0;
    if resources.is_empty() {
        return Ok(removed);
    }
    for writer in writers {
        if writer.page_write_replaces_all_entries() {
            continue;
        }
        removed += writer
            .clear_stale_entries_for_live_resources(tenant, resource_type, resources)
            .await?;
    }
    Ok(removed)
}

/// Sweeps the index entries of resources the source no longer holds, after a
/// `clearExisting` run rebuilt every live resource (#2278). Per writer and per
/// type it pages the ids the writer indexed, asks the source which are live,
/// re-checks the ones that are not (a resource created meanwhile is live
/// again) and deletes the rest. Writers that cannot list their index are
/// skipped with a warning; an error in one writer does not stop the others.
/// Returns the number of entries removed, or the errors joined, or `Ok(None)`
/// when cancelled.
#[allow(clippy::too_many_arguments)]
async fn sweep_orphans(
    tenant: &TenantContext,
    source: &Arc<dyn ReindexSource>,
    writers: &[Arc<dyn ReindexTarget>],
    resource_types: &[String],
    limit: u32,
    cancel: &watch::Receiver<bool>,
    jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>,
    job_id: &str,
) -> Result<Option<u64>, String> {
    let mut removed_total = 0u64;
    let mut errors: Vec<String> = Vec::new();
    for (index, writer) in writers.iter().enumerate() {
        'types: for resource_type in resource_types {
            let mut cursor: Option<String> = None;
            loop {
                if *cancel.borrow() {
                    return Ok(None);
                }
                let listed = retry_transient_read(
                    writer
                        .list_indexed_resource_ids_page(
                            tenant,
                            resource_type,
                            cursor.as_deref(),
                            limit,
                        )
                        .await,
                    || {
                        writer.list_indexed_resource_ids_page(
                            tenant,
                            resource_type,
                            cursor.as_deref(),
                            limit,
                        )
                    },
                )
                .await;
                let (ids, next) = match listed {
                    Ok(page) => page,
                    Err(crate::error::StorageError::Backend(
                        crate::error::BackendError::UnsupportedCapability { .. },
                    )) => {
                        tracing::warn!(
                            writer = index,
                            "writer cannot list its indexed ids; skipping the orphan sweep for it"
                        );
                        break 'types;
                    }
                    Err(e) => {
                        errors.push(format!("writer {index}, {resource_type}: {e}"));
                        break 'types;
                    }
                };
                let outcome: StorageResult<u64> = async {
                    if ids.is_empty() {
                        return Ok(0);
                    }
                    let live = retry_transient_read(
                        source
                            .fetch_resources_by_ids(tenant, resource_type, &ids)
                            .await,
                        || source.fetch_resources_by_ids(tenant, resource_type, &ids),
                    )
                    .await?;
                    let missing = ids_missing_from(&ids, &live);
                    if missing.is_empty() {
                        return Ok(0);
                    }
                    // Re-check right before deleting: a resource created since
                    // the first look must keep its fresh entries.
                    let again = retry_transient_read(
                        source
                            .fetch_resources_by_ids(tenant, resource_type, &missing)
                            .await,
                        || source.fetch_resources_by_ids(tenant, resource_type, &missing),
                    )
                    .await?;
                    let orphans = ids_missing_from(&missing, &again);
                    writer
                        .delete_search_entries_for_resources(tenant, resource_type, &orphans)
                        .await
                }
                .await;
                match outcome {
                    Ok(removed) => {
                        removed_total += removed;
                        if removed > 0
                            && let Some(progress) = jobs.write().get_mut(job_id)
                        {
                            progress.orphans_removed += removed;
                        }
                    }
                    Err(e) => {
                        errors.push(format!("writer {index}, {resource_type}: {e}"));
                        break 'types;
                    }
                }
                match next {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(Some(removed_total))
    } else {
        Err(errors.join("; "))
    }
}

fn exit_outcome(outcome: &Result<(), RunExit>) -> &'static str {
    match outcome {
        Ok(()) => OUTCOME_COMPLETED,
        Err(RunExit::Cancelled) => OUTCOME_CANCELLED,
        Err(RunExit::Failed(_)) => OUTCOME_FAILED,
    }
}

fn job_outcome(
    jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>,
    job_id: &str,
    path_outcome: &'static str,
) -> &'static str {
    match jobs.read().get(job_id).map(|p| p.status) {
        Some(ReindexStatus::Completed) => OUTCOME_COMPLETED,
        Some(ReindexStatus::Cancelled) => OUTCOME_CANCELLED,
        Some(ReindexStatus::Failed) => OUTCOME_FAILED,
        _ => path_outcome,
    }
}

fn log_job_end(
    stats: &ReindexRunStats,
    jobs: &Arc<RwLock<HashMap<String, ReindexProgress>>>,
    tenant: &str,
    job_id: &str,
    path_outcome: &'static str,
) {
    let outcome = job_outcome(jobs, job_id, path_outcome);
    log_job_finished(tenant, job_id, &stats.finish_job(outcome, Instant::now()));
}

fn record_and_log_page(
    stats: &mut ReindexRunStats,
    tenant: &str,
    job_id: &str,
    resource_type: &str,
    record: PageRecord,
) {
    let recorded = stats.record_page(record.clone(), Instant::now());
    log_page(tenant, job_id, resource_type, &recorded, &record);
    if let Some(p) = &recorded.progress {
        log_progress(tenant, job_id, p);
    }
}

/// Logs L1 `reindex job started` (INFO), once per run, after counting and
/// before `clear_existing` or `begin_bulk_index_rebuild`. Field order:
/// `tenant, job_id, types, total, batch_size, batch_bytes, bulk_index_rebuild,
/// clear_existing, resource_scoped, writers, setup_ms, prefetch, streams`.
/// `types`/`total` come from `stats` (job-scoped, fixed for the run); the rest
/// mirror the request's shape so each arm's configuration is visible in the
/// log. `setup_ms` is the time from entry into `run_reindex` to the end of
/// counting; `prefetch` is the manager's [`ReindexOperation::with_prefetch`]
/// setting (#1250). `streams` is the page streams per type the run resolved
/// (the request's or the automatic choice, capped by the writers); a type
/// may still get fewer, see L2. Fields are appended only, never renamed,
/// removed or reordered (#1403).
#[allow(clippy::too_many_arguments)]
fn log_job_started(
    tenant: &str,
    job_id: &str,
    stats: &ReindexRunStats,
    batch_size: u32,
    batch_bytes: u64,
    bulk_index_rebuild: bool,
    clear_existing: bool,
    resource_scoped: bool,
    writers: usize,
    setup: Duration,
    prefetch: bool,
    streams: usize,
) {
    tracing::info!(
        tenant = %tenant,
        job_id = %job_id,
        types = stats.types() as u64,
        total = stats.total(),
        batch_size = batch_size as u64,
        batch_bytes = batch_bytes,
        bulk_index_rebuild = bulk_index_rebuild,
        clear_existing = clear_existing,
        resource_scoped = resource_scoped,
        writers = writers as u64,
        setup_ms = millis(setup),
        prefetch = prefetch,
        streams = streams as u64,
        "reindex job started"
    );
}

/// Logs L2 `reindex type started` (INFO), once per type, when its `for`
/// iteration begins. Field order: `tenant, job_id, resource_type, type_index,
/// types, type_total, elapsed_ms, streams`. `type_index` is the type's 1-based
/// position in the run's order; `type_total` is that type's resource count
/// from the initial count or estimate (or the number of distinct named ids, or
/// `0` when an estimate could not be obtained). `elapsed_ms`
/// is the job clock (time since entry into `run_reindex`) at this line, never
/// the type's own clock. `streams` is the page streams this type runs on:
/// one, or the id ranges its source split it into. Fields are appended only,
/// never renamed, removed or reordered (#1403).
fn log_type_started(tenant: &str, job_id: &str, s: &TypeStarted, streams: usize) {
    tracing::info!(
        tenant = %tenant,
        job_id = %job_id,
        resource_type = %s.resource_type,
        type_index = s.type_index as u64,
        types = s.types as u64,
        type_total = s.type_total,
        elapsed_ms = millis(s.elapsed),
        streams = streams as u64,
        "reindex type started"
    );
}

/// Logs L3 `reindex type finished` (INFO), exactly once per L2, on every
/// path on which `run_reindex` returns (completed, cancelled or failed).
/// Field order: `tenant, job_id, resource_type, outcome, type_index,
/// type_resources, type_total, type_elapsed_ms, type_resources_per_s,
/// elapsed_ms, entries, failed, pages, fetch_ms, write_ms, extract_ms,
/// delete_ms, insert_ms, writer_other_ms, yield_ms, other_ms, deleted,
/// inserted, insert_commands, fetch_wait_ms, db_wait_ms, sub_batches,
/// pool_sub_batches, stale_found, stale_remaining, metadata_skipped`.
/// `outcome` is this type's
/// own exit path — a type that
/// finished all its pages is always `completed`, even if a later type or the
/// job as a whole fails or is cancelled. Every counter and phase field
/// (`entries` through `pool_sub_batches`) is scoped to this type only, since
/// its L2. `type_elapsed_ms` is this type's own clock; `elapsed_ms` is always
/// the job clock. `writer_other_ms = write − (extract + db_wait_or_busy)` and
/// `other_ms = type_elapsed − (fetch_wait + write + yield)`, both computed by
/// subtracting on `Duration`s, saturating at zero, and truncating to whole
/// milliseconds only afterward (never truncate-then-subtract). They equal
/// this type's fetch/delete/insert-based values whenever nothing was
/// prefetched and no writer measured a separate database wait.
/// `fetch_wait_ms` is the driver's wait for its page (equal to `fetch_ms`
/// unless the source prefetched it); `db_wait_ms` is
/// `writer.db_wait_or_busy()`; `sub_batches`/`pool_sub_batches` are the
/// extraction units this type's pages ran, and how many of those ran on the
/// rayon pool. `deleted`/`inserted`/`insert_commands` come from the type's
/// accumulated `ReindexPageStats` (writer-reported; zero for a writer that
/// does not measure). Fields are appended only, never renamed, removed or
/// reordered — the one sanctioned exception is the redefinition of
/// `other_ms`/`writer_other_ms` on the critical path (#1403).
fn log_type_finished(tenant: &str, job_id: &str, s: &TypeSummary) {
    let phases = PhaseMillis::of(&s.counters, s.type_elapsed);
    tracing::info!(
        tenant = %tenant,
        job_id = %job_id,
        resource_type = %s.resource_type,
        outcome = %s.outcome,
        type_index = s.type_index as u64,
        type_resources = s.counters.resources,
        type_total = s.type_total,
        type_elapsed_ms = millis(s.type_elapsed),
        type_resources_per_s = per_second(s.counters.resources, s.type_elapsed),
        elapsed_ms = millis(s.elapsed),
        entries = s.counters.entries,
        failed = s.counters.failed,
        pages = s.counters.pages,
        fetch_ms = phases.fetch_ms,
        write_ms = phases.write_ms,
        extract_ms = phases.extract_ms,
        delete_ms = phases.delete_ms,
        insert_ms = phases.insert_ms,
        writer_other_ms = phases.writer_other_ms,
        yield_ms = phases.yield_ms,
        other_ms = phases.other_ms,
        deleted = s.counters.writer.deleted_entries,
        inserted = s.counters.writer.inserted_entries,
        insert_commands = s.counters.writer.insert_commands,
        fetch_wait_ms = phases.fetch_wait_ms,
        db_wait_ms = phases.db_wait_ms,
        sub_batches = s.counters.writer.sub_batches,
        pool_sub_batches = s.counters.writer.pool_sub_batches,
        stale_found = s.counters.writer.stale_rows_found,
        stale_remaining = s.counters.writer.stale_rows_remaining,
        metadata_skipped = s.counters.writer.metadata_updates_skipped,
        "reindex type finished"
    );
}

/// Logs L4 `reindex progress` (INFO), at the first page boundary at which at
/// least `progress_interval` has passed since the previous L4, or since the
/// page loop started. Field order: `tenant, job_id, resource_type,
/// type_index, type_resources, type_total, type_elapsed_ms,
/// type_resources_per_s, processed, total, elapsed_ms, interval_ms,
/// interval_resources, interval_resources_per_s, entries, failed, pages,
/// fetch_ms, write_ms, extract_ms, delete_ms, insert_ms, writer_other_ms,
/// yield_ms, other_ms, deleted, inserted, insert_commands, fetch_wait_ms,
/// db_wait_ms`. L4 does **not** carry `sub_batches`/`pool_sub_batches` or
/// `stale_found`/`stale_remaining`, to stay within the log line's field
/// budget. **Scope is the open type, not
/// the whole job**: `type_resources`, `type_total`, `type_elapsed_ms`,
/// `type_resources_per_s`, and every counter and phase field from `entries`
/// through `db_wait_ms`, describe only the type open since its own `reindex
/// type started` line — Observation running after Patient must never inherit
/// Patient's counts. `processed`, `total` and `elapsed_ms` are job-scoped.
/// `interval_ms`/`interval_resources`/`interval_resources_per_s` are
/// job-level, measured since the previous L4 (an interval can span a type
/// boundary). When no type is open, `resource_type` is the sentinel `-`
/// (`NO_TYPE`) and every type-scoped field is zero — no logged value is ever
/// empty. `writer_other_ms = write − (extract + db_wait_or_busy)` and
/// `other_ms = type_elapsed − (fetch_wait + write + yield)`, both
/// saturating-subtract-then-truncate on `Duration`s, as in L3: they equal
/// this type's fetch/delete/insert-based values whenever nothing was
/// prefetched and no writer measured a separate database wait.
/// `fetch_wait_ms` is the driver's wait for its page (equal to `fetch_ms`
/// unless prefetched); `db_wait_ms` is `writer.db_wait_or_busy()`. Fields are
/// appended only, never renamed, removed or reordered (#1403).
fn log_progress(tenant: &str, job_id: &str, s: &ProgressSnapshot) {
    let phases = PhaseMillis::of(&s.type_counters, s.type_elapsed);
    tracing::info!(
        tenant = %tenant,
        job_id = %job_id,
        resource_type = %s.resource_type,
        type_index = s.type_index as u64,
        type_resources = s.type_counters.resources,
        type_total = s.type_total,
        type_elapsed_ms = millis(s.type_elapsed),
        type_resources_per_s = per_second(s.type_counters.resources, s.type_elapsed),
        processed = s.processed,
        total = s.total,
        elapsed_ms = millis(s.elapsed),
        interval_ms = millis(s.interval),
        interval_resources = s.interval_resources,
        interval_resources_per_s = per_second(s.interval_resources, s.interval),
        entries = s.type_counters.entries,
        failed = s.type_counters.failed,
        pages = s.type_counters.pages,
        fetch_ms = phases.fetch_ms,
        write_ms = phases.write_ms,
        extract_ms = phases.extract_ms,
        delete_ms = phases.delete_ms,
        insert_ms = phases.insert_ms,
        writer_other_ms = phases.writer_other_ms,
        yield_ms = phases.yield_ms,
        other_ms = phases.other_ms,
        deleted = s.type_counters.writer.deleted_entries,
        inserted = s.type_counters.writer.inserted_entries,
        insert_commands = s.type_counters.writer.insert_commands,
        fetch_wait_ms = phases.fetch_wait_ms,
        db_wait_ms = phases.db_wait_ms,
        "reindex progress"
    );
}

/// Logs L5 `reindex job finished` (INFO), once per run that logged L1, on
/// every path on which `run_reindex` returns after L1, and always **before**
/// `run_reindex` writes the terminal status (the one exception: a synchronous
/// `cancel()` may write `Cancelled` first — see [`job_outcome`]). Field
/// order: `tenant, job_id, outcome, types_done, types, processed, total,
/// elapsed_ms, resources_per_s, entries, failed, pages, fetch_ms, write_ms,
/// extract_ms, delete_ms, insert_ms, writer_other_ms, yield_ms, other_ms,
/// deleted, inserted, insert_commands, fetch_wait_ms, db_wait_ms,
/// sub_batches, pool_sub_batches, stale_found, stale_remaining,
/// metadata_skipped`. `outcome` is the job's already-written
/// terminal status if one exists, otherwise the exit path's outcome
/// (`job_outcome`). `types_done` counts types whose L3 said `completed`.
/// Every counter and phase field (`entries` through `pool_sub_batches`) is
/// job-scoped (summed over every type), unlike L3/L4's type scope.
/// `elapsed_ms` is the job clock. `writer_other_ms = write − (extract +
/// db_wait_or_busy)` and `other_ms = elapsed_ms − (fetch_wait + write +
/// yield)`, both saturating-subtract-then-truncate on `Duration`s, as in L3:
/// they equal the job's fetch/delete/insert-based values whenever nothing
/// was prefetched and no writer measured a separate database wait.
/// `fetch_wait_ms` is the driver's wait for its page (equal to `fetch_ms`
/// unless prefetched); `db_wait_ms` is `writer.db_wait_or_busy()`;
/// `sub_batches`/`pool_sub_batches` are the extraction units the job ran, and
/// how many of those ran on the rayon pool. Fields are appended only, never
/// renamed, removed or reordered (#1403).
fn log_job_finished(tenant: &str, job_id: &str, s: &JobSummary) {
    let phases = PhaseMillis::of(&s.counters, s.elapsed);
    tracing::info!(
        tenant = %tenant,
        job_id = %job_id,
        outcome = %s.outcome,
        types_done = s.types_done as u64,
        types = s.types as u64,
        processed = s.counters.resources,
        total = s.total,
        elapsed_ms = millis(s.elapsed),
        resources_per_s = per_second(s.counters.resources, s.elapsed),
        entries = s.counters.entries,
        failed = s.counters.failed,
        pages = s.counters.pages,
        fetch_ms = phases.fetch_ms,
        write_ms = phases.write_ms,
        extract_ms = phases.extract_ms,
        delete_ms = phases.delete_ms,
        insert_ms = phases.insert_ms,
        writer_other_ms = phases.writer_other_ms,
        yield_ms = phases.yield_ms,
        other_ms = phases.other_ms,
        deleted = s.counters.writer.deleted_entries,
        inserted = s.counters.writer.inserted_entries,
        insert_commands = s.counters.writer.insert_commands,
        fetch_wait_ms = phases.fetch_wait_ms,
        db_wait_ms = phases.db_wait_ms,
        sub_batches = s.counters.writer.sub_batches,
        pool_sub_batches = s.counters.writer.pool_sub_batches,
        stale_found = s.counters.writer.stale_rows_found,
        stale_remaining = s.counters.writer.stale_rows_remaining,
        metadata_skipped = s.counters.writer.metadata_updates_skipped,
        "reindex job finished"
    );
}

/// Logs L6 `reindex page` (DEBUG; needs
/// `RUST_LOG=…,helios_persistence::search::reindex=debug`), after every page
/// or id batch. Field order: `tenant, job_id, resource_type, page, resources,
/// type_elapsed_ms, entries, failed, fetch_ms, write_ms, extract_ms,
/// delete_ms, insert_ms, deleted, inserted, insert_commands, fetch_wait_ms,
/// db_wait_ms, sub_batches, pool_sub_batches, stale_found, stale_remaining,
/// metadata_skipped`. Every counter and phase field
/// describes only this one page — `page` is the 1-based page number within
/// the open type, `resources` is this page's own count. L6 has no derived
/// `other_ms`/`writer_other_ms` fields: `fetch_ms`/`write_ms` are the
/// driver's own timings for this page, and `extract_ms`/`delete_ms`/
/// `insert_ms`/`deleted`/`inserted`/`insert_commands` come straight from
/// this page's `ReindexPageStats` (writer-reported; zero for a writer that
/// does not measure). `fetch_wait_ms` is the driver's wait for this page
/// (equal to `fetch_ms` unless it was prefetched); `db_wait_ms` is this
/// page's `writer.db_wait_or_busy()`; `sub_batches`/`pool_sub_batches` are
/// this page's own extraction units, and how many ran on the rayon pool.
/// Fields are appended only, never renamed, removed or reordered (#1403).
fn log_page(
    tenant: &str,
    job_id: &str,
    resource_type: &str,
    recorded: &RecordedPage,
    r: &PageRecord,
) {
    tracing::debug!(
        tenant = %tenant,
        job_id = %job_id,
        resource_type = %resource_type,
        page = recorded.page,
        resources = r.resources,
        type_elapsed_ms = millis(recorded.type_elapsed),
        entries = r.entries,
        failed = r.failed,
        fetch_ms = millis(r.fetch),
        write_ms = millis(r.write),
        extract_ms = millis(r.writer.extract),
        delete_ms = millis(r.writer.delete),
        insert_ms = millis(r.writer.insert),
        deleted = r.writer.deleted_entries,
        inserted = r.writer.inserted_entries,
        insert_commands = r.writer.insert_commands,
        fetch_wait_ms = millis(r.fetch_wait),
        db_wait_ms = millis(r.writer.db_wait_or_busy()),
        sub_batches = r.writer.sub_batches,
        pool_sub_batches = r.writer.pool_sub_batches,
        stale_found = r.writer.stale_rows_found,
        stale_remaining = r.writer.stale_rows_remaining,
        metadata_skipped = r.writer.metadata_updates_skipped,
        "reindex page"
    );
}

/// A page fetch running ahead of the page being written. Dropping it aborts
/// the client-side future at its next yield point, so a run that stops does
/// not keep polling a fetch it no longer needs — though a request the driver
/// has already sent still runs to completion on the storage backend
/// (#1403).
struct PrefetchedPage {
    handle: tokio::task::JoinHandle<(StorageResult<Option<ResourcePage>>, Duration)>,
}

impl PrefetchedPage {
    fn spawn(
        source: Arc<dyn ReindexSource>,
        tenant: TenantContext,
        resource_type: String,
        cursor: String,
        limit: u32,
        max_bytes: u64,
    ) -> Self {
        Self {
            handle: tokio::spawn(async move {
                let started = Instant::now();
                let _span = crate::perf::span(crate::perf::Phase::ReindexFetch);
                let page = source
                    .fetch_resources_page_ahead(&tenant, &resource_type, &cursor, limit, max_bytes)
                    .await;
                (page, started.elapsed())
            }),
        }
    }

    /// A panic inside the fetch resumes here, where an unprefetched fetch
    /// would itself have panicked.
    async fn wait(mut self) -> (StorageResult<Option<ResourcePage>>, Duration) {
        let _span = crate::perf::span(crate::perf::Phase::ReindexFetchWait);
        match (&mut self.handle).await {
            Ok(done) => done,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => (
                Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "reindex".to_string(),
                        message: format!("page prefetch ended without a result: {e}"),
                        source: None,
                    },
                )),
                Duration::ZERO,
            ),
        }
    }
}

impl Drop for PrefetchedPage {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Streams the driver picks for a run that leaves [`ReindexRequest::streams`]
/// at `0`: half the cores, at most this many. Each stream keeps one page at
/// the writers and the next one fetching, so past a handful the store, not
/// the driver, is the bound; the writers' [`ReindexTarget::max_streams`]
/// still cap it (SQLite to one).
pub const MAX_AUTO_REINDEX_STREAMS: usize = 8;

/// A type is split across streams only when every stream gets at least this
/// many pages; below that the split costs more than it saves.
const MIN_PAGES_PER_STREAM: u64 = 2;

/// Types counted at once before a run starts paging, so the count of the
/// largest type, not the sum over types, is what delays the first page.
const COUNT_CONCURRENCY: usize = 4;

/// The streams of a run whose request leaves it to the driver (`streams`
/// of `0`): half the machine's cores, clamped to
/// `1..=`[`MAX_AUTO_REINDEX_STREAMS`].
pub fn auto_reindex_streams() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, MAX_AUTO_REINDEX_STREAMS))
        .unwrap_or(1)
}

/// The streams a run gets: the request's choice (or the automatic one),
/// capped by every writer's [`ReindexTarget::max_streams`]; one for a run
/// with an id range (already one range), named resources (fetched by id), or
/// an `updated_since` floor unless `time_scoped_parallel` is opted into.
/// When `time_scoped_parallel` is on, time-scoped runs participate in
/// multi-stream splitting through [`ReindexSource::stream_partitions`]; a
/// source that cannot split falls back cleanly to a single stream inside
/// [`stream_sources`].
fn resolve_streams(
    request: &ReindexRequest,
    writers: &[Arc<dyn ReindexTarget>],
    time_scoped_parallel: bool,
) -> usize {
    if request.id_range().is_some()
        || request.resource_ids.is_some()
        || (request.updated_since.is_some() && !time_scoped_parallel)
    {
        return 1;
    }
    let requested = if request.streams == 0 {
        auto_reindex_streams()
    } else {
        request.streams as usize
    };
    let cap = writers
        .iter()
        .map(|writer| writer.max_streams())
        .min()
        .unwrap_or(1);
    requested.min(cap).max(1)
}

/// Turns a source's split points into the id ranges of a type's streams:
/// `[None, b₁)`, `[b₁, b₂)`, …, `[bₙ, None)` over the first `streams − 1`
/// distinct, non-empty boundaries in byte order. Empty when there are none.
pub(crate) fn id_ranges_from_boundaries(
    boundaries: Vec<String>,
    streams: usize,
) -> Vec<ReindexIdRange> {
    let mut bounds: Vec<String> = boundaries
        .into_iter()
        .filter(|bound| !bound.is_empty())
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    bounds.truncate(streams.saturating_sub(1));
    if bounds.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::with_capacity(bounds.len() + 1);
    let mut start: Option<String> = None;
    for end in bounds {
        ranges.push(ReindexIdRange {
            start: start.take(),
            end: Some(end.clone()),
        });
        start = Some(end);
    }
    ranges.push(ReindexIdRange { start, end: None });
    ranges
}

/// What every page stream of a run shares: the job's identity and writers,
/// the run's accounting behind mutexes that are never held across an await,
/// and its two stop signals — the job's cancellation flag, and the run-local
/// `stop` a failing stream raises so its siblings end at their next page
/// boundary instead of paging on for a job that is already failed.
struct RunShared {
    job_id: String,
    tenant: TenantContext,
    tenant_label: String,
    writers: Vec<Arc<dyn ReindexTarget>>,
    jobs: Arc<ReindexJobs>,
    stats: parking_lot::Mutex<ReindexRunStats>,
    failures: parking_lot::Mutex<ResourceFailureLog>,
    /// Pages in a row, over every stream of the run, that failed transiently
    /// end to end ([`track_failed_pages`], #2290). Shared so a store that is
    /// down stops the run after the same number of failed pages however many
    /// streams it has; any page that writes resets it.
    consecutive_failed_pages: parking_lot::Mutex<u32>,
    cancel: watch::Receiver<bool>,
    stop: AtomicBool,
    page_limit: u32,
    batch_bytes: u64,
    /// Whether a writer asked for the gap between pages
    /// ([`ReindexTarget::wants_page_yield`]).
    page_yield: bool,
    /// The manager's prefetch policy (`HFS_REINDEX_PREFETCH`, #1250); the
    /// source still decides per cursor.
    prefetch: bool,
    /// Opt-in (`HFS_REINDEX_TIME_SCOPED_PARALLEL`, default `false`): allow
    /// sources that gate time-scoped page prefetch behind this flag to overlap
    /// page fetches with writes.
    time_scoped_parallel: bool,
    /// A metadata-only run's options (#2008); `None` for a rebuild.
    metadata: Option<MetadataOnly>,
    /// A `clearExisting` run that rebuilds (#2278): pages drop the entries a
    /// non-replacing writer would keep, and named batches drop the entries of
    /// ids the source no longer holds.
    clear_existing: bool,
    /// Whether this run opted into estimated totals (`HFS_REINDEX_ESTIMATE_TOTAL=true`).
    total_is_estimated: bool,
    /// Where the run's progress is kept so a restart can continue it (#4342);
    /// `None` for every run but an automatic whole-type generation.
    checkpoint: Option<CheckpointRecorder>,
}

/// One page stream of a type, ready to run.
struct TypeStream {
    source: Arc<dyn ReindexSource>,
    /// Its position in the type's checkpoint.
    stream: u32,
    /// Where an earlier run left it; `None` starts from the beginning.
    cursor: Option<String>,
}

impl RunShared {
    /// Takes back progress that was counted for work the run repeats after all.
    fn unseed_progress(&self, processed: u64, failed: u64) {
        if let Some(progress) = self.jobs.write().get_mut(&self.job_id) {
            progress.processed_resources = progress.processed_resources.saturating_sub(processed);
            progress.errors_omitted = progress.errors_omitted.saturating_sub(failed);
            progress.omitted_permanent = progress.omitted_permanent.saturating_sub(failed);
        }
    }

    fn cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Stands back between two pages when a writer asked for it; the gap is
    /// booked against the run and the open type.
    async fn yield_if_wanted(&self) {
        if !self.page_yield {
            return;
        }
        let yielded = Instant::now();
        yield_between_pages().await;
        self.stats.lock().add_yield(yielded.elapsed());
    }

    /// Counts a page towards (or resets) the run's consecutive failed pages
    /// and says whether the run must stop.
    fn track_failed_pages(&self, batch: &BatchOutcome) -> Result<(), RunExit> {
        track_failed_pages(&mut self.consecutive_failed_pages.lock(), batch)
    }

    fn record_page(&self, resource_type: &str, record: PageRecord) {
        let mut stats = self.stats.lock();
        record_and_log_page(
            &mut stats,
            &self.tenant_label,
            &self.job_id,
            resource_type,
            record,
        );
    }
}

/// One page stream of a type: the fetch → prefetch → write loop over
/// `source` (the whole type, or one of its id ranges). `Ok(())` when the
/// stream ran out of pages, or stopped early because a sibling failed.
async fn run_page_stream(
    shared: Arc<RunShared>,
    stream: TypeStream,
    resource_type: String,
) -> Result<(), RunExit> {
    let TypeStream {
        source,
        stream,
        mut cursor,
    } = stream;
    let page_limit = shared.page_limit;
    // Whether `cursor` is an earlier run's and the source has not taken it yet.
    let mut resuming = cursor.is_some();
    // Set by the first page that left a resource to retry: the stored progress
    // stays before that page, or a restart would skip the resource (#4342).
    let mut frozen = false;
    let mut prefetched: Option<PrefetchedPage> = None;
    loop {
        if shared.cancelled() {
            return Err(RunExit::Cancelled); // dropping `prefetched` aborts it
        }
        if shared.stopped() {
            return Ok(());
        }
        let wait_started = Instant::now();
        let (fetched, fetch, fetch_wait) = match prefetched.take() {
            Some(next) => {
                let (ahead, ahead_fetch) = next.wait().await;
                match ahead {
                    Ok(Some(page)) => (Ok(page), ahead_fetch, wait_started.elapsed()),
                    Ok(None) => {
                        // The source would not fetch this cursor ahead of the write
                        // (it ends a phase). The previous page's write has finished,
                        // so fetch it now.
                        let serial_started = Instant::now();
                        let fetch_span = crate::perf::span(crate::perf::Phase::ReindexFetch);
                        let fetched = source
                            .fetch_resources_page_capped(
                                &shared.tenant,
                                &resource_type,
                                cursor.as_deref(),
                                page_limit,
                                shared.batch_bytes,
                            )
                            .await;
                        drop(fetch_span);
                        (
                            fetched,
                            ahead_fetch + serial_started.elapsed(),
                            wait_started.elapsed(),
                        )
                    }
                    Err(e) => (Err(e), ahead_fetch, wait_started.elapsed()),
                }
            }
            None => {
                let fetch_span = crate::perf::span(crate::perf::Phase::ReindexFetch);
                let fetched = source
                    .fetch_resources_page_capped(
                        &shared.tenant,
                        &resource_type,
                        cursor.as_deref(),
                        page_limit,
                        shared.batch_bytes,
                    )
                    .await;
                drop(fetch_span);
                let fetch = wait_started.elapsed();
                (fetched, fetch, fetch) // exactly equal when nothing was prefetched
            }
        };
        let fetched = retry_transient_read(fetched, || {
            source.fetch_resources_page_capped(
                &shared.tenant,
                &resource_type,
                cursor.as_deref(),
                page_limit,
                shared.batch_bytes,
            )
        })
        .await;
        let page = match fetched {
            Ok(page) => page,
            // A stored cursor the source rejects would fail every restart the
            // same way, so the stream starts over instead.
            Err(e) if resuming && !is_transient_error(&e) => {
                tracing::warn!(
                    tenant = %shared.tenant_label,
                    job_id = %shared.job_id,
                    resource_type = %resource_type,
                    stream,
                    reason = "the source rejected the stored cursor",
                    error = %e,
                    "search index rebuild checkpoint discarded; starting over"
                );
                if let Some(recorder) = &shared.checkpoint
                    && let Some(old) = recorder.restart_stream(&resource_type, stream).await
                {
                    shared.unseed_progress(old.processed, old.failed);
                }
                resuming = false;
                cursor = None;
                continue;
            }
            Err(e) => {
                return Err(RunExit::Failed(format!(
                    "Failed to fetch resources: {}",
                    e.client_text()
                )));
            }
        };
        resuming = false;
        // Fetch the next page of THIS stream while this one is written, when
        // the manager's policy (`HFS_REINDEX_PREFETCH`) and the source both
        // allow it.
        if shared.prefetch
            && let Some(next) = page.next_cursor.as_deref()
            && if shared.time_scoped_parallel {
                source.may_prefetch_time_scoped_page(next)
            } else {
                source.may_prefetch_page(next)
            }
        {
            prefetched = Some(PrefetchedPage::spawn(
                source.clone(),
                shared.tenant.clone(),
                resource_type.clone(),
                next.to_string(),
                page_limit,
                shared.batch_bytes,
            ));
        }
        // A row the source read but could not decode is a resource that
        // stays unsearchable until the row is repaired: a permanent
        // failure, recorded rather than silently dropped (#1125).
        for skipped in &page.skipped {
            record_resource_failure(
                &shared.jobs,
                &shared.job_id,
                &shared.failures,
                &resource_type,
                &skipped.resource_id,
                format!("Failed to read stored resource: {}", skipped.reason),
                false,
            );
        }

        // A writer whose page write keeps a resource's old entries
        // (Elasticsearch's dropped `contained[]` documents) loses them
        // here, a page at a time, now that nothing cleared up front.
        if shared.clear_existing {
            if let Err(e) = clear_stale_entries_from_writers(
                &shared.writers,
                &shared.tenant,
                &resource_type,
                &page.resources,
            )
            .await
            {
                return Err(RunExit::Failed(format!(
                    "Failed to clear search index entries: {e}"
                )));
            }
        }

        // Rebuild the page through every writer.
        let batch_outcome = write_resource_batch(
            &shared.tenant,
            &shared.writers,
            &shared.jobs,
            &shared.job_id,
            &shared.failures,
            &resource_type,
            &page.resources,
            page.skipped.len() as u64,
            shared.metadata,
            shared.total_is_estimated,
        )
        .await;
        let tracked = shared.track_failed_pages(&batch_outcome);

        shared.record_page(
            &resource_type,
            PageRecord {
                resources: (page.resources.len() + page.skipped.len()) as u64,
                entries: batch_outcome.entries,
                failed: page.skipped.len() as u64 + batch_outcome.failed,
                fetch,
                fetch_wait,
                write: batch_outcome.write,
                writer: batch_outcome.writer,
            },
        );
        frozen |= batch_outcome.last_error.is_some();
        // The page is in the index, so the progress may move past it. This is
        // the written page's cursor; the one being prefetched is ahead of it.
        if let Some(recorder) = &shared.checkpoint
            && !frozen
        {
            recorder
                .advance(
                    &resource_type,
                    stream,
                    page.next_cursor.as_deref(),
                    (page.resources.len() + page.skipped.len()) as u64,
                    page.skipped.len() as u64 + batch_outcome.failed,
                )
                .await;
        }
        tracked?;

        // Check if there are more pages
        match page.next_cursor {
            Some(next) => {
                cursor = Some(next);
                // Stand back before re-taking the write lock for the
                // next page. Only between pages: the last page has no
                // successor to hold the lock against.
                shared.yield_if_wanted().await;
            }
            None => break,
        }
    }
    Ok(())
}

/// A run scoped to named resources fetches them in batches of `batch_size`
/// ids, on one stream; an id deleted since it was named is simply absent,
/// and counts as processed with nothing to index.
async fn run_named_batches(
    shared: &Arc<RunShared>,
    source: &Arc<dyn ReindexSource>,
    resource_type: &str,
    ids: &[String],
) -> Result<(), RunExit> {
    for (batch_index, batch) in ids.chunks(shared.page_limit.max(1) as usize).enumerate() {
        if shared.cancelled() {
            return Err(RunExit::Cancelled);
        }
        // Between two batches only, never before the first or
        // after the last: the gap exists to let a foreground
        // writer take the lock, and there is nothing to yield to
        // once this run has stopped writing.
        if batch_index > 0 {
            shared.yield_if_wanted().await;
        }
        let fetch_started = Instant::now();
        let fetch_span = crate::perf::span(crate::perf::Phase::ReindexFetch);
        let fetched = retry_transient_read(
            source
                .fetch_resources_by_ids(&shared.tenant, resource_type, batch)
                .await,
            || source.fetch_resources_by_ids(&shared.tenant, resource_type, batch),
        )
        .await;
        drop(fetch_span);
        let fetch_time = fetch_started.elapsed();
        let resources = match fetched {
            Ok(resources) => resources,
            Err(e) => {
                return Err(RunExit::Failed(format!(
                    "Failed to fetch resources: {}",
                    e.client_text()
                )));
            }
        };
        let missing = (batch.len() as u64).saturating_sub(resources.len() as u64);
        if shared.clear_existing {
            // The named ids the source no longer holds are never
            // rewritten, so their entries go here; a writer whose
            // page write does not replace everything also loses
            // the entries of the ids it is about to rewrite.
            let gone = ids_missing_from(batch, &resources);
            let cleared = async {
                delete_ids_from_writers(&shared.writers, &shared.tenant, resource_type, &gone)
                    .await?;
                clear_stale_entries_from_writers(
                    &shared.writers,
                    &shared.tenant,
                    resource_type,
                    &resources,
                )
                .await
            }
            .await;
            if let Err(e) = cleared {
                return Err(RunExit::Failed(format!(
                    "Failed to clear search index entries: {e}"
                )));
            }
        }
        let batch_outcome = write_resource_batch(
            &shared.tenant,
            &shared.writers,
            &shared.jobs,
            &shared.job_id,
            &shared.failures,
            resource_type,
            &resources,
            missing,
            shared.metadata,
            shared.total_is_estimated,
        )
        .await;
        let tracked = shared.track_failed_pages(&batch_outcome);
        shared.record_page(
            resource_type,
            PageRecord {
                resources: batch.len() as u64,
                entries: batch_outcome.entries,
                failed: batch_outcome.failed,
                fetch: fetch_time,
                fetch_wait: fetch_time,
                write: batch_outcome.write,
                writer: batch_outcome.writer,
            },
        );
        tracked?;
    }
    Ok(())
}

/// The sources of a type's streams: the source's own [`ReindexSource::stream_partitions`]
/// (such as disjoint timestamp windows for time-scoped views), else id-range
/// views when the source offers split points for it, else the whole type on one
/// stream. A source that cannot split (an error, or a refused ranged view)
/// costs the type its parallelism, never its rebuild.
async fn stream_sources(
    shared: &RunShared,
    source: &Arc<dyn ReindexSource>,
    resource_type: &str,
    streams: usize,
) -> Vec<(Arc<dyn ReindexSource>, CheckpointWalk)> {
    let one_stream = || vec![(source.clone(), CheckpointWalk::Whole)];
    if streams <= 1 {
        return one_stream();
    }
    let min_per_stream = u64::from(shared.page_limit.max(1)) * MIN_PAGES_PER_STREAM;
    match source
        .clone()
        .stream_partitions(&shared.tenant, resource_type, streams, min_per_stream)
        .await
    {
        Ok(partitions) if partitions.len() >= 2 => {
            return partitions
                .into_iter()
                .map(|partition| (partition, CheckpointWalk::Opaque))
                .collect();
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(
                tenant = %shared.tenant_label,
                job_id = %shared.job_id,
                resource_type,
                error = %error,
                "reindex could not partition the type across streams; rebuilding it on one stream"
            );
            return one_stream();
        }
    }
    let boundaries = match source
        .id_range_boundaries(&shared.tenant, resource_type, streams, min_per_stream)
        .await
    {
        Ok(boundaries) => boundaries,
        Err(error) => {
            tracing::warn!(
                tenant = %shared.tenant_label,
                job_id = %shared.job_id,
                resource_type,
                error = %error,
                "reindex could not split the type into id ranges; rebuilding it on one stream"
            );
            return one_stream();
        }
    };
    let ranges = id_ranges_from_boundaries(boundaries, streams);
    if ranges.len() < 2 {
        return one_stream();
    }
    let mut sources = Vec::with_capacity(ranges.len());
    for range in ranges {
        let walk = CheckpointWalk::IdRange {
            start: range.start.clone(),
            end: range.end.clone(),
        };
        match source.clone().with_id_range(range) {
            Ok(view) => sources.push((view, walk)),
            Err(error) => {
                tracing::warn!(
                    tenant = %shared.tenant_label,
                    job_id = %shared.job_id,
                    resource_type,
                    error = %error,
                    "reindex source offered split points but no ranged view; rebuilding the type on one stream"
                );
                return one_stream();
            }
        }
    }
    sources
}

/// The streams a type runs on: where an earlier run left them, or a fresh
/// split ([`stream_sources`]).
async fn plan_type_streams(
    shared: &RunShared,
    source: &Arc<dyn ReindexSource>,
    resource_type: &str,
    streams: usize,
) -> Vec<TypeStream> {
    if let Some(recorder) = &shared.checkpoint
        && let Some(stored) = recorder.resumable_streams(resource_type).await
    {
        let processed: u64 = stored.iter().map(|s| s.processed).sum();
        let failed: u64 = stored.iter().map(|s| s.failed).sum();
        let resumed: StorageResult<Vec<TypeStream>> = stored
            .into_iter()
            .filter(|s| !s.done)
            .map(|s| {
                let source = match s.walk {
                    CheckpointWalk::IdRange { start, end } => source
                        .clone()
                        .with_id_range(ReindexIdRange { start, end })?,
                    CheckpointWalk::Whole | CheckpointWalk::Opaque => source.clone(),
                };
                Ok(TypeStream {
                    source,
                    stream: s.stream,
                    cursor: s.cursor,
                })
            })
            .collect();
        match resumed {
            Ok(resumed) => {
                tracing::info!(
                    tenant = %shared.tenant_label,
                    job_id = %shared.job_id,
                    resource_type,
                    processed,
                    permanent_failures = failed,
                    streams = resumed.len(),
                    done = false,
                    "search index rebuild resuming from checkpoint"
                );
                return resumed;
            }
            Err(error) => {
                tracing::warn!(
                    tenant = %shared.tenant_label,
                    job_id = %shared.job_id,
                    resource_type,
                    reason = "the source cannot repeat the stored id ranges",
                    error = %error,
                    "search index rebuild checkpoint discarded; starting over"
                );
                shared.unseed_progress(processed, failed);
            }
        }
    }
    let sources = stream_sources(shared, source, resource_type, streams).await;
    if let Some(recorder) = &shared.checkpoint {
        // Before the first page.
        let indexes = index_states(&shared.writers, &shared.tenant, resource_type)
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    tenant = %shared.tenant_label,
                    job_id = %shared.job_id,
                    resource_type,
                    error = %error,
                    "could not identify the search index a rebuild writes to; a restart during this rebuild repeats this type"
                );
            })
            .ok();
        let walks = sources.iter().map(|(_, walk)| walk.clone());
        recorder.restart_type(resource_type, indexes, walks).await;
    }
    sources
        .into_iter()
        .enumerate()
        .map(|(stream, (source, _))| TypeStream {
            source,
            stream: stream as u32,
            cursor: None,
        })
        .collect()
}

/// Whether every live resource of each of `types` was stored at or after
/// `since`, so that a run with that time floor still walks the types whole.
/// One probe per type, stopping at the first type that is not covered. A
/// source that cannot tell, or whose probe fails, counts as not covered.
async fn window_covers_types(
    source: &Arc<dyn ReindexSource>,
    tenant: &TenantContext,
    types: &[String],
    since: DateTime<Utc>,
) -> bool {
    for resource_type in types {
        let covered = source.covers_all_since(tenant, resource_type, since).await;
        if !matches!(covered, Ok(Some(true))) {
            return false;
        }
    }
    true
}

/// Whether `(tenant, types, since)` covers every live resource across every
/// resource type and every tenant in the store, so that a time-scoped run is
/// safe to drop and rebuild global search/FTS indexes. A source that cannot
/// tell, or whose probe fails, counts as not covered.
async fn window_covers_store(
    source: &Arc<dyn ReindexSource>,
    tenant: &TenantContext,
    types: &[String],
    since: DateTime<Utc>,
) -> bool {
    match source.covers_all_store_since(tenant, types, since).await {
        Ok(Some(true)) => true,
        Ok(Some(false)) | Ok(None) => false,
        Err(e) => {
            tracing::warn!(
                tenant = %tenant.tenant_id(),
                error = %e,
                "covers_all_store_since probe failed; keeping indexes live"
            );
            false
        }
    }
}

/// Rebuilds one type on its `streams`, each over its own source. One stream
/// runs on this task, exactly as a single-stream run always has; several run
/// as spawned tasks, so a writer's blocking extraction (`block_in_place`) on
/// one never stalls the others. The first stream to fail stops its siblings
/// at their next page boundary and its error is the type's; a panic in any
/// stream is re-raised here once the siblings have stopped, so the job ends
/// the way a panicking single stream did.
async fn run_type_streams(
    shared: &Arc<RunShared>,
    resource_type: &str,
    streams: Vec<TypeStream>,
) -> Result<(), RunExit> {
    let mut streams = streams.into_iter();
    let Some(first) = streams.next() else {
        return Ok(());
    };
    let Some(second) = streams.next() else {
        return run_page_stream(shared.clone(), first, resource_type.to_string()).await;
    };
    let mut set = tokio::task::JoinSet::new();
    for stream in [first, second].into_iter().chain(streams) {
        set.spawn(run_page_stream(
            shared.clone(),
            stream,
            resource_type.to_string(),
        ));
    }
    let mut outcome: Result<(), RunExit> = Ok(());
    let mut panic_payload = None;
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(exit)) => {
                shared.stop.store(true, Ordering::SeqCst);
                if outcome.is_ok() {
                    outcome = Err(exit);
                }
            }
            Err(error) if error.is_panic() => {
                shared.stop.store(true, Ordering::SeqCst);
                panic_payload.get_or_insert(error.into_panic());
            }
            Err(error) => {
                shared.stop.store(true, Ordering::SeqCst);
                if outcome.is_ok() {
                    outcome = Err(RunExit::Failed(format!(
                        "page stream ended without a result: {error}"
                    )));
                }
            }
        }
    }
    if let Some(payload) = panic_payload {
        std::panic::resume_unwind(payload);
    }
    outcome
}

/// Counts what an earlier run already rebuilt towards a resumed job (#4342),
/// so its progress continues instead of going back to zero. Its permanent
/// failures count too, though their details are gone: the job must not end as
/// clean.
fn seed_progress(
    jobs: &ReindexJobs,
    job_id: &str,
    stored: &CheckpointProgress,
    types: &[String],
    type_totals: &HashMap<String, u64>,
    total_is_estimated: bool,
) {
    let (mut processed, mut failed) = (0u64, 0u64);
    for resource_type in types {
        let total = type_totals.get(resource_type).copied().unwrap_or(0);
        let recorded: u64 = stored.streams_of(resource_type).map(|s| s.processed).sum();
        if stored.is_type_done(resource_type) {
            processed += if total_is_estimated { recorded } else { total };
        } else if stored.resumable_streams(resource_type).is_some() {
            processed += if total_is_estimated {
                recorded
            } else {
                recorded.min(total)
            };
        } else {
            continue;
        }
        failed += stored
            .streams_of(resource_type)
            .map(|s| s.failed)
            .sum::<u64>();
    }
    if let Some(progress) = jobs.write().get_mut(job_id) {
        progress.processed_resources = processed;
        if total_is_estimated {
            progress.total_resources = progress.total_resources.max(processed);
        }
        progress.errors_omitted += failed;
        progress.omitted_permanent += failed;
    }
}

/// Drives a reindex job to completion in the background.
///
/// Reads resources from `source` and rewrites the search entries for each one
/// into **every** writer. On a composite deployment that means both the SQL
/// primary's index table and the Elasticsearch index — rebuilding only one of
/// them leaves search inconsistent with the resources.
///
/// Types are rebuilt one after another; within a type, up to
/// [`ReindexRequest::streams`] page streams run at once, each over its own
/// id range of the source (see [`run_type_streams`]).
#[allow(clippy::too_many_arguments)]
async fn run_reindex(
    job_id: String,
    tenant: TenantContext,
    request: ReindexRequest,
    source: Arc<dyn ReindexSource>,
    writers: Vec<Arc<dyn ReindexTarget>>,
    registries: Arc<crate::search::TenantSearchRegistries>,
    jobs: Arc<RwLock<HashMap<String, ReindexProgress>>>,
    cancel_rx: watch::Receiver<bool>,
    progress_interval: Duration,
    prefetch: bool,
    estimate_total: bool,
    time_scoped_parallel: bool,
    checkpoint: Option<CheckpointPlan>,
    checkpoint_interval: Duration,
    checkpoints: Option<Arc<dyn DeferredReindexLedger>>,
    refresh_statistics: bool,
) {
    let run_started = Instant::now();
    let perf_run = crate::perf::enabled().then(|| (Instant::now(), crate::perf::snapshot()));
    // The writers extract with their own tenant registries; the driver no
    // longer runs a second extraction just to count entries — the per-page
    // outcomes report what was actually written.
    let _ = registries;
    // Mark as started — unless the job already reached a terminal state before
    // this task was first polled.
    //
    // `ReindexOperation::cancel` writes `Cancelled` synchronously, but this
    // task is spawned by `start` and may not run until after that write.
    // Unconditionally stamping `InProgress` here would then resurrect a job the
    // caller has already been told is finished, and leave it reporting
    // "in progress" all the way to the first cancellation check further down —
    // past `list_resource_types`, every `count_resources`, and the optional
    // index clear. Bailing out instead is both the honest status and a faster
    // cancellation: the work below is pointless for a cancelled job.
    {
        let mut jobs_guard = jobs.write();
        match jobs_guard.get_mut(&job_id) {
            Some(progress) if progress.status.is_finished() => return,
            Some(progress) => {
                progress.status = ReindexStatus::InProgress;
                progress.started_at = Some(chrono::Utc::now().to_rfc3339());
            }
            None => {}
        }
    }

    // Named resources, grouped by type: a run scoped to them fetches exactly
    // these ids instead of paging whole types (#1125).
    let named_resources: Option<std::collections::BTreeMap<String, Vec<String>>> =
        request.resource_ids.as_ref().map(|resources| {
            let mut by_type: std::collections::BTreeMap<String, BTreeSet<String>> =
                std::collections::BTreeMap::new();
            for resource in resources {
                by_type
                    .entry(resource.resource_type.clone())
                    .or_default()
                    .insert(resource.resource_id.clone());
            }
            by_type
                .into_iter()
                .map(|(resource_type, ids)| (resource_type, ids.into_iter().collect()))
                .collect()
        });

    // Determine resource types to process, remembering whether the request
    // named them so that clearing stays within that scope.
    let type_scoped = request.resource_types.is_some();
    // Whether the run pages every resource of its types, unless a time floor
    // narrows it: `bulkIndexRebuild` and `clearExisting` rebuild every
    // resource like any other run.
    let pages_whole_types = request.search_param_urls.is_none()
        && request.resource_ids.is_none()
        && request.id_start.is_none()
        && request.id_end.is_none()
        && !request.clear_only
        && !request.metadata_only;
    // A metadata-only run writes through the writers that keep metadata, and
    // only those; `start` refused it if there are none (#2008).
    let metadata = request.metadata_only.then_some(MetadataOnly {
        skip_existing: request.skip_existing_metadata,
    });
    let writers: Vec<Arc<dyn ReindexTarget>> = if metadata.is_some() {
        writers
            .into_iter()
            .filter(|writer| writer.supports_search_metadata())
            .collect()
    } else {
        writers
    };

    // Capture committed `search_index_dirty` marker IDs BEFORE listing
    // resource types or reading page 1: any unindexed write that commits after
    // this point gets a new ID outside the snapshot and survives completion.
    let can_clear_dirty = request.search_param_urls.is_none()
        && request.resource_ids.is_none()
        && request.id_start.is_none()
        && request.id_end.is_none()
        && !request.clear_only
        && !request.metadata_only
        && request
            .resource_types
            .as_ref()
            .is_none_or(|types| !types.is_empty());
    // A resumed run keeps the snapshot of the run it continues: a marker newer
    // than that may stand for a write behind the cursor (#4342).
    let resumed = checkpoint.as_ref().and_then(|plan| plan.resume.as_ref());
    let capture_dirty_snapshots = async || {
        if !can_clear_dirty {
            return Vec::new();
        }
        let coverage = match request.resource_types.as_deref() {
            Some(types) => ReindexCoverage::Types(types),
            None => ReindexCoverage::Tenant,
        };
        let mut snapshots = Vec::with_capacity(writers.len());
        for writer in &writers {
            snapshots.push(
                writer
                    .capture_dirty_index_snapshot(&tenant, coverage, request.updated_since)
                    .await,
            );
        }
        snapshots
    };
    let mut dirty_snapshots: Vec<Vec<i64>> = match resumed {
        Some(resumed) => resumed.scope.dirty_snapshots.clone(),
        None => capture_dirty_snapshots().await,
    };

    let resource_types = match (&named_resources, request.resource_types.clone()) {
        (Some(named), _) => named.keys().cloned().collect(),
        (None, Some(types)) => types,
        (None, None) => {
            match retry_transient_read(source.list_resource_types(&tenant).await, || {
                source.list_resource_types(&tenant)
            })
            .await
            {
                Ok(types) => types,
                Err(e) => {
                    mark_failed(
                        &jobs,
                        &job_id,
                        format!("Failed to list resource types: {e}"),
                    );
                    return;
                }
            }
        }
    };

    // A clear-only run pages no type.
    let paged_types: &[String] = if request.clear_only {
        &[]
    } else {
        &resource_types
    };

    // Whether the run rebuilds every resource of its types (see
    // `ReindexTarget::reindex_run_completed`). A run scoped by `updatedSince`
    // rebuilds only its window unless `time_scoped_parallel` is opted into and
    // nothing in its types is older than the floor. Without the opt-in no
    // `covers_all_since` probe runs and no run is promoted to whole types.
    let rebuilds_whole_types = pages_whole_types
        && match request.updated_since {
            None => true,
            Some(since) => {
                time_scoped_parallel
                    && !paged_types.is_empty()
                    && window_covers_types(&source, &tenant, paged_types, since).await
            }
        };

    // Time-scoped bulk index rebuild (`HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE`)
    // drops and rebuilds global value (and optionally FTS GIN) indexes ONLY
    // when the `updatedSince` window covers every live row of EVERY resource
    // type in EVERY tenant (e.g., an initial single-tenant bulk load). Any
    // other populated tenant, unrequested type, or older live row keeps the
    // indexes live.
    let bulk_index_rebuild_active = request.bulk_index_rebuild
        // Nothing left to page: dropping the indexes would only rebuild them.
        && !resumed.is_some_and(|resumed| {
            paged_types
                .iter()
                .all(|resource_type| resumed.progress.is_type_done(resource_type))
        })
        && match request.updated_since {
            None => true,
            Some(since) => {
                pages_whole_types
                    && !paged_types.is_empty()
                    && window_covers_store(&source, &tenant, paged_types, since).await
            }
        };
    if request.bulk_index_rebuild && !bulk_index_rebuild_active {
        tracing::info!(
            tenant = %tenant.tenant_id(),
            job_id = %job_id,
            "bulk index rebuild skipped: updatedSince window does not cover all live rows across all types and tenants, or nothing is left to rebuild"
        );
    }

    // Count total resources. The counts only size the job's progress, but
    // every type's count must land before the first page for the log and
    // status contract (`total` is fixed for the run), so the types are
    // counted `COUNT_CONCURRENCY` at a time rather than one after another,
    // and the status shows the total growing as they land.
    let mut total_resources: u64 = 0;
    let mut type_totals: HashMap<String, u64> = HashMap::new();
    // Whether the total is the source's estimate, or unknown, and not a count. An estimate
    // gives way to what the run processed when the run completes (see the end
    // of this function).
    let mut total_is_estimated = false;
    if let Some(named) = &named_resources {
        total_resources = named.values().map(|ids| ids.len() as u64).sum();
        for (resource_type, ids) in named {
            type_totals.insert(resource_type.clone(), ids.len() as u64);
        }
    } else if !paged_types.is_empty() {
        use futures::StreamExt;
        // With estimated totals opted into, a time-scoped run asks its
        // source for an estimate before it asks for a count; every other run
        // only counts. The window is often what a bulk load just wrote, and
        // on PostgreSQL an exact count of those rows visits the table for
        // each of them until vacuum has marked their pages all-visible: the
        // count alone can outlast the rebuild. A source with no cheap
        // estimate answers `Ok(None)` and is counted.
        let prefer_estimate = estimate_total && request.updated_since.is_some();
        let mut counts = futures::stream::iter(paged_types.iter().cloned())
            .map(|resource_type| {
                let source = source.clone();
                let tenant = tenant.clone();
                let job_id = job_id.clone();
                // Each type answers with its size and whether that size is
                // an estimate.
                async move {
                    if prefer_estimate {
                        match source.estimate_resources(&tenant, &resource_type).await {
                            Ok(Some(estimate)) => return (resource_type, Ok((estimate, true))),
                            Ok(None) => {}
                            Err(e) => {
                                tracing::warn!(
                                    tenant = %tenant.tenant_id(),
                                    job_id = %job_id,
                                    resource_type = %resource_type,
                                    error = %e,
                                    "estimate_resources failed; continuing with unknown type total"
                                );
                                return (resource_type, Ok((0, true)));
                            }
                        }
                    }
                    match source.count_resources(&tenant, &resource_type).await {
                        // Only the progress needs it.
                        Err(e) if is_transient_error(&e) => {
                            tracing::warn!(
                                tenant = %tenant.tenant_id(),
                                job_id = %job_id,
                                resource_type = %resource_type,
                                error = %e,
                                "count_resources failed; continuing with unknown type total"
                            );
                            (resource_type, Ok((0, true)))
                        }
                        count => (resource_type, count.map(|count| (count, false))),
                    }
                }
            })
            .buffer_unordered(COUNT_CONCURRENCY);
        while let Some((resource_type, result)) = counts.next().await {
            match result {
                Ok((count, estimated)) => {
                    total_resources = total_resources.saturating_add(count);
                    type_totals.insert(resource_type, count);
                    total_is_estimated |= estimated;
                    if let Some(progress) = jobs.write().get_mut(&job_id) {
                        progress.total_resources = total_resources;
                    }
                }
                Err(e) => {
                    mark_failed(
                        &jobs,
                        &job_id,
                        format!("Failed to count {resource_type}: {e}"),
                    );
                    return;
                }
            }
        }
    }

    // Update total
    {
        let mut jobs_guard = jobs.write();
        if let Some(progress) = jobs_guard.get_mut(&job_id) {
            progress.total_resources = total_resources;
        }
    }

    let checkpoint = match checkpoint {
        Some(mut plan) => {
            let resuming = plan.resume.is_some();
            // Right before the first page, and before anything relies on the
            // stored progress.
            if let Err(e) = plan.take_over(&tenant, &job_id, &writers).await {
                mark_failed(
                    &jobs,
                    &job_id,
                    format!("Failed to continue from the rebuild checkpoint: {e}"),
                );
                return;
            }
            if resuming && plan.resume.is_none() {
                dirty_snapshots = capture_dirty_snapshots().await;
            }
            if let Some(resumed) = &plan.resume {
                seed_progress(
                    &jobs,
                    &job_id,
                    &resumed.progress,
                    paged_types,
                    &type_totals,
                    total_is_estimated,
                );
            }
            let fresh_scope = |manifests, fingerprint| {
                CheckpointScope::new(
                    paged_types.iter().cloned(),
                    request.updated_since,
                    manifests,
                    fingerprint,
                    dirty_snapshots.clone(),
                )
            };
            Some(
                CheckpointRecorder::begin(
                    plan,
                    &tenant,
                    &job_id,
                    fresh_scope,
                    checkpoint_interval,
                    &writers,
                )
                .await,
            )
        }
        None => None,
    };

    let tenant_label = tenant.tenant_id().as_str().to_string();
    let mut stats = ReindexRunStats::new(
        run_started,
        total_resources,
        paged_types.len(),
        progress_interval,
    );
    let streams = resolve_streams(&request, &writers, time_scoped_parallel);
    log_job_started(
        &tenant_label,
        &job_id,
        &stats,
        request.batch_size,
        request.batch_bytes,
        bulk_index_rebuild_active,
        request.clear_existing || request.clear_only,
        named_resources.is_some(),
        writers.len(),
        run_started.elapsed(),
        prefetch,
        streams,
    );

    // `clearOnly` empties the run's scope, in every writer and only within
    // that scope (#1624): the requested types, or the whole tenant. (It cannot
    // name resources; `validate` refuses that.) `clearExisting` does NOT clear
    // up front (#2278): an interrupted run would leave the scope unsearchable.
    // It replaces entries as it rebuilds and sweeps orphans once complete.
    if request.clear_only {
        let scope = if type_scoped {
            format!("types {resource_types:?}")
        } else {
            "the whole tenant".to_string()
        };
        // Before the clear, so a stop in between is safe, and again after it,
        // for a rebuild that began meanwhile and whose first pages went too.
        let discard = async || match &checkpoints {
            Some(ledger) => discard_checkpoint(ledger, &tenant).await,
            None => Ok(()),
        };
        let mut discarded = discard().await;
        let mut cleared_writers: Vec<usize> = Vec::new();
        for (index, writer) in writers.iter().enumerate() {
            if discarded.is_err() {
                break;
            }
            let cleared = writer
                .clear_search_index_for_types(
                    &tenant,
                    type_scoped.then_some(resource_types.as_slice()),
                )
                .await;
            match cleared {
                Ok(_) => cleared_writers.push(index),
                Err(e) => {
                    let message = format!(
                        "Failed to clear search index for {scope}: {e}; writers already \
                         cleared: {cleared_writers:?} of {} (the scope stays empty there until \
                         it is rebuilt)",
                        writers.len()
                    );
                    tracing::error!(
                        job_id = %job_id,
                        tenant = %tenant_label,
                        "{message}"
                    );
                    log_job_end(&stats, &jobs, &tenant_label, &job_id, OUTCOME_FAILED);
                    mark_failed(&jobs, &job_id, message);
                    return;
                }
            }
        }
        if discarded.is_ok() {
            discarded = discard().await;
        }
        if let Err(e) = discarded {
            let message = format!(
                "Could not discard the checkpoint of an interrupted search index rebuild while \
                 clearing {scope}: {e}; writers already cleared: {cleared_writers:?} of {}",
                writers.len()
            );
            tracing::error!(job_id = %job_id, tenant = %tenant_label, "{message}");
            log_job_end(&stats, &jobs, &tenant_label, &job_id, OUTCOME_FAILED);
            mark_failed(&jobs, &job_id, message);
            return;
        }
    }

    // Bulk index rebuild (opt-in): every writer drops what it can before the
    // pages, and gets its `end` on every exit path below (normal completion,
    // cancellation, failed begin, page error, or panic anywhere inside the
    // window).
    let writer_in_window: Vec<AtomicBool> =
        (0..writers.len()).map(|_| AtomicBool::new(false)).collect();

    struct BulkIndexRebuildCloseOutcome {
        first_error: Option<crate::error::StorageError>,
        first_panic: Option<Box<dyn std::any::Any + Send>>,
    }

    async fn close_active_bulk_index_rebuild_writers(
        writers: &[Arc<dyn ReindexTarget>],
        writer_in_window: &[AtomicBool],
        job_id: &str,
        log_error_context: Option<&str>,
    ) -> BulkIndexRebuildCloseOutcome {
        let mut first_error = None;
        let mut first_panic = None;
        for (idx, writer) in writers.iter().enumerate() {
            // Atomically claim and clear this writer's in-window flag BEFORE
            // calling `end_bulk_index_rebuild()`, guaranteeing no writer can
            // ever be ended twice across normal, failed-begin, or panic paths.
            if !writer_in_window[idx].swap(false, Ordering::AcqRel) {
                continue;
            }
            match AssertUnwindSafe(writer.end_bulk_index_rebuild())
                .catch_unwind()
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if let Some(context) = log_error_context {
                        tracing::warn!(
                            job_id = %job_id,
                            writer_index = idx,
                            error = %err,
                            "{context}"
                        );
                    }
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
                Err(panic_payload) => {
                    tracing::error!(
                        job_id = %job_id,
                        writer_index = idx,
                        "writer panicked while leaving bulk index rebuild; continuing to close remaining writers"
                    );
                    if first_panic.is_none() {
                        first_panic = Some(panic_payload);
                    }
                }
            }
        }
        BulkIndexRebuildCloseOutcome {
            first_error,
            first_panic,
        }
    }

    enum BulkWindowBody {
        BeginFailed {
            stats: ReindexRunStats,
            error: crate::error::StorageError,
        },
        Completed {
            shared: Arc<RunShared>,
            outcome: Result<(), RunExit>,
        },
    }

    let window_result = AssertUnwindSafe(async {
        if bulk_index_rebuild_active {
            for (idx, writer) in writers.iter().enumerate() {
                match writer.begin_bulk_index_rebuild().await {
                    Ok(()) => {
                        writer_in_window[idx].store(true, Ordering::Release);
                    }
                    Err(error) => {
                        return BulkWindowBody::BeginFailed { stats, error };
                    }
                }
            }
        }

        stats.mark_pages_started(Instant::now());
        let shared = Arc::new(RunShared {
            job_id: job_id.clone(),
            tenant: tenant.clone(),
            tenant_label: tenant_label.clone(),
            writers: writers.clone(),
            jobs: jobs.clone(),
            stats: parking_lot::Mutex::new(stats),
            failures: parking_lot::Mutex::new(ResourceFailureLog::new(&job_id, &tenant)),
            consecutive_failed_pages: parking_lot::Mutex::new(0),
            cancel: cancel_rx,
            stop: AtomicBool::new(false),
            page_limit: request.batch_size.max(1),
            batch_bytes: request.batch_bytes,
            page_yield: writers.iter().any(|writer| writer.wants_page_yield()),
            prefetch,
            time_scoped_parallel,
            metadata,
            clear_existing: request.clear_existing && !request.clear_only,
            total_is_estimated,
            checkpoint,
        });
        let outcome: Result<(), RunExit> = async {
            // Process each resource type
            for resource_type in paged_types {
                // Check for cancellation
                if shared.cancelled() {
                    return Err(RunExit::Cancelled);
                }

                // Update current resource type
                {
                    let mut jobs_guard = jobs.write();
                    if let Some(progress) = jobs_guard.get_mut(&job_id) {
                        progress.current_resource_type = Some(resource_type.clone());
                    }
                }
                shared.failures.lock().start_type(resource_type);
                let type_total = type_totals
                    .get(resource_type.as_str())
                    .copied()
                    .unwrap_or(0);

                // An earlier run finished this type (#4342).
                if let Some(recorder) = &shared.checkpoint
                    && recorder.is_type_done(resource_type).await
                {
                    tracing::info!(
                        tenant = %tenant_label,
                        job_id = %job_id,
                        resource_type = %resource_type,
                        processed = type_total,
                        done = true,
                        "search index rebuild resuming from checkpoint"
                    );
                    let mut stats = shared.stats.lock();
                    stats.start_type(resource_type, type_total, Instant::now());
                    stats.finish_type(OUTCOME_COMPLETED, Instant::now());
                    continue;
                }

                if let Some(ids) = named_resources
                    .as_ref()
                    .and_then(|named| named.get(resource_type))
                {
                    let started =
                        shared
                            .stats
                            .lock()
                            .start_type(resource_type, type_total, Instant::now());
                    log_type_started(&tenant_label, &job_id, &started, 1);
                    run_named_batches(&shared, &source, resource_type, ids).await?;
                } else {
                    // The split is read before the type's clock starts, so its
                    // cost shows in `elapsed_ms`, not in the type's own phases.
                    let type_streams =
                        plan_type_streams(&shared, &source, resource_type, streams).await;
                    let started =
                        shared
                            .stats
                            .lock()
                            .start_type(resource_type, type_total, Instant::now());
                    log_type_started(&tenant_label, &job_id, &started, type_streams.len());
                    run_type_streams(&shared, resource_type, type_streams).await?;
                }
                if let Some(summary) = shared
                    .stats
                    .lock()
                    .finish_type(OUTCOME_COMPLETED, Instant::now())
                {
                    log_type_finished(&tenant_label, &job_id, &summary);
                }
            }

            Ok(())
        }
        .await;
        shared.failures.lock().finish_type();
        if let Some(summary) = shared
            .stats
            .lock()
            .finish_type(exit_outcome(&outcome), Instant::now())
        {
            log_type_finished(&tenant_label, &job_id, &summary);
        }

        BulkWindowBody::Completed { shared, outcome }
    })
    .catch_unwind()
    .await;

    let (shared, outcome) = match window_result {
        Ok(BulkWindowBody::BeginFailed { stats, error }) => {
            // The writers that already entered the window leave it, so a
            // failed start does not keep their indexes dropped.
            let close = close_active_bulk_index_rebuild_writers(
                &writers,
                &writer_in_window,
                &job_id,
                Some("could not leave bulk index rebuild after a later writer failed to enter it"),
            )
            .await;
            if let Some(panic_payload) = close.first_panic {
                std::panic::resume_unwind(panic_payload);
            }
            log_job_end(&stats, &jobs, &tenant_label, &job_id, OUTCOME_FAILED);
            mark_failed(
                &jobs,
                &job_id,
                format!("Failed to enter bulk index rebuild: {error}"),
            );
            return;
        }
        Ok(BulkWindowBody::Completed { shared, outcome }) => (shared, outcome),
        Err(panic_payload) => {
            // Close every writer that entered the window before rethrowing the
            // original panic so the outer `catch_unwind` marks the job with
            // `"Reindex task panicked before completing"`.
            let _ = close_active_bulk_index_rebuild_writers(
                &writers,
                &writer_in_window,
                &job_id,
                Some("could not leave bulk index rebuild after reindex task panicked"),
            )
            .await;
            std::panic::resume_unwind(panic_payload);
        }
    };

    if bulk_index_rebuild_active {
        // Every active writer leaves the window, even after an earlier one
        // failed or panicked: any panic resumes unwind after all writers close,
        // otherwise the first error fails the job.
        let close =
            close_active_bulk_index_rebuild_writers(&writers, &writer_in_window, &job_id, None)
                .await;
        if let Some(panic_payload) = close.first_panic {
            std::panic::resume_unwind(panic_payload);
        }
        if let Some(e) = close.first_error {
            log_job_end(
                &shared.stats.lock(),
                &jobs,
                &tenant_label,
                &job_id,
                OUTCOME_FAILED,
            );
            mark_failed(
                &jobs,
                &job_id,
                format!("Failed to leave bulk index rebuild: {e}"),
            );
            return;
        }
    } else if request.bulk_index_rebuild && outcome.is_ok() {
        for writer in &writers {
            if let Err(e) = writer.restore_bulk_indexes().await {
                log_job_end(
                    &shared.stats.lock(),
                    &jobs,
                    &tenant_label,
                    &job_id,
                    OUTCOME_FAILED,
                );
                mark_failed(
                    &jobs,
                    &job_id,
                    format!("Failed to build the indexes an earlier rebuild dropped: {e}"),
                );
                return;
            }
        }
    }

    match outcome {
        Err(RunExit::Cancelled) => {
            log_job_end(
                &shared.stats.lock(),
                &jobs,
                &tenant_label,
                &job_id,
                OUTCOME_CANCELLED,
            );
            return mark_cancelled(&jobs, &job_id);
        }
        Err(RunExit::Failed(msg)) => {
            log_job_end(
                &shared.stats.lock(),
                &jobs,
                &tenant_label,
                &job_id,
                OUTCOME_FAILED,
            );
            return mark_failed(&jobs, &job_id, msg);
        }
        Ok(()) => {}
    }

    // The rebuild is complete: drop the entries of resources the source no
    // longer holds (#2278). Only a whole-type `clearExisting` run has any; a run
    // named by ids removed its own as it went.
    if request.clear_existing && !request.clear_only && named_resources.is_none() {
        let swept = sweep_orphans(
            &tenant,
            &source,
            &writers,
            &resource_types,
            request.batch_size.max(1),
            &shared.cancel,
            &jobs,
            &job_id,
        )
        .await;
        match swept {
            Ok(Some(removed)) => {
                tracing::info!(
                    job_id = %job_id,
                    tenant = %tenant_label,
                    orphans_removed = removed,
                    "reindex orphan sweep finished"
                );
            }
            Ok(None) => {
                log_job_end(
                    &shared.stats.lock(),
                    &jobs,
                    &tenant_label,
                    &job_id,
                    OUTCOME_CANCELLED,
                );
                return mark_cancelled(&jobs, &job_id);
            }
            Err(errors) => {
                log_job_end(
                    &shared.stats.lock(),
                    &jobs,
                    &tenant_label,
                    &job_id,
                    OUTCOME_FAILED,
                );
                return mark_failed(
                    &jobs,
                    &job_id,
                    format!(
                        "Orphan sweep failed; the index is complete but may hold stale rows: {errors}"
                    ),
                );
            }
        }
    }

    if let Some((started, before)) = perf_run {
        let processed = jobs
            .read()
            .get(&job_id)
            .map(|progress| progress.processed_resources)
            .unwrap_or(0);
        let report =
            crate::perf::report_since(&before, processed, started.elapsed()).replace('\n', " | ");
        tracing::info!(
            target: "hfs_perf",
            job_id = %job_id,
            resources = processed,
            process_global = true,
            single_job_required = true,
            phases = %report,
            "reindex phase summary"
        );
    }

    log_job_end(
        &shared.stats.lock(),
        &jobs,
        &tenant_label,
        &job_id,
        OUTCOME_COMPLETED,
    );

    if refresh_statistics && !request.clear_only && named_resources.is_none() {
        let processed = jobs
            .read()
            .get(&job_id)
            .map_or(0, |progress| progress.processed_resources);
        let force = !rebuilds_little(request.updated_since, processed);
        source.refresh_planner_statistics(force).await;
    }

    // Tell the writers what was rebuilt in full before the job reads
    // `Completed`, so a client that sees it complete sees what they record.
    let clean = jobs
        .read()
        .get(&job_id)
        .is_some_and(|progress| progress.status.is_running() && !progress.has_errors());
    if clean && rebuilds_whole_types {
        let coverage = if type_scoped {
            ReindexCoverage::Types(&resource_types)
        } else {
            ReindexCoverage::Tenant
        };
        for writer in &writers {
            writer.reindex_run_completed(&tenant, coverage).await;
        }
    }
    // A checkpointed run may cover fewer types than the snapshot, or follow a
    // run that left failures behind.
    let covers_dirty = match &shared.checkpoint {
        Some(recorder) => recorder.covers_dirty_snapshot().await,
        None => true,
    };
    if clean && can_clear_dirty && covers_dirty {
        for (writer, ids) in writers.iter().zip(&dirty_snapshots) {
            if !ids.is_empty() {
                writer.clear_dirty_index_snapshot(&tenant, ids).await;
            }
        }
    }

    // Mark as completed
    {
        let mut jobs_guard = jobs.write();
        if let Some(progress) = jobs_guard.get_mut(&job_id)
            && progress.status.is_running()
        {
            // An estimated total gives way to the exact one, now that the run
            // knows it: until here the job may have shown a total it was never
            // going to reach.
            if total_is_estimated {
                progress.total_resources = progress.processed_resources;
            }
            progress.status = ReindexStatus::Completed;
            progress.completed_at = Some(chrono::Utc::now().to_rfc3339());
            progress.current_resource_type = None;
        }
    }
}

/// [`crate::core::DeferredReindexHook`] adapter over [`ReindexOperation`],
/// for the bulk fast-load path (#903): the submit worker fires it after a
/// manifest that ingested with deferred indexing, and it starts the same
/// background reindex `POST /$reindex` would, restricted to the manifest's
/// types.
#[derive(Clone)]
pub struct ReindexOnFinish {
    op: std::sync::Arc<ReindexOperation>,
    max_concurrency: usize,
    /// Request shape for the generations this hook enqueues.
    options: AutomaticRunOptions,
    /// Clears the persisted "owes a rebuild" marker when a generation ends
    /// (#1125). `None` keeps the pre-#1125 behaviour: nothing is recorded and
    /// nothing is resumed.
    ledger: Option<Arc<dyn DeferredReindexLedger>>,
}

/// The page the deferred rebuild uses. `ReindexRequest`'s default of 100
/// suits an operator-driven `$reindex` on a live server, where a small
/// transaction keeps the write lock short. The rebuild after a fast-load is
/// a different workload: it is the bulk of the import's wall clock, and
/// each page is one COMMIT, whose cost is fixed per transaction rather than
/// per row. Measured on the SQLite backend, 100 -> 1000 took the rebuild
/// from 1,695 to 1,926 resources/s; 5,000 gained a further 2% and holds
/// five times the resources in memory per page, so 1,000 it is.
pub const DEFERRED_REINDEX_BATCH_SIZE: u32 = 1000;

impl ReindexOnFinish {
    /// Wraps a reindex manager with one automatic generation at a time.
    pub fn new(op: std::sync::Arc<ReindexOperation>) -> Self {
        Self::with_max_concurrency(op, DEFAULT_AUTOMATIC_REINDEX_CONCURRENCY)
    }

    /// Wraps a reindex manager and limits automatic generations to
    /// `max_concurrency`. Resident tenant state is limited to twice that value,
    /// so queued tenants can compete with follow-up generations.
    pub fn with_max_concurrency(
        op: std::sync::Arc<ReindexOperation>,
        max_concurrency: usize,
    ) -> Self {
        Self {
            op,
            max_concurrency: max_concurrency.clamp(1, Semaphore::MAX_PERMITS),
            options: AutomaticRunOptions::default(),
            ledger: None,
        }
    }

    /// Overrides the resources-per-transaction page of the rebuild.
    pub fn with_batch_size(mut self, batch_size: u32) -> Self {
        self.options.batch_size = batch_size.max(1);
        self
    }

    /// Records rebuild completion in `ledger`, so an outstanding rebuild is
    /// discoverable — and resumable — after a restart (#1125).
    pub fn with_ledger(mut self, ledger: Arc<dyn DeferredReindexLedger>) -> Self {
        // One operation serves one job store, so a second hook over it brings
        // the same ledger.
        let _ = self.op.checkpoints.set(ledger.clone());
        self.ledger = Some(ledger);
        self
    }

    /// Caps one page of the rebuild by bytes of stored content as well as by
    /// resource count (`0` = count only).
    pub fn with_batch_bytes(mut self, batch_bytes: u64) -> Self {
        self.options.batch_bytes = batch_bytes;
        self
    }

    /// Runs the rebuild in bulk index rebuild mode
    /// (`HFS_BULK_SUBMIT_BULK_INDEX_REBUILD`): the writer's value indexes are
    /// dropped for the duration and built once, sorted, at the end.
    pub fn with_bulk_index_rebuild(mut self, on: bool) -> Self {
        self.options.bulk_index_rebuild = on;
        self
    }

    /// Opts into applying `bulk_index_rebuild` to time-scoped (`updated_since`)
    /// type generations (`HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE`, default
    /// `false`). Small resource-ID generations still never drop indexes.
    pub fn with_bulk_index_rebuild_since(mut self, on: bool) -> Self {
        self.options.bulk_index_rebuild_since = on;
        self
    }

    /// Page streams per type for the rebuilds this hook starts
    /// (`HFS_REINDEX_STREAMS`; `0` = auto, see [`ReindexRequest::streams`]).
    pub fn with_streams(mut self, streams: u32) -> Self {
        self.options.streams = streams;
        self
    }

    /// Caps the resources one generation takes from the manifests that named
    /// theirs, in whole manifests: what a restart repeats at most (#4342).
    pub fn with_max_resources(mut self, max_resources: usize) -> Self {
        self.options.max_resources = max_resources;
        self
    }

    /// The streams setting this hook's rebuild runs use (`0` = auto).
    pub fn streams(&self) -> u32 {
        self.options.streams
    }

    /// The byte cap this hook's rebuild runs use (`0` = count only). Exposed
    /// so a caller — or a test, without downcasting the `Arc<dyn
    /// DeferredReindexHook>` this type is usually erased behind — can confirm
    /// what `with_batch_bytes` actually set (#1499).
    pub fn batch_bytes(&self) -> u64 {
        self.options.batch_bytes
    }

    async fn enqueue(
        &self,
        tenant: &crate::tenant::TenantContext,
        resource_types: Vec<String>,
        resources: Vec<ResourceRef>,
        context: DeferredReindexContext,
    ) {
        self.op
            .automatic
            .clone()
            .enqueue(EnqueueGeneration {
                op: self.op.clone(),
                tenant: tenant.clone(),
                resource_types,
                resources,
                context,
                options: self.options,
                max_concurrency: self.max_concurrency,
                ledger: self.ledger.clone(),
            })
            .await;
    }
}

#[async_trait::async_trait]
impl crate::core::DeferredReindexHook for ReindexOnFinish {
    async fn reindex_types(
        &self,
        tenant: &crate::tenant::TenantContext,
        resource_types: Vec<String>,
    ) {
        self.enqueue(
            tenant,
            resource_types,
            Vec::new(),
            DeferredReindexContext::default(),
        )
        .await;
    }

    async fn reindex_types_with_context(
        &self,
        tenant: &crate::tenant::TenantContext,
        resource_types: Vec<String>,
        context: DeferredReindexContext,
    ) {
        self.enqueue(tenant, resource_types, Vec::new(), context)
            .await;
    }

    async fn reindex_resources_with_context(
        &self,
        tenant: &crate::tenant::TenantContext,
        resources: Vec<ResourceRef>,
        context: DeferredReindexContext,
    ) {
        self.enqueue(tenant, Vec::new(), resources, context).await;
    }

    async fn wait_for_room(&self) {
        self.op.automatic.wait_for_room().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::DeferredReindexHook;

    #[derive(Default)]
    struct LifecycleSource {
        blocked: bool,
        fail: bool,
        panic: bool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait]
    impl ReindexSource for LifecycleSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            self.entered.notify_one();
            if self.blocked {
                self.release.notified().await;
            }
            assert!(!self.panic, "injected reindex task panic");
            if self.fail {
                return Err(crate::error::BackendError::Unavailable {
                    backend_name: "test".into(),
                    message: "injected failure".into(),
                }
                .into());
            }
            Ok(Vec::new())
        }
        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            unreachable!("empty source has no types")
        }
        async fn fetch_resources_page(
            &self,
            _: &TenantContext,
            _: &str,
            _: Option<&str>,
            _: u32,
        ) -> StorageResult<ResourcePage> {
            unreachable!("empty source has no pages")
        }
    }

    #[derive(Clone, Copy)]
    enum CountBehavior {
        Clean,
        Fail,
        Panic,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ControlledEvent {
        Count {
            tenant: String,
            resource_type: String,
        },
        Write {
            tenant: String,
            resource_type: String,
        },
    }

    #[test]
    fn reindex_page_stats_accumulate_adds_every_field() {
        let mut total = ReindexPageStats {
            extract: Duration::from_millis(1),
            delete: Duration::from_millis(2),
            insert: Duration::from_millis(3),
            deleted_entries: 4,
            inserted_entries: 5,
            insert_commands: 6,
            metadata_updates_skipped: 7,
            ..ReindexPageStats::default()
        };
        let other = ReindexPageStats {
            extract: Duration::from_millis(10),
            delete: Duration::from_millis(20),
            insert: Duration::from_millis(30),
            deleted_entries: 40,
            inserted_entries: 50,
            insert_commands: 60,
            metadata_updates_skipped: 70,
            ..ReindexPageStats::default()
        };
        total.accumulate(&other);
        assert_eq!(total.extract, Duration::from_millis(11));
        assert_eq!(total.delete, Duration::from_millis(22));
        assert_eq!(total.insert, Duration::from_millis(33));
        assert_eq!(total.deleted_entries, 44);
        assert_eq!(total.inserted_entries, 55);
        assert_eq!(total.insert_commands, 66);
        assert_eq!(total.metadata_updates_skipped, 77);
    }

    /// The default `_timed` must behave exactly like calling
    /// `write_search_entries_page` directly: same outcomes, same side effects,
    /// and it must leave `stats` untouched — proving the plumbing before any
    /// writer (MongoDB, in Task 4) overrides it (#1403).
    #[tokio::test]
    async fn default_timed_page_write_delegates_and_measures_nothing() {
        // Two fresh targets: `RecordingTarget` is stateful (it records what it
        // wrote), so the untimed and timed calls each need their own instance to
        // compare like for like.
        let first = RecordingTarget {
            permanent: BTreeSet::from(["p1".to_string()]),
            ..Default::default()
        };
        let second = RecordingTarget {
            permanent: BTreeSet::from(["p1".to_string()]),
            ..Default::default()
        };
        let tenant = named_tenant("default-timed-delegates");
        let resources: Vec<StoredResource> = ["p0", "p1", "p2"]
            .into_iter()
            .map(|id| {
                StoredResource::new(
                    "Patient",
                    id,
                    tenant.tenant_id().clone(),
                    serde_json::json!({"resourceType": "Patient", "id": id}),
                    helios_fhir::FhirVersion::default(),
                )
            })
            .collect();

        let untimed = first.write_search_entries_page(&tenant, &resources).await;
        let target: &dyn ReindexTarget = &second;
        let mut stats = ReindexPageStats::default();
        let timed = target
            .write_search_entries_page_timed(&tenant, &resources, &mut stats)
            .await;

        let simplify = |v: Vec<StorageResult<usize>>| {
            v.into_iter()
                .map(|r| r.as_ref().ok().copied())
                .collect::<Vec<_>>()
        };
        assert_eq!(simplify(untimed), vec![Some(1), None, Some(1)]);
        assert_eq!(simplify(timed), vec![Some(1), None, Some(1)]);
        assert_eq!(
            first.written.lock().clone(),
            vec!["p0".to_string(), "p1".to_string(), "p2".to_string()]
        );
        assert_eq!(
            second.written.lock().clone(),
            vec!["p0".to_string(), "p1".to_string(), "p2".to_string()]
        );
        assert_eq!(stats, ReindexPageStats::default());
    }

    struct ControlledBackend {
        events: tokio::sync::mpsc::UnboundedSender<ControlledEvent>,
        write_gate: Arc<Semaphore>,
        count_behaviors: parking_lot::Mutex<std::collections::VecDeque<CountBehavior>>,
        count_calls: std::sync::atomic::AtomicUsize,
        write_calls: std::sync::atomic::AtomicUsize,
        active_writes: std::sync::atomic::AtomicUsize,
        max_active_writes: std::sync::atomic::AtomicUsize,
        failing_writes: std::sync::atomic::AtomicUsize,
        permanent_failing_writes: std::sync::atomic::AtomicUsize,
    }

    impl ControlledBackend {
        fn new(
            count_behaviors: Vec<CountBehavior>,
            failing_writes: usize,
        ) -> (
            Arc<Self>,
            tokio::sync::mpsc::UnboundedReceiver<ControlledEvent>,
        ) {
            let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    events,
                    write_gate: Arc::new(Semaphore::new(0)),
                    count_behaviors: parking_lot::Mutex::new(count_behaviors.into()),
                    count_calls: std::sync::atomic::AtomicUsize::new(0),
                    write_calls: std::sync::atomic::AtomicUsize::new(0),
                    active_writes: std::sync::atomic::AtomicUsize::new(0),
                    max_active_writes: std::sync::atomic::AtomicUsize::new(0),
                    failing_writes: std::sync::atomic::AtomicUsize::new(failing_writes),
                    permanent_failing_writes: std::sync::atomic::AtomicUsize::new(0),
                }),
                receiver,
            )
        }

        fn record_active_write(&self) {
            let active = self.active_writes.fetch_add(1, Ordering::SeqCst) + 1;
            let mut observed = self.max_active_writes.load(Ordering::SeqCst);
            while active > observed {
                match self.max_active_writes.compare_exchange_weak(
                    observed,
                    active,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break,
                    Err(current) => observed = current,
                }
            }
        }
    }

    #[async_trait]
    impl ReindexSource for ControlledBackend {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }

        async fn count_resources(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
        ) -> StorageResult<u64> {
            self.count_calls.fetch_add(1, Ordering::SeqCst);
            let _ = self.events.send(ControlledEvent::Count {
                tenant: tenant.tenant_id().to_string(),
                resource_type: resource_type.to_string(),
            });
            match self
                .count_behaviors
                .lock()
                .pop_front()
                .unwrap_or(CountBehavior::Clean)
            {
                CountBehavior::Clean => Ok(1),
                // Permanent: a transient one does not fail the run.
                CountBehavior::Fail => Err(crate::error::BackendError::Internal {
                    backend_name: "controlled".into(),
                    message: "injected count failure".into(),
                    source: None,
                }
                .into()),
                CountBehavior::Panic => panic!("injected count panic"),
            }
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            _: Option<&str>,
            _: u32,
        ) -> StorageResult<ResourcePage> {
            Ok(ResourcePage {
                resources: vec![StoredResource::new(
                    resource_type,
                    "controlled-1",
                    tenant.tenant_id().clone(),
                    serde_json::json!({"resourceType": resource_type, "id": "controlled-1"}),
                    helios_fhir::FhirVersion::default(),
                )],
                next_cursor: None,
                skipped: Vec::new(),
            })
        }
    }

    #[async_trait]
    impl ReindexTarget for ControlledBackend {
        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            Ok(0)
        }

        // `fetch_update` was deprecated in Rust 1.98 in favour of
        // `try_update`, but the new name is still unstable
        // (`atomic_try_update`) on the workspace's 1.90 MSRV, so the old
        // one stays until the MSRV catches up.
        #[allow(deprecated)]
        async fn write_search_entries(
            &self,
            tenant: &TenantContext,
            resource: &StoredResource,
        ) -> StorageResult<usize> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            self.record_active_write();
            let _ = self.events.send(ControlledEvent::Write {
                tenant: tenant.tenant_id().to_string(),
                resource_type: resource.resource_type().to_string(),
            });
            let permit = self
                .write_gate
                .acquire()
                .await
                .expect("controlled write gate remains open");
            permit.forget();
            self.active_writes.fetch_sub(1, Ordering::SeqCst);
            if self
                .failing_writes
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(crate::error::BackendError::Unavailable {
                    backend_name: "controlled".into(),
                    message: "injected write failure".into(),
                }
                .into());
            }
            if self
                .permanent_failing_writes
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(crate::error::BackendError::Internal {
                    backend_name: "controlled".into(),
                    message: "injected permanent write failure".into(),
                    source: None,
                }
                .into());
            }
            Ok(1)
        }

        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            Ok(0)
        }
    }

    fn controlled_operation(backend: Arc<ControlledBackend>) -> Arc<ReindexOperation> {
        Arc::new(ReindexOperation::new(
            backend,
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ))
    }

    fn named_tenant(name: &str) -> TenantContext {
        TenantContext::new(
            crate::tenant::TenantId::new(name),
            crate::tenant::TenantPermissions::full_access(),
        )
    }

    async fn next_controlled_event(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ControlledEvent>,
    ) -> ControlledEvent {
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("controlled reindex emitted no event")
            .expect("controlled event channel closed")
    }

    async fn await_automatic_idle(op: &ReindexOperation) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if op.automatic.tenants.lock().await.is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("automatic reindex coordinator did not become idle");
    }

    async fn await_tenant_waiting(op: &ReindexOperation, tenant: &str) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if op
                    .automatic
                    .tenants
                    .lock()
                    .await
                    .get(tenant)
                    .is_some_and(|state| state.waiting_for_generation)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("tenant did not wait for a generation permit");
    }

    async fn await_controlled_write(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ControlledEvent>,
        tenant: &str,
        resource_type: &str,
    ) {
        assert_eq!(
            next_controlled_event(events).await,
            ControlledEvent::Count {
                tenant: tenant.to_string(),
                resource_type: resource_type.to_string(),
            }
        );
        assert_eq!(
            next_controlled_event(events).await,
            ControlledEvent::Write {
                tenant: tenant.to_string(),
                resource_type: resource_type.to_string(),
            }
        );
    }

    /// The write of a resource retry generation: it names its resources, so
    /// it fetches them by id without counting (paging) the type first.
    async fn await_controlled_retry_write(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ControlledEvent>,
        tenant: &str,
        resource_type: &str,
    ) {
        assert_eq!(
            next_controlled_event(events).await,
            ControlledEvent::Write {
                tenant: tenant.to_string(),
                resource_type: resource_type.to_string(),
            }
        );
    }

    fn lifecycle_operation(source: Arc<LifecycleSource>) -> ReindexOperation {
        ReindexOperation::with_parts(
            source,
            Vec::new(),
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        )
    }

    async fn start_lifecycle_job(op: &ReindexOperation) -> String {
        op.start(TenantContext::system(), ReindexRequest::default(), None)
            .await
            .unwrap()
    }

    async fn await_terminal(op: &ReindexOperation, id: &str) -> ReindexProgress {
        // Real time, not just yields: a transient page error is retried after
        // a short sleep (#2278).
        for _ in 0..2000 {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
            if let Some(progress) = op
                .jobs
                .read()
                .get(id)
                .filter(|p| p.status.is_finished())
                .cloned()
            {
                return progress;
            }
        }
        panic!("job never reached terminal status");
    }

    /// One type whose page fetch fails, so the run leaves through the
    /// failure path of the page loop.
    struct FailingPageSource;

    #[async_trait]
    impl ReindexSource for FailingPageSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }
        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            Ok(1)
        }
        async fn fetch_resources_page(
            &self,
            _: &TenantContext,
            _: &str,
            _: Option<&str>,
            _: u32,
        ) -> StorageResult<ResourcePage> {
            Err(crate::error::BackendError::Unavailable {
                backend_name: "test".into(),
                message: "injected page failure".into(),
            }
            .into())
        }
    }

    /// One type yielding a single Patient resource so page execution and
    /// post-end completion hooks run cleanly.
    struct OnePatientSource;

    #[async_trait]
    impl ReindexSource for OnePatientSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }
        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            Ok(1)
        }
        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            _: u32,
        ) -> StorageResult<ResourcePage> {
            if cursor.is_some() {
                return Ok(ResourcePage {
                    resources: Vec::new(),
                    next_cursor: None,
                    skipped: Vec::new(),
                });
            }
            Ok(ResourcePage {
                resources: vec![StoredResource::new(
                    resource_type,
                    "p-1",
                    tenant.tenant_id().clone(),
                    serde_json::json!({"resourceType": resource_type, "id": "p-1"}),
                    helios_fhir::FhirVersion::default(),
                )],
                next_cursor: None,
                skipped: Vec::new(),
            })
        }
    }

    /// Counts the bulk-rebuild transitions it is asked for.
    #[derive(Default)]
    struct CountingTarget {
        begun: std::sync::atomic::AtomicUsize,
        ended: std::sync::atomic::AtomicUsize,
        fail_begin: bool,
        fail_end: bool,
        panic_begin: bool,
        panic_wants_page_yield: bool,
        panic_write: bool,
        panic_end: bool,
        panic_after_end: bool,
    }

    fn injected(message: &str) -> crate::error::StorageError {
        crate::error::BackendError::Unavailable {
            backend_name: "test".into(),
            message: message.into(),
        }
        .into()
    }

    #[async_trait]
    impl ReindexTarget for CountingTarget {
        fn wants_page_yield(&self) -> bool {
            if self.panic_wants_page_yield {
                panic!("injected wants_page_yield panic");
            }
            // Return false so `writers.iter().any(|w| w.wants_page_yield())`
            // does not short-circuit before reaching a later test writer.
            false
        }
        async fn reindex_run_completed(&self, _: &TenantContext, _: ReindexCoverage<'_>) {
            if self.panic_after_end {
                panic!("injected panic after normal end");
            }
        }
        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            Ok(0)
        }
        async fn write_search_entries(
            &self,
            _: &TenantContext,
            _: &StoredResource,
        ) -> StorageResult<usize> {
            if self.panic_write {
                panic!("injected write_search_entries panic");
            }
            Ok(1)
        }
        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            Ok(0)
        }
        async fn begin_bulk_index_rebuild(&self) -> StorageResult<()> {
            if self.panic_begin {
                panic!("injected begin_bulk_index_rebuild panic");
            }
            if self.fail_begin {
                return Err(injected("injected begin failure"));
            }
            self.begun.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn end_bulk_index_rebuild(&self) -> StorageResult<()> {
            self.ended.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.panic_end {
                panic!("injected end_bulk_index_rebuild panic");
            }
            if self.fail_end {
                return Err(injected("injected end failure"));
            }
            Ok(())
        }
    }

    /// A writer that failed to enter (or leave) the bulk index window does
    /// not keep the others' indexes dropped: every writer that began gets
    /// its `end` (combined-stack review PG F2c).
    #[tokio::test]
    async fn bulk_index_rebuild_ends_every_begun_writer_when_one_fails() {
        let first = Arc::new(CountingTarget::default());
        let failing_begin = Arc::new(CountingTarget {
            fail_begin: true,
            ..Default::default()
        });
        let op = ReindexOperation::with_parts(
            Arc::new(FailingPageSource),
            vec![first.clone(), failing_begin.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        assert_eq!(await_terminal(&op, &id).await.status, ReindexStatus::Failed);
        assert_eq!(first.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            first.ended.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the writer that began left the window when the next one failed to enter"
        );
        assert_eq!(
            failing_begin
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        let failing_end = Arc::new(CountingTarget {
            fail_end: true,
            ..Default::default()
        });
        let last = Arc::new(CountingTarget::default());
        let op = ReindexOperation::with_parts(
            Arc::new(FailingPageSource),
            vec![failing_end.clone(), last.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        assert_eq!(await_terminal(&op, &id).await.status, ReindexStatus::Failed);
        assert_eq!(
            last.ended.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a writer after one whose end failed still leaves the window"
        );
    }

    /// A run that fails inside its page loop still leaves bulk index rebuild
    /// mode: the writer would otherwise be left without its indexes until the
    /// next process start.
    #[tokio::test]
    async fn bulk_index_rebuild_ends_on_the_failure_path() {
        let target = Arc::new(CountingTarget::default());
        let op = ReindexOperation::with_parts(
            Arc::new(FailingPageSource),
            vec![target.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(target.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target.ended.load(std::sync::atomic::Ordering::SeqCst), 1);

        // And a run without the flag never touches the hooks.
        let id = op
            .start(TenantContext::system(), ReindexRequest::default(), None)
            .await
            .unwrap();
        await_terminal(&op, &id).await;
        assert_eq!(target.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target.ended.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A panicking mock writer during page execution closes every started
    /// writer's bulk-rebuild window exactly once and surfaces the panic to the
    /// outer reindex job handler.
    #[tokio::test]
    async fn bulk_index_rebuild_ends_started_writers_on_page_write_panic() {
        let first = Arc::new(CountingTarget::default());
        let panicking = Arc::new(CountingTarget {
            panic_write: true,
            ..Default::default()
        });
        let op = ReindexOperation::with_parts(
            Arc::new(OnePatientSource),
            vec![first.clone(), panicking.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(
            progress.error_message.as_deref(),
            Some("Reindex task panicked before completing")
        );
        assert_eq!(first.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(first.ended.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(panicking.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(panicking.ended.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A panic during bulk-rebuild setup (`begin_bulk_index_rebuild` on a later
    /// writer or `wants_page_yield` during `RunShared` construction) ends only
    /// the writers that succeeded `begin`, each exactly once, and never ends an
    /// unstarted writer.
    #[tokio::test]
    async fn bulk_index_rebuild_ends_only_started_writers_on_setup_panic() {
        // 1. Panic inside `begin_bulk_index_rebuild` on writer 2 (of 3).
        let started = Arc::new(CountingTarget::default());
        let panicking_begin = Arc::new(CountingTarget {
            panic_begin: true,
            ..Default::default()
        });
        let unreached = Arc::new(CountingTarget::default());
        let op = ReindexOperation::with_parts(
            Arc::new(OnePatientSource),
            vec![started.clone(), panicking_begin.clone(), unreached.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(
            progress.error_message.as_deref(),
            Some("Reindex task panicked before completing")
        );
        assert_eq!(started.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(started.ended.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            panicking_begin
                .begun
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            panicking_begin
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "panicking begin writer never entered the window and must not be ended"
        );
        assert_eq!(unreached.begun.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            unreached.ended.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "unstarted writer after a panicking begin must never be ended"
        );

        // 2. Panic inside `wants_page_yield()` during `RunShared` construction
        //    after both writers entered the bulk-rebuild window.
        let first = Arc::new(CountingTarget::default());
        let panicking_yield = Arc::new(CountingTarget {
            panic_wants_page_yield: true,
            ..Default::default()
        });
        let op = ReindexOperation::with_parts(
            Arc::new(OnePatientSource),
            vec![first.clone(), panicking_yield.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(
            progress.error_message.as_deref(),
            Some("Reindex task panicked before completing")
        );
        assert_eq!(first.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(first.ended.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            panicking_yield
                .begun
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            panicking_yield
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    /// A panicking `end_bulk_index_rebuild` on writer 1 still closes writer 2
    /// (across normal-end, panic-cleanup, and failed-begin-cleanup paths), and
    /// a panic occurring after normal end never ends any writer a second time.
    #[tokio::test]
    async fn bulk_index_rebuild_closes_remaining_writers_on_end_panic_without_double_end() {
        // 1. Normal-path end panics on writer 1 -> writer 2 still closes once.
        let panicking_end = Arc::new(CountingTarget {
            panic_end: true,
            ..Default::default()
        });
        let second = Arc::new(CountingTarget::default());
        let op = ReindexOperation::with_parts(
            Arc::new(OnePatientSource),
            vec![panicking_end.clone(), second.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(
            progress.error_message.as_deref(),
            Some("Reindex task panicked before completing")
        );
        assert_eq!(
            panicking_end
                .begun
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            panicking_end
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(second.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            second.ended.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "writer 2 must still close when writer 1 panics during normal end"
        );

        // 2. Page write panics on writer 2 AND writer 1 panics during panic
        //    cleanup end -> writer 2 still closes once, neither is double-ended.
        let panicking_end_on_unwind = Arc::new(CountingTarget {
            panic_end: true,
            ..Default::default()
        });
        let panicking_write = Arc::new(CountingTarget {
            panic_write: true,
            ..Default::default()
        });
        let op = ReindexOperation::with_parts(
            Arc::new(OnePatientSource),
            vec![panicking_end_on_unwind.clone(), panicking_write.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(
            progress.error_message.as_deref(),
            Some("Reindex task panicked before completing")
        );
        assert_eq!(
            panicking_end_on_unwind
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            panicking_write
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "writer 2 must still close during panic cleanup even if writer 1 panics in end"
        );

        // 3. Failed-begin cleanup panics on writer 1 -> writer 2 (started) still
        //    closes once, writer 3 (failed begin) is never ended.
        let panicking_end_on_begin_err = Arc::new(CountingTarget {
            panic_end: true,
            ..Default::default()
        });
        let started_second = Arc::new(CountingTarget::default());
        let failing_third = Arc::new(CountingTarget {
            fail_begin: true,
            ..Default::default()
        });
        let op = ReindexOperation::with_parts(
            Arc::new(OnePatientSource),
            vec![
                panicking_end_on_begin_err.clone(),
                started_second.clone(),
                failing_third.clone(),
            ],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(
            progress.error_message.as_deref(),
            Some("Reindex task panicked before completing")
        );
        assert_eq!(
            panicking_end_on_begin_err
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            started_second
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            failing_third
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // 4. Both writers leave the window normally, then a panic happens after
        //    normal end (`reindex_run_completed`) -> neither writer is ended twice.
        let panicking_after_end = Arc::new(CountingTarget {
            panic_after_end: true,
            ..Default::default()
        });
        let companion = Arc::new(CountingTarget::default());
        let op = ReindexOperation::with_parts(
            Arc::new(OnePatientSource),
            vec![panicking_after_end.clone(), companion.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let id = op
            .start(
                TenantContext::system(),
                ReindexRequest::default().with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(
            progress.error_message.as_deref(),
            Some("Reindex task panicked before completing")
        );
        assert_eq!(
            panicking_after_end
                .begun
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            panicking_after_end
                .ended
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a panic after normal end must not end writer 1 a second time"
        );
        assert_eq!(companion.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            companion.ended.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a panic after normal end must not end writer 2 a second time"
        );
    }

    #[tokio::test]
    async fn test_retention_completed_jobs_release_channels_and_keep_status() {
        let op = lifecycle_operation(Arc::new(LifecycleSource::default()));
        for _ in 0..3 {
            let id = start_lifecycle_job(&op).await;
            assert_eq!(
                await_terminal(&op, &id).await.status,
                ReindexStatus::Completed
            );
            assert!(
                !op.cancel_channels.read().contains_key(&id),
                "finished job retained sender"
            );
            assert_eq!(
                op.get_progress(&id).await.unwrap().status,
                ReindexStatus::Completed
            );
            op.cancel(&id).await.unwrap(); // Terminal cancellation remains idempotent.
            assert_eq!(
                op.get_progress(&id).await.unwrap().status,
                ReindexStatus::Completed
            );
        }
        assert_eq!(op.list_jobs().len(), 3);
    }

    #[tokio::test]
    async fn a_job_is_visible_and_cancellable_only_by_its_own_tenant() {
        let op = lifecycle_operation(Arc::new(LifecycleSource::default()));
        let tenant_a = TenantContext::new(
            crate::tenant::TenantId::new("tenant-a"),
            crate::tenant::TenantPermissions::full_access(),
        );
        let id = op
            .start(tenant_a, ReindexRequest::default(), None)
            .await
            .unwrap();

        // Another tenant sees what an unknown id looks like.
        assert!(op.get_progress_for_tenant("tenant-b", &id).await.is_none());
        assert!(
            op.get_progress_for_tenant("tenant-a", "no-such-job")
                .await
                .is_none()
        );
        assert!(matches!(
            op.cancel_for_tenant("tenant-b", &id).await,
            Err(ReindexError::JobNotFound { .. })
        ));

        // The refused cancel left the job alone: it runs to completion.
        assert_eq!(
            await_terminal(&op, &id).await.status,
            ReindexStatus::Completed
        );

        // The owner still reads and cancels (a finished job cancels as a no-op).
        let progress = op.get_progress_for_tenant("tenant-a", &id).await.unwrap();
        assert_eq!(progress.tenant_id.as_deref(), Some("tenant-a"));
        op.cancel_for_tenant("tenant-a", &id).await.unwrap();
    }

    #[tokio::test]
    async fn a_running_job_is_not_cancelled_by_another_tenant() {
        let op = lifecycle_operation(Arc::new(LifecycleSource::default()));
        let mut running = ReindexProgress::new("job-1");
        running.tenant_id = Some("tenant-a".to_string());
        running.status = ReindexStatus::InProgress;
        op.jobs.write().insert("job-1".to_string(), running);

        assert!(op.cancel_for_tenant("tenant-b", "job-1").await.is_err());
        assert_eq!(
            op.get_progress("job-1").await.unwrap().status,
            ReindexStatus::InProgress
        );

        op.cancel_for_tenant("tenant-a", "job-1").await.unwrap();
        assert_eq!(
            op.get_progress("job-1").await.unwrap().status,
            ReindexStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn a_job_without_a_tenant_is_invisible_to_every_tenant() {
        let op = lifecycle_operation(Arc::new(LifecycleSource::default()));
        let mut running = ReindexProgress::new("legacy");
        running.status = ReindexStatus::InProgress;
        assert!(running.tenant_id.is_none());
        op.jobs.write().insert("legacy".to_string(), running);

        assert!(
            op.get_progress_for_tenant("tenant-a", "legacy")
                .await
                .is_none()
        );
        assert!(op.get_progress_for_tenant("", "legacy").await.is_none());
        assert!(op.cancel_for_tenant("tenant-a", "legacy").await.is_err());
        assert_eq!(
            op.get_progress("legacy").await.unwrap().status,
            ReindexStatus::InProgress
        );
    }

    #[tokio::test]
    async fn test_retention_failed_job_releases_channel() {
        let op = lifecycle_operation(Arc::new(LifecycleSource {
            fail: true,
            ..Default::default()
        }));
        let id = start_lifecycle_job(&op).await;
        let progress = await_terminal(&op, &id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert!(
            progress
                .error_message
                .unwrap()
                .contains("Failed to list resource types")
        );
        assert!(op.cancel_channels.read().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_retention_cancelled_task_is_protected_until_it_returns() {
        let source = Arc::new(LifecycleSource {
            blocked: true,
            ..Default::default()
        });
        let op = lifecycle_operation(source.clone());
        let id = start_lifecycle_job(&op).await;
        source.entered.notified().await;
        op.cancel(&id).await.unwrap();
        op.jobs.write().get_mut(&id).unwrap().completed_at =
            Some((chrono::Utc::now() - chrono::Duration::hours(25)).to_rfc3339());
        op.cleanup_old_jobs(0);
        assert!(
            op.jobs.read().contains_key(&id),
            "cleanup evicted a task still using its status"
        );
        assert!(op.cancel_channels.read().contains_key(&id));
        tokio::time::advance(std::time::Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        assert!(
            op.jobs.read().contains_key(&id),
            "periodic cleanup evicted a live cancelled task"
        );
        // Restore a recent timestamp before allowing the task to return, so
        // the next assertion tests cancellation state rather than expiry.
        op.jobs.write().get_mut(&id).unwrap().completed_at = Some(chrono::Utc::now().to_rfc3339());
        source.release.notify_one();
        for _ in 0..100 {
            if op.cancel_channels.read().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(op.cancel_channels.read().is_empty());
        assert_eq!(
            op.get_progress(&id).await.unwrap().status,
            ReindexStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn test_retention_panicked_task_does_not_leave_active_metadata() {
        let op = lifecycle_operation(Arc::new(LifecycleSource {
            panic: true,
            ..Default::default()
        }));
        let id = start_lifecycle_job(&op).await;
        assert_eq!(await_terminal(&op, &id).await.status, ReindexStatus::Failed);
        assert!(op.cancel_channels.read().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_retention_idle_sweep_expires_status_without_api_calls() {
        let op = lifecycle_operation(Arc::new(LifecycleSource::default()));
        let id = start_lifecycle_job(&op).await;
        await_terminal(&op, &id).await;
        op.jobs.write().get_mut(&id).unwrap().completed_at =
            Some((chrono::Utc::now() - chrono::Duration::hours(25)).to_rfc3339());
        tokio::time::advance(std::time::Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        assert!(
            !op.jobs.read().contains_key(&id),
            "idle manager retained expired status"
        );
        assert!(op.cancel_channels.read().is_empty());
    }

    #[tokio::test]
    async fn test_retention_keeps_latest_1024_terminal_statuses() {
        let source = Arc::new(LifecycleSource {
            blocked: true,
            ..Default::default()
        });
        let op = lifecycle_operation(source.clone());
        let active = start_lifecycle_job(&op).await;
        source.entered.notified().await;
        // Empty explicit types let other jobs finish while this one is blocked.
        let first = op
            .start(
                TenantContext::system(),
                ReindexRequest::for_types(Vec::<String>::new()),
                None,
            )
            .await
            .unwrap();
        await_terminal(&op, &first).await;
        op.jobs.write().get_mut(&first).unwrap().completed_at =
            Some((chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339());
        let mut latest = first.clone();
        for _ in 0..1024 {
            latest = op
                .start(
                    TenantContext::system(),
                    ReindexRequest::for_types(Vec::<String>::new()),
                    None,
                )
                .await
                .unwrap();
            await_terminal(&op, &latest).await;
        }
        assert_eq!(op.jobs.read().len(), 1025); // 1024 terminal plus the active task.
        assert!(op.get_progress(&first).await.is_none());
        assert_eq!(
            op.get_progress(&latest).await.unwrap().status,
            ReindexStatus::Completed
        );
        assert_eq!(
            op.get_progress(&active).await.unwrap().status,
            ReindexStatus::InProgress
        );
        assert_eq!(op.cancel_channels.read().len(), 1);
        op.cancel(&active).await.unwrap();
        source.release.notify_one();
        for _ in 0..100 {
            if op.cancel_channels.read().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(op.cancel_channels.read().is_empty());
        assert_eq!(
            op.get_progress(&active).await.unwrap().status,
            ReindexStatus::Cancelled
        );
    }

    #[cfg(feature = "R4")]
    #[derive(Default)]
    struct BlockingStartAudit {
        entered: tokio::sync::Notify,
    }

    #[cfg(feature = "R4")]
    #[async_trait]
    impl helios_audit::AuditSink for BlockingStartAudit {
        async fn record(&self, _: helios_fhir::r4::AuditEvent) {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        async fn flush(&self) {}
        fn name(&self) -> &str {
            "blocking-start-audit"
        }
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_retention_aborted_kickoff_does_not_leave_queued_metadata() {
        let audit = Arc::new(BlockingStartAudit::default());
        let op = Arc::new(
            lifecycle_operation(Arc::new(LifecycleSource::default()))
                .with_audit(audit.clone(), "Device/test"),
        );
        let kickoff = tokio::spawn({
            let op = op.clone();
            async move { start_lifecycle_job(&op).await }
        });
        audit.entered.notified().await;
        assert_eq!(op.jobs.read().len(), 1);
        kickoff.abort();
        assert!(kickoff.await.unwrap_err().is_cancelled());
        assert!(op.cancel_channels.read().is_empty());
        assert!(
            op.jobs
                .read()
                .values()
                .all(|p| p.status == ReindexStatus::Failed && p.completed_at.is_some())
        );
    }

    #[tokio::test]
    async fn test_retention_sweeper_does_not_keep_manager_state_alive() {
        let op = lifecycle_operation(Arc::new(LifecycleSource::default()));
        let id = start_lifecycle_job(&op).await;
        await_terminal(&op, &id).await;
        let jobs = Arc::downgrade(&op.jobs);
        let channels = Arc::downgrade(&op.cancel_channels);
        drop(op);
        tokio::task::yield_now().await;
        assert!(jobs.upgrade().is_none());
        assert!(channels.upgrade().is_none());
    }

    #[tokio::test]
    async fn automatic_reindex_clones_coalesce_same_tenant_after_resource_fetch() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::with_max_concurrency(op.clone(), 2);
        let cloned_hook = hook.clone();
        let tenant = named_tenant("coalesced");

        hook.reindex_types(&tenant, vec!["Patient".to_string()])
            .await;
        await_controlled_write(&mut events, "coalesced", "Patient").await;

        // The first scan has fetched this Patient and is blocked in its write.
        // A callback on a cloned wrapper must create one follow-up generation.
        cloned_hook
            .reindex_types(&tenant, vec!["Patient".to_string()])
            .await;
        backend.write_gate.add_permits(1);
        await_controlled_write(&mut events, "coalesced", "Patient").await;
        backend.write_gate.add_permits(1);

        await_automatic_idle(&op).await;
        assert_eq!(backend.count_calls.load(Ordering::SeqCst), 2);
        assert_eq!(backend.write_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn automatic_reindex_keeps_tenants_separate_and_respects_concurrency() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::with_max_concurrency(op.clone(), 2);
        let alpha = named_tenant("alpha");
        let beta = named_tenant("beta");

        hook.reindex_types(&alpha, vec!["Patient".to_string()])
            .await;
        hook.reindex_types(&beta, vec!["Observation".to_string()])
            .await;

        let mut writes = Vec::new();
        while writes.len() < 2 {
            if let ControlledEvent::Write {
                tenant,
                resource_type,
            } = next_controlled_event(&mut events).await
            {
                writes.push((tenant, resource_type));
            }
        }
        writes.sort();
        assert_eq!(
            writes,
            vec![
                ("alpha".to_string(), "Patient".to_string()),
                ("beta".to_string(), "Observation".to_string())
            ]
        );
        assert_eq!(backend.max_active_writes.load(Ordering::SeqCst), 2);
        assert_eq!(op.automatic.tenants.lock().await.len(), 2);

        backend.write_gate.add_permits(2);
        await_automatic_idle(&op).await;
    }

    #[tokio::test]
    async fn automatic_reindex_backpressures_before_adding_a_new_tenant() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::with_max_concurrency(op.clone(), 1);
        let alpha = named_tenant("bounded-alpha");
        let beta = named_tenant("bounded-beta");
        let gamma = named_tenant("bounded-gamma");

        hook.reindex_types(&alpha, vec!["Patient".to_string()])
            .await;
        await_controlled_write(&mut events, "bounded-alpha", "Patient").await;

        hook.reindex_types(&beta, vec!["Observation".to_string()])
            .await;
        await_tenant_waiting(&op, "bounded-beta").await;
        assert_eq!(op.automatic.tenants.lock().await.len(), 2);

        let waiting = tokio::spawn({
            let hook = hook.clone();
            async move {
                hook.reindex_types(&gamma, vec!["Condition".to_string()])
                    .await;
            }
        });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!waiting.is_finished());
        assert_eq!(op.automatic.tenants.lock().await.len(), 2);

        backend.write_gate.add_permits(1);
        await_controlled_write(&mut events, "bounded-beta", "Observation").await;
        waiting.await.unwrap();
        assert_eq!(op.automatic.tenants.lock().await.len(), 2);
        backend.write_gate.add_permits(1);
        await_controlled_write(&mut events, "bounded-gamma", "Condition").await;
        backend.write_gate.add_permits(1);
        await_automatic_idle(&op).await;
    }

    #[tokio::test]
    async fn simultaneous_first_callbacks_recheck_and_merge_before_scan_finishes() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::with_max_concurrency(op.clone(), 1);
        let tenant = named_tenant("simultaneous");
        let limits = op.automatic.limits(1);
        let held_first = limits
            .resident_tenants
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let held_second = limits
            .resident_tenants
            .clone()
            .acquire_owned()
            .await
            .unwrap();

        let first = tokio::spawn({
            let hook = hook.clone();
            let tenant = tenant.clone();
            async move {
                hook.reindex_types(&tenant, vec!["Patient".to_string()])
                    .await
            }
        });
        let second = tokio::spawn({
            let hook = hook.clone();
            async move {
                hook.reindex_types(&tenant, vec!["Observation".to_string()])
                    .await
            }
        });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!first.is_finished());
        assert!(!second.is_finished());

        drop(held_first);
        let first_write = loop {
            let event = next_controlled_event(&mut events).await;
            if matches!(event, ControlledEvent::Write { .. }) {
                break event;
            }
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            first.await.unwrap();
            second.await.unwrap();
        })
        .await
        .expect("the losing callback waited for the active scan to drain");

        drop(held_second);
        backend.write_gate.add_permits(4);
        await_automatic_idle(&op).await;
        let written_types: BTreeSet<_> = std::iter::once(first_write)
            .chain(std::iter::from_fn(|| events.try_recv().ok()))
            .filter_map(|event| match event {
                ControlledEvent::Write { resource_type, .. } => Some(resource_type),
                ControlledEvent::Count { .. } => None,
            })
            .collect();
        assert_eq!(
            written_types,
            BTreeSet::from(["Observation".to_string(), "Patient".to_string()])
        );
        assert_eq!(backend.count_calls.load(Ordering::SeqCst), 2);
        assert_eq!(backend.write_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn queued_tenant_runs_before_an_active_tenants_follow_up() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::with_max_concurrency(op.clone(), 1);
        let alpha = named_tenant("fair-alpha");
        let beta = named_tenant("fair-beta");

        hook.reindex_types(&alpha, vec!["Patient".to_string()])
            .await;
        await_controlled_write(&mut events, "fair-alpha", "Patient").await;
        hook.reindex_types(&alpha, vec!["Condition".to_string()])
            .await;
        hook.reindex_types(&beta, vec!["Observation".to_string()])
            .await;
        await_tenant_waiting(&op, "fair-beta").await;

        backend.write_gate.add_permits(1);
        await_controlled_write(&mut events, "fair-beta", "Observation").await;
        backend.write_gate.add_permits(1);
        await_controlled_write(&mut events, "fair-alpha", "Condition").await;
        backend.write_gate.add_permits(1);
        await_automatic_idle(&op).await;
    }

    #[tokio::test]
    async fn terminal_driver_does_not_adopt_a_reinserted_tenant_entry() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::with_max_concurrency(op.clone(), 1);
        let tenant = named_tenant("reinserted");
        let barrier = Arc::new(AutomaticTerminalBarrier {
            removed: tokio::sync::Notify::new(),
            resume: Semaphore::new(0),
        });
        *op.automatic.terminal_barrier.lock().await = Some(barrier.clone());

        hook.reindex_types(&tenant, vec!["Patient".to_string()])
            .await;
        await_controlled_write(&mut events, "reinserted", "Patient").await;
        let removed = barrier.removed.notified();
        backend.write_gate.add_permits(1);
        removed.await;

        // Model a fresh callback after the old driver removed its entry but
        // before that driver returned. Keep the fresh entry resident without
        // spawning its new driver so any scan can only come from the stale one.
        let limits = op.automatic.limits(1);
        let fresh_resident = limits
            .resident_tenants
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        op.automatic.tenants.lock().await.insert(
            "reinserted".to_string(),
            AutomaticTenantState {
                type_requests: BTreeMap::from([(
                    None,
                    TypeRequest {
                        types: BTreeSet::from(["Observation".to_string()]),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
        );
        op.automatic.tenant_changed.notify_waiters();
        barrier.resume.add_permits(1);

        let released_by_old_driver = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                permit = limits.resident_tenants.clone().acquire_owned() => {
                    permit.expect("resident semaphore remains open")
                }
                event = events.recv() => {
                    panic!("stale driver consumed the fresh tenant entry: {event:?}")
                }
            }
        })
        .await
        .expect("old tenant driver did not return after removing its entry");

        assert_eq!(backend.count_calls.load(Ordering::SeqCst), 1);
        op.automatic.tenants.lock().await.remove("reinserted");
        drop(fresh_resident);
        drop(released_by_old_driver);
    }

    #[tokio::test]
    async fn explicit_reindex_is_independent_from_automatic_admission() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::with_max_concurrency(op.clone(), 1);
        let tenant = named_tenant("explicit-independent");

        hook.reindex_types(&tenant, vec!["Patient".to_string()])
            .await;
        await_controlled_write(&mut events, "explicit-independent", "Patient").await;
        let explicit_job = op
            .start(tenant, ReindexRequest::for_types(["Observation"]), None)
            .await
            .unwrap();
        await_controlled_write(&mut events, "explicit-independent", "Observation").await;
        assert_eq!(backend.max_active_writes.load(Ordering::SeqCst), 2);

        backend.write_gate.add_permits(2);
        await_automatic_idle(&op).await;
        assert_eq!(
            await_terminal(&op, &explicit_job).await.status,
            ReindexStatus::Completed
        );
    }

    #[tokio::test]
    async fn automatic_reindex_clean_success_does_not_retry() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::new(op.clone());

        hook.reindex_types(&named_tenant("clean"), vec!["Patient".to_string()])
            .await;
        await_controlled_write(&mut events, "clean", "Patient").await;
        backend.write_gate.add_permits(1);
        await_automatic_idle(&op).await;

        assert_eq!(backend.count_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.write_calls.load(Ordering::SeqCst), 1);
    }

    /// Records every marker the coordinator clears, in order (#1213).
    #[derive(Default)]
    struct RecordingLedger {
        cleared: parking_lot::Mutex<Vec<(String, String)>>,
    }

    impl RecordingLedger {
        /// The manifests cleared so far, sorted.
        fn cleared(&self) -> Vec<String> {
            let mut cleared: Vec<_> = self
                .cleared
                .lock()
                .iter()
                .map(|(_, manifest)| manifest.clone())
                .collect();
            cleared.sort();
            cleared
        }

        /// Waits until `count` markers were cleared. The clear runs after the
        /// tenant entry is gone, so an idle coordinator does not imply it.
        async fn await_cleared(&self, count: usize) -> Vec<String> {
            tokio::time::timeout(Duration::from_secs(2), async {
                while self.cleared.lock().len() < count {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("expected {count} cleared markers, got {:?}", self.cleared())
            });
            self.cleared()
        }
    }

    #[async_trait]
    impl DeferredReindexLedger for RecordingLedger {
        async fn rebuild_finished(&self, tenant: &TenantContext, manifest_id: &str) -> bool {
            self.cleared
                .lock()
                .push((tenant.tenant_id().to_string(), manifest_id.to_string()));
            true
        }
    }

    fn manifest_context(manifest_id: &str) -> DeferredReindexContext {
        DeferredReindexContext {
            submission_id: Some("submission-1213".to_string()),
            manifest_id: Some(manifest_id.to_string()),
            ingested_since: None,
            resumed: None,
        }
    }

    async fn await_write_calls(backend: &ControlledBackend, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.write_calls.load(Ordering::SeqCst) < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("controlled backend did not reach the expected writes");
    }

    /// #1213: manifests merged into one pending generation each owe a
    /// rebuild, and that generation clears every one of their markers — not
    /// only the marker of the last request merged into it.
    #[tokio::test]
    async fn merged_manifests_all_clear_their_markers() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let ledger = Arc::new(RecordingLedger::default());
        let hook = ReindexOnFinish::new(op.clone()).with_ledger(ledger.clone());
        let tenant = named_tenant("ledger-merge");

        hook.reindex_types_with_context(
            &tenant,
            vec!["Patient".to_string()],
            manifest_context("m-1"),
        )
        .await;
        await_controlled_write(&mut events, "ledger-merge", "Patient").await;
        // Generation 0 is running, so these two merge into generation 1.
        hook.reindex_types_with_context(
            &tenant,
            vec!["Observation".to_string()],
            manifest_context("m-2"),
        )
        .await;
        hook.reindex_types_with_context(
            &tenant,
            vec!["Condition".to_string()],
            manifest_context("m-3"),
        )
        .await;
        assert!(ledger.cleared().is_empty());

        backend.write_gate.add_permits(1);
        assert_eq!(ledger.await_cleared(1).await, vec!["m-1"]);
        backend.write_gate.add_permits(2);
        await_automatic_idle(&op).await;

        assert_eq!(ledger.await_cleared(3).await, vec!["m-1", "m-2", "m-3"]);
        assert_eq!(op.list_jobs().len(), 2, "m-2 and m-3 shared one generation");
        assert!(
            ledger
                .cleared
                .lock()
                .iter()
                .all(|(tenant, _)| tenant == "ledger-merge")
        );
    }

    /// A generation that fails and queues a retry hands its markers to the
    /// retry: none is cleared by the failure, and all are once the retry
    /// ends clean.
    #[tokio::test]
    async fn owed_manifests_survive_a_retried_failure() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let ledger = Arc::new(RecordingLedger::default());
        let hook = ReindexOnFinish::new(op.clone()).with_ledger(ledger.clone());
        let tenant = named_tenant("ledger-retry");

        hook.reindex_types_with_context(
            &tenant,
            vec!["Patient".to_string()],
            manifest_context("m-0"),
        )
        .await;
        await_controlled_write(&mut events, "ledger-retry", "Patient").await;
        hook.reindex_types_with_context(
            &tenant,
            vec!["Observation".to_string()],
            manifest_context("m-1"),
        )
        .await;
        hook.reindex_types_with_context(
            &tenant,
            vec!["Condition".to_string()],
            manifest_context("m-2"),
        )
        .await;

        backend.write_gate.add_permits(1);
        assert_eq!(ledger.await_cleared(1).await, vec!["m-0"]);

        // The merged generation's first write fails transiently, so it ends
        // Failed and queues a retry of only that resource.
        backend.failing_writes.store(1, Ordering::SeqCst);
        backend.write_gate.add_permits(2);
        await_write_calls(&backend, 4).await;
        tokio::task::yield_now().await;
        assert_eq!(
            ledger.cleared(),
            vec!["m-0"],
            "a failed generation must not clear the markers it owed"
        );

        backend.write_gate.add_permits(1);
        await_automatic_idle(&op).await;
        assert_eq!(ledger.await_cleared(3).await, vec!["m-0", "m-1", "m-2"]);
        assert_eq!(op.list_jobs().len(), 3);
    }

    #[tokio::test]
    async fn automatic_reindex_retries_failure_error_result_and_panic_once() {
        for behavior in [CountBehavior::Fail, CountBehavior::Panic] {
            let (backend, mut events) = ControlledBackend::new(vec![behavior, behavior], 0);
            let op = controlled_operation(backend.clone());
            let hook = ReindexOnFinish::new(op.clone());
            let tenant = named_tenant("failed-count");

            hook.reindex_types(&tenant, vec!["Patient".to_string()])
                .await;
            for _ in 0..2 {
                assert_eq!(
                    next_controlled_event(&mut events).await,
                    ControlledEvent::Count {
                        tenant: "failed-count".to_string(),
                        resource_type: "Patient".to_string(),
                    }
                );
            }
            await_automatic_idle(&op).await;
            assert_eq!(backend.count_calls.load(Ordering::SeqCst), 2);
        }

        // Per-resource transient write errors leave the physical job Completed
        // but are still failures for automatic retry policy. The retry covers
        // only the failed resource: it is written again, but its type is not
        // counted (paged) a second time, and it is not retried a third time.
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 2);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::new(op.clone());
        hook.reindex_types(
            &named_tenant("errorful-completion"),
            vec!["Patient".to_string()],
        )
        .await;
        await_controlled_write(&mut events, "errorful-completion", "Patient").await;
        backend.write_gate.add_permits(1);
        await_controlled_retry_write(&mut events, "errorful-completion", "Patient").await;
        backend.write_gate.add_permits(1);
        await_automatic_idle(&op).await;
        assert_eq!(backend.count_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.write_calls.load(Ordering::SeqCst), 2);
        let mut jobs = op.list_jobs();
        jobs.sort_by_key(|job| job.total_resources);
        assert_eq!(jobs.len(), 2);
        assert!(
            jobs.iter()
                .all(|job| job.status == ReindexStatus::Completed)
        );
        assert!(
            jobs.iter()
                .all(|job| job.errors.len() == 1 && job.errors[0].resource_id == "controlled-1")
        );
    }

    #[tokio::test]
    async fn automatic_reindex_does_not_retry_a_completion_with_only_permanent_errors() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        backend.permanent_failing_writes.store(1, Ordering::SeqCst);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::new(op.clone());

        hook.reindex_types(
            &named_tenant("permanent-errors"),
            vec!["Patient".to_string()],
        )
        .await;
        await_controlled_write(&mut events, "permanent-errors", "Patient").await;
        // Enough permits for a retry, so a wrongly retried job shows up as a
        // second count and write instead of a hang.
        backend.write_gate.add_permits(2);
        await_automatic_idle(&op).await;

        assert_eq!(backend.count_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.write_calls.load(Ordering::SeqCst), 1);
        let jobs = op.list_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, ReindexStatus::Completed);
        assert_eq!(jobs[0].errors.len(), 1);
        assert!(!jobs[0].errors[0].retryable);
        assert_eq!(jobs[0].errors[0].resource_id, "controlled-1");
        assert_eq!(jobs[0].tenant_id.as_deref(), Some("permanent-errors"));
    }

    #[test]
    fn automatic_outcome_retries_unless_every_resource_error_is_permanent() {
        let error = |id: &str, retryable| ReindexProgressError {
            resource_type: "Provenance".to_string(),
            resource_id: id.to_string(),
            error: format!("rejected {id}"),
            retryable,
        };
        let mut progress = ReindexProgress::new("job");
        progress.status = ReindexStatus::Completed;
        assert!(matches!(
            automatic_outcome(Some(progress.clone())),
            AutomaticGenerationOutcome::Clean
        ));

        progress.errors.push(error("big", false));
        match automatic_outcome(Some(progress.clone())) {
            AutomaticGenerationOutcome::PermanentErrors {
                count,
                resources,
                first_error,
            } => {
                assert_eq!(count, 1);
                assert_eq!(resources, "Provenance/big");
                assert_eq!(first_error, "rejected big");
            }
            other => panic!("expected permanent errors, got {other:?}"),
        }

        // One transient error among permanent ones earns the retry — of the
        // transient resources only, each once even when several writers failed
        // on it, while the log names every failing resource.
        progress.errors.push(error("flaky", true));
        progress.errors.push(error("flaky", true));
        progress.errors.push(error("blip", true));
        match automatic_outcome(Some(progress.clone())) {
            AutomaticGenerationOutcome::Failed {
                summary,
                resources,
                retry,
            } => {
                assert!(summary.contains("4 resource errors"), "{summary}");
                assert_eq!(
                    resources,
                    "Provenance/big, Provenance/flaky, Provenance/blip"
                );
                assert_eq!(
                    retry,
                    RetryScope::Resources(vec![
                        ResourceRef::new("Provenance", "blip"),
                        ResourceRef::new("Provenance", "flaky"),
                    ])
                );
            }
            other => panic!("expected a failure, got {other:?}"),
        }

        // Past the cap the retry rebuilds the failing types instead of holding
        // and fetching every failed resource by id.
        let mut many = progress.clone();
        many.errors
            .extend((0..=MAX_RETRY_RESOURCES).map(|n| ReindexProgressError {
                resource_type: "Observation".to_string(),
                resource_id: format!("o{n}"),
                error: String::new(),
                retryable: true,
            }));
        match automatic_outcome(Some(many)) {
            AutomaticGenerationOutcome::Failed { retry, .. } => assert_eq!(
                retry,
                RetryScope::Types(vec!["Observation".to_string(), "Provenance".to_string()])
            ),
            other => panic!("expected a failure, got {other:?}"),
        }

        // A job that failed as a whole is retried whatever its resource
        // errors: it may have stopped before most of its resources.
        progress.errors.truncate(2);
        progress.status = ReindexStatus::Failed;
        progress.error_message = Some("Failed to fetch resources".to_string());
        assert!(matches!(
            automatic_outcome(Some(progress)),
            AutomaticGenerationOutcome::Failed {
                retry: RetryScope::Generation,
                ..
            }
        ));
        assert!(matches!(
            automatic_outcome(None),
            AutomaticGenerationOutcome::Failed {
                retry: RetryScope::Generation,
                ..
            }
        ));
    }

    #[test]
    fn logged_resources_names_the_first_distinct_failures() {
        let errors: Vec<ReindexProgressError> = ["a", "a", "b", "c", "d", "e", "f"]
            .iter()
            .map(|id| ReindexProgressError {
                resource_type: "Provenance".to_string(),
                resource_id: id.to_string(),
                error: String::new(),
                retryable: true,
            })
            .collect();
        assert_eq!(
            logged_resources(&errors),
            "Provenance/a, Provenance/b, Provenance/c, Provenance/d, Provenance/e"
        );
    }

    #[test]
    fn push_error_bounds_the_list_and_counts_the_rest() {
        let jobs: Arc<ReindexJobs> = Arc::default();
        jobs.write()
            .insert("job".to_string(), ReindexProgress::new("job"));
        let total = MAX_REPORTED_RESOURCE_ERRORS + 7;
        for n in 0..total {
            push_error(
                &jobs,
                "job",
                "Provenance",
                &format!("p{n}"),
                format!("failed p{n}"),
                n % 2 == 0,
            );
        }
        let progress = jobs.read().get("job").cloned().unwrap();
        assert_eq!(progress.errors.len(), MAX_REPORTED_RESOURCE_ERRORS);
        assert_eq!(progress.error_count(), total as u64);
        assert_eq!(progress.errors_omitted, 7);
        for (n, error) in progress.errors.iter().enumerate() {
            assert_eq!(error.resource_id, format!("p{n}"));
            assert_eq!(error.error, format!("failed p{n}"));
        }
        // Omitted ids 100..107: the even ones are transient and keep their id.
        let omitted: Vec<_> = progress
            .omitted_retry_ids
            .iter()
            .map(|r| r.resource_id.clone())
            .collect();
        assert_eq!(omitted, vec!["p100", "p102", "p104", "p106"]);
        assert_eq!(progress.omitted_permanent, 3);
        assert_eq!(progress.permanent_error_count(), 50 + 3);
        assert!(progress.retry_types.contains("Provenance"));
    }

    #[test]
    fn push_error_memory_stays_bounded_for_many_failures() {
        let jobs: Arc<ReindexJobs> = Arc::default();
        jobs.write()
            .insert("job".to_string(), ReindexProgress::new("job"));
        let total = MAX_RETRY_RESOURCES + 500;
        for n in 0..total {
            push_error(&jobs, "job", "Patient", &format!("p{n}"), "x".into(), true);
        }
        let progress = jobs.read().get("job").cloned().unwrap();
        assert_eq!(progress.errors.len(), MAX_REPORTED_RESOURCE_ERRORS);
        assert_eq!(progress.error_count(), total as u64);
        assert_eq!(progress.omitted_retry_ids.len(), MAX_RETRY_RESOURCES + 1);
    }

    #[test]
    fn progress_without_the_counter_fields_still_deserializes() {
        let mut value = serde_json::to_value(ReindexProgress::new("old")).unwrap();
        let object = value.as_object_mut().unwrap();
        for key in [
            "errors_omitted",
            "omitted_permanent",
            "omitted_retry_ids",
            "retry_types",
        ] {
            object.remove(key);
        }
        let progress: ReindexProgress = serde_json::from_value(value).unwrap();
        assert_eq!(progress.error_count(), 0);
        assert!(progress.omitted_retry_ids.is_empty());
    }

    #[test]
    fn automatic_outcome_names_listed_and_omitted_transient_ids() {
        let jobs: Arc<ReindexJobs> = Arc::default();
        jobs.write()
            .insert("job".to_string(), ReindexProgress::new("job"));
        let total = MAX_REPORTED_RESOURCE_ERRORS + 10;
        for n in 0..total {
            push_error(&jobs, "job", "Patient", &format!("p{n}"), "x".into(), true);
        }
        let mut progress = jobs.read().get("job").cloned().unwrap();
        progress.status = ReindexStatus::Completed;
        match automatic_outcome(Some(progress)) {
            AutomaticGenerationOutcome::Failed {
                retry: RetryScope::Resources(resources),
                ..
            } => assert_eq!(resources.len(), total),
            other => panic!("expected a resource retry, got {other:?}"),
        }
    }

    #[test]
    fn transient_errors_are_the_ones_rest_answers_with_503_or_504() {
        use crate::error::BackendError;
        let backend_name = || "test".to_string();
        let message = || "detail".to_string();
        for transient in [
            BackendError::Unavailable {
                backend_name: backend_name(),
                message: message(),
            },
            BackendError::ConnectionFailed {
                backend_name: backend_name(),
                message: message(),
            },
            BackendError::PoolExhausted {
                backend_name: backend_name(),
            },
            BackendError::Timeout {
                backend_name: backend_name(),
                message: message(),
            },
        ] {
            assert!(is_transient_error(&transient.into()));
        }
        for permanent in [
            BackendError::Internal {
                backend_name: backend_name(),
                message: message(),
                source: None,
            },
            BackendError::QueryError { message: message() },
            BackendError::SerializationError { message: message() },
        ] {
            assert!(!is_transient_error(&permanent.into()));
        }
    }

    #[tokio::test]
    async fn automatic_reindex_keeps_new_work_after_a_retry_is_exhausted() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 2);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::new(op.clone());
        let tenant = named_tenant("failed-retry-with-pending");

        hook.reindex_types(&tenant, vec!["Patient".to_string()])
            .await;
        await_controlled_write(&mut events, "failed-retry-with-pending", "Patient").await;
        backend.write_gate.add_permits(1);

        // The first failure schedules one retry of the failed resource. Queue
        // unrelated work while that retry is in flight, then make the retry
        // fail as well.
        await_controlled_retry_write(&mut events, "failed-retry-with-pending", "Patient").await;
        hook.reindex_types(&tenant, vec!["Observation".to_string()])
            .await;
        backend.write_gate.add_permits(1);

        // Exhausting Patient's retry must not discard the later callback.
        await_controlled_write(&mut events, "failed-retry-with-pending", "Observation").await;
        backend.write_gate.add_permits(1);
        await_automatic_idle(&op).await;

        assert_eq!(backend.count_calls.load(Ordering::SeqCst), 2);
        assert_eq!(backend.write_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn automatic_reindex_cancellation_drops_active_types_but_runs_pending_types() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let hook = ReindexOnFinish::new(op.clone());
        let tenant = named_tenant("cancelled");

        hook.reindex_types(&tenant, vec!["Patient".to_string()])
            .await;
        await_controlled_write(&mut events, "cancelled", "Patient").await;
        hook.reindex_types(&tenant, vec!["Observation".to_string()])
            .await;
        let active_job = op
            .list_jobs()
            .into_iter()
            .find(|progress| progress.status == ReindexStatus::InProgress)
            .expect("automatic job is running")
            .job_id;
        op.cancel(&active_job).await.unwrap();
        backend.write_gate.add_permits(1);

        await_controlled_write(&mut events, "cancelled", "Observation").await;
        backend.write_gate.add_permits(1);
        await_automatic_idle(&op).await;
        assert_eq!(backend.count_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn automatic_reindex_operation_instances_do_not_share_targets() {
        let (first, mut first_events) = ControlledBackend::new(Vec::new(), 0);
        let (second, mut second_events) = ControlledBackend::new(Vec::new(), 0);
        let first_op = controlled_operation(first.clone());
        let second_op = controlled_operation(second.clone());
        let tenant = named_tenant("same-tenant");

        ReindexOnFinish::new(first_op.clone())
            .reindex_types(&tenant, vec!["Patient".to_string()])
            .await;
        ReindexOnFinish::new(second_op.clone())
            .reindex_types(&tenant, vec!["Observation".to_string()])
            .await;
        await_controlled_write(&mut first_events, "same-tenant", "Patient").await;
        await_controlled_write(&mut second_events, "same-tenant", "Observation").await;

        assert_eq!(first.write_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second.write_calls.load(Ordering::SeqCst), 1);
        first.write_gate.add_permits(1);
        second.write_gate.add_permits(1);
        await_automatic_idle(&first_op).await;
        await_automatic_idle(&second_op).await;
    }

    /// A source holding `Patient/p0..p{n}` that pages by position and counts
    /// the pages it serves.
    struct PagedSource {
        ids: Vec<String>,
        pages: std::sync::atomic::AtomicUsize,
        max_bytes_seen: parking_lot::Mutex<Vec<u64>>,
    }

    impl PagedSource {
        fn new(n: usize) -> Self {
            Self {
                ids: (0..n).map(|i| format!("p{i}")).collect(),
                pages: std::sync::atomic::AtomicUsize::new(0),
                max_bytes_seen: parking_lot::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ReindexSource for PagedSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }

        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            Ok(self.ids.len() as u64)
        }

        async fn fetch_resources_page_capped(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
            max_bytes: u64,
        ) -> StorageResult<ResourcePage> {
            self.max_bytes_seen.lock().push(max_bytes);
            self.fetch_resources_page(tenant, resource_type, cursor, limit)
                .await
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            self.pages.fetch_add(1, Ordering::SeqCst);
            let start: usize = cursor.map_or(0, |c| c.parse().unwrap());
            let end = (start + limit as usize).min(self.ids.len());
            Ok(ResourcePage {
                resources: self.ids[start..end]
                    .iter()
                    .map(|id| {
                        StoredResource::new(
                            resource_type,
                            id,
                            tenant.tenant_id().clone(),
                            serde_json::json!({"resourceType": resource_type, "id": id}),
                            helios_fhir::FhirVersion::default(),
                        )
                    })
                    .collect(),
                next_cursor: (end < self.ids.len()).then(|| end.to_string()),
                skipped: Vec::new(),
            })
        }
    }

    /// One event of a [`PrefetchingSource`]/[`PrefetchingWriter`] run (#1403).
    /// `page` is the 1-based page number the event concerns.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum PrefetchEvent {
        FetchStart(String, usize),
        FetchEnd(String, usize),
        AheadDeclined(String, usize),
        WriteStart(String, usize),
        WriteEnd(String, usize),
    }

    /// A scripted multi-type, multi-page `ReindexSource`. Cursors are plain
    /// `"{type}:{page}"`, or carry a caller-chosen prefix from `special`
    /// (`"hold:{type}:{page}"` makes [`Self::may_prefetch_page`] decline it;
    /// `"edge:{type}:{page}"` makes it accepted but
    /// [`Self::fetch_resources_page_ahead`] decline the actual fetch). A
    /// per-cursor gate ([`Self::gate_for`]) blocks that cursor's fetch until
    /// released; [`Self::fail_cursor`]/[`Self::panic_cursor`] make it error or
    /// panic instead of returning data (#1403).
    struct PrefetchingSource {
        events: Arc<parking_lot::Mutex<Vec<PrefetchEvent>>>,
        types: Vec<(String, Vec<Vec<String>>)>,
        special: HashMap<(String, usize), &'static str>,
        gates: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
        fail: parking_lot::Mutex<std::collections::HashSet<String>>,
        panic: parking_lot::Mutex<std::collections::HashSet<String>>,
        /// The `(limit, max_bytes)` seen by every `fetch_resources_page_ahead`
        /// call, in call order, regardless of whether the fetch went on to run
        /// or was declined. Lets a test confirm the driver's own page limit and
        /// byte cap reach the ahead fetch unchanged (#1403).
        ahead_calls: parking_lot::Mutex<Vec<(u32, u64)>>,
    }

    impl PrefetchingSource {
        fn new(
            types: Vec<(&str, Vec<Vec<&str>>)>,
        ) -> (Arc<Self>, Arc<parking_lot::Mutex<Vec<PrefetchEvent>>>) {
            Self::with_special(types, HashMap::new())
        }

        fn with_special(
            types: Vec<(&str, Vec<Vec<&str>>)>,
            special: HashMap<(String, usize), &'static str>,
        ) -> (Arc<Self>, Arc<parking_lot::Mutex<Vec<PrefetchEvent>>>) {
            let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let types = types
                .into_iter()
                .map(|(t, pages)| {
                    (
                        t.to_string(),
                        pages
                            .into_iter()
                            .map(|p| p.into_iter().map(String::from).collect())
                            .collect(),
                    )
                })
                .collect();
            let source = Arc::new(Self {
                events: events.clone(),
                types,
                special,
                gates: parking_lot::Mutex::new(HashMap::new()),
                fail: parking_lot::Mutex::new(std::collections::HashSet::new()),
                panic: parking_lot::Mutex::new(std::collections::HashSet::new()),
                ahead_calls: parking_lot::Mutex::new(Vec::new()),
            });
            (source, events)
        }

        /// The `(limit, max_bytes)` recorded from every
        /// `fetch_resources_page_ahead` call so far, in call order.
        fn ahead_calls(&self) -> Vec<(u32, u64)> {
            self.ahead_calls.lock().clone()
        }

        fn cursor_for(&self, resource_type: &str, page: usize) -> String {
            match self.special.get(&(resource_type.to_string(), page)) {
                Some(prefix) => format!("{prefix}:{resource_type}:{page}"),
                None => format!("{resource_type}:{page}"),
            }
        }

        fn strip_prefix(cursor: &str) -> &str {
            cursor
                .strip_prefix("hold:")
                .or_else(|| cursor.strip_prefix("edge:"))
                .unwrap_or(cursor)
        }

        fn type_of(cursor: &str) -> String {
            Self::strip_prefix(cursor)
                .rsplit_once(':')
                .map(|(t, _)| t.to_string())
                .unwrap_or_default()
        }

        fn page_number(cursor: &str) -> usize {
            Self::strip_prefix(cursor)
                .rsplit(':')
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
        }

        fn total_pages(&self, resource_type: &str) -> usize {
            self.types
                .iter()
                .find(|(t, _)| t == resource_type)
                .map(|(_, p)| p.len())
                .unwrap_or(0)
        }

        fn gate_for(&self, cursor: &str) -> Arc<tokio::sync::Notify> {
            self.gates
                .lock()
                .entry(cursor.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                .clone()
        }

        fn fail_cursor(&self, cursor: &str) {
            self.fail.lock().insert(cursor.to_string());
        }

        fn panic_cursor(&self, cursor: &str) {
            self.panic.lock().insert(cursor.to_string());
        }

        async fn fetch(&self, cursor: &str) -> StorageResult<Vec<String>> {
            let resource_type = Self::type_of(cursor);
            let page = Self::page_number(cursor);
            self.events
                .lock()
                .push(PrefetchEvent::FetchStart(resource_type.clone(), page));
            if self.panic.lock().contains(cursor) {
                panic!("PrefetchingSource: scripted panic for {cursor}");
            }
            // Bind the gate first: `if let Some(x) = <mutex guard>.method()` keeps
            // the `parking_lot::MutexGuard` temporary alive through the `then`
            // branch in edition 2024 (its temporaries drop only before `else`),
            // and parking_lot's guards are `!Send` without the `send_guard`
            // feature (not enabled in this crate), so awaiting inside that
            // branch would make this method's future non-`Send` — required by
            // `#[async_trait]` for `fetch_resources_page`/`_page_ahead` (#1403).
            let gate = self.gates.lock().get(cursor).cloned();
            if let Some(notify) = gate {
                notify.notified().await;
            }
            let result = if self.fail.lock().contains(cursor) {
                Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "prefetching-source".to_string(),
                        message: "scripted fetch failure".to_string(),
                        source: None,
                    },
                ))
            } else {
                let (_, pages) = self
                    .types
                    .iter()
                    .find(|(t, _)| *t == resource_type)
                    .expect("known type");
                Ok(pages
                    .get(page.saturating_sub(1))
                    .cloned()
                    .unwrap_or_default())
            };
            self.events
                .lock()
                .push(PrefetchEvent::FetchEnd(resource_type, page));
            result
        }

        fn build_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            page: usize,
            ids: Vec<String>,
        ) -> ResourcePage {
            let resources = ids
                .into_iter()
                .map(|id| {
                    StoredResource::new(
                        resource_type,
                        &id,
                        tenant.tenant_id().clone(),
                        serde_json::json!({"resourceType": resource_type, "id": id}),
                        helios_fhir::FhirVersion::default(),
                    )
                })
                .collect();
            let next_cursor = (page < self.total_pages(resource_type))
                .then(|| self.cursor_for(resource_type, page + 1));
            ResourcePage {
                resources,
                next_cursor,
                skipped: Vec::new(),
            }
        }
    }

    #[async_trait]
    impl ReindexSource for PrefetchingSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(self.types.iter().map(|(t, _)| t.clone()).collect())
        }

        async fn count_resources(
            &self,
            _: &TenantContext,
            resource_type: &str,
        ) -> StorageResult<u64> {
            let (_, pages) = self
                .types
                .iter()
                .find(|(t, _)| t == resource_type)
                .expect("known type");
            Ok(pages.iter().map(|p| p.len() as u64).sum())
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            _limit: u32,
        ) -> StorageResult<ResourcePage> {
            let (page, cursor_str) = match cursor {
                Some(c) => (Self::page_number(c), c.to_string()),
                None => (1, self.cursor_for(resource_type, 1)),
            };
            let ids = self.fetch(&cursor_str).await?;
            Ok(self.build_page(tenant, resource_type, page, ids))
        }

        fn may_prefetch_page(&self, cursor: &str) -> bool {
            !cursor.starts_with("hold:")
        }

        async fn fetch_resources_page_ahead(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: &str,
            limit: u32,
            max_bytes: u64,
        ) -> StorageResult<Option<ResourcePage>> {
            self.ahead_calls.lock().push((limit, max_bytes));
            if cursor.starts_with("edge:") {
                let page = Self::page_number(cursor);
                self.events.lock().push(PrefetchEvent::AheadDeclined(
                    resource_type.to_string(),
                    page,
                ));
                return Ok(None);
            }
            let ids = self.fetch(cursor).await?;
            let page = Self::page_number(cursor);
            Ok(Some(self.build_page(tenant, resource_type, page, ids)))
        }
    }

    /// The 1-based page number a `PrefetchingSource` resource id encodes: the
    /// numeric suffix of its id, plus one (`"p3"` -> page 4). Every fixture in
    /// this test module uses ids of the form `{letters}{digits}`, but this
    /// only agrees with [`PrefetchingSource::page_number`]'s cursor-derived
    /// numbering when every page in the fixture holds exactly one resource: a
    /// fixture like `[["p0","p1"],["p2"]]` does not, because `p2`'s digit
    /// gives page 3 while the cursor puts it on page 2. A test built on a
    /// fixture whose pages hold more than one resource must not assume the
    /// two numberings match (#1403).
    fn resource_page_number(id: &str) -> usize {
        let digits: String = id.chars().skip_while(|c| !c.is_ascii_digit()).collect();
        digits.parse::<usize>().map(|n| n + 1).unwrap_or(0)
    }

    /// Pairs with [`PrefetchingSource`]. Overrides `write_search_entries_page`
    /// so one event covers the whole page, and asserts (`AtomicBool::swap`)
    /// that no second page's write starts before the first has returned. The
    /// page number recorded in `WriteStart`/`WriteEnd` comes from the first
    /// resource's id ([`resource_page_number`]), not from a call counter, so a
    /// test asserting pages arrived in a particular order can actually fail
    /// (#1403).
    struct PrefetchingWriter {
        events: Arc<parking_lot::Mutex<Vec<PrefetchEvent>>>,
        writing: Arc<AtomicBool>,
        /// When set to `Some((resource_type, page))`, that page's write blocks,
        /// with a 2s timeout, until `events` shows `FetchStart(resource_type,
        /// page + 1)` — proving a prefetch of the *next* page is genuinely in
        /// flight before this page's write is allowed to finish. Sets
        /// `hold_timed_out` instead of panicking on timeout, so the test can
        /// assert on it directly (#1403).
        hold_until_next_fetch: Option<(String, usize)>,
        hold_timed_out: Arc<AtomicBool>,
        /// When set to `Some((resource_type, page, notify))`, that page's
        /// write blocks on `notify` after `WriteStart` is recorded and before
        /// `WriteEnd` — lets a test hold a page's write open on purpose, to
        /// prove a job was cancelled while that page was still in flight
        /// (#1403).
        write_gate: Option<(String, usize, Arc<tokio::sync::Notify>)>,
    }

    #[async_trait]
    impl ReindexTarget for PrefetchingWriter {
        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            Ok(0)
        }

        async fn write_search_entries(
            &self,
            _: &TenantContext,
            _: &StoredResource,
        ) -> StorageResult<usize> {
            Ok(1)
        }

        async fn write_search_entries_page(
            &self,
            _: &TenantContext,
            resources: &[StoredResource],
        ) -> Vec<StorageResult<usize>> {
            if resources.is_empty() {
                return Vec::new();
            }
            let resource_type = resources[0].resource_type().to_string();
            let page = resource_page_number(resources[0].id());

            assert!(
                !self.writing.swap(true, Ordering::SeqCst),
                "two pages' writes overlapped"
            );
            self.events
                .lock()
                .push(PrefetchEvent::WriteStart(resource_type.clone(), page));

            if let Some((hold_type, hold_page)) = &self.hold_until_next_fetch {
                if hold_type == &resource_type && *hold_page == page {
                    let next_page = page + 1;
                    let events = self.events.clone();
                    let target_type = resource_type.clone();
                    let waited = tokio::time::timeout(Duration::from_secs(2), async move {
                        loop {
                            let seen = events.lock().iter().any(|e| {
                                matches!(e, PrefetchEvent::FetchStart(t, p) if *t == target_type && *p == next_page)
                            });
                            if seen {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await;
                    if waited.is_err() {
                        self.hold_timed_out.store(true, Ordering::SeqCst);
                    }
                }
            }

            if let Some((gate_type, gate_page, notify)) = &self.write_gate {
                if gate_type == &resource_type && *gate_page == page {
                    notify.notified().await;
                }
            }

            tokio::task::yield_now().await;
            self.events
                .lock()
                .push(PrefetchEvent::WriteEnd(resource_type, page));
            self.writing.store(false, Ordering::SeqCst);
            resources.iter().map(|_| Ok(1)).collect()
        }

        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            Ok(0)
        }
    }

    fn prefetch_fixture(
        source: Arc<PrefetchingSource>,
        events: Arc<parking_lot::Mutex<Vec<PrefetchEvent>>>,
    ) -> Arc<ReindexOperation> {
        let writer = Arc::new(PrefetchingWriter {
            events,
            writing: Arc::new(AtomicBool::new(false)),
            hold_until_next_fetch: None,
            hold_timed_out: Arc::new(AtomicBool::new(false)),
            write_gate: None,
        });
        Arc::new(ReindexOperation::with_parts(
            source,
            vec![writer as Arc<dyn ReindexTarget>],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ))
    }

    #[tokio::test]
    async fn prefetch_fetches_the_next_page_while_the_current_one_is_written() {
        let (source, events) =
            PrefetchingSource::new(vec![("Patient", vec![vec!["p0", "p1"], vec!["p2"]])]);
        let hold_timed_out = Arc::new(AtomicBool::new(false));
        let writer = Arc::new(PrefetchingWriter {
            events: events.clone(),
            writing: Arc::new(AtomicBool::new(false)),
            hold_until_next_fetch: Some(("Patient".to_string(), 1)),
            hold_timed_out: hold_timed_out.clone(),
            write_gate: None,
        });
        let op = Arc::new(ReindexOperation::with_parts(
            source,
            vec![writer as Arc<dyn ReindexTarget>],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ));
        let job = op
            .start(
                named_tenant("prefetch-overlap"),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
                None,
            )
            .await
            .expect("start");

        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert!(
            !hold_timed_out.load(Ordering::SeqCst),
            "page 1's write must observe page 2's fetch already started within 2s: a \
             strictly serial driver never starts it until page 1's write has returned, \
             so it would time out here"
        );
    }

    /// `HFS_REINDEX_PREFETCH=false` keeps the strictly serial loop even on a
    /// source that would allow the overlap (#1250): no ahead fetch is ever
    /// asked for, and every page is fetched only after the previous one's
    /// write has returned.
    #[tokio::test]
    async fn prefetch_off_on_the_operation_keeps_the_loop_serial_on_a_willing_source() {
        let (source, events) =
            PrefetchingSource::new(vec![("Patient", vec![vec!["p0"], vec!["p1"], vec!["p2"]])]);
        let writer = Arc::new(PrefetchingWriter {
            events: events.clone(),
            writing: Arc::new(AtomicBool::new(false)),
            hold_until_next_fetch: None,
            hold_timed_out: Arc::new(AtomicBool::new(false)),
            write_gate: None,
        });
        let op = Arc::new(
            ReindexOperation::with_parts(
                source.clone(),
                vec![writer as Arc<dyn ReindexTarget>],
                Arc::new(crate::search::TenantSearchRegistries::base_only()),
            )
            .with_prefetch(false),
        );
        assert!(!op.prefetch());
        let job = op
            .start(
                named_tenant("prefetch-off"),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(1),
                None,
            )
            .await
            .expect("start");

        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert!(
            source.ahead_calls.lock().is_empty(),
            "with prefetch off the driver must never ask for an ahead fetch"
        );
        let log = events.lock().clone();
        for page in 1..3 {
            let write_end = log
                .iter()
                .position(
                    |e| matches!(e, PrefetchEvent::WriteEnd(t, p) if t == "Patient" && *p == page),
                )
                .expect("page written");
            let next_fetch = log
                .iter()
                .position(|e| matches!(e, PrefetchEvent::FetchStart(t, p) if t == "Patient" && *p == page + 1))
                .expect("next page fetched");
            assert!(
                next_fetch > write_end,
                "page {} must be fetched only after page {page}'s write returned: {log:?}",
                page + 1
            );
        }
    }

    #[tokio::test]
    async fn prefetch_ahead_fetch_carries_the_request_page_limit_and_byte_cap() {
        let (source, events) =
            PrefetchingSource::new(vec![("Patient", vec![vec!["p0"], vec!["p1"], vec!["p2"]])]);
        let op = prefetch_fixture(source.clone(), events.clone());
        let job = op
            .start(
                named_tenant("prefetch-limit-and-bytes"),
                ReindexRequest::for_types(vec!["Patient".to_string()])
                    .with_batch_size(2)
                    .with_batch_bytes(4096),
                None,
            )
            .await
            .expect("start");
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);

        let calls = source.ahead_calls();
        assert_eq!(
            calls.len(),
            2,
            "a 3-page run makes exactly 2 ahead calls, for pages 1 and 2: {calls:?}"
        );
        for call in &calls {
            assert_eq!(*call, (2, 4096), "{calls:?}");
        }
    }

    #[tokio::test]
    async fn prefetch_keeps_page_writes_serial_and_in_fetch_order() {
        let (source, events) = PrefetchingSource::new(vec![(
            "Patient",
            vec![vec!["p0"], vec!["p1"], vec!["p2"], vec!["p3"], vec!["p4"]],
        )]);
        let op = prefetch_fixture(source.clone(), events.clone());
        let job = op
            .start(
                named_tenant("prefetch-serial-order"),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(1),
                None,
            )
            .await
            .expect("start");
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(progress.processed_resources, 5);

        let log = events.lock();
        let pages_in_order: Vec<usize> = log
            .iter()
            .filter_map(|e| match e {
                PrefetchEvent::WriteStart(t, p) if t == "Patient" => Some(*p),
                _ => None,
            })
            .collect();
        assert_eq!(pages_in_order, vec![1, 2, 3, 4, 5], "{log:?}");
    }

    #[tokio::test]
    async fn prefetch_never_crosses_a_resource_type() {
        let (source, events) = PrefetchingSource::new(vec![
            ("A", vec![vec!["a0"], vec!["a1"]]),
            ("B", vec![vec!["b0"], vec!["b1"]]),
        ]);
        let op = prefetch_fixture(source.clone(), events.clone());
        let job = op
            .start(
                named_tenant("prefetch-no-cross-type"),
                ReindexRequest::for_types(vec!["A".to_string(), "B".to_string()])
                    .with_batch_size(1),
                None,
            )
            .await
            .expect("start");
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);

        let log = events.lock();
        let write_end_a2 = log
            .iter()
            .position(|e| matches!(e, PrefetchEvent::WriteEnd(t, 2) if t == "A"))
            .expect("WriteEnd(A,2)");
        let fetch_start_b1 = log
            .iter()
            .position(|e| matches!(e, PrefetchEvent::FetchStart(t, 1) if t == "B"))
            .expect("FetchStart(B,1)");
        assert!(fetch_start_b1 > write_end_a2, "{log:?}");
    }

    #[tokio::test]
    async fn prefetch_waits_for_the_write_when_the_source_declines_the_cursor() {
        let mut special = HashMap::new();
        special.insert(("Patient".to_string(), 2), "hold");
        let (source, events) = PrefetchingSource::with_special(
            vec![("Patient", vec![vec!["p0"], vec!["p1"]])],
            special,
        );
        let op = prefetch_fixture(source.clone(), events.clone());
        let job = op
            .start(
                named_tenant("prefetch-declines-cursor"),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(1),
                None,
            )
            .await
            .expect("start");
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);

        let log = events.lock();
        let write_end_1 = log
            .iter()
            .position(|e| matches!(e, PrefetchEvent::WriteEnd(t, 1) if t == "Patient"))
            .expect("WriteEnd(Patient,1)");
        let fetch_start_2 = log
            .iter()
            .position(|e| matches!(e, PrefetchEvent::FetchStart(t, 2) if t == "Patient"))
            .expect("FetchStart(Patient,2)");
        assert!(fetch_start_2 > write_end_1, "{log:?}");
    }

    #[tokio::test]
    async fn cancellation_with_prefetch_writes_nothing_after_the_page_in_flight() {
        // `ReindexOperation::cancel` writes `ReindexStatus::Cancelled`
        // synchronously (it does not wait for the task to stop), so this test
        // must not treat "status is Cancelled" as proof the prefetch was
        // aborted. It instead proves that two ways: (1) it holds
        // page 1's write open with `write_gate` until *after* `cancel()` has
        // been called, so the cancellation genuinely lands while a page is in
        // flight and a prefetch of page 2 is genuinely running; (2) it polls
        // `cancel_channels` — which the task's own return removes — with a
        // timeout, proving the un-awaited, gated-forever prefetch of page 2
        // was aborted rather than awaited (#1403).
        let (source, events) =
            PrefetchingSource::new(vec![("Patient", vec![vec!["p0", "p1"], vec!["p2"]])]);
        let _blocked_forever = source.gate_for("Patient:2"); // never notified
        let write_gate = Arc::new(tokio::sync::Notify::new());
        let writer = Arc::new(PrefetchingWriter {
            events: events.clone(),
            writing: Arc::new(AtomicBool::new(false)),
            hold_until_next_fetch: None,
            hold_timed_out: Arc::new(AtomicBool::new(false)),
            write_gate: Some(("Patient".to_string(), 1, write_gate.clone())),
        });
        let op = Arc::new(ReindexOperation::with_parts(
            source,
            vec![writer as Arc<dyn ReindexTarget>],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ));
        let job = op
            .start(
                named_tenant("prefetch-cancel"),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
                None,
            )
            .await
            .expect("start");

        // Wait for page 1's write to start (it is gated open by `write_gate`)
        // and for page 2's prefetch to start — proving a prefetch is
        // genuinely in flight — before cancelling.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let ready = {
                    let log = events.lock();
                    log.iter()
                        .any(|e| matches!(e, PrefetchEvent::WriteStart(t, 1) if t == "Patient"))
                        && log
                            .iter()
                            .any(|e| matches!(e, PrefetchEvent::FetchStart(t, 2) if t == "Patient"))
                };
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("page 1's write and page 2's prefetch must both start");

        op.cancel(&job).await.expect("cancel");
        write_gate.notify_one();

        tokio::time::timeout(Duration::from_secs(2), async {
            while op.cancel_channels.read().contains_key(&job) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect(
            "the cancelled reindex task did not return: a blocked, un-awaited \
             prefetch must be aborted, not awaited",
        );

        let progress = op.get_progress(&job).await.expect("progress");
        assert_eq!(progress.status, ReindexStatus::Cancelled);
        let write_starts = events
            .lock()
            .iter()
            .filter(|e| matches!(e, PrefetchEvent::WriteStart(..)))
            .count();
        assert_eq!(write_starts, 1, "only page 1 may have been written");
    }

    #[tokio::test]
    async fn a_failed_prefetch_fails_the_run_after_the_page_in_flight_is_written() {
        let (source, events) =
            PrefetchingSource::new(vec![("Patient", vec![vec!["p0", "p1"], vec!["p2"]])]);
        source.fail_cursor("Patient:2");
        let op = prefetch_fixture(source.clone(), events.clone());
        let job = op
            .start(
                named_tenant("prefetch-fail"),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
                None,
            )
            .await
            .expect("start");
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert!(
            progress
                .error_message
                .as_deref()
                .unwrap_or("")
                .starts_with("Failed to fetch resources:"),
            "{:?}",
            progress.error_message
        );
        assert_eq!(
            progress.processed_resources, 2,
            "page 1 (2 resources) must have been written first"
        );
    }

    #[tokio::test]
    async fn a_panicking_prefetch_fails_the_run() {
        let (source, events) =
            PrefetchingSource::new(vec![("Patient", vec![vec!["p0", "p1"], vec!["p2"]])]);
        source.panic_cursor("Patient:2");
        let op = prefetch_fixture(source.clone(), events);
        let job = op
            .start(
                named_tenant("prefetch-panic"),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
                None,
            )
            .await
            .expect("start");
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(
            progress.error_message.as_deref(),
            Some("Reindex task panicked before completing")
        );
    }

    #[tokio::test]
    async fn prefetch_refetches_serially_after_the_write_when_the_ahead_fetch_declines() {
        let mut special = HashMap::new();
        special.insert(("Patient".to_string(), 2), "edge");
        let (source, events) = PrefetchingSource::with_special(
            vec![("Patient", vec![vec!["p0", "p1"], vec!["p2"]])],
            special,
        );
        let op = prefetch_fixture(source.clone(), events.clone());
        let job = op
            .start(
                named_tenant("prefetch-edge"),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
                None,
            )
            .await
            .expect("start");
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(progress.processed_resources, 3);

        let log = events.lock();
        assert!(
            log.contains(&PrefetchEvent::AheadDeclined("Patient".to_string(), 2)),
            "the ahead fetch for page 2 must have run and declined: {log:?}"
        );
        let write_end_1 = log
            .iter()
            .position(|e| matches!(e, PrefetchEvent::WriteEnd(t, 1) if t == "Patient"))
            .expect("WriteEnd(Patient,1)");
        let fetch_starts_2: Vec<usize> = log
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, PrefetchEvent::FetchStart(t, 2) if t == "Patient"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            fetch_starts_2.len(),
            1,
            "exactly one serial FetchStart(2): {log:?}"
        );
        assert!(
            fetch_starts_2[0] > write_end_1,
            "the serial re-fetch must start after page 1's write: {log:?}"
        );
    }

    /// A cancelled run stops at the *page boundary*: the page that was in
    /// flight when the cancellation arrived is written in full, and no
    /// following page is fetched — so none of its resources reaches a
    /// statement.
    ///
    /// `ReindexOperation::cancel` marks the job `Cancelled` synchronously, so
    /// that status is terminal while the page it interrupted is still running;
    /// the signal that the task itself has stopped is its cancellation channel
    /// being released, which is what this waits for before counting the
    /// source's pages.
    #[tokio::test]
    async fn cancellation_during_a_page_finishes_it_and_stops_before_the_next_fetch() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let source = Arc::new(PagedSource::new(9));
        let source_port: Arc<dyn ReindexSource> = source.clone();
        let writers: Vec<Arc<dyn ReindexTarget>> = vec![backend.clone()];
        let op = Arc::new(ReindexOperation::with_parts(
            source_port,
            writers,
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ));
        let tenant = named_tenant("cancelled-page");
        let tenant_id = tenant.tenant_id().to_string();

        let job_id = op
            .start(
                tenant.clone(),
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
                None,
            )
            .await
            .expect("start the reindex");

        // Page one is in flight and blocked inside its first resource's write.
        assert_eq!(
            next_controlled_event(&mut events).await,
            ControlledEvent::Write {
                tenant: tenant_id.clone(),
                resource_type: "Patient".to_string(),
            }
        );
        assert_eq!(source.pages.load(Ordering::SeqCst), 1);

        op.cancel(&job_id).await.expect("cancel the job");
        assert_eq!(
            op.get_progress(&job_id).await.expect("progress").status,
            ReindexStatus::Cancelled
        );
        assert!(
            op.cancel_channels.read().contains_key(&job_id),
            "`cancel` writes terminal status, not task exit: the page is still running"
        );
        assert_eq!(
            backend.write_calls.load(Ordering::SeqCst),
            1,
            "the page in flight is mid-way through its resources"
        );

        // Let the in-flight page finish — two resources, two gated writes.
        backend.write_gate.add_permits(2);

        // The task releases its cancellation channel when it returns, which is
        // the only signal that it has stopped for good.
        tokio::time::timeout(Duration::from_secs(2), async {
            while op.cancel_channels.read().contains_key(&job_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the cancelled reindex task did not return");

        assert_eq!(
            backend.write_calls.load(Ordering::SeqCst),
            2,
            "the page that was in flight when the cancellation arrived finished"
        );
        assert_eq!(
            source.pages.load(Ordering::SeqCst),
            1,
            "the driver fetched a page after cancellation"
        );
        assert_eq!(
            op.get_progress(&job_id).await.expect("progress").status,
            ReindexStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn fetch_resources_by_ids_default_scans_pages_and_stops_when_all_found() {
        let tenant = named_tenant("by-ids");
        let source = PagedSource::new(FETCH_BY_IDS_SCAN_PAGE as usize * 3);

        // Ids on the first and second page: the third page is never read.
        let wanted = vec!["p1".to_string(), format!("p{}", FETCH_BY_IDS_SCAN_PAGE + 5)];
        let mut found: Vec<String> = source
            .fetch_resources_by_ids(&tenant, "Patient", &wanted)
            .await
            .unwrap()
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        found.sort();
        let mut expected = wanted.clone();
        expected.sort();
        assert_eq!(found, expected);
        assert_eq!(source.pages.load(Ordering::SeqCst), 2);

        // An id that no longer exists is absent, and the scan ends at the last page.
        let source = PagedSource::new(3);
        let found = source
            .fetch_resources_by_ids(&tenant, "Patient", &["p2".to_string(), "gone".to_string()])
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id(), "p2");

        // No ids, no reads.
        let source = PagedSource::new(3);
        assert!(
            source
                .fetch_resources_by_ids(&tenant, "Patient", &[])
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(source.pages.load(Ordering::SeqCst), 0);
    }

    /// A source holding `Patient/p0..p{n}` that pages by position and records
    /// when each page was served, so a test can measure the gap the driver
    /// leaves between two page writes.
    struct TimedPageSource {
        ids: Vec<String>,
        fetched_at: parking_lot::Mutex<Vec<Instant>>,
    }

    impl TimedPageSource {
        fn new(n: usize) -> Self {
            Self {
                ids: (0..n).map(|i| format!("p{i}")).collect(),
                fetched_at: parking_lot::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ReindexSource for TimedPageSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }

        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            Ok(self.ids.len() as u64)
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            self.fetched_at.lock().push(Instant::now());
            let start: usize = cursor.map_or(0, |c| c.parse().unwrap());
            let end = (start + limit as usize).min(self.ids.len());
            Ok(ResourcePage {
                resources: self.ids[start..end]
                    .iter()
                    .map(|id| {
                        StoredResource::new(
                            resource_type,
                            id,
                            tenant.tenant_id().clone(),
                            serde_json::json!({"resourceType": resource_type, "id": id}),
                            helios_fhir::FhirVersion::default(),
                        )
                    })
                    .collect(),
                next_cursor: (end < self.ids.len()).then(|| end.to_string()),
                skipped: Vec::new(),
            })
        }
    }

    /// The driver must not re-take the storage write lock the instant it let
    /// go of it. Page writes are back-to-back `IMMEDIATE` transactions on the
    /// SQLite backend, and with no gap between them a foreground writer parked
    /// on the write lock waits out its whole `busy_timeout` and fails with
    /// "database is locked" (#1185).
    ///
    /// The mirror property — no pause after the *last* page — is structural
    /// rather than timed: the `None` arm of the cursor match breaks out of the
    /// loop before the yield is reached.
    #[tokio::test]
    async fn pages_are_written_with_a_gap_a_foreground_writer_can_use() {
        let source = Arc::new(TimedPageSource::new(3));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source.clone(), target.clone());

        let job = op
            .start(
                named_tenant("page-yield"),
                ReindexRequest::default().with_batch_size(1),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);

        let fetched_at = source.fetched_at.lock().clone();
        assert_eq!(fetched_at.len(), 3, "expected one fetch per page");
        for pair in fetched_at.windows(2) {
            let gap = pair[1].duration_since(pair[0]);
            assert!(
                gap >= REINDEX_PAGE_YIELD,
                "consecutive pages must be separated by at least \
                 {REINDEX_PAGE_YIELD:?} so a foreground writer can take the \
                 lock, got {gap:?}"
            );
        }
    }

    /// Records the ids it is asked to write, failing some of them.
    #[derive(Default)]
    struct RecordingTarget {
        written: parking_lot::Mutex<Vec<String>>,
        /// Ids whose first write fails transiently.
        transient_once: parking_lot::Mutex<BTreeSet<String>>,
        /// Ids whose every write is rejected.
        permanent: BTreeSet<String>,
        /// Every `reindex_run_completed` coverage, in call order.
        completed: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ReindexTarget for RecordingTarget {
        async fn reindex_run_completed(&self, _: &TenantContext, coverage: ReindexCoverage<'_>) {
            self.completed.lock().push(match coverage {
                ReindexCoverage::Tenant => "tenant".to_string(),
                ReindexCoverage::Types(types) => format!("types {types:?}"),
            });
        }

        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            Ok(0)
        }

        async fn write_search_entries(
            &self,
            _: &TenantContext,
            resource: &StoredResource,
        ) -> StorageResult<usize> {
            let id = resource.id().to_string();
            self.written.lock().push(id.clone());
            if self.transient_once.lock().remove(&id) {
                return Err(crate::error::BackendError::Unavailable {
                    backend_name: "recording".into(),
                    message: format!("injected transient failure of {id}"),
                }
                .into());
            }
            if self.permanent.contains(&id) {
                return Err(crate::error::BackendError::Internal {
                    backend_name: "recording".into(),
                    message: format!("injected rejection of {id}"),
                    source: None,
                }
                .into());
            }
            Ok(1)
        }

        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            Ok(0)
        }
    }

    /// A writer with search metadata (#2008): records each metadata page and
    /// fails `fail` transiently; its index writes must never be called.
    #[derive(Default)]
    struct MetadataTarget {
        pages: parking_lot::Mutex<Vec<(Vec<String>, bool)>>,
        fail: BTreeSet<String>,
    }

    #[async_trait]
    impl ReindexTarget for MetadataTarget {
        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            panic!("a metadata-only run deletes no index entries")
        }

        async fn write_search_entries(
            &self,
            _: &TenantContext,
            _: &StoredResource,
        ) -> StorageResult<usize> {
            panic!("a metadata-only run writes no index entries")
        }

        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            panic!("a metadata-only run clears nothing")
        }

        fn supports_search_metadata(&self) -> bool {
            true
        }

        async fn write_search_metadata_page(
            &self,
            _: &TenantContext,
            resources: &[StoredResource],
            skip_existing: bool,
        ) -> (
            Vec<StorageResult<()>>,
            u64,
            Vec<crate::search::ExtractionFailure>,
        ) {
            self.pages.lock().push((
                resources.iter().map(|r| r.id().to_string()).collect(),
                skip_existing,
            ));
            let results: Vec<StorageResult<()>> = resources
                .iter()
                .map(|r| {
                    if self.fail.contains(r.id()) {
                        Err(crate::error::BackendError::Unavailable {
                            backend_name: "metadata".into(),
                            message: format!("injected failure of {}", r.id()),
                        }
                        .into())
                    } else {
                        Ok(())
                    }
                })
                .collect();
            let written = results.iter().filter(|r| r.is_ok()).count() as u64;
            (results, written, Vec::new())
        }
    }

    /// A metadata-only run (#2008) writes only through the writers that keep
    /// metadata, counts what they wrote as `metadata_updated` rather than
    /// entries, records their per-resource failures, and says so in
    /// `$reindex-status`.
    #[tokio::test]
    async fn metadata_only_run_writes_only_metadata_through_supporting_writers() {
        let metadata = Arc::new(MetadataTarget {
            fail: BTreeSet::from(["p1".to_string()]),
            ..MetadataTarget::default()
        });
        let index = Arc::new(RecordingTarget::default());
        let op = ReindexOperation::with_parts(
            Arc::new(PagedSource::new(5)),
            vec![index.clone(), metadata.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let request = ReindexRequest::all()
            .metadata_only()
            .skip_existing_metadata()
            .with_batch_size(2);
        let id = op
            .start(TenantContext::system(), request, None)
            .await
            .unwrap();
        // Pages are spaced by `REINDEX_PAGE_YIELD`, longer than
        // `await_terminal`'s yields last.
        let progress = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match op.get_progress(&id).await {
                    Some(progress) if progress.status.is_finished() => break progress,
                    _ => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        })
        .await
        .expect("job reaches a terminal status");

        assert_eq!(progress.status, ReindexStatus::Completed);
        assert!(progress.metadata_only);
        assert_eq!(progress.processed_resources, 5);
        assert_eq!(progress.metadata_updated, 4);
        assert_eq!(progress.entries_created, 0);
        assert_eq!(progress.errors.len(), 1);
        assert_eq!(progress.errors[0].resource_id, "p1");
        assert!(progress.errors[0].retryable);
        assert!(
            progress.errors[0]
                .error
                .starts_with("Failed to write search metadata:")
        );
        assert_eq!(
            *metadata.pages.lock(),
            vec![
                (vec!["p0".to_string(), "p1".to_string()], true),
                (vec!["p2".to_string(), "p3".to_string()], true),
                (vec!["p4".to_string()], true),
            ]
        );
        assert!(
            index.written.lock().is_empty(),
            "the index writer is skipped"
        );

        let parameters = progress.to_parameters();
        let parameter = |name: &str| {
            parameters["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == name)
                .cloned()
        };
        assert_eq!(parameter("metadataOnly").unwrap()["valueBoolean"], true);
        assert_eq!(parameter("metadataUpdated").unwrap()["valueInteger"], 4);
        let rebuild = ReindexProgress::new("rebuild").to_parameters();
        assert!(
            !rebuild.to_string().contains("metadataOnly"),
            "a rebuild's status has no metadata fields"
        );
    }

    /// Without a writer that keeps metadata, a metadata-only run is refused
    /// before a job id is issued, and the default page write refuses every
    /// resource (#2008).
    #[tokio::test]
    async fn metadata_only_run_is_unsupported_without_a_metadata_writer() {
        let index = Arc::new(RecordingTarget::default());
        assert!(!index.supports_search_metadata());
        let op = ReindexOperation::with_parts(
            Arc::new(PagedSource::new(2)),
            vec![index.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let error = op
            .start(
                TenantContext::system(),
                ReindexRequest::all().metadata_only(),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ReindexError::Unsupported { capability } if capability == "metadata-only reindex"),
            "{error:?}"
        );
        assert!(op.list_jobs().is_empty());

        let resources = PagedSource::new(2)
            .fetch_resources_page(&TenantContext::system(), "Patient", None, 2)
            .await
            .unwrap()
            .resources;
        let (results, written, _) = index
            .write_search_metadata_page(&TenantContext::system(), &resources, false)
            .await;
        assert_eq!(written, 0);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| matches!(
            r,
            Err(crate::error::StorageError::Backend(
                crate::error::BackendError::UnsupportedCapability { .. }
            ))
        )));
    }

    #[test]
    fn metadata_only_rejects_what_would_touch_the_index() {
        for (request, expected) in [
            (
                ReindexRequest::all().metadata_only().clear_existing(),
                "metadataOnly cannot be combined with clearExisting",
            ),
            (
                ReindexRequest::all().metadata_only().clear_only(),
                "metadataOnly cannot be combined with clearOnly",
            ),
            (
                ReindexRequest::all()
                    .metadata_only()
                    .with_bulk_index_rebuild(true),
                "metadataOnly cannot be combined with a bulk index rebuild",
            ),
            (
                ReindexRequest::all().skip_existing_metadata(),
                "skipExistingMetadata requires metadataOnly",
            ),
        ] {
            let error = request.validate().unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        assert!(
            ReindexRequest {
                id_start: Some("4".to_string()),
                ..ReindexRequest::for_types(["Patient"]).metadata_only()
            }
            .validate()
            .is_ok(),
            "an id range combines with metadataOnly"
        );
    }

    /// Records the scope of every clear (#1624). Its page write replaces
    /// without deleting first, as PostgreSQL and Elasticsearch do, so every
    /// per-resource delete it records came from the clear, not the rebuild.
    #[derive(Default)]
    struct ClearScopeTarget {
        /// The scope of every clear: `None` for the whole tenant, else the types.
        cleared: parking_lot::Mutex<Vec<Option<Vec<String>>>>,
        /// Every per-resource delete, as `(type, id)`.
        deleted: parking_lot::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl ReindexTarget for ClearScopeTarget {
        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            resource_type: &str,
            resource_id: &str,
        ) -> StorageResult<u64> {
            self.deleted
                .lock()
                .push((resource_type.to_string(), resource_id.to_string()));
            Ok(0)
        }

        async fn write_search_entries(
            &self,
            _: &TenantContext,
            _: &StoredResource,
        ) -> StorageResult<usize> {
            Ok(1)
        }

        async fn write_search_entries_page(
            &self,
            tenant: &TenantContext,
            resources: &[StoredResource],
        ) -> Vec<StorageResult<usize>> {
            let mut results = Vec::with_capacity(resources.len());
            for resource in resources {
                results.push(self.write_search_entries(tenant, resource).await);
            }
            results
        }

        async fn clear_search_index(&self, tenant: &TenantContext) -> StorageResult<u64> {
            self.clear_search_index_for_types(tenant, None).await
        }

        async fn clear_search_index_for_types(
            &self,
            _: &TenantContext,
            resource_types: Option<&[String]>,
        ) -> StorageResult<u64> {
            self.cleared
                .lock()
                .push(resource_types.map(<[String]>::to_vec));
            Ok(0)
        }
    }

    /// A writer that only implements the tenant-wide clear, as a writer
    /// written before scoped clearing existed would (#1624).
    #[derive(Default)]
    struct TenantWideOnlyTarget {
        cleared: std::sync::atomic::AtomicUsize,
        written: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ReindexTarget for TenantWideOnlyTarget {
        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            Ok(0)
        }

        async fn write_search_entries(
            &self,
            _: &TenantContext,
            _: &StoredResource,
        ) -> StorageResult<usize> {
            self.written.fetch_add(1, Ordering::SeqCst);
            Ok(1)
        }

        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            self.cleared.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }
    }

    /// Runs `request` against two clear-recording writers and returns them.
    async fn clear_scope_of(request: ReindexRequest) -> [Arc<ClearScopeTarget>; 2] {
        let writers = [
            Arc::new(ClearScopeTarget::default()),
            Arc::new(ClearScopeTarget::default()),
        ];
        let op = ReindexOperation::with_parts(
            Arc::new(PagedSource::new(3)),
            writers
                .iter()
                .map(|writer| writer.clone() as Arc<dyn ReindexTarget>)
                .collect(),
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let job = op
            .start(named_tenant("clear-scope"), request, None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        writers
    }

    #[tokio::test]
    async fn a_type_scoped_clear_passes_its_types_to_every_writer() {
        for writer in clear_scope_of(ReindexRequest::for_types(["Patient"]).clear_only()).await {
            assert_eq!(*writer.cleared.lock(), [Some(vec!["Patient".to_string()])]);
            assert!(writer.deleted.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn an_unscoped_clear_still_clears_the_whole_tenant() {
        for writer in clear_scope_of(ReindexRequest::all().clear_only()).await {
            assert_eq!(*writer.cleared.lock(), [None]);
            assert!(writer.deleted.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn clear_existing_does_not_clear_up_front() {
        // Nothing is emptied before the rebuild (#2278), whatever the scope;
        // `ClearScopeTarget` cannot list its index, so the sweep is skipped
        // and the run still completes.
        for request in [
            ReindexRequest::for_types(["Patient"]).clear_existing(),
            ReindexRequest::all().clear_existing(),
        ] {
            for writer in clear_scope_of(request).await {
                assert!(writer.cleared.lock().is_empty(), "no up-front clear");
                assert!(writer.deleted.lock().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn a_resource_scoped_clear_deletes_only_the_named_resources_the_source_lacks() {
        // `PagedSource` holds p0..p2: p1 is live and rewritten, `gone` is not.
        let request = ReindexRequest::for_resources([
            ResourceRef::new("Patient", "p1"),
            ResourceRef::new("Patient", "gone"),
            ResourceRef::new("Patient", "gone"),
        ])
        .clear_existing();
        for writer in clear_scope_of(request).await {
            assert!(writer.cleared.lock().is_empty(), "no type or tenant clear");
            assert_eq!(
                *writer.deleted.lock(),
                [("Patient".to_string(), "gone".to_string())]
            );
        }
    }

    #[tokio::test]
    async fn a_writer_without_scoped_clearing_accepts_an_empty_scope() {
        let writer = TenantWideOnlyTarget::default();
        let tenant = named_tenant("empty-clear-scope");
        assert_eq!(
            writer
                .clear_search_index_for_types(&tenant, Some(&[]))
                .await
                .unwrap(),
            0
        );
        assert_eq!(writer.cleared.load(Ordering::SeqCst), 0);
        writer
            .clear_search_index_for_types(&tenant, None)
            .await
            .unwrap();
        assert_eq!(writer.cleared.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_writer_without_scoped_clearing_fails_a_type_scoped_clear() {
        let writer = Arc::new(TenantWideOnlyTarget::default());
        let op = ReindexOperation::with_parts(
            Arc::new(PagedSource::new(3)),
            vec![writer.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let job = op
            .start(
                named_tenant("scopeless-writer"),
                ReindexRequest::for_types(["Patient"]).clear_only(),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Failed);
        let message = progress.error_message.unwrap_or_default();
        assert!(
            message.contains("type-scoped search-index clearing"),
            "{message}"
        );
        // Refused, not widened: nothing cleared and nothing rebuilt.
        assert_eq!(writer.cleared.load(Ordering::SeqCst), 0);
        assert_eq!(writer.written.load(Ordering::SeqCst), 0);
    }

    /// A writer that lists the ids it "indexes" and records what is deleted,
    /// for the orphan sweep (#2278).
    struct SweepTarget {
        indexed: Vec<String>,
        lists: bool,
        replaces: bool,
        list_calls: std::sync::atomic::AtomicUsize,
        cleared: std::sync::atomic::AtomicUsize,
        deleted: parking_lot::Mutex<Vec<String>>,
    }

    impl SweepTarget {
        fn new(indexed: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                indexed: indexed.iter().map(|id| id.to_string()).collect(),
                lists: true,
                replaces: true,
                list_calls: Default::default(),
                cleared: Default::default(),
                deleted: Default::default(),
            })
        }
    }

    #[async_trait]
    impl ReindexTarget for SweepTarget {
        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            resource_id: &str,
        ) -> StorageResult<u64> {
            self.deleted.lock().push(resource_id.to_string());
            Ok(1)
        }

        async fn write_search_entries(
            &self,
            _: &TenantContext,
            _: &StoredResource,
        ) -> StorageResult<usize> {
            Ok(1)
        }

        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            self.cleared.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }

        async fn clear_search_index_for_types(
            &self,
            _: &TenantContext,
            _: Option<&[String]>,
        ) -> StorageResult<u64> {
            self.cleared.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }

        fn page_write_replaces_all_entries(&self) -> bool {
            self.replaces
        }

        // Replaces without recording a delete, so `deleted` holds only what
        // the driver asked to delete.
        async fn write_search_entries_page(
            &self,
            _: &TenantContext,
            resources: &[StoredResource],
        ) -> Vec<StorageResult<usize>> {
            resources.iter().map(|_| Ok(1)).collect()
        }

        async fn list_indexed_resource_ids_page(
            &self,
            _: &TenantContext,
            _: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<(Vec<String>, Option<String>)> {
            if !self.lists {
                return Err(crate::error::BackendError::UnsupportedCapability {
                    backend_name: "sweep target".into(),
                    capability: "listing indexed resource ids".into(),
                }
                .into());
            }
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            let start: usize = cursor.map_or(0, |c| c.parse().unwrap());
            let end = (start + limit as usize).min(self.indexed.len());
            Ok((
                self.indexed[start..end].to_vec(),
                (end < self.indexed.len()).then(|| end.to_string()),
            ))
        }
    }

    /// A [`PagedSource`] whose read of one cursor can fail a set number of
    /// times (transiently or for good) or pause until released.
    struct FlakySource {
        inner: PagedSource,
        fail_cursor: &'static str,
        failures_left: std::sync::atomic::AtomicUsize,
        permanent: bool,
        reached: tokio::sync::Notify,
        resume: Option<Semaphore>,
    }

    impl FlakySource {
        fn new(n: usize, fail_cursor: &'static str, failures: usize, permanent: bool) -> Arc<Self> {
            Arc::new(Self {
                inner: PagedSource::new(n),
                fail_cursor,
                failures_left: failures.into(),
                permanent,
                reached: tokio::sync::Notify::new(),
                resume: None,
            })
        }

        fn gated(n: usize, cursor: &'static str) -> Arc<Self> {
            Arc::new(Self {
                inner: PagedSource::new(n),
                fail_cursor: cursor,
                failures_left: 0.into(),
                permanent: false,
                reached: tokio::sync::Notify::new(),
                resume: Some(Semaphore::new(0)),
            })
        }

        /// Spends one of the remaining injected failures, if any are left.
        fn take_failure(&self) -> bool {
            let left = &self.failures_left;
            loop {
                let n = left.load(Ordering::SeqCst);
                if n == 0 {
                    return false;
                }
                if left
                    .compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return true;
                }
            }
        }
    }

    #[async_trait]
    impl ReindexSource for FlakySource {
        async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
            self.inner.list_resource_types(tenant).await
        }

        async fn count_resources(&self, tenant: &TenantContext, t: &str) -> StorageResult<u64> {
            self.inner.count_resources(tenant, t).await
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            if cursor == Some(self.fail_cursor) {
                if let Some(resume) = &self.resume {
                    self.reached.notify_one();
                    resume.acquire().await.unwrap().forget();
                } else if self.take_failure() {
                    return Err(if self.permanent {
                        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                            backend_name: "flaky".into(),
                            message: "injected permanent failure".into(),
                            source: None,
                        })
                    } else {
                        crate::error::BackendError::Unavailable {
                            backend_name: "flaky".into(),
                            message: "injected page failure".into(),
                        }
                        .into()
                    });
                }
            }
            self.inner
                .fetch_resources_page(tenant, resource_type, cursor, limit)
                .await
        }
    }

    fn sweep_operation(
        source: Arc<dyn ReindexSource>,
        writer: Arc<SweepTarget>,
    ) -> ReindexOperation {
        ReindexOperation::with_parts(
            source,
            vec![writer],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        )
    }

    fn sweep_request() -> ReindexRequest {
        ReindexRequest::for_types(["Patient"])
            .clear_existing()
            .with_batch_size(2)
    }

    #[tokio::test]
    async fn a_completed_clear_existing_run_sweeps_exactly_the_orphans() {
        let writer = SweepTarget::new(&["p0", "p1", "p2", "gone1", "gone2"]);
        let op = sweep_operation(Arc::new(PagedSource::new(3)), writer.clone());
        let job = op
            .start(named_tenant("sweep"), sweep_request(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        assert_eq!(
            writer.cleared.load(Ordering::SeqCst),
            0,
            "no up-front clear"
        );
        let mut deleted = writer.deleted.lock().clone();
        deleted.sort();
        assert_eq!(deleted, ["gone1", "gone2"]);
        assert_eq!(progress.orphans_removed, 2);
        assert!(
            writer.list_calls.load(Ordering::SeqCst) >= 3,
            "paged listing"
        );
    }

    #[tokio::test]
    async fn a_writer_that_cannot_list_skips_the_sweep_and_the_run_completes() {
        let mut writer = SweepTarget::new(&["gone"]);
        Arc::get_mut(&mut writer).unwrap().lists = false;
        let op = sweep_operation(Arc::new(PagedSource::new(3)), writer.clone());
        let job = op
            .start(named_tenant("sweep-unsupported"), sweep_request(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        assert!(writer.deleted.lock().is_empty());
    }

    #[tokio::test]
    async fn a_non_replacing_writer_loses_each_pages_entries_before_the_write() {
        let mut writer = SweepTarget::new(&[]);
        Arc::get_mut(&mut writer).unwrap().replaces = false;
        let op = sweep_operation(Arc::new(PagedSource::new(3)), writer.clone());
        let job = op
            .start(named_tenant("sweep-non-replacing"), sweep_request(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        let mut deleted = writer.deleted.lock().clone();
        deleted.sort();
        assert_eq!(deleted, ["p0", "p1", "p2"]);
    }

    #[tokio::test]
    async fn a_cancelled_clear_existing_run_neither_clears_nor_sweeps() {
        let writer = SweepTarget::new(&["p0", "p1", "p2", "gone"]);
        let source = FlakySource::gated(5, "2");
        let op = sweep_operation(source.clone(), writer.clone());
        let job = op
            .start(named_tenant("sweep-cancel"), sweep_request(), None)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), source.reached.notified())
            .await
            .expect("page 2 must be requested");

        op.cancel(&job).await.expect("cancel");
        source.resume.as_ref().unwrap().add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), async {
            while op.cancel_channels.read().contains_key(&job) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the cancelled task must return");

        let progress = op.get_progress(&job).await.unwrap();
        assert_eq!(progress.status, ReindexStatus::Cancelled);
        assert_eq!(writer.cleared.load(Ordering::SeqCst), 0);
        assert_eq!(writer.list_calls.load(Ordering::SeqCst), 0, "no sweep");
        assert!(writer.deleted.lock().is_empty());
    }

    #[tokio::test]
    async fn a_page_failure_after_the_first_page_leaves_the_index_alone() {
        let writer = SweepTarget::new(&["gone"]);
        let source = FlakySource::new(5, "2", usize::MAX, true);
        let op = sweep_operation(source, writer.clone());
        let job = op
            .start(named_tenant("sweep-fail"), sweep_request(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Failed);
        assert_eq!(writer.cleared.load(Ordering::SeqCst), 0);
        assert_eq!(writer.list_calls.load(Ordering::SeqCst), 0, "no sweep");
        assert!(writer.deleted.lock().is_empty());
    }

    #[tokio::test]
    async fn a_transient_read_error_is_retried() {
        let writer = SweepTarget::new(&[]);
        let source = FlakySource::new(5, "2", 2, false);
        let op = sweep_operation(source, writer);
        let job = op
            .start(named_tenant("retry-ok"), sweep_request(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        assert_eq!(progress.processed_resources, 5);
    }

    #[tokio::test]
    async fn a_transient_read_error_that_persists_fails_the_run() {
        let writer = SweepTarget::new(&[]);
        let source = FlakySource::new(5, "2", READ_ATTEMPTS as usize, false);
        let op = sweep_operation(source, writer);
        let job = op
            .start(named_tenant("retry-fail"), sweep_request(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
    }

    #[tokio::test]
    async fn a_failed_clear_only_names_the_writers_already_cleared() {
        struct RefusingTarget;
        #[async_trait]
        impl ReindexTarget for RefusingTarget {
            async fn delete_search_entries(
                &self,
                _: &TenantContext,
                _: &str,
                _: &str,
            ) -> StorageResult<u64> {
                Ok(0)
            }
            async fn write_search_entries(
                &self,
                _: &TenantContext,
                _: &StoredResource,
            ) -> StorageResult<usize> {
                Ok(0)
            }
            async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
                Err(crate::error::BackendError::Unavailable {
                    backend_name: "refusing".into(),
                    message: "injected clear failure".into(),
                }
                .into())
            }
        }

        let first = SweepTarget::new(&[]);
        let op = ReindexOperation::with_parts(
            Arc::new(PagedSource::new(3)),
            vec![first.clone(), Arc::new(RefusingTarget)],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let job = op
            .start(
                named_tenant("clear-only-partial"),
                ReindexRequest::all().clear_only(),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Failed);
        let message = progress.error_message.unwrap_or_default();
        assert!(
            message.contains("writers already cleared: [0] of 2"),
            "{message}"
        );
    }

    /// A `PagedSource` that supports id ranges: its ranged view holds only the
    /// ids in range (#1739).
    struct RangeCapableSource(PagedSource);

    #[async_trait]
    impl ReindexSource for RangeCapableSource {
        async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
            self.0.list_resource_types(tenant).await
        }

        async fn count_resources(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
        ) -> StorageResult<u64> {
            self.0.count_resources(tenant, resource_type).await
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            self.0
                .fetch_resources_page(tenant, resource_type, cursor, limit)
                .await
        }

        fn with_id_range(
            self: Arc<Self>,
            range: ReindexIdRange,
        ) -> StorageResult<Arc<dyn ReindexSource>> {
            let ids = self
                .0
                .ids
                .iter()
                .filter(|id| range.contains(id))
                .cloned()
                .collect();
            Ok(Arc::new(PagedSource {
                ids,
                pages: std::sync::atomic::AtomicUsize::new(0),
                max_bytes_seen: parking_lot::Mutex::new(Vec::new()),
            }))
        }
    }

    fn patient_range(start: Option<&str>, end: Option<&str>) -> ReindexRequest {
        ReindexRequest {
            id_start: start.map(str::to_string),
            id_end: end.map(str::to_string),
            ..ReindexRequest::for_types(["Patient"])
        }
    }

    #[test]
    fn validate_accepts_a_range_on_one_type() {
        for request in [
            patient_range(Some("4"), Some("8")),
            patient_range(None, Some("8")),
            patient_range(Some("4"), None),
            ReindexRequest::for_types(["Patient"]).clear_only(),
            ReindexRequest::all().clear_only(),
            ReindexRequest::for_types(Vec::<String>::new()).clear_only(),
            ReindexRequest::all(),
        ] {
            assert!(request.validate().is_ok(), "{request:?}");
        }
    }

    #[test]
    fn validate_rejects_each_invalid_combination() {
        let range = patient_range(Some("4"), Some("8"));
        let cases = [
            (
                ReindexRequest {
                    id_start: Some("4".to_string()),
                    ..ReindexRequest::all()
                },
                "exactly one resource type",
            ),
            (
                ReindexRequest {
                    id_end: Some("8".to_string()),
                    ..ReindexRequest::for_types(["Patient", "Observation"])
                },
                "exactly one resource type",
            ),
            (range.clone().clear_existing(), "clearExisting"),
            (range.clone().clear_only(), "clearOnly"),
            (
                ReindexRequest {
                    id_start: Some("4".to_string()),
                    ..ReindexRequest::for_resources([ResourceRef::new("Patient", "5")])
                },
                "named resources",
            ),
            (
                range.clone().with_bulk_index_rebuild(true),
                "idStart/idEnd cannot be combined with a bulk index rebuild",
            ),
            (patient_range(Some(""), Some("8")), "cannot be empty"),
            (patient_range(Some("4"), Some("")), "cannot be empty"),
            (patient_range(Some("8"), Some("4")), "less than idEnd"),
            (patient_range(Some("4"), Some("4")), "less than idEnd"),
            (
                ReindexRequest::for_resources([ResourceRef::new("Patient", "5")]).clear_only(),
                "clearOnly cannot be combined with named resources",
            ),
            (
                ReindexRequest::for_types(["Patient"])
                    .clear_only()
                    .with_bulk_index_rebuild(true),
                "clearOnly cannot be combined with a bulk index rebuild",
            ),
            (ReindexRequest::for_types(["*"]), "not a resource type"),
            (
                ReindexRequest::for_types(["Patient", "*"]).clear_only(),
                "not a resource type",
            ),
        ];
        for (request, expected) in cases {
            match request.validate() {
                Err(ReindexError::InvalidRequest { message }) => {
                    assert!(message.contains(expected), "{request:?}: {message}")
                }
                other => panic!("{request:?} was not rejected: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn an_invalid_request_is_rejected_before_a_job_starts() {
        let source = Arc::new(PagedSource::new(3));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source.clone(), target.clone());

        let result = op
            .start(
                named_tenant("invalid-range"),
                patient_range(Some("8"), Some("4")),
                None,
            )
            .await;

        assert!(
            matches!(result, Err(ReindexError::InvalidRequest { .. })),
            "{result:?}"
        );
        assert!(op.jobs.read().is_empty(), "no job id was issued");
        assert_eq!(source.pages.load(Ordering::SeqCst), 0);
        assert!(target.written.lock().is_empty());
    }

    #[tokio::test]
    async fn a_ranged_request_fails_on_a_source_without_range_support() {
        let source = Arc::new(PagedSource::new(3));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source.clone(), target.clone());

        let result = op
            .start(
                named_tenant("unranged-source"),
                patient_range(Some("p1"), None),
                None,
            )
            .await;

        match result {
            Err(ReindexError::Unsupported { capability }) => {
                assert_eq!(capability, "id-range reindex")
            }
            other => panic!("expected the source to refuse the range: {other:?}"),
        }
        // Refused, not widened: no job, no page read, nothing written.
        assert!(op.jobs.read().is_empty());
        assert_eq!(source.pages.load(Ordering::SeqCst), 0);
        assert!(target.written.lock().is_empty());
    }

    #[tokio::test]
    async fn a_ranged_run_counts_and_writes_only_its_range() {
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(
            Arc::new(RangeCapableSource(PagedSource::new(10))),
            target.clone(),
        );

        let job = op
            .start(
                named_tenant("ranged-run"),
                patient_range(Some("p3"), Some("p6")).with_batch_size(2),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        assert_eq!(progress.total_resources, 3);
        assert_eq!(progress.processed_resources, 3);
        assert_eq!(*target.written.lock(), ["p3", "p4", "p5"]);
    }

    /// Runs a clear-only `request` against a clear-recording writer and returns
    /// the writer, the job's final progress and the pages the source served.
    async fn run_clear_only(
        request: ReindexRequest,
    ) -> (Arc<ClearScopeTarget>, ReindexProgress, usize) {
        let source = Arc::new(PagedSource::new(3));
        let writer = Arc::new(ClearScopeTarget::default());
        let op = ReindexOperation::with_parts(
            source.clone(),
            vec![writer.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let job = op
            .start(named_tenant("clear-only"), request, None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        (writer, progress, source.pages.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn clear_only_on_a_type_clears_that_type_and_pages_nothing() {
        let (writer, progress, pages) =
            run_clear_only(ReindexRequest::for_types(["Patient"]).clear_only()).await;

        assert_eq!(*writer.cleared.lock(), [Some(vec!["Patient".to_string()])]);
        assert!(writer.deleted.lock().is_empty());
        assert_eq!(pages, 0);
        assert_eq!(progress.total_resources, 0);
        assert_eq!(progress.processed_resources, 0);
    }

    #[tokio::test]
    async fn clear_only_on_the_tenant_clears_every_type_and_pages_nothing() {
        let (writer, progress, pages) = run_clear_only(ReindexRequest::all().clear_only()).await;

        assert_eq!(*writer.cleared.lock(), [None]);
        assert_eq!(pages, 0);
        assert_eq!(progress.processed_resources, 0);
    }

    #[tokio::test]
    async fn clear_only_with_an_empty_type_list_clears_nothing() {
        let writer = Arc::new(TenantWideOnlyTarget::default());
        let op = ReindexOperation::with_parts(
            Arc::new(PagedSource::new(3)),
            vec![writer.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        );
        let job = op
            .start(
                named_tenant("clear-only-empty"),
                ReindexRequest::for_types(Vec::<String>::new()).clear_only(),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        assert_eq!(writer.cleared.load(Ordering::SeqCst), 0);
        assert_eq!(writer.written.load(Ordering::SeqCst), 0);
    }

    /// A run tells its writers what it rebuilt in full only when it rebuilt
    /// every resource of its types with no error: the whole tenant (also with
    /// `bulkIndexRebuild` or `clearExisting`) or the named types. A range, a
    /// named parameter or resource, `clearOnly`, `metadataOnly` and a run with
    /// a rejected resource tell nothing.
    #[tokio::test]
    async fn a_run_reports_its_coverage_only_when_it_rebuilt_whole_types_cleanly() {
        let cases: Vec<(ReindexRequest, Option<&str>)> = vec![
            (ReindexRequest::default(), Some("tenant")),
            (
                ReindexRequest::default().with_bulk_index_rebuild(true),
                Some("tenant"),
            ),
            (
                ReindexRequest {
                    clear_existing: true,
                    ..ReindexRequest::default()
                },
                Some("tenant"),
            ),
            (
                ReindexRequest::for_types(["Patient"]),
                Some("types [\"Patient\"]"),
            ),
            (patient_range(Some("p1"), None), None),
            (
                ReindexRequest {
                    search_param_urls: Some(vec!["http://x/SearchParameter/y".into()]),
                    ..ReindexRequest::default()
                },
                None,
            ),
            (
                ReindexRequest {
                    resource_ids: Some(vec![ResourceRef {
                        resource_type: "Patient".into(),
                        resource_id: "p1".into(),
                    }]),
                    ..ReindexRequest::default()
                },
                None,
            ),
            (
                ReindexRequest {
                    clear_only: true,
                    ..ReindexRequest::default()
                },
                None,
            ),
        ];
        for (request, expected) in cases {
            let target = Arc::new(RecordingTarget::default());
            let op = recording_operation(
                Arc::new(RangeCapableSource(PagedSource::new(3))),
                target.clone(),
            );
            let label = format!("{request:?}");
            let job = op
                .start(named_tenant("coverage"), request, None)
                .await
                .unwrap();
            let progress = await_finished(&op, &job).await;
            assert_eq!(progress.status, ReindexStatus::Completed, "{label}");
            assert_eq!(
                target.completed.lock().clone(),
                expected.map(str::to_string).into_iter().collect::<Vec<_>>(),
                "{label}"
            );
        }

        // A rejected resource: the run completes with errors, no coverage.
        let target = Arc::new(RecordingTarget {
            permanent: BTreeSet::from(["p1".to_string()]),
            ..Default::default()
        });
        let progress = run_paged(3, target.clone(), ReindexRequest::default()).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert!(progress.has_errors());
        assert!(target.completed.lock().is_empty());
    }

    fn recording_operation(
        source: Arc<dyn ReindexSource>,
        target: Arc<dyn ReindexTarget>,
    ) -> Arc<ReindexOperation> {
        Arc::new(ReindexOperation::with_parts(
            source,
            vec![target],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ))
    }

    fn estimated_operation(
        source: Arc<dyn ReindexSource>,
        target: Arc<dyn ReindexTarget>,
    ) -> Arc<ReindexOperation> {
        Arc::new(
            ReindexOperation::with_parts(
                source,
                vec![target],
                Arc::new(crate::search::TenantSearchRegistries::base_only()),
            )
            .with_estimate_total(true),
        )
    }

    async fn await_finished(op: &ReindexOperation, id: &str) -> ReindexProgress {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(progress) = op.get_progress(id).await
                    && progress.status.is_finished()
                {
                    return progress;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reindex job did not finish")
    }

    async fn run_paged(
        n: usize,
        target: Arc<RecordingTarget>,
        request: ReindexRequest,
    ) -> ReindexProgress {
        let op = recording_operation(Arc::new(PagedSource::new(n)), target);
        let job = op
            .start(named_tenant("failed-pages"), request, None)
            .await
            .unwrap();
        await_finished(&op, &job).await
    }

    fn failing(ids: impl IntoIterator<Item = usize>) -> Arc<RecordingTarget> {
        let target = RecordingTarget::default();
        target
            .transient_once
            .lock()
            .extend(ids.into_iter().map(|n| format!("p{n}")));
        Arc::new(target)
    }

    #[test]
    fn a_page_fails_when_all_resources_fail_and_one_transiently() {
        assert!(page_failed(&[true, true], &[false, true]));
        // A store that is down behind one unextractable document still counts.
        assert!(page_failed(&[true], &[true]));
        // Only permanent failures: the store is fine, the page is not "down".
        assert!(!page_failed(&[true, true], &[false, false]));
        // A resource that succeeded.
        assert!(!page_failed(&[true, false], &[true, false]));
        assert!(!page_failed(&[], &[]));
    }

    #[tokio::test]
    async fn consecutive_failed_pages_stop_the_job() {
        // Pages of 2: p0..p5 fail, so three pages fail in a row.
        let target = failing(0..6);
        let progress = run_paged(
            20,
            target.clone(),
            ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
        )
        .await;
        assert_eq!(progress.status, ReindexStatus::Failed, "{progress:?}");
        let message = progress.error_message.clone().unwrap();
        assert!(message.contains("consecutive failed pages"), "{message}");
        assert_eq!(target.written.lock().len(), 6, "no page after the stop");
        assert_eq!(progress.error_count(), 6);
    }

    #[tokio::test]
    async fn a_good_page_resets_the_failed_page_count() {
        // Pages 1, 2 and 4, 5 fail; page 3 succeeds in between.
        let target = failing([0, 1, 2, 3, 6, 7, 8, 9]);
        let progress = run_paged(
            12,
            target.clone(),
            ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
        )
        .await;
        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        assert_eq!(progress.error_count(), 8);
        assert!(progress.error_message.is_none());
    }

    #[tokio::test]
    async fn the_by_ids_path_stops_after_consecutive_failed_pages() {
        // Named ids are walked in sorted order: p0, p1, p10, p11, p12, p13, ...
        let target = failing([0, 1, 10, 11, 12, 13]);
        let ids = (0..20).map(|n| ResourceRef::new("Patient", format!("p{n}")));
        let progress = run_paged(
            20,
            target.clone(),
            ReindexRequest::for_resources(ids).with_batch_size(2),
        )
        .await;
        assert_eq!(progress.status, ReindexStatus::Failed, "{progress:?}");
        assert_eq!(target.written.lock().len(), 6);
    }

    #[tokio::test]
    async fn a_stopped_automatic_job_retries_the_generation() {
        let target = failing(0..6);
        let progress = run_paged(
            20,
            target,
            ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
        )
        .await;
        match automatic_outcome(Some(progress)) {
            AutomaticGenerationOutcome::Failed {
                retry: RetryScope::Generation,
                ..
            } => {}
            other => panic!("expected a generation retry, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_manual_run_inherits_the_default_batch_bytes() {
        let source = Arc::new(PagedSource::new(2));
        let op = ReindexOperation::with_parts(
            source.clone(),
            vec![Arc::new(RecordingTarget::default())],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        )
        .with_default_batch_bytes(1234);
        for (tenant, request) in [
            (
                "bytes",
                ReindexRequest::for_types(vec!["Patient".to_string()]),
            ),
            (
                "bytes-explicit",
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_bytes(99),
            ),
        ] {
            let job = op.start(named_tenant(tenant), request, None).await.unwrap();
            assert_eq!(
                await_finished(&op, &job).await.status,
                ReindexStatus::Completed
            );
        }
        let seen = source.max_bytes_seen.lock().clone();
        assert!(seen.contains(&1234), "default applied: {seen:?}");
        assert!(seen.contains(&99), "explicit value kept: {seen:?}");
    }

    #[tokio::test]
    async fn a_run_scoped_to_resources_writes_only_those_resources() {
        let source = Arc::new(PagedSource::new(10));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source.clone(), target.clone());

        let job = op
            .start(
                named_tenant("by-ids-run"),
                ReindexRequest::for_resources([
                    ResourceRef::new("Patient", "p7"),
                    ResourceRef::new("Patient", "p2"),
                    ResourceRef::new("Patient", "p2"),
                    ResourceRef::new("Patient", "deleted"),
                ])
                .with_batch_size(1),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Completed);
        assert!(progress.errors.is_empty(), "{:?}", progress.errors);
        let mut written = target.written.lock().clone();
        written.sort();
        assert_eq!(written, vec!["p2".to_string(), "p7".to_string()]);
        // Three distinct ids named; the deleted one counts as processed with
        // nothing to index.
        assert_eq!(progress.total_resources, 3);
        assert_eq!(progress.processed_resources, 3);
        assert_eq!(progress.entries_created, 2);
    }

    /// Two pages of `Patient`; the first also reports a row it could not
    /// decode.
    struct SkippingSource;

    #[async_trait]
    impl ReindexSource for SkippingSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }

        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            Ok(3)
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            _: u32,
        ) -> StorageResult<ResourcePage> {
            let resource = |id: &str| {
                StoredResource::new(
                    resource_type,
                    id,
                    tenant.tenant_id().clone(),
                    serde_json::json!({"resourceType": resource_type, "id": id}),
                    helios_fhir::FhirVersion::default(),
                )
            };
            Ok(match cursor {
                None => ResourcePage {
                    resources: vec![resource("good-1")],
                    next_cursor: Some("page-2".to_string()),
                    skipped: vec![SkippedResource {
                        resource_id: "corrupt".to_string(),
                        reason: "invalid JSON".to_string(),
                    }],
                },
                Some(_) => ResourcePage {
                    resources: vec![resource("good-2")],
                    ..Default::default()
                },
            })
        }
    }

    #[tokio::test]
    async fn an_unreadable_row_is_a_permanent_error_and_paging_continues() {
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(Arc::new(SkippingSource), target.clone());

        let job = op
            .start(named_tenant("skipped-rows"), ReindexRequest::all(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;

        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(
            *target.written.lock(),
            vec!["good-1".to_string(), "good-2".to_string()]
        );
        assert_eq!(progress.processed_resources, 3);
        assert_eq!(progress.errors.len(), 1);
        let error = &progress.errors[0];
        assert_eq!(error.resource_type, "Patient");
        assert_eq!(error.resource_id, "corrupt");
        assert!(!error.retryable);
        assert!(error.error.contains("invalid JSON"), "{}", error.error);
        assert!(progress.has_only_permanent_errors());
    }

    /// The outcome of the terminal (`complete`) audit event in `sink`, once the
    /// job's background task has recorded it.
    #[cfg(feature = "R4")]
    async fn terminal_audit_outcome(sink: &crate::test_audit::CollectorSink) -> Option<String> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let terminal = sink.events().into_iter().find(|event| {
                    crate::test_audit::detail_map(event)
                        .get("phase")
                        .map(String::as_str)
                        == Some("complete")
                });
                if let Some(event) = terminal {
                    return event.outcome.and_then(|o| o.value);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("no terminal audit event")
    }

    #[cfg(feature = "R4")]
    fn audited_operation(
        source: Arc<dyn ReindexSource>,
        sink: &crate::test_audit::CollectorSink,
    ) -> Arc<ReindexOperation> {
        Arc::new(
            ReindexOperation::with_parts(
                source,
                vec![Arc::new(RecordingTarget::default())],
                Arc::new(crate::search::TenantSearchRegistries::base_only()),
            )
            .with_audit(Arc::new(sink.clone()), "Device/test"),
        )
    }

    /// A job that finished its traversal with resource errors is audited as a
    /// minor failure, not a success.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn a_completed_job_with_resource_errors_audits_as_a_minor_failure() {
        let sink = crate::test_audit::CollectorSink::new();
        let op = audited_operation(Arc::new(SkippingSource), &sink);

        let job = op
            .start(named_tenant("audit-errors"), ReindexRequest::all(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(progress.errors.len(), 1);

        assert_eq!(terminal_audit_outcome(&sink).await.as_deref(), Some("4"));
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn a_clean_completed_job_audits_as_a_success() {
        let sink = crate::test_audit::CollectorSink::new();
        let op = audited_operation(Arc::new(PagedSource::new(3)), &sink);

        let job = op
            .start(named_tenant("audit-clean"), ReindexRequest::all(), None)
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert!(!progress.has_errors());

        assert_eq!(terminal_audit_outcome(&sink).await.as_deref(), Some("0"));
    }

    #[tokio::test]
    async fn automatic_retry_covers_only_the_transiently_failed_resources() {
        let source = Arc::new(PagedSource::new(5));
        let target = Arc::new(RecordingTarget {
            transient_once: parking_lot::Mutex::new(BTreeSet::from([
                "p1".to_string(),
                "p3".to_string(),
            ])),
            permanent: BTreeSet::from(["p4".to_string()]),
            ..Default::default()
        });
        let op = recording_operation(source, target.clone());

        ReindexOnFinish::new(op.clone())
            .reindex_types(&named_tenant("retry-by-id"), vec!["Patient".to_string()])
            .await;
        await_automatic_idle(&op).await;

        // Generation 0 writes the whole type; the retry writes the two
        // resources that failed transiently — not the rejected p4, and not the
        // three that indexed.
        let written = target.written.lock().clone();
        assert_eq!(written.len(), 7, "{written:?}");
        assert_eq!(&written[..5], ["p0", "p1", "p2", "p3", "p4"]);
        let mut retried = written[5..].to_vec();
        retried.sort();
        assert_eq!(retried, ["p1", "p3"]);

        let mut jobs = op.list_jobs();
        jobs.sort_by_key(|job| std::cmp::Reverse(job.total_resources));
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].total_resources, 5);
        assert_eq!(jobs[0].errors.len(), 3);
        assert_eq!(jobs[1].total_resources, 2);
        assert!(jobs[1].errors.is_empty(), "{:?}", jobs[1].errors);
        assert!(
            jobs.iter()
                .all(|job| job.status == ReindexStatus::Completed)
        );
    }

    /// A manifest rebuilt through the ids
    /// ledger path is a first attempt, not a retry. A transient failure must
    /// be retried once, as a manifest's whole-type generation is.
    #[tokio::test]
    async fn ids_path_manifest_rebuild_retries_a_transient_failure() {
        let source = Arc::new(PagedSource::new(5));
        let target = Arc::new(RecordingTarget {
            transient_once: parking_lot::Mutex::new(BTreeSet::from(["p1".to_string()])),
            ..Default::default()
        });
        let op = recording_operation(source, target.clone());
        let ledger = Arc::new(RecordingLedger::default());
        let resources: Vec<ResourceRef> = (0..5)
            .map(|i| ResourceRef::new("Patient", format!("p{i}")))
            .collect();
        ReindexOnFinish::new(op.clone())
            .with_ledger(ledger.clone())
            .reindex_resources_with_context(
                &named_tenant("ids-path-retry"),
                resources,
                manifest_context("m-ids"),
            )
            .await;
        await_automatic_idle(&op).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let written = target.written.lock().clone();
        assert_eq!(
            written.iter().filter(|id| id.as_str() == "p1").count(),
            2,
            "p1 failed transiently on the manifest's only rebuild and was never retried: {written:?}; jobs={}; cleared={:?}",
            op.list_jobs().len(),
            ledger.cleared()
        );
    }

    /// Changes the source after the failed write has consumed its snapshot.
    /// This checks the driver boundary, not atomicity with a MongoDB command
    /// that may still be running after an uncertain write outcome.
    async fn automatic_retry_after_source_change(delete: bool) {
        struct ChangingBackend {
            current: parking_lot::Mutex<Option<StoredResource>>,
            delete: bool,
            pages: std::sync::atomic::AtomicUsize,
            fetched_ids: parking_lot::Mutex<Vec<Vec<String>>>,
            written: parking_lot::Mutex<Vec<(String, serde_json::Value)>>,
        }

        #[async_trait]
        impl ReindexSource for ChangingBackend {
            async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
                Ok(vec!["Patient".to_string()])
            }

            async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
                Ok(u64::from(self.current.lock().is_some()))
            }

            async fn fetch_resources_page(
                &self,
                _: &TenantContext,
                _: &str,
                _: Option<&str>,
                _: u32,
            ) -> StorageResult<ResourcePage> {
                self.pages.fetch_add(1, Ordering::SeqCst);
                Ok(ResourcePage {
                    resources: self.current.lock().iter().cloned().collect(),
                    next_cursor: None,
                    skipped: Vec::new(),
                })
            }

            async fn fetch_resources_by_ids(
                &self,
                _: &TenantContext,
                resource_type: &str,
                ids: &[String],
            ) -> StorageResult<Vec<StoredResource>> {
                assert_eq!(resource_type, "Patient");
                self.fetched_ids.lock().push(ids.to_vec());
                Ok(self
                    .current
                    .lock()
                    .iter()
                    .filter(|resource| ids.iter().any(|id| id == resource.id()))
                    .cloned()
                    .collect())
            }
        }

        #[async_trait]
        impl ReindexTarget for ChangingBackend {
            async fn delete_search_entries(
                &self,
                _: &TenantContext,
                _: &str,
                _: &str,
            ) -> StorageResult<u64> {
                Ok(0)
            }

            async fn write_search_entries(
                &self,
                _: &TenantContext,
                resource: &StoredResource,
            ) -> StorageResult<usize> {
                let mut written = self.written.lock();
                written.push((
                    resource.version_id().to_string(),
                    resource.content().clone(),
                ));
                if written.len() == 1 {
                    *self.current.lock() = if self.delete {
                        None
                    } else {
                        Some(resource.clone().new_version(
                            serde_json::json!({"resourceType": "Patient", "id": "p1", "active": true}),
                            crate::types::ResourceMethod::Put,
                        ))
                    };
                    return Err(crate::error::BackendError::Unavailable {
                        backend_name: "changing-source".into(),
                        message: "injected transient page write failure".into(),
                    }
                    .into());
                }
                Ok(1)
            }

            async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
                panic!("a resource retry must not clear the tenant index")
            }
        }

        let tenant = named_tenant(if delete {
            "retry-deleted"
        } else {
            "retry-updated"
        });
        let original = serde_json::json!({"resourceType": "Patient", "id": "p1", "active": false});
        let backend = Arc::new(ChangingBackend {
            current: parking_lot::Mutex::new(Some(StoredResource::new(
                "Patient",
                "p1",
                tenant.tenant_id().clone(),
                original.clone(),
                helios_fhir::FhirVersion::default(),
            ))),
            delete,
            pages: std::sync::atomic::AtomicUsize::new(0),
            fetched_ids: parking_lot::Mutex::new(Vec::new()),
            written: parking_lot::Mutex::new(Vec::new()),
        });
        let op = Arc::new(ReindexOperation::with_parts(
            backend.clone(),
            vec![backend.clone()],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ));
        ReindexOnFinish::new(op.clone())
            .reindex_types(&tenant, vec!["Patient".to_string()])
            .await;
        await_automatic_idle(&op).await;

        assert_eq!(backend.pages.load(Ordering::SeqCst), 1);
        assert_eq!(*backend.fetched_ids.lock(), vec![vec!["p1".to_string()]]);
        let written = backend.written.lock();
        assert_eq!(written[0], ("1".to_string(), original));
        if delete {
            assert_eq!(
                written.len(),
                1,
                "deleted resources must not replay a saved snapshot"
            );
        } else {
            assert_eq!(written.len(), 2);
            assert_eq!(written[1].0, "2");
            assert_eq!(written[1].1["active"], true);
        }

        let jobs = op.list_jobs();
        assert_eq!(jobs.len(), 2);
        assert!(
            jobs.iter()
                .all(|job| job.status == ReindexStatus::Completed)
        );
        let first = jobs.iter().find(|job| !job.resource_scoped).unwrap();
        assert_eq!(first.errors.len(), 1);
        assert!(first.errors[0].retryable);
        let serialized = serde_json::to_value(first).unwrap();
        assert_eq!(serialized["errors"][0]["retryable"], true);
        let parameters = first.to_parameters();
        let error = parameters["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|parameter| parameter["name"] == "error")
            .unwrap();
        assert!(
            error["part"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| { part["name"] == "retryable" && part["valueBoolean"] == true })
        );
        let retry = jobs.iter().find(|job| job.resource_scoped).unwrap();
        assert_eq!(retry.total_resources, 1);
        assert_eq!(retry.processed_resources, 1);
        assert!(retry.errors.is_empty());
        assert_eq!(retry.entries_created, u64::from(!delete));
    }

    #[tokio::test]
    async fn automatic_resource_retry_reads_the_updated_version() {
        automatic_retry_after_source_change(false).await;
    }

    #[tokio::test]
    async fn automatic_resource_retry_skips_a_resource_deleted_after_failure() {
        automatic_retry_after_source_change(true).await;
    }

    #[tokio::test]
    async fn a_failed_resource_retry_is_not_retried_again() {
        let source = Arc::new(PagedSource::new(3));
        let target = Arc::new(RecordingTarget::default());
        // p1 fails transiently on both attempts.
        target.transient_once.lock().insert("p1".to_string());
        struct TwiceFailing(Arc<RecordingTarget>);
        #[async_trait]
        impl ReindexTarget for TwiceFailing {
            async fn delete_search_entries(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                id: &str,
            ) -> StorageResult<u64> {
                self.0
                    .delete_search_entries(tenant, resource_type, id)
                    .await
            }
            async fn write_search_entries(
                &self,
                tenant: &TenantContext,
                resource: &StoredResource,
            ) -> StorageResult<usize> {
                let outcome = self.0.write_search_entries(tenant, resource).await;
                if resource.id() == "p1" {
                    self.0.transient_once.lock().insert("p1".to_string());
                }
                outcome
            }
            async fn clear_search_index(&self, tenant: &TenantContext) -> StorageResult<u64> {
                self.0.clear_search_index(tenant).await
            }
        }
        let op = Arc::new(ReindexOperation::with_parts(
            source,
            vec![Arc::new(TwiceFailing(target.clone()))],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ));

        ReindexOnFinish::new(op.clone())
            .reindex_types(
                &named_tenant("retry-exhausted"),
                vec!["Patient".to_string()],
            )
            .await;
        await_automatic_idle(&op).await;

        let written = target.written.lock().clone();
        assert_eq!(written, ["p0", "p1", "p2", "p1"]);
        assert_eq!(op.list_jobs().len(), 2);
    }

    #[test]
    fn reindex_request_for_resources_scopes_types_and_ids() {
        let request = ReindexRequest::for_resources([
            ResourceRef::new("Provenance", "b"),
            ResourceRef::new("Patient", "a"),
            ResourceRef::new("Provenance", "c"),
        ]);
        assert_eq!(
            request.resource_types,
            Some(vec!["Patient".to_string(), "Provenance".to_string()])
        );
        assert_eq!(request.resource_ids.as_ref().map(Vec::len), Some(3));
        assert_eq!(request.batch_size, default_batch_size());

        // A request serialized before the field existed still deserializes.
        let legacy: ReindexRequest = serde_json::from_value(
            serde_json::json!({"resource_types": null, "search_param_urls": null}),
        )
        .unwrap();
        assert!(legacy.resource_ids.is_none());
        assert!(ReindexRequest::default().resource_ids.is_none());
        assert!(ResourcePage::default().skipped.is_empty());
    }

    #[test]
    fn test_reindex_request() {
        let req = ReindexRequest::for_types(vec!["Patient", "Observation"])
            .with_batch_size(50)
            .clear_existing();

        assert_eq!(req.resource_types.as_ref().unwrap().len(), 2);
        assert_eq!(req.batch_size, 50);
        assert!(req.clear_existing);
    }

    #[test]
    fn test_reindex_status() {
        assert!(ReindexStatus::InProgress.is_running());
        assert!(!ReindexStatus::Completed.is_running());
        assert!(ReindexStatus::Completed.is_finished());
        assert!(ReindexStatus::Failed.is_finished());
    }

    #[test]
    fn test_reindex_progress() {
        let mut progress = ReindexProgress::new("job-123");
        progress.total_resources = 100;
        progress.processed_resources = 50;

        assert_eq!(progress.percentage(), 50.0);
        assert!(!progress.has_errors());

        progress.errors.push(ReindexProgressError {
            resource_type: "Patient".to_string(),
            resource_id: "1".to_string(),
            error: "test error".to_string(),
            retryable: true,
        });

        assert!(progress.has_errors());
        assert!(!progress.has_only_permanent_errors());

        // Errors recorded before classification existed keep their retry.
        let unclassified: ReindexProgressError = serde_json::from_value(serde_json::json!({
            "resource_type": "Patient",
            "resource_id": "1",
            "error": "test error"
        }))
        .unwrap();
        assert!(unclassified.retryable);
    }

    #[test]
    fn test_progress_to_parameters() {
        let progress = ReindexProgress::new("job-123");
        let params = progress.to_parameters();

        assert_eq!(params["resourceType"], "Parameters");
        assert!(params["parameter"].is_array());
    }

    #[test]
    fn test_progress_to_parameters_reports_timestamps_once_set() {
        let value = |params: &serde_json::Value, name: &str| {
            params["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .find(|parameter| parameter["name"] == name)
                .map(|parameter| parameter["valueDateTime"].clone())
        };
        let mut progress = ReindexProgress::new("job-123");
        let params = progress.to_parameters();
        assert_eq!(value(&params, "startedAt"), None);
        assert_eq!(value(&params, "completedAt"), None);

        progress.started_at = Some("2026-09-25T10:00:00+00:00".to_string());
        let params = progress.to_parameters();
        assert_eq!(
            value(&params, "startedAt"),
            Some(serde_json::json!("2026-09-25T10:00:00+00:00"))
        );
        assert_eq!(value(&params, "completedAt"), None);

        progress.completed_at = Some("2026-09-25T10:02:25+00:00".to_string());
        let params = progress.to_parameters();
        assert_eq!(
            value(&params, "completedAt"),
            Some(serde_json::json!("2026-09-25T10:02:25+00:00"))
        );
    }

    #[test]
    fn test_progress_to_parameters_lists_bounded_resource_errors() {
        let named = |params: &serde_json::Value, name: &str| -> Vec<serde_json::Value> {
            params["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|parameter| parameter["name"] == name)
                .cloned()
                .collect()
        };
        let mut progress = ReindexProgress::new("job-123");
        progress.status = ReindexStatus::Completed;
        progress.errors.push(ReindexProgressError {
            resource_type: "Provenance".to_string(),
            resource_id: "oversized".to_string(),
            error: "nested documents exceeded the allowed limit".to_string(),
            retryable: false,
        });
        let params = progress.to_parameters();
        assert!(named(&params, "errorMessage").is_empty());
        assert!(named(&params, "errorsOmitted").is_empty());
        let errors = named(&params, "error");
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0]["part"],
            serde_json::json!([
                {"name": "resourceType", "valueCode": "Provenance"},
                {"name": "resourceId", "valueId": "oversized"},
                {"name": "message", "valueString": "nested documents exceeded the allowed limit"},
                {"name": "retryable", "valueBoolean": false}
            ])
        );

        for n in 0..MAX_REPORTED_RESOURCE_ERRORS + 4 {
            progress.errors.push(ReindexProgressError {
                resource_type: "Patient".to_string(),
                resource_id: format!("p{n}"),
                error: "unavailable".to_string(),
                retryable: true,
            });
        }
        progress.error_message = Some("Failed to fetch resources".to_string());
        let params = progress.to_parameters();
        let total = MAX_REPORTED_RESOURCE_ERRORS + 5;
        assert_eq!(named(&params, "errorCount")[0]["valueInteger"], total);
        assert_eq!(named(&params, "error").len(), MAX_REPORTED_RESOURCE_ERRORS);
        assert_eq!(named(&params, "errorsOmitted")[0]["valueInteger"], 5);
        assert_eq!(
            named(&params, "errorMessage")[0]["valueString"],
            "Failed to fetch resources"
        );
    }

    // --- #1403 PR0: the six-line log contract -------------------------------

    const CONTRACT_MESSAGES: &[&str] = &[
        "reindex job started",
        "reindex type started",
        "reindex type finished",
        "reindex progress",
        "reindex job finished",
        "reindex page",
    ];

    const JOB_STARTED_FIELDS: &[&str] = &[
        "tenant",
        "job_id",
        "types",
        "total",
        "batch_size",
        "batch_bytes",
        "bulk_index_rebuild",
        "clear_existing",
        "resource_scoped",
        "writers",
        "setup_ms",
        "prefetch",
        "streams",
    ];
    const TYPE_STARTED_FIELDS: &[&str] = &[
        "tenant",
        "job_id",
        "resource_type",
        "type_index",
        "types",
        "type_total",
        "elapsed_ms",
        "streams",
    ];
    const TYPE_FINISHED_FIELDS: &[&str] = &[
        "tenant",
        "job_id",
        "resource_type",
        "outcome",
        "type_index",
        "type_resources",
        "type_total",
        "type_elapsed_ms",
        "type_resources_per_s",
        "elapsed_ms",
        "entries",
        "failed",
        "pages",
        "fetch_ms",
        "write_ms",
        "extract_ms",
        "delete_ms",
        "insert_ms",
        "writer_other_ms",
        "yield_ms",
        "other_ms",
        "deleted",
        "inserted",
        "insert_commands",
        "fetch_wait_ms",
        "db_wait_ms",
        "sub_batches",
        "pool_sub_batches",
        "stale_found",
        "stale_remaining",
        "metadata_skipped",
    ];
    const PROGRESS_FIELDS: &[&str] = &[
        "tenant",
        "job_id",
        "resource_type",
        "type_index",
        "type_resources",
        "type_total",
        "type_elapsed_ms",
        "type_resources_per_s",
        "processed",
        "total",
        "elapsed_ms",
        "interval_ms",
        "interval_resources",
        "interval_resources_per_s",
        "entries",
        "failed",
        "pages",
        "fetch_ms",
        "write_ms",
        "extract_ms",
        "delete_ms",
        "insert_ms",
        "writer_other_ms",
        "yield_ms",
        "other_ms",
        "deleted",
        "inserted",
        "insert_commands",
        "fetch_wait_ms",
        "db_wait_ms",
    ];
    const JOB_FINISHED_FIELDS: &[&str] = &[
        "tenant",
        "job_id",
        "outcome",
        "types_done",
        "types",
        "processed",
        "total",
        "elapsed_ms",
        "resources_per_s",
        "entries",
        "failed",
        "pages",
        "fetch_ms",
        "write_ms",
        "extract_ms",
        "delete_ms",
        "insert_ms",
        "writer_other_ms",
        "yield_ms",
        "other_ms",
        "deleted",
        "inserted",
        "insert_commands",
        "fetch_wait_ms",
        "db_wait_ms",
        "sub_batches",
        "pool_sub_batches",
        "stale_found",
        "stale_remaining",
        "metadata_skipped",
    ];
    const PAGE_FIELDS: &[&str] = &[
        "tenant",
        "job_id",
        "resource_type",
        "page",
        "resources",
        "type_elapsed_ms",
        "entries",
        "failed",
        "fetch_ms",
        "write_ms",
        "extract_ms",
        "delete_ms",
        "insert_ms",
        "deleted",
        "inserted",
        "insert_commands",
        "fetch_wait_ms",
        "db_wait_ms",
        "sub_batches",
        "pool_sub_batches",
        "stale_found",
        "stale_remaining",
        "metadata_skipped",
    ];

    /// One captured `reindex ...` event: field names in printed (macro) order,
    /// `message` excluded, plus each field's `{value:?}` text (a `%`-recorded
    /// string arrives unquoted; a bare `&str` would arrive quoted, but this
    /// module logs none).
    #[derive(Debug, Clone)]
    struct ContractEvent {
        level: tracing::Level,
        message: String,
        names: Vec<&'static str>,
        values: HashMap<&'static str, String>,
    }

    /// New code; shaped like `core/bulk_submit_worker.rs`'s `CaptureEvents` but
    /// not shared with it, because this one keeps per-field values and filters to
    /// this module's six contract messages instead of collecting flat text.
    struct CaptureContract {
        events: Arc<std::sync::Mutex<Vec<ContractEvent>>>,
    }

    /// Keeps `tracing-core`'s callsite interest cache in dynamic (`sometimes`)
    /// mode for this module's callsites for the lifetime of the test binary.
    ///
    /// `tracing-core`'s `Dispatchers::has_just_one` fast path stays `true`
    /// while at most one scoped `Dispatch` exists. When only one contract test
    /// has called `set_default`, any parallel test thread without a subscriber
    /// that hits an unregistered callsite first runs `Rebuilder::JustOne`
    /// against its own `NoSubscriber` and caches `Interest::never()` globally,
    /// dropping events on the capturing thread until a second dispatcher is
    /// registered. Holding two live `Dispatch`es (without touching the global
    /// default, which `#[tracing_test::traced_test]` tests claim for
    /// themselves) permanently clears `has_just_one` so every callsite queries
    /// registered dispatchers and caches `Interest::sometimes()` for
    /// `helios_persistence::search::reindex`.
    struct KeepReindexCallsitesEnabled;

    impl tracing::Subscriber for KeepReindexCallsitesEnabled {
        fn register_callsite(
            &self,
            meta: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            if meta.target() == "helios_persistence::search::reindex" {
                tracing::subscriber::Interest::sometimes()
            } else {
                tracing::subscriber::Interest::never()
            }
        }
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            false
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn pin_reindex_callsite_interest() {
        static PINNED: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
        PINNED.get_or_init(|| {
            [
                tracing::Dispatch::new(KeepReindexCallsitesEnabled),
                tracing::Dispatch::new(KeepReindexCallsitesEnabled),
            ]
        });
    }

    impl tracing::Subscriber for CaptureContract {
        fn register_callsite(
            &self,
            meta: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            if meta.target() == "helios_persistence::search::reindex" {
                tracing::subscriber::Interest::sometimes()
            } else {
                tracing::subscriber::Interest::never()
            }
        }
        fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
            meta.target() == "helios_persistence::search::reindex"
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if event.metadata().target() != "helios_persistence::search::reindex" {
                return;
            }
            struct Visitor {
                values: HashMap<&'static str, String>,
                message: String,
            }
            impl tracing::field::Visit for Visitor {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        self.message = format!("{value:?}");
                    } else {
                        self.values.insert(field.name(), format!("{value:?}"));
                    }
                }
            }
            let mut visitor = Visitor {
                values: HashMap::new(),
                message: String::new(),
            };
            event.record(&mut visitor);
            if !CONTRACT_MESSAGES.contains(&visitor.message.as_str()) {
                return;
            }
            let names: Vec<&'static str> = event
                .metadata()
                .fields()
                .iter()
                .map(|f| f.name())
                .filter(|n| *n != "message")
                .collect();
            self.events.lock().unwrap().push(ContractEvent {
                level: *event.metadata().level(),
                message: visitor.message,
                names,
                values: visitor.values,
            });
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn capture_contract() -> (
        tracing::subscriber::DefaultGuard,
        Arc<std::sync::Mutex<Vec<ContractEvent>>>,
    ) {
        pin_reindex_callsite_interest();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let guard = tracing::subscriber::set_default(CaptureContract {
            events: events.clone(),
        });
        // Rebuild after pinning and installing the thread-local subscriber so
        // any callsite registered before the first `capture_contract` call is
        // switched off `Interest::never()`.
        tracing::callsite::rebuild_interest_cache();
        (guard, events)
    }

    /// Every captured event's field names match the documented order for its
    /// message, and its level is DEBUG for `reindex page`, INFO for the rest. A
    /// lost subscriber (an empty capture) fails loudly rather than passing
    /// vacuously.
    fn assert_contract(events: &[ContractEvent]) {
        assert!(
            !events.is_empty(),
            "no reindex contract events were captured"
        );
        for event in events {
            let (expected_names, expected_level): (&[&str], tracing::Level) =
                match event.message.as_str() {
                    "reindex job started" => (JOB_STARTED_FIELDS, tracing::Level::INFO),
                    "reindex type started" => (TYPE_STARTED_FIELDS, tracing::Level::INFO),
                    "reindex type finished" => (TYPE_FINISHED_FIELDS, tracing::Level::INFO),
                    "reindex progress" => (PROGRESS_FIELDS, tracing::Level::INFO),
                    "reindex job finished" => (JOB_FINISHED_FIELDS, tracing::Level::INFO),
                    "reindex page" => (PAGE_FIELDS, tracing::Level::DEBUG),
                    other => panic!("unexpected contract message {other:?}"),
                };
            assert_eq!(event.names, expected_names, "{}", event.message);
            assert_eq!(event.level, expected_level, "{}", event.message);
        }
    }

    #[test]
    fn field_lists_append_fetch_wait_and_db_wait() {
        // Appended only: the writer-wait pair, then the sub-batch pair, then the
        // stale-row pair from delete verification, then the skipped metadata
        // writes (#2005).
        let appended = [
            "fetch_wait_ms",
            "db_wait_ms",
            "sub_batches",
            "pool_sub_batches",
            "stale_found",
            "stale_remaining",
            "metadata_skipped",
        ];
        assert_eq!(
            &TYPE_FINISHED_FIELDS[TYPE_FINISHED_FIELDS.len() - 7..],
            appended
        );
        assert_eq!(
            &PROGRESS_FIELDS[PROGRESS_FIELDS.len() - 2..],
            ["fetch_wait_ms", "db_wait_ms"]
        );
        assert!(
            !PROGRESS_FIELDS.contains(&"sub_batches") && !PROGRESS_FIELDS.contains(&"stale_found"),
            "L4 must not carry sub_batches, pool_sub_batches or the stale-row pair (#1403)"
        );
        assert_eq!(
            &JOB_FINISHED_FIELDS[JOB_FINISHED_FIELDS.len() - 7..],
            appended
        );
        assert_eq!(&PAGE_FIELDS[PAGE_FIELDS.len() - 7..], appended);
    }

    #[test]
    fn exit_outcome_maps_every_exit() {
        assert_eq!(exit_outcome(&Ok(())), OUTCOME_COMPLETED);
        assert_eq!(exit_outcome(&Err(RunExit::Cancelled)), OUTCOME_CANCELLED);
        assert_eq!(
            exit_outcome(&Err(RunExit::Failed("boom".to_string()))),
            OUTCOME_FAILED
        );
    }

    #[test]
    fn job_outcome_prefers_a_terminal_status_already_written() {
        let jobs: Arc<RwLock<HashMap<String, ReindexProgress>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let mut progress = ReindexProgress::new("j");
        progress.status = ReindexStatus::InProgress;
        jobs.write().insert("j".to_string(), progress);

        assert_eq!(
            job_outcome(&jobs, "j", OUTCOME_COMPLETED),
            OUTCOME_COMPLETED
        );

        jobs.write().get_mut("j").unwrap().status = ReindexStatus::Cancelled;
        assert_eq!(
            job_outcome(&jobs, "j", OUTCOME_COMPLETED),
            OUTCOME_CANCELLED
        );

        jobs.write().get_mut("j").unwrap().status = ReindexStatus::Completed;
        assert_eq!(job_outcome(&jobs, "j", OUTCOME_FAILED), OUTCOME_COMPLETED);

        jobs.write().remove("j");
        assert_eq!(job_outcome(&jobs, "j", OUTCOME_FAILED), OUTCOME_FAILED);
    }

    /// Injects fixed writer-phase durations and counts per call, without
    /// sleeping, so the driver's saturating-subtraction formulas can be checked
    /// against exact numbers instead of timing noise.
    #[derive(Default)]
    struct MeasuringTarget;

    #[async_trait]
    impl ReindexTarget for MeasuringTarget {
        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            Ok(0)
        }
        async fn write_search_entries(
            &self,
            _: &TenantContext,
            _: &StoredResource,
        ) -> StorageResult<usize> {
            Ok(1)
        }
        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            Ok(0)
        }
        async fn write_search_entries_page(
            &self,
            tenant: &TenantContext,
            resources: &[StoredResource],
        ) -> Vec<StorageResult<usize>> {
            let mut stats = ReindexPageStats::default();
            self.write_search_entries_page_timed(tenant, resources, &mut stats)
                .await
        }
        async fn write_search_entries_page_timed(
            &self,
            _: &TenantContext,
            resources: &[StoredResource],
            stats: &mut ReindexPageStats,
        ) -> Vec<StorageResult<usize>> {
            stats.extract += Duration::from_millis(3);
            stats.deleted_entries += 2;
            stats.inserted_entries += 5;
            stats.insert_commands += 1;
            resources.iter().map(|_| Ok(1)).collect()
        }
    }

    /// The regression test for S1's major review defect: L4 (`reindex progress`)
    /// must be scoped to the *open type*, not the whole job — Observation
    /// running after Patient must not carry Patient's rows into its own quartiles.
    #[tokio::test]
    async fn a_run_logs_job_type_progress_and_page_lines_with_the_documented_fields() {
        let (_guard, events) = capture_contract();
        let source = Arc::new(PagedSource::new(5));
        let op = Arc::new(
            ReindexOperation::with_parts(
                source,
                vec![Arc::new(MeasuringTarget)],
                Arc::new(crate::search::TenantSearchRegistries::base_only()),
            )
            .with_progress_interval(Duration::ZERO),
        );
        let tenant = named_tenant("driver-log-contract");
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let job_id = op
            .start(
                tenant,
                ReindexRequest::for_types(vec!["Patient".to_string(), "Observation".to_string()])
                    .with_batch_size(2),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job_id).await;
        assert_eq!(progress.status, ReindexStatus::Completed);

        let events = events.lock().unwrap().clone();
        assert_contract(&events);

        let messages: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            vec![
                "reindex job started",
                "reindex type started",
                "reindex page",
                "reindex progress",
                "reindex page",
                "reindex progress",
                "reindex page",
                "reindex progress",
                "reindex type finished",
                "reindex type started",
                "reindex page",
                "reindex progress",
                "reindex page",
                "reindex progress",
                "reindex page",
                "reindex progress",
                "reindex type finished",
                "reindex job finished",
            ]
        );

        let pages: Vec<&ContractEvent> = events
            .iter()
            .filter(|e| e.message == "reindex page")
            .collect();
        assert_eq!(pages.len(), 6);
        let first_type_pages: Vec<&str> = pages[..3]
            .iter()
            .map(|e| e.values["page"].as_str())
            .collect();
        assert_eq!(first_type_pages, vec!["1", "2", "3"]);
        let first_type_resources: Vec<&str> = pages[..3]
            .iter()
            .map(|e| e.values["resources"].as_str())
            .collect();
        assert_eq!(first_type_resources, vec!["2", "2", "1"]);

        let obs_progress: Vec<&ContractEvent> = events
            .iter()
            .filter(|e| {
                e.message == "reindex progress"
                    && e.values.get("resource_type").map(String::as_str) == Some("Observation")
            })
            .collect();
        assert_eq!(obs_progress.len(), 3);
        assert_eq!(
            obs_progress
                .iter()
                .map(|e| e.values["pages"].as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2", "3"]
        );
        assert_eq!(
            obs_progress
                .iter()
                .map(|e| e.values["type_resources"].as_str())
                .collect::<Vec<_>>(),
            vec!["2", "4", "5"]
        );
        assert_eq!(
            obs_progress
                .iter()
                .map(|e| e.values["extract_ms"].as_str())
                .collect::<Vec<_>>(),
            vec!["3", "6", "9"]
        );
        assert_eq!(
            obs_progress
                .iter()
                .map(|e| e.values["inserted"].as_str())
                .collect::<Vec<_>>(),
            vec!["5", "10", "15"]
        );
        assert_eq!(
            obs_progress
                .iter()
                .map(|e| e.values["insert_commands"].as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2", "3"]
        );
        assert_eq!(
            obs_progress
                .iter()
                .map(|e| e.values["processed"].as_str())
                .collect::<Vec<_>>(),
            vec!["7", "9", "10"]
        );
        assert_eq!(
            obs_progress
                .iter()
                .map(|e| e.values["interval_resources"].as_str())
                .collect::<Vec<_>>(),
            vec!["2", "2", "1"]
        );

        for tf in events
            .iter()
            .filter(|e| e.message == "reindex type finished")
        {
            assert_eq!(tf.values["outcome"], "completed");
            assert_eq!(tf.values["type_resources"], "5");
            assert_eq!(tf.values["type_total"], "5");
            assert_eq!(tf.values["pages"], "3");
            assert_eq!(tf.values["entries"], "5");
            assert_eq!(tf.values["failed"], "0");
            assert_eq!(tf.values["extract_ms"], "9");
            assert_eq!(tf.values["deleted"], "6");
            assert_eq!(tf.values["inserted"], "15");
            assert_eq!(tf.values["insert_commands"], "3");
            assert_eq!(
                tf.values["writer_other_ms"], "0",
                "the double injects durations without sleeping, so subtraction must saturate exactly at 0"
            );
            let yield_ms: u64 = tf.values["yield_ms"].parse().unwrap();
            assert!(
                yield_ms >= 10,
                "expected >= 10 from two 5 ms yields, got {yield_ms}"
            );
        }

        let l2: Vec<&ContractEvent> = events
            .iter()
            .filter(|e| e.message == "reindex type started")
            .collect();
        assert_eq!(l2[0].values["type_index"], "1");
        assert_eq!(l2[1].values["type_index"], "2");
        for e in &l2 {
            assert_eq!(e.values["types"], "2");
            assert_eq!(e.values["type_total"], "5");
        }

        let l1 = events
            .iter()
            .find(|e| e.message == "reindex job started")
            .unwrap();
        assert_eq!(l1.values["types"], "2");
        assert_eq!(l1.values["total"], "10");
        assert_eq!(l1.values["batch_size"], "2");
        assert_eq!(l1.values["batch_bytes"], "0");
        assert_eq!(l1.values["bulk_index_rebuild"], "false");
        assert_eq!(l1.values["clear_existing"], "false");
        assert_eq!(l1.values["resource_scoped"], "false");
        assert_eq!(l1.values["writers"], "1");
        assert_eq!(l1.values["prefetch"], "true");
        assert_eq!(l1.values["tenant"], tenant_id);
        assert_eq!(l1.values["job_id"], job_id);

        let l5 = events
            .iter()
            .find(|e| e.message == "reindex job finished")
            .unwrap();
        assert_eq!(l5.values["outcome"], "completed");
        assert_eq!(l5.values["types_done"], "2");
        assert_eq!(l5.values["types"], "2");
        assert_eq!(l5.values["processed"], "10");
        assert_eq!(l5.values["total"], "10");
        assert_eq!(l5.values["pages"], "6");
        assert_eq!(l5.values["entries"], "10");
        assert_eq!(l5.values["extract_ms"], "18");
        assert_eq!(l5.values["deleted"], "12");
        assert_eq!(l5.values["inserted"], "30");
        assert_eq!(l5.values["insert_commands"], "6");
        assert_eq!(
            l5.values["processed"].parse::<u64>().unwrap(),
            progress.processed_resources
        );

        let mut last_elapsed: Option<u64> = None;
        for e in &events {
            if let Some(v) = e.values.get("elapsed_ms") {
                let ms: u64 = v.parse().unwrap();
                if let Some(prev) = last_elapsed {
                    assert!(ms >= prev, "elapsed_ms decreased: {prev} -> {ms}");
                }
                last_elapsed = Some(ms);
            }
        }
    }

    #[tokio::test]
    async fn a_writer_that_does_not_measure_logs_zero_writer_phases() {
        let (_guard, events) = capture_contract();
        let source = Arc::new(TimedPageSource::new(3));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source, target);
        let job_id = op
            .start(
                named_tenant("undefault-writer"),
                ReindexRequest::default(),
                None,
            )
            .await
            .unwrap();
        await_finished(&op, &job_id).await;

        let events = events.lock().unwrap().clone();
        assert_contract(&events);
        let l3 = events
            .iter()
            .find(|e| e.message == "reindex type finished")
            .unwrap();
        assert_eq!(l3.values["extract_ms"], "0");
        assert_eq!(l3.values["delete_ms"], "0");
        assert_eq!(l3.values["insert_ms"], "0");
        assert_eq!(l3.values["deleted"], "0");
        assert_eq!(l3.values["inserted"], "0");
        assert_eq!(l3.values["insert_commands"], "0");
        assert!(l3.values.contains_key("write_ms"));
        assert!(
            !events.iter().any(|e| e.message == "reindex progress"),
            "the default 60 s interval must not fire for a run this short"
        );
    }

    #[tokio::test]
    async fn a_run_scoped_to_named_resources_logs_one_page_per_id_batch() {
        let (_guard, events) = capture_contract();
        let source = Arc::new(PagedSource::new(10));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source, target);
        let job_id = op
            .start(
                named_tenant("named-resources-log"),
                ReindexRequest::for_resources([
                    ResourceRef::new("Patient", "p7"),
                    ResourceRef::new("Patient", "p2"),
                    ResourceRef::new("Patient", "p2"),
                    ResourceRef::new("Patient", "deleted"),
                ])
                .with_batch_size(2),
                None,
            )
            .await
            .unwrap();
        await_finished(&op, &job_id).await;

        let events = events.lock().unwrap().clone();
        assert_contract(&events);
        let l1 = events
            .iter()
            .find(|e| e.message == "reindex job started")
            .unwrap();
        assert_eq!(l1.values["resource_scoped"], "true");
        assert_eq!(l1.values["total"], "3");
        assert_eq!(l1.values["types"], "1");
        let l2 = events
            .iter()
            .find(|e| e.message == "reindex type started")
            .unwrap();
        assert_eq!(l2.values["type_total"], "3");
        let pages: Vec<&ContractEvent> = events
            .iter()
            .filter(|e| e.message == "reindex page")
            .collect();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].values["resources"], "2");
        assert_eq!(pages[1].values["resources"], "1");
        let l3 = events
            .iter()
            .find(|e| e.message == "reindex type finished")
            .unwrap();
        assert_eq!(l3.values["type_resources"], "3");
        assert_eq!(l3.values["pages"], "2");
        assert_eq!(l3.values["entries"], "2");
        assert_eq!(l3.values["failed"], "0");
        let yield_ms: u64 = l3.values["yield_ms"].parse().unwrap();
        assert!(yield_ms >= 5);
        let l5 = events
            .iter()
            .find(|e| e.message == "reindex job finished")
            .unwrap();
        assert_eq!(l5.values["processed"], "3");
    }

    #[tokio::test]
    async fn a_failed_page_closes_its_type_and_the_job_as_failed() {
        let (_guard, events) = capture_contract();
        let source: Arc<dyn ReindexSource> = Arc::new(FailingPageSource);
        let target: Arc<dyn ReindexTarget> = Arc::new(CountingTarget::default());
        let op = Arc::new(ReindexOperation::with_parts(
            source,
            vec![target],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ));
        let job_id = op
            .start(
                named_tenant("failed-page-log"),
                ReindexRequest::default(),
                None,
            )
            .await
            .unwrap();
        await_finished(&op, &job_id).await;

        let events = events.lock().unwrap().clone();
        assert_contract(&events);
        // Filter to INFO before indexing: `FailingPageSource` fails the fetch, so
        // no `reindex page`/`reindex progress` DEBUG or extra INFO line is
        // expected here, but the filter is applied for the same reason the
        // cancelled-run test below needs it — indexing raw `events` would silently
        // break if a future change added a DEBUG line before L3/L5.
        let info: Vec<&ContractEvent> = events
            .iter()
            .filter(|e| e.level == tracing::Level::INFO)
            .collect();
        let messages: Vec<&str> = info.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            vec![
                "reindex job started",
                "reindex type started",
                "reindex type finished",
                "reindex job finished"
            ]
        );
        assert_eq!(info[1].values["type_total"], "1");
        assert_eq!(info[2].values["outcome"], "failed");
        assert_eq!(info[2].values["type_resources"], "0");
        assert_eq!(info[2].values["pages"], "0");
        assert_eq!(info[3].values["outcome"], "failed");
        assert_eq!(info[3].values["types_done"], "0");
        assert_eq!(info[3].values["processed"], "0");
        assert_eq!(info[3].values["total"], "1");
    }

    #[tokio::test]
    async fn a_cancelled_run_closes_the_open_type_as_cancelled() {
        let (_guard, events) = capture_contract();
        let (backend, mut controlled_events) = ControlledBackend::new(Vec::new(), 0);
        let source = Arc::new(PagedSource::new(9));
        let source_port: Arc<dyn ReindexSource> = source.clone();
        let writers: Vec<Arc<dyn ReindexTarget>> = vec![backend.clone()];
        let op = Arc::new(
            ReindexOperation::with_parts(
                source_port,
                writers,
                Arc::new(crate::search::TenantSearchRegistries::base_only()),
            )
            .with_progress_interval(Duration::from_secs(3600)),
        );
        let tenant = named_tenant("cancelled-run-log");
        let tenant_id = tenant.tenant_id().to_string();

        let job_id = op
            .start(
                tenant,
                ReindexRequest::for_types(vec!["Patient".to_string()]).with_batch_size(2),
                None,
            )
            .await
            .expect("start the reindex");

        assert_eq!(
            next_controlled_event(&mut controlled_events).await,
            ControlledEvent::Write {
                tenant: tenant_id,
                resource_type: "Patient".to_string()
            }
        );

        op.cancel(&job_id).await.expect("cancel the job");
        backend.write_gate.add_permits(2);
        tokio::time::timeout(Duration::from_secs(2), async {
            while op.cancel_channels.read().contains_key(&job_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the cancelled reindex task did not return");

        let events = events.lock().unwrap().clone();
        assert_contract(&events);
        // This run writes one page (`resources=2`), so the DEBUG `reindex page`
        // line (L6) is captured alongside the four INFO lines. Filter to INFO
        // before asserting order and indexing by position, or `events[2]` lands
        // on L6 (which has no `outcome` field) instead of L3, and `HashMap`
        // indexing panics.
        let info: Vec<&ContractEvent> = events
            .iter()
            .filter(|e| e.level == tracing::Level::INFO)
            .collect();
        let messages: Vec<&str> = info.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            vec![
                "reindex job started",
                "reindex type started",
                "reindex type finished",
                "reindex job finished"
            ]
        );
        assert_eq!(info[2].values["outcome"], "cancelled");
        assert_eq!(info[2].values["type_resources"], "2");
        assert_eq!(info[2].values["pages"], "1");
        assert_eq!(info[3].values["outcome"], "cancelled");
        let page_events: Vec<&ContractEvent> = events
            .iter()
            .filter(|e| e.message == "reindex page")
            .collect();
        assert_eq!(page_events.len(), 1);
        assert_eq!(page_events[0].values["page"], "1");
        assert_eq!(page_events[0].values["resources"], "2");
        assert!(!events.iter().any(|e| e.message == "reindex progress"));
    }

    // ------------------------------------------------------------------
    // Page streams: K id-range streams per type (`ReindexRequest::streams`)
    // ------------------------------------------------------------------

    /// A source of `n` resources (`p000..`) that offers equal split points
    /// and id-range views, and counts the pages each view fetched. A view
    /// whose range starts at `fail_from` fails its first fetch.
    struct SplittingSource {
        ids: Vec<String>,
        boundaries: Vec<String>,
        views: parking_lot::Mutex<Vec<ReindexIdRange>>,
        pages_by_view: Arc<parking_lot::Mutex<HashMap<String, usize>>>,
        fail_from: Option<String>,
        /// The failing view's fetch waits for a permit here before it fails,
        /// so a test can order the failure after a sibling's write.
        fail_gate: Arc<tokio::sync::Semaphore>,
    }

    impl SplittingSource {
        fn new(n: usize, boundaries: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                ids: (0..n).map(|i| format!("p{i:03}")).collect(),
                boundaries: boundaries.iter().map(|b| b.to_string()).collect(),
                views: parking_lot::Mutex::new(Vec::new()),
                pages_by_view: Arc::new(parking_lot::Mutex::new(HashMap::new())),
                fail_from: None,
                fail_gate: Arc::new(tokio::sync::Semaphore::new(
                    tokio::sync::Semaphore::MAX_PERMITS,
                )),
            })
        }

        fn pages_of(&self, view: &str) -> usize {
            self.pages_by_view.lock().get(view).copied().unwrap_or(0)
        }
    }

    /// One id range of a [`SplittingSource`].
    struct SplitView {
        key: String,
        ids: Vec<String>,
        pages_by_view: Arc<parking_lot::Mutex<HashMap<String, usize>>>,
        fail: bool,
        fail_gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    #[async_trait]
    impl ReindexSource for SplitView {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }

        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            Ok(self.ids.len() as u64)
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            if let Some(gate) = &self.fail_gate {
                gate.acquire().await.expect("fail gate").forget();
            }
            *self
                .pages_by_view
                .lock()
                .entry(self.key.clone())
                .or_default() += 1;
            if self.fail {
                // A permanent error: an `Unavailable` one is retried by
                // `retry_transient_read`, and each retry would wait on
                // `fail_gate` again, which the test releases only once.
                return Err(crate::error::BackendError::Internal {
                    backend_name: "split".into(),
                    message: format!("injected fetch failure of range {}", self.key),
                    source: None,
                }
                .into());
            }
            let start: usize = cursor.map_or(0, |c| c.parse().unwrap());
            let end = (start + limit as usize).min(self.ids.len());
            Ok(ResourcePage {
                resources: self.ids[start..end]
                    .iter()
                    .map(|id| {
                        StoredResource::new(
                            resource_type,
                            id,
                            tenant.tenant_id().clone(),
                            serde_json::json!({"resourceType": resource_type, "id": id}),
                            helios_fhir::FhirVersion::default(),
                        )
                    })
                    .collect(),
                next_cursor: (end < self.ids.len()).then(|| end.to_string()),
                skipped: Vec::new(),
            })
        }
    }

    #[async_trait]
    impl ReindexSource for SplittingSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }

        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            Ok(self.ids.len() as u64)
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            SplitView {
                key: "-".to_string(),
                ids: self.ids.clone(),
                pages_by_view: self.pages_by_view.clone(),
                fail: false,
                fail_gate: None,
            }
            .fetch_resources_page(tenant, resource_type, cursor, limit)
            .await
        }

        async fn id_range_boundaries(
            &self,
            _: &TenantContext,
            _: &str,
            streams: usize,
            _: u64,
        ) -> StorageResult<Vec<String>> {
            Ok(self
                .boundaries
                .iter()
                .take(streams.saturating_sub(1))
                .cloned()
                .collect())
        }

        fn with_id_range(
            self: Arc<Self>,
            range: ReindexIdRange,
        ) -> StorageResult<Arc<dyn ReindexSource>> {
            self.views.lock().push(range.clone());
            let key = range.start.clone().unwrap_or_else(|| "-".to_string());
            let fail = self.fail_from.is_some() && self.fail_from == range.start;
            Ok(Arc::new(SplitView {
                fail,
                fail_gate: fail.then(|| self.fail_gate.clone()),
                key,
                ids: self
                    .ids
                    .iter()
                    .filter(|id| range.contains(id))
                    .cloned()
                    .collect(),
                pages_by_view: self.pages_by_view.clone(),
            }))
        }
    }

    /// A writer that records every page it wrote and, when gated, holds each
    /// page until a permit arrives; reports its own stream cap and yield wish.
    struct StreamTarget {
        written: parking_lot::Mutex<Vec<Vec<String>>>,
        gate: Option<Semaphore>,
        in_flight: std::sync::atomic::AtomicUsize,
        max_in_flight: std::sync::atomic::AtomicUsize,
        max_streams: usize,
        wants_yield: bool,
    }

    impl StreamTarget {
        fn new(max_streams: usize, gated: bool) -> Arc<Self> {
            Arc::new(Self {
                written: parking_lot::Mutex::new(Vec::new()),
                gate: gated.then(|| Semaphore::new(0)),
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                max_in_flight: std::sync::atomic::AtomicUsize::new(0),
                max_streams,
                wants_yield: true,
            })
        }

        fn written_ids(&self) -> Vec<String> {
            self.written.lock().iter().flatten().cloned().collect()
        }
    }

    #[async_trait]
    impl ReindexTarget for StreamTarget {
        fn max_streams(&self) -> usize {
            self.max_streams
        }

        fn wants_page_yield(&self) -> bool {
            self.wants_yield
        }

        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            Ok(0)
        }

        async fn write_search_entries(
            &self,
            _: &TenantContext,
            _: &StoredResource,
        ) -> StorageResult<usize> {
            Ok(1)
        }

        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            Ok(0)
        }

        async fn write_search_entries_page(
            &self,
            _: &TenantContext,
            resources: &[StoredResource],
        ) -> Vec<StorageResult<usize>> {
            let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(active, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                let permit = gate.acquire().await.expect("gate open");
                permit.forget();
            }
            self.written
                .lock()
                .push(resources.iter().map(|r| r.id().to_string()).collect());
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            resources.iter().map(|_| Ok(1)).collect()
        }
    }

    async fn await_in_flight(target: &StreamTarget, n: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while target.in_flight.load(Ordering::SeqCst) < n {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{n} page writes never became concurrent"));
    }

    fn streams_operation(
        source: Arc<dyn ReindexSource>,
        target: Arc<StreamTarget>,
    ) -> Arc<ReindexOperation> {
        Arc::new(ReindexOperation::with_parts(
            source,
            vec![target],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ))
    }

    #[test]
    fn resolve_streams_caps_the_request_by_every_writer() {
        let caps = |caps: &[usize]| -> Vec<Arc<dyn ReindexTarget>> {
            caps.iter()
                .map(|&cap| StreamTarget::new(cap, false) as Arc<dyn ReindexTarget>)
                .collect()
        };
        let types = ReindexRequest::for_types(["Patient"]);
        assert_eq!(
            resolve_streams(&types, &caps(&[usize::MAX, 8]), false),
            auto_reindex_streams(),
            "auto is the machine's choice when no writer caps it lower"
        );
        assert_eq!(resolve_streams(&types, &caps(&[1, 8]), false), 1);
        assert_eq!(
            resolve_streams(&types.clone().with_streams(3), &caps(&[8]), false),
            3
        );
        assert_eq!(
            resolve_streams(&types.clone().with_streams(50), &caps(&[8]), false),
            8
        );
        assert_eq!(
            resolve_streams(&types.clone().with_streams(4), &[], false),
            1
        );
        assert_eq!(
            resolve_streams(
                &patient_range(Some("4"), None).with_streams(4),
                &caps(&[8]),
                false
            ),
            1,
            "a ranged request is already one range"
        );
        assert_eq!(
            resolve_streams(
                &ReindexRequest::for_resources([ResourceRef::new("Patient", "p1")]).with_streams(4),
                &caps(&[8]),
                false
            ),
            1,
            "named resources are fetched by id on one stream"
        );
        assert_eq!(
            resolve_streams(
                &ReindexRequest::for_types(["Patient"])
                    .with_streams(4)
                    .with_updated_since(Some(chrono::Utc::now())),
                &caps(&[8]),
                false
            ),
            1,
            "default parity: time-scoped runs stay single-stream when time_scoped_parallel is off"
        );
        assert_eq!(
            resolve_streams(
                &ReindexRequest::for_types(["Patient"])
                    .with_streams(4)
                    .with_updated_since(Some(chrono::Utc::now())),
                &caps(&[8]),
                true
            ),
            4,
            "opt-in time_scoped_parallel honours streams via stream_partitions"
        );
        assert!((1..=MAX_AUTO_REINDEX_STREAMS).contains(&auto_reindex_streams()));
    }

    #[test]
    fn id_ranges_from_boundaries_lay_the_ranges_end_to_end() {
        let ranges =
            id_ranges_from_boundaries(vec!["c".into(), "a".into(), "a".into(), String::new()], 4);
        assert_eq!(
            ranges,
            vec![
                ReindexIdRange {
                    start: None,
                    end: Some("a".into())
                },
                ReindexIdRange {
                    start: Some("a".into()),
                    end: Some("c".into())
                },
                ReindexIdRange {
                    start: Some("c".into()),
                    end: None
                },
            ]
        );
        assert_eq!(
            id_ranges_from_boundaries(vec!["a".into(), "c".into()], 2),
            vec![
                ReindexIdRange {
                    start: None,
                    end: Some("a".into())
                },
                ReindexIdRange {
                    start: Some("a".into()),
                    end: None
                },
            ],
            "more boundaries than streams − 1 are folded into the last range"
        );
        assert!(id_ranges_from_boundaries(vec![], 4).is_empty());
        assert!(id_ranges_from_boundaries(vec!["a".into()], 1).is_empty());
    }

    // Single-threaded: the contract capture is a thread-local subscriber.
    #[tokio::test]
    async fn a_multi_stream_run_writes_every_resource_once_across_its_ranges() {
        let (_guard, events) = capture_contract();
        let source = SplittingSource::new(10, &["p003", "p006"]);
        let target = StreamTarget::new(8, false);
        let op = streams_operation(source.clone(), target.clone());
        let job_id = op
            .start(
                named_tenant("streams-all-once"),
                ReindexRequest::for_types(["Patient"])
                    .with_batch_size(2)
                    .with_streams(3),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job_id).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(progress.processed_resources, 10);
        assert_eq!(progress.total_resources, 10);
        assert_eq!(progress.entries_created, 10);
        assert!(progress.errors.is_empty());

        let mut written = target.written_ids();
        written.sort();
        assert_eq!(written, source.ids, "every resource written exactly once");
        assert_eq!(
            source.views.lock().clone(),
            vec![
                ReindexIdRange {
                    start: None,
                    end: Some("p003".into())
                },
                ReindexIdRange {
                    start: Some("p003".into()),
                    end: Some("p006".into())
                },
                ReindexIdRange {
                    start: Some("p006".into()),
                    end: None
                },
            ]
        );
        // 3, 3 and 4 ids at a page of 2: 2 + 2 + 2 pages.
        assert_eq!(source.pages_of("-"), 2);
        assert_eq!(source.pages_of("p003"), 2);
        assert_eq!(source.pages_of("p006"), 2);

        let events = events.lock().unwrap().clone();
        assert_contract(&events);
        let l1 = events
            .iter()
            .find(|e| e.message == "reindex job started")
            .unwrap();
        assert_eq!(l1.values["streams"], "3");
        let l2 = events
            .iter()
            .find(|e| e.message == "reindex type started")
            .unwrap();
        assert_eq!(l2.values["streams"], "3");
        assert_eq!(l2.values["type_total"], "10");
        let l3 = events
            .iter()
            .find(|e| e.message == "reindex type finished")
            .unwrap();
        assert_eq!(l3.values["pages"], "6");
        assert_eq!(l3.values["type_resources"], "10");
        assert_eq!(l3.values["outcome"], "completed");
    }

    #[tokio::test]
    async fn a_writer_capped_at_one_stream_keeps_the_type_on_one_stream() {
        let (_guard, events) = capture_contract();
        let source = SplittingSource::new(6, &["p002", "p004"]);
        let target = StreamTarget::new(1, false);
        let op = streams_operation(source.clone(), target.clone());
        let job_id = op
            .start(
                named_tenant("streams-capped"),
                ReindexRequest::for_types(["Patient"])
                    .with_batch_size(2)
                    .with_streams(3),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job_id).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(progress.processed_resources, 6);
        assert!(
            source.views.lock().is_empty(),
            "no ranged view is taken for a single stream"
        );
        assert_eq!(source.pages_of("-"), 3);
        assert_eq!(target.max_in_flight.load(Ordering::SeqCst), 1);
        let events = events.lock().unwrap().clone();
        let l2 = events
            .iter()
            .find(|e| e.message == "reindex type started")
            .unwrap();
        assert_eq!(l2.values["streams"], "1");
    }

    #[tokio::test]
    async fn a_source_without_split_points_runs_one_stream() {
        let source = Arc::new(PagedSource::new(5));
        let target = StreamTarget::new(8, false);
        let op = streams_operation(source.clone(), target.clone());
        let job_id = op
            .start(
                named_tenant("streams-unsplit"),
                ReindexRequest::for_types(["Patient"])
                    .with_batch_size(2)
                    .with_streams(4),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job_id).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(progress.processed_resources, 5);
        assert_eq!(source.pages.load(Ordering::SeqCst), 3);
        assert_eq!(target.max_in_flight.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancellation_stops_every_stream_at_its_page_boundary() {
        let source = SplittingSource::new(8, &["p004"]);
        let target = StreamTarget::new(8, true);
        let op = streams_operation(source.clone(), target.clone());
        let job_id = op
            .start(
                named_tenant("streams-cancel"),
                ReindexRequest::for_types(["Patient"])
                    .with_batch_size(2)
                    .with_streams(2),
                None,
            )
            .await
            .unwrap();
        // Both streams have their first page in flight at the writer.
        await_in_flight(&target, 2).await;
        assert_eq!(source.pages_of("-"), 1);
        assert_eq!(source.pages_of("p004"), 1);

        op.cancel(&job_id).await.expect("cancel");
        assert_eq!(
            op.get_progress(&job_id).await.unwrap().status,
            ReindexStatus::Cancelled
        );
        // Let the two in-flight pages finish.
        target.gate.as_ref().unwrap().add_permits(2);
        tokio::time::timeout(Duration::from_secs(2), async {
            while op.cancel_channels.read().contains_key(&job_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the cancelled run did not return");

        assert_eq!(
            target.written_ids().len(),
            4,
            "each stream finished the page it had in flight"
        );
        assert_eq!(
            source.pages_of("-"),
            1,
            "no stream fetched after the cancellation"
        );
        assert_eq!(source.pages_of("p004"), 1);
        assert_eq!(
            op.get_progress(&job_id).await.unwrap().status,
            ReindexStatus::Cancelled
        );
    }

    // Single-threaded: the contract capture is a thread-local subscriber,
    // and the job and its streams run as spawned tasks.
    #[tokio::test]
    async fn a_failing_stream_fails_the_job_and_stops_its_siblings() {
        let (_guard, events) = capture_contract();
        let mut source = SplittingSource::new(8, &["p004"]);
        {
            let source = Arc::get_mut(&mut source).unwrap();
            source.fail_from = Some("p004".into());
            source.fail_gate = Arc::new(tokio::sync::Semaphore::new(0));
        }
        let target = StreamTarget::new(8, true);
        let op = streams_operation(source.clone(), target.clone());
        let job_id = op
            .start(
                named_tenant("streams-fail"),
                ReindexRequest::for_types(["Patient"])
                    .with_batch_size(2)
                    .with_streams(2),
                None,
            )
            .await
            .unwrap();
        // The first range's page is in flight at the writer; the second
        // range's first fetch has failed by the time it is released.
        await_in_flight(&target, 1).await;
        source.fail_gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(2), async {
            while source.pages_of("p004") < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the failing range never fetched");
        // Let the failed stream's exit reach the type's join and raise `stop`.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        target.gate.as_ref().unwrap().add_permits(1);

        let progress = await_finished(&op, &job_id).await;
        assert_eq!(progress.status, ReindexStatus::Failed);
        // `errorMessage` is served by `$reindex-status`: the storage fault's
        // own text stays in the log.
        let message = progress.error_message.as_deref().unwrap_or_default();
        assert!(
            message.contains(crate::error::INTERNAL_STORAGE_TEXT),
            "{message:?}"
        );
        assert!(
            !message.contains("injected fetch failure of range p004"),
            "{message:?}"
        );
        assert_eq!(
            source.pages_of("-"),
            1,
            "the surviving stream stopped at its next page boundary"
        );
        assert_eq!(target.written_ids().len(), 2);
        let events = events.lock().unwrap().clone();
        let l3 = events
            .iter()
            .find(|e| e.message == "reindex type finished")
            .unwrap();
        assert_eq!(l3.values["outcome"], "failed");
        let l5 = events
            .iter()
            .find(|e| e.message == "reindex job finished")
            .unwrap();
        assert_eq!(l5.values["outcome"], "failed");
    }

    #[tokio::test]
    async fn a_writer_that_needs_no_page_gap_gets_none() {
        let (_guard, events) = capture_contract();
        let source = Arc::new(PagedSource::new(6));
        let mut target = StreamTarget::new(1, false);
        Arc::get_mut(&mut target).unwrap().wants_yield = false;
        let op = streams_operation(source.clone(), target.clone());
        let job_id = op
            .start(
                named_tenant("streams-no-yield"),
                ReindexRequest::for_types(["Patient"]).with_batch_size(2),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job_id).await;
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(target.written_ids().len(), 6);
        let events = events.lock().unwrap().clone();
        let l3 = events
            .iter()
            .find(|e| e.message == "reindex type finished")
            .unwrap();
        assert_eq!(l3.values["pages"], "3");
        assert_eq!(
            l3.values["yield_ms"], "0",
            "no gap between pages for a writer that holds no lock"
        );
    }

    #[test]
    fn the_automatic_hook_carries_its_streams_into_every_generation() {
        let (backend, _events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend);
        let hook = ReindexOnFinish::new(op).with_streams(3);
        assert_eq!(hook.streams(), 3);
        let request = GenerationScope::Types {
            types: vec!["Patient".to_string()],
            since: None,
        }
        .request(hook.options);
        assert_eq!(request.streams, 3);
        assert_eq!(
            GenerationScope::Types {
                types: vec!["Patient".to_string()],
                since: None,
            }
            .request(AutomaticRunOptions::default())
            .streams,
            0,
            "the library default leaves the choice to the driver"
        );
    }

    // ---- #945 L3: time-scoped deferred rebuilds -------------------------

    fn at(minute: u32) -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(2026, 10, 10, 12, minute, 0).unwrap()
    }

    /// A `PagedSource` whose resources carry a `last_updated` (`p{i}` at
    /// minute `i`) and that can scope itself by time; it records every floor
    /// it is asked for.
    struct SinceSource {
        inner: PagedSource,
        floors: Arc<parking_lot::Mutex<Vec<DateTime<Utc>>>>,
    }

    impl SinceSource {
        fn new(n: usize) -> Self {
            Self {
                inner: PagedSource::new(n),
                floors: Arc::default(),
            }
        }
    }

    #[async_trait]
    impl ReindexSource for SinceSource {
        async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
            self.inner.list_resource_types(tenant).await
        }

        async fn count_resources(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
        ) -> StorageResult<u64> {
            self.inner.count_resources(tenant, resource_type).await
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            self.inner
                .fetch_resources_page(tenant, resource_type, cursor, limit)
                .await
        }

        fn with_updated_since(
            self: Arc<Self>,
            since: DateTime<Utc>,
        ) -> StorageResult<Arc<dyn ReindexSource>> {
            self.floors.lock().push(since);
            let ids = self
                .inner
                .ids
                .iter()
                .enumerate()
                .filter(|(minute, _)| at(*minute as u32) >= since)
                .map(|(_, id)| id.clone())
                .collect();
            Ok(Arc::new(PagedSource {
                ids,
                pages: std::sync::atomic::AtomicUsize::new(0),
                max_bytes_seen: parking_lot::Mutex::new(Vec::new()),
            }))
        }
    }

    fn since_context(manifest_id: &str, since: Option<DateTime<Utc>>) -> DeferredReindexContext {
        DeferredReindexContext {
            ingested_since: since,
            ..manifest_context(manifest_id)
        }
    }

    #[test]
    fn pending_floors_merge_to_the_earliest_and_an_unbounded_request_wins() {
        let merged = PendingSince::Empty.merge(Some(at(30))).merge(Some(at(10)));
        assert_eq!(merged.floor(), Some(at(10)));
        assert_eq!(merged.merge(Some(at(20))).floor(), Some(at(10)));
        // A request without a floor asks for the whole types: nothing narrows
        // the generation again until it has run.
        let unbounded = merged.merge(None);
        assert_eq!(unbounded, PendingSince::Unbounded);
        assert_eq!(unbounded.merge(Some(at(5))).floor(), None);
        assert_eq!(PendingSince::Empty.merge(None).floor(), None);
        assert_eq!(PendingSince::Empty.floor(), None);
    }

    #[test]
    fn merged_requests_keep_the_lowest_floor_and_named_resources_leave_it_alone() {
        let mut state = AutomaticTenantState::default();
        let patient: BTreeSet<String> = ["Patient".to_string()].into();
        state.merge_request(
            patient.clone(),
            BTreeSet::new(),
            &since_context("m-1", Some(at(20))),
        );
        // Named resources carry no floor and must not widen or narrow it.
        state.merge_request(
            BTreeSet::new(),
            [ResourceRef::new("Patient", "x")].into(),
            &since_context("m-2", None),
        );
        assert_eq!(
            merged_type_request(&state.type_requests).since.floor(),
            Some(at(20))
        );
        state.merge_request(
            patient.clone(),
            BTreeSet::new(),
            &since_context("m-3", Some(at(5))),
        );
        assert_eq!(
            merged_type_request(&state.type_requests).since.floor(),
            Some(at(5))
        );
        assert_eq!(state.owed_manifests.len(), 3);
        state.merge_request(patient, BTreeSet::new(), &since_context("m-4", None));
        assert_eq!(
            merged_type_request(&state.type_requests).since,
            PendingSince::Unbounded
        );
        assert_eq!(state.queued_resources(), 1);
    }

    /// #4342: a generation takes whole manifests up to the cap, and the markers
    /// of exactly those that have nothing else queued.
    #[test]
    fn a_resource_generation_takes_whole_manifests_and_their_markers() {
        let ids = |manifest: &str, count: usize| -> BTreeSet<ResourceRef> {
            (0..count)
                .map(|i| ResourceRef::new("Patient", format!("{manifest}-{i}")))
                .collect()
        };
        let named =
            |ids: &[&str]| -> BTreeSet<String> { ids.iter().map(|i| i.to_string()).collect() };
        let mut state = AutomaticTenantState::default();
        for (manifest, count) in [("a", 3), ("b", 3), ("c", 9), ("d", 1)] {
            let context = since_context(manifest, None);
            state.merge_request(BTreeSet::new(), ids(manifest, count), &context);
        }
        // `d` also owes a whole type.
        state.request_types(Some("d".to_string()), ["Patient".to_string()], None);

        for (manifests, resources, finishing) in [
            (&["a", "b"][..], 6, &["a", "b"][..]),
            // More than the cap on its own.
            (&["c"], 9, &["c"]),
            (&["d"], 1, &[]),
        ] {
            let taken = state.take_resource_requests(7).unwrap();
            assert_eq!(taken.manifests, named(manifests));
            assert_eq!(taken.resources.len(), resources);
            assert_eq!(state.take_finishing_manifests(), named(finishing));
        }
        assert!(state.take_resource_requests(7).is_none());
        state.type_requests.clear();
        assert_eq!(state.take_finishing_manifests(), named(&["d"]));

        // A retry goes first, alone, and holds its manifests' markers.
        let context = since_context("e", None);
        state.merge_request(BTreeSet::new(), ids("e", 1), &context);
        state.retry_resources(named(&["a"]), vec![ResourceRef::new("Patient", "a-0")]);
        state.owed_manifests.insert("a".to_string());
        assert!(!state.take_resource_requests(7).unwrap().first_attempt);
        assert_eq!(state.take_finishing_manifests(), named(&["a"]));
        assert!(state.take_resource_requests(7).unwrap().first_attempt);
    }

    #[test]
    fn time_scoped_type_generations_honour_bulk_index_rebuild_while_resource_generations_do_not() {
        let default_options = AutomaticRunOptions {
            batch_size: 100,
            bulk_index_rebuild: true,
            bulk_index_rebuild_since: false,
            batch_bytes: 1 << 20,
            ..AutomaticRunOptions::default()
        };
        let opt_in_options = AutomaticRunOptions {
            bulk_index_rebuild_since: true,
            ..default_options
        };
        let scoped = GenerationScope::Types {
            types: vec!["Patient".to_string()],
            since: Some(at(1)),
        };
        // Even with bulk_index_rebuild=true, time-scoped generations keep
        // value indexes live unless opted in.
        let default_request = scoped.request(default_options);
        assert_eq!(default_request.updated_since, Some(at(1)));
        assert!(!default_request.bulk_index_rebuild);
        assert!(default_request.validate().is_ok());

        // Opt-in: large time-scoped type generations request bulk index rebuild;
        // direct validate() still rejects the pair while an opted-in start accepts it.
        let request = scoped.request(opt_in_options);
        assert_eq!(request.updated_since, Some(at(1)));
        assert!(request.bulk_index_rebuild);
        assert!(request.validate().is_err());
        assert!(request.validate_with_bulk_index_rebuild_since(true).is_ok());

        let whole = scoped.unbounded().request(default_options);
        assert_eq!(whole.updated_since, None);
        assert!(whole.bulk_index_rebuild);
        assert!(whole.validate().is_ok());

        // Small manifests routed through named resources still never drop indexes.
        let named = GenerationScope::Resources(vec![ResourceRef::new("Patient", "p1")])
            .request(opt_in_options);
        assert!(!named.bulk_index_rebuild);
        assert!(named.validate().is_ok());
    }

    #[tokio::test]
    async fn default_operation_rejects_updated_since_with_bulk_index_rebuild() {
        let source = Arc::new(SinceSource::new(5));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source, target);
        assert!(!op.bulk_index_rebuild_since());
        let err = op
            .start(
                named_tenant("default-reject-bir-since"),
                ReindexRequest::for_types(["Patient"])
                    .with_updated_since(Some(at(1)))
                    .with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ReindexError::InvalidRequest { .. }),
            "default operation must reject updated_since + bulk_index_rebuild: {err:?}"
        );
    }

    #[tokio::test]
    async fn time_scoped_bulk_index_rebuild_requires_whole_store_coverage() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CoversStoreSource {
            inner: Arc<SinceSource>,
            covers_type: Option<bool>,
            /// The store probe's answer; `Err(())` makes the probe fail.
            covers_store: Result<Option<bool>, ()>,
        }

        #[async_trait]
        impl ReindexSource for CoversStoreSource {
            async fn list_resource_types(
                &self,
                tenant: &TenantContext,
            ) -> StorageResult<Vec<String>> {
                self.inner.list_resource_types(tenant).await
            }
            async fn count_resources(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
            ) -> StorageResult<u64> {
                self.inner.count_resources(tenant, resource_type).await
            }
            async fn fetch_resources_page(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                cursor: Option<&str>,
                limit: u32,
            ) -> StorageResult<ResourcePage> {
                self.inner
                    .fetch_resources_page(tenant, resource_type, cursor, limit)
                    .await
            }
            fn with_updated_since(
                self: Arc<Self>,
                since: DateTime<Utc>,
            ) -> StorageResult<Arc<dyn ReindexSource>> {
                let inner = self.inner.clone().with_updated_since(since)?;
                struct CoveredView {
                    inner: Arc<dyn ReindexSource>,
                    covers_type: Option<bool>,
                    covers_store: Result<Option<bool>, ()>,
                }
                #[async_trait]
                impl ReindexSource for CoveredView {
                    async fn list_resource_types(
                        &self,
                        tenant: &TenantContext,
                    ) -> StorageResult<Vec<String>> {
                        self.inner.list_resource_types(tenant).await
                    }
                    async fn count_resources(
                        &self,
                        tenant: &TenantContext,
                        resource_type: &str,
                    ) -> StorageResult<u64> {
                        self.inner.count_resources(tenant, resource_type).await
                    }
                    async fn fetch_resources_page(
                        &self,
                        tenant: &TenantContext,
                        resource_type: &str,
                        cursor: Option<&str>,
                        limit: u32,
                    ) -> StorageResult<ResourcePage> {
                        self.inner
                            .fetch_resources_page(tenant, resource_type, cursor, limit)
                            .await
                    }
                    async fn covers_all_since(
                        &self,
                        _tenant: &TenantContext,
                        _resource_type: &str,
                        _since: DateTime<Utc>,
                    ) -> StorageResult<Option<bool>> {
                        Ok(self.covers_type)
                    }
                    async fn covers_all_store_since(
                        &self,
                        _tenant: &TenantContext,
                        _resource_types: &[String],
                        _since: DateTime<Utc>,
                    ) -> StorageResult<Option<bool>> {
                        self.covers_store.map_err(|()| {
                            crate::error::StorageError::Backend(
                                crate::error::BackendError::Internal {
                                    backend_name: "test".to_string(),
                                    message: "store coverage probe failed".to_string(),
                                    source: None,
                                },
                            )
                        })
                    }
                }
                Ok(Arc::new(CoveredView {
                    inner,
                    covers_type: self.covers_type,
                    covers_store: self.covers_store,
                }))
            }
        }

        struct BulkRebuildSpy {
            inner: RecordingTarget,
            begun_bulk: Arc<AtomicUsize>,
            ended_bulk: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ReindexTarget for BulkRebuildSpy {
            async fn delete_search_entries(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                resource_id: &str,
            ) -> StorageResult<u64> {
                self.inner
                    .delete_search_entries(tenant, resource_type, resource_id)
                    .await
            }
            async fn write_search_entries(
                &self,
                tenant: &TenantContext,
                resource: &StoredResource,
            ) -> StorageResult<usize> {
                self.inner.write_search_entries(tenant, resource).await
            }
            async fn clear_search_index(&self, tenant: &TenantContext) -> StorageResult<u64> {
                self.inner.clear_search_index(tenant).await
            }
            async fn begin_bulk_index_rebuild(&self) -> StorageResult<()> {
                self.begun_bulk.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn end_bulk_index_rebuild(&self) -> StorageResult<()> {
                self.ended_bulk.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        // 1. Whole-store coverage (`Some(true)`): enters and leaves bulk index rebuild.
        let begun_whole = Arc::new(AtomicUsize::new(0));
        let ended_whole = Arc::new(AtomicUsize::new(0));
        let op_whole = ReindexOperation::with_parts(
            Arc::new(CoversStoreSource {
                inner: Arc::new(SinceSource::new(5)),
                covers_type: Some(true),
                covers_store: Ok(Some(true)),
            }),
            vec![Arc::new(BulkRebuildSpy {
                inner: RecordingTarget::default(),
                begun_bulk: begun_whole.clone(),
                ended_bulk: ended_whole.clone(),
            })],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        )
        .with_bulk_index_rebuild_since(true);
        let job_whole = op_whole
            .start(
                named_tenant("bir-since-whole"),
                ReindexRequest::for_types(["Patient"])
                    .with_updated_since(Some(at(0)))
                    .with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        let done_whole = await_finished(&op_whole, &job_whole).await;
        assert_eq!(
            done_whole.status,
            ReindexStatus::Completed,
            "{done_whole:?}"
        );
        assert_eq!(begun_whole.load(Ordering::SeqCst), 1);
        assert_eq!(ended_whole.load(Ordering::SeqCst), 1);

        // 2. Type-only coverage (`covers_type = Some(true)` but `covers_store = Some(false)`),
        //    partial window, unknown store coverage (`None`) and a store probe that
        //    fails: never drops global value indexes even with
        //    bulk_index_rebuild_since=true, and the run still completes.
        for (label, covers_type, covers_store) in [
            ("type-only-not-store", Some(true), Ok(Some(false))),
            ("partial", Some(false), Ok(Some(false))),
            ("unknown", Some(true), Ok(None)),
            ("probe-error", Some(true), Err(())),
        ] {
            let begun = Arc::new(AtomicUsize::new(0));
            let ended = Arc::new(AtomicUsize::new(0));
            let op = ReindexOperation::with_parts(
                Arc::new(CoversStoreSource {
                    inner: Arc::new(SinceSource::new(5)),
                    covers_type,
                    covers_store,
                }),
                vec![Arc::new(BulkRebuildSpy {
                    inner: RecordingTarget::default(),
                    begun_bulk: begun.clone(),
                    ended_bulk: ended.clone(),
                })],
                Arc::new(crate::search::TenantSearchRegistries::base_only()),
            )
            .with_bulk_index_rebuild_since(true);
            let job = op
                .start(
                    named_tenant(&format!("bir-since-{label}")),
                    ReindexRequest::for_types(["Patient"])
                        .with_updated_since(Some(at(3)))
                        .with_bulk_index_rebuild(true),
                    None,
                )
                .await
                .unwrap();
            let done = await_finished(&op, &job).await;
            assert_eq!(done.status, ReindexStatus::Completed, "{label}: {done:?}");
            assert_eq!(
                begun.load(Ordering::SeqCst),
                0,
                "{label}: non-whole-store time window must not drop global value indexes"
            );
            assert_eq!(ended.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn validate_rejects_a_floor_combined_with_another_scope() {
        let scoped = ReindexRequest::for_types(["Patient"]).with_updated_since(Some(at(1)));
        assert!(scoped.validate().is_ok());
        for (request, needle) in [
            (scoped.clone().clear_existing(), "clearExisting"),
            (scoped.clone().clear_only(), "clearOnly"),
            (
                scoped.clone().with_bulk_index_rebuild(true),
                "bulk index rebuild",
            ),
            (
                ReindexRequest {
                    id_start: Some("p1".to_string()),
                    ..scoped.clone()
                },
                "idStart/idEnd",
            ),
            (
                ReindexRequest::for_resources([ResourceRef::new("Patient", "p1")])
                    .with_updated_since(Some(at(1))),
                "named resources",
            ),
        ] {
            let message = request.validate().unwrap_err().to_string();
            assert!(message.contains(needle), "{needle}: {message}");
        }
    }

    #[tokio::test]
    async fn a_time_scoped_run_counts_and_writes_only_its_window() {
        let source = Arc::new(SinceSource::new(10));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source.clone(), target.clone());
        let job = op
            .start(
                named_tenant("since-run"),
                ReindexRequest::for_types(["Patient"])
                    .with_updated_since(Some(at(7)))
                    .with_batch_size(2),
                None,
            )
            .await
            .unwrap();
        let progress = await_finished(&op, &job).await;
        assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
        assert_eq!(progress.total_resources, 3);
        assert_eq!(progress.processed_resources, 3);
        assert_eq!(progress.updated_since, Some(at(7).to_rfc3339()));
        assert_eq!(*target.written.lock(), ["p7", "p8", "p9"]);
        assert_eq!(*source.floors.lock(), [at(7)]);
        // The window is not the type: resources older than the floor were not
        // rebuilt, so the run must not report whole-type coverage.
        assert!(
            target.completed.lock().is_empty(),
            "a time-scoped run reported coverage: {:?}",
            target.completed.lock()
        );
    }

    #[tokio::test]
    async fn a_floor_on_a_source_without_a_time_index_is_refused_not_widened() {
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(Arc::new(PagedSource::new(3)), target.clone());
        let started = op
            .start(
                named_tenant("since-unsupported"),
                ReindexRequest::for_types(["Patient"]).with_updated_since(Some(at(1))),
                None,
            )
            .await;
        assert!(
            matches!(started, Err(ReindexError::Unsupported { .. })),
            "{started:?}"
        );
        assert!(op.list_jobs().is_empty());
        assert!(target.written.lock().is_empty());
    }

    #[tokio::test]
    async fn the_hook_rebuilds_a_manifest_since_its_floor() {
        let source = Arc::new(SinceSource::new(10));
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(source.clone(), target.clone());
        let hook = ReindexOnFinish::new(op.clone());
        hook.reindex_types_with_context(
            &named_tenant("hook-since"),
            vec!["Patient".to_string()],
            since_context("m-1", Some(at(8))),
        )
        .await;
        await_automatic_idle(&op).await;
        await_jobs_finished(&op).await;
        assert_eq!(*source.floors.lock(), [at(8)]);
        assert_eq!(*target.written.lock(), ["p8", "p9"]);

        // Without a floor the hook walks the type whole, as it always did.
        hook.reindex_types_with_context(
            &named_tenant("hook-since"),
            vec!["Patient".to_string()],
            since_context("m-2", None),
        )
        .await;
        await_automatic_idle(&op).await;
        await_jobs_finished(&op).await;
        assert_eq!(source.floors.lock().len(), 1);
        assert_eq!(target.written.lock().len(), 2 + 10);
    }

    #[tokio::test]
    async fn the_hook_falls_back_to_whole_types_on_a_source_without_a_time_index() {
        let target = Arc::new(RecordingTarget::default());
        let op = recording_operation(Arc::new(PagedSource::new(4)), target.clone());
        let ledger = Arc::new(RecordingLedger::default());
        let hook = ReindexOnFinish::new(op.clone()).with_ledger(ledger.clone());
        hook.reindex_types_with_context(
            &named_tenant("hook-fallback"),
            vec!["Patient".to_string()],
            since_context("m-1", Some(at(2))),
        )
        .await;
        await_automatic_idle(&op).await;
        assert_eq!(ledger.await_cleared(1).await, vec!["m-1"]);
        await_jobs_finished(&op).await;
        assert_eq!(*target.written.lock(), ["p0", "p1", "p2", "p3"]);
    }

    /// A time-scoped generation leaves queued resources for a resource
    /// generation of their own, so it must not clear the markers of the
    /// manifests that queued them: a restart between the two would forget
    /// that their resources still owe a rebuild. Its own manifest is done.
    #[tokio::test]
    async fn markers_stay_while_resources_are_queued_behind_a_time_scoped_generation() {
        let (backend, mut events) = ControlledBackend::new(Vec::new(), 0);
        let op = controlled_operation(backend.clone());
        let ledger = Arc::new(RecordingLedger::default());
        let hook = ReindexOnFinish::new(op.clone()).with_ledger(ledger.clone());
        let tenant = named_tenant("ledger-since");

        hook.reindex_types_with_context(
            &tenant,
            vec!["Patient".to_string()],
            manifest_context("m-1"),
        )
        .await;
        await_controlled_write(&mut events, "ledger-since", "Patient").await;
        // Generation 0 is running: a manifest's named resources and another
        // manifest's time-scoped types queue behind it.
        hook.reindex_resources_with_context(
            &tenant,
            vec![ResourceRef::new("Patient", "controlled-1")],
            manifest_context("m-2"),
        )
        .await;
        hook.reindex_types_with_context(
            &tenant,
            vec!["Observation".to_string()],
            since_context("m-3", Some(at(1))),
        )
        .await;

        backend.write_gate.add_permits(1);
        assert_eq!(ledger.await_cleared(1).await, vec!["m-1"]);
        // Generation 1: Observation since the floor (widened: the controlled
        // source has no time index). The Patient resource stays queued.
        await_controlled_write(&mut events, "ledger-since", "Observation").await;
        backend.write_gate.add_permits(1);
        // Generation 2 fetches the queued resource by id; generation 1 has
        // finished and cleared what it owned by now.
        await_controlled_retry_write(&mut events, "ledger-since", "Patient").await;
        assert_eq!(ledger.cleared(), vec!["m-1", "m-3"]);
        backend.write_gate.add_permits(1);
        await_automatic_idle(&op).await;
        assert_eq!(ledger.await_cleared(3).await, vec!["m-1", "m-2", "m-3"]);
    }

    /// A whole-type generation takes over the queued resources of its types, so
    /// when it and its retry fail, the manifest that named them still owes them,
    /// even if its other resources are rebuilt later.
    #[tokio::test]
    async fn a_failed_type_generation_keeps_the_markers_of_the_resources_it_took() {
        let (backend, mut events) = ControlledBackend::new(
            vec![
                CountBehavior::Clean,
                CountBehavior::Fail,
                CountBehavior::Fail,
            ],
            0,
        );
        let op = controlled_operation(backend.clone());
        let ledger = Arc::new(RecordingLedger::default());
        let hook = ReindexOnFinish::new(op.clone()).with_ledger(ledger.clone());
        let tenant = named_tenant("ledger-taken");

        hook.reindex_types_with_context(
            &tenant,
            vec!["Condition".to_string()],
            manifest_context("m-1"),
        )
        .await;
        await_controlled_write(&mut events, "ledger-taken", "Condition").await;
        hook.reindex_resources_with_context(
            &tenant,
            vec![
                ResourceRef::new("Patient", "controlled-1"),
                ResourceRef::new("Observation", "controlled-1"),
            ],
            manifest_context("m-2"),
        )
        .await;
        hook.reindex_types_with_context(
            &tenant,
            vec!["Patient".to_string()],
            manifest_context("m-3"),
        )
        .await;

        // The Patient generation and its retry fail; Observation is written.
        backend.write_gate.add_permits(2);
        await_automatic_idle(&op).await;
        assert_eq!(op.list_jobs().len(), 4);
        assert_eq!(ledger.await_cleared(1).await, vec!["m-1"]);
    }

    /// A source that records how often it is asked to count a type and how
    /// often to estimate it — itself and every time-scoped view it hands
    /// out, since a run with a floor reads through the view. It can also
    /// fail every page fetch after a number of them.
    struct CountingSource {
        inner: Arc<dyn ReindexSource>,
        count_calls: Arc<std::sync::atomic::AtomicUsize>,
        estimate_calls: Arc<std::sync::atomic::AtomicUsize>,
        /// What it answers an estimate with: `None` is a source that has no
        /// cheap estimate.
        estimate: Option<u64>,
        /// When `true`, `estimate_resources` returns an error (e.g. a
        /// statement timeout on the planner probe).
        fail_estimate: bool,
        /// How many more listings of the types and counts fail, transiently.
        failing_lists: Arc<std::sync::atomic::AtomicUsize>,
        failing_counts: Arc<std::sync::atomic::AtomicUsize>,
        /// How many page fetches succeed before every later one fails.
        fail_after_pages: Option<usize>,
        pages_served: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl CountingSource {
        /// Over a [`SinceSource`] of ten patients, `p0`..`p9`, answering every
        /// estimate with `estimate`.
        fn with_estimate(estimate: Option<u64>) -> Arc<Self> {
            Self::build(estimate, false, None)
        }

        /// The same source, returning an error from every `estimate_resources`
        /// call.
        fn failing_estimate() -> Arc<Self> {
            Self::build(None, true, None)
        }

        /// The same source, serving `pages` pages and failing the fetch of
        /// every later one, with an optional source estimate.
        fn failing_after_pages_with_estimate(pages: usize, estimate: Option<u64>) -> Arc<Self> {
            Self::build(estimate, false, Some(pages))
        }

        fn build(
            estimate: Option<u64>,
            fail_estimate: bool,
            fail_after_pages: Option<usize>,
        ) -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::new(SinceSource::new(10)),
                count_calls: Arc::default(),
                estimate_calls: Arc::default(),
                estimate,
                fail_estimate,
                failing_lists: Arc::default(),
                failing_counts: Arc::default(),
                fail_after_pages,
                pages_served: Arc::default(),
            })
        }

        // `fetch_update`'s replacement, `try_update`, is newer than our MSRV.
        #[allow(deprecated)]
        fn fail_transiently(left: &std::sync::atomic::AtomicUsize) -> StorageResult<()> {
            left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .map_or(Ok(()), |_| {
                Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::Unavailable {
                        backend_name: "test".to_string(),
                        message: "no primary".to_string(),
                    },
                ))
            })
        }

        fn count_calls(&self) -> usize {
            self.count_calls.load(Ordering::SeqCst)
        }

        fn estimate_calls(&self) -> usize {
            self.estimate_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ReindexSource for CountingSource {
        async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
            Self::fail_transiently(&self.failing_lists)?;
            self.inner.list_resource_types(tenant).await
        }

        async fn count_resources(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
        ) -> StorageResult<u64> {
            self.count_calls.fetch_add(1, Ordering::SeqCst);
            Self::fail_transiently(&self.failing_counts)?;
            self.inner.count_resources(tenant, resource_type).await
        }

        async fn estimate_resources(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
        ) -> StorageResult<Option<u64>> {
            self.estimate_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_estimate {
                return Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "test".to_string(),
                        message: "injected estimate timeout".to_string(),
                        source: None,
                    },
                ));
            }
            Ok(self.estimate)
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            let page_no = self.pages_served.fetch_add(1, Ordering::SeqCst);
            if self
                .fail_after_pages
                .is_some_and(|fail_at| page_no >= fail_at)
            {
                return Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "test".to_string(),
                        message: "injected page fetch failure".to_string(),
                        source: None,
                    },
                ));
            }
            self.inner
                .fetch_resources_page(tenant, resource_type, cursor, limit)
                .await
        }

        fn with_updated_since(
            self: Arc<Self>,
            since: DateTime<Utc>,
        ) -> StorageResult<Arc<dyn ReindexSource>> {
            Ok(Arc::new(Self {
                inner: self.inner.clone().with_updated_since(since)?,
                count_calls: self.count_calls.clone(),
                estimate_calls: self.estimate_calls.clone(),
                estimate: self.estimate,
                fail_estimate: self.fail_estimate,
                failing_lists: self.failing_lists.clone(),
                failing_counts: self.failing_counts.clone(),
                fail_after_pages: self.fail_after_pages,
                pages_served: self.pages_served.clone(),
            }))
        }
    }

    /// A [`RecordingTarget`] that holds the write of one page (`pause_on_page`,
    /// 0-based) until it is released, so a test can read the job's progress
    /// while the run is in flight: it awaits `paused`, looks, and notifies
    /// `release`.
    struct GatedRecordingTarget {
        inner: RecordingTarget,
        pause_on_page: usize,
        pages_seen: std::sync::atomic::AtomicUsize,
        paused: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl GatedRecordingTarget {
        fn new(pause_on_page: usize) -> Arc<Self> {
            Arc::new(Self {
                inner: RecordingTarget::default(),
                pause_on_page,
                pages_seen: std::sync::atomic::AtomicUsize::new(0),
                paused: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            })
        }
    }

    #[async_trait]
    impl ReindexTarget for GatedRecordingTarget {
        async fn delete_search_entries(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            resource_id: &str,
        ) -> StorageResult<u64> {
            self.inner
                .delete_search_entries(tenant, resource_type, resource_id)
                .await
        }

        async fn clear_search_index(&self, tenant: &TenantContext) -> StorageResult<u64> {
            self.inner.clear_search_index(tenant).await
        }

        async fn clear_search_index_for_types(
            &self,
            tenant: &TenantContext,
            resource_types: Option<&[String]>,
        ) -> StorageResult<u64> {
            self.inner
                .clear_search_index_for_types(tenant, resource_types)
                .await
        }

        async fn write_search_entries(
            &self,
            tenant: &TenantContext,
            resource: &StoredResource,
        ) -> StorageResult<usize> {
            self.inner.write_search_entries(tenant, resource).await
        }

        async fn write_search_entries_page(
            &self,
            tenant: &TenantContext,
            resources: &[StoredResource],
        ) -> Vec<StorageResult<usize>> {
            let page_no = self.pages_seen.fetch_add(1, Ordering::SeqCst);
            if page_no == self.pause_on_page {
                self.paused.notify_one();
                self.release.notified().await;
            }
            self.inner
                .write_search_entries_page(tenant, resources)
                .await
        }
    }

    /// A run over the patients stored from minute `from` on, two to a page.
    fn window_request(from: u32) -> ReindexRequest {
        ReindexRequest::for_types(["Patient"])
            .with_updated_since(Some(at(from)))
            .with_batch_size(2)
    }

    #[test]
    fn percentage_is_unclamped_matching_base() {
        // `ReindexProgress::percentage()` is the plain ratio, with no clamp.
        // A run sized by an estimate keeps it at or below 100 by raising its
        // own `total_resources`.
        let mut progress = ReindexProgress::new("unclamped-test");
        progress.total_resources = 1_000;
        progress.processed_resources = 1_200;
        assert_eq!(progress.percentage(), 120.0);
        let params = progress.to_parameters();
        let pct = params["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "percentage")
            .and_then(|p| p["valueDecimal"].as_f64())
            .unwrap();
        assert_eq!(pct, 120.0);
    }

    #[tokio::test]
    async fn an_underestimated_run_lifts_total_as_processed_passes_estimate_and_reconciles() {
        // The window holds five resources and the source estimates two. Held on
        // its third page, the run has processed four rows and lifted total to
        // four so percentage stays <= 100 and dashboard sums never see
        // processed > total.
        let source = CountingSource::with_estimate(Some(2));
        let target = GatedRecordingTarget::new(2);
        let op = estimated_operation(source.clone(), target.clone());
        let job = op
            .start(named_tenant("est-under"), window_request(5), None)
            .await
            .unwrap();
        target.paused.notified().await;
        let mid = op.get_progress(&job).await.unwrap();
        assert_eq!(mid.status, ReindexStatus::InProgress);
        assert_eq!(mid.processed_resources, 4);
        assert_eq!(
            mid.total_resources, 4,
            "opt-in estimated run must lift total when processed passes estimate"
        );
        assert_eq!(mid.percentage(), 100.0);
        target.release.notify_one();

        let done = await_finished(&op, &job).await;
        assert_eq!(done.status, ReindexStatus::Completed, "{done:?}");
        assert_eq!(done.processed_resources, 5);
        assert_eq!(
            done.total_resources, 5,
            "completed total must reconcile to actual processed resources"
        );
        assert_eq!(done.percentage(), 100.0);
        assert_eq!(source.count_calls(), 0);
        assert_eq!(source.estimate_calls(), 1);
    }

    #[tokio::test]
    async fn an_overestimated_run_reports_estimate_and_reconciles_at_completion() {
        // The window holds three resources and the source estimates twenty.
        // Held on its second page, the run has processed two rows.
        let source = CountingSource::with_estimate(Some(20));
        let target = GatedRecordingTarget::new(1);
        let op = estimated_operation(source.clone(), target.clone());
        let job = op
            .start(named_tenant("est-over"), window_request(7), None)
            .await
            .unwrap();
        target.paused.notified().await;
        let mid = op.get_progress(&job).await.unwrap();
        assert_eq!(mid.status, ReindexStatus::InProgress);
        assert_eq!(mid.total_resources, 20, "mid-run must report the estimate");
        assert_eq!(mid.processed_resources, 2);
        assert!((mid.percentage() - 10.0).abs() < 1e-6);
        target.release.notify_one();

        let done = await_finished(&op, &job).await;
        assert_eq!(done.status, ReindexStatus::Completed, "{done:?}");
        assert_eq!(done.processed_resources, 3);
        assert_eq!(
            done.total_resources, 3,
            "completed total must reconcile down to actual processed resources"
        );
        assert_eq!(done.percentage(), 100.0);
        assert_eq!(source.count_calls(), 0);
        assert_eq!(source.estimate_calls(), 1);
    }

    #[tokio::test]
    async fn a_time_scoped_run_falls_back_to_count_when_source_has_no_estimator() {
        let source = CountingSource::with_estimate(None);
        let op = estimated_operation(source.clone(), Arc::new(RecordingTarget::default()));
        let job = op
            .start(named_tenant("src-no-est"), window_request(7), None)
            .await
            .unwrap();
        let done = await_finished(&op, &job).await;
        assert_eq!(done.status, ReindexStatus::Completed, "{done:?}");
        assert_eq!(done.total_resources, 3);
        assert_eq!(done.processed_resources, 3);
        assert_eq!(source.estimate_calls(), 1);
        assert_eq!(source.count_calls(), 1);
    }

    /// A store without a primary for a moment must not end the run before its
    /// first page (#4342).
    #[tokio::test]
    async fn a_run_survives_transient_errors_before_its_first_page() {
        let source = CountingSource::with_estimate(None);
        source.failing_lists.store(1, Ordering::SeqCst);
        source.failing_counts.store(usize::MAX, Ordering::SeqCst);
        let op = estimated_operation(source.clone(), Arc::new(RecordingTarget::default()));
        let job = op
            .start(named_tenant("no-primary"), ReindexRequest::all(), None)
            .await
            .unwrap();
        let done = await_finished(&op, &job).await;
        assert_eq!(done.status, ReindexStatus::Completed, "{done:?}");
        assert_eq!((done.processed_resources, done.total_resources), (10, 10));
    }

    #[tokio::test]
    async fn a_time_scoped_run_survives_an_erroring_estimator() {
        let source = CountingSource::failing_estimate();
        let op = estimated_operation(source.clone(), Arc::new(RecordingTarget::default()));
        let job = op
            .start(named_tenant("src-err-est"), window_request(7), None)
            .await
            .unwrap();
        let done = await_finished(&op, &job).await;
        assert_eq!(done.status, ReindexStatus::Completed, "{done:?}");
        assert_eq!(done.processed_resources, 3);
        assert_eq!(
            done.total_resources, 3,
            "an estimator error must not fail the run and must reconcile total on completion"
        );
        assert_eq!(source.estimate_calls(), 1);
        assert_eq!(source.count_calls(), 0);
    }

    #[tokio::test]
    async fn a_cancelled_estimated_run_keeps_its_total_at_least_what_it_processed() {
        // Cancelled on its third page, with four resources processed against a
        // source estimate of one.
        let source = CountingSource::with_estimate(Some(1));
        let target = GatedRecordingTarget::new(2);
        let op = estimated_operation(source.clone(), target.clone());
        let (job, exit) = op
            .start_tracked(named_tenant("est-cancel"), window_request(5), None)
            .await
            .unwrap();
        target.paused.notified().await;
        op.cancel(&job).await.unwrap();
        target.release.notify_one();
        let _ = exit.await;
        let cancelled = op.get_progress(&job).await.unwrap();
        assert_eq!(cancelled.status, ReindexStatus::Cancelled);
        assert!(cancelled.processed_resources >= 4);
        assert!(
            cancelled.total_resources >= cancelled.processed_resources,
            "cancelled estimated job must not report total < processed: {cancelled:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_estimated_run_keeps_its_total_at_least_what_it_processed() {
        // Failed fetching its second page, with two resources processed against
        // a source estimate of one.
        let source = CountingSource::failing_after_pages_with_estimate(1, Some(1));
        let op = estimated_operation(source, Arc::new(RecordingTarget::default()));
        let (job, _exit) = op
            .start_tracked(named_tenant("est-fail"), window_request(5), None)
            .await
            .unwrap();
        let failed = await_finished(&op, &job).await;
        assert_eq!(failed.status, ReindexStatus::Failed);
        assert_eq!(failed.processed_resources, 2);
        assert_eq!(
            failed.total_resources, 2,
            "failed estimated job must not report total < processed: {failed:?}"
        );
    }

    #[tokio::test]
    async fn default_run_never_lifts_total_on_cancel_fail_or_late_write() {
        // With `estimate_total == false`, a run whose `count_resources`
        // returned less than it then processes (e.g. concurrent inserts after
        // the upfront count) leaves `total_resources` alone on cancel, on
        // failure and on late page writes.
        struct UnderCountSource {
            inner: SinceSource,
            fail_after_pages: Option<usize>,
            pages_served: std::sync::atomic::AtomicUsize,
        }

        #[async_trait]
        impl ReindexSource for UnderCountSource {
            async fn list_resource_types(
                &self,
                tenant: &TenantContext,
            ) -> StorageResult<Vec<String>> {
                self.inner.list_resource_types(tenant).await
            }

            async fn count_resources(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
            ) -> StorageResult<u64> {
                Ok(1)
            }

            async fn fetch_resources_page(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                cursor: Option<&str>,
                limit: u32,
            ) -> StorageResult<ResourcePage> {
                let page_no = self.pages_served.fetch_add(1, Ordering::SeqCst);
                if self.fail_after_pages.is_some_and(|n| page_no >= n) {
                    return Err(crate::error::StorageError::Backend(
                        crate::error::BackendError::Internal {
                            backend_name: "test".to_string(),
                            message: "injected page failure".to_string(),
                            source: None,
                        },
                    ));
                }
                self.inner
                    .fetch_resources_page(tenant, resource_type, cursor, limit)
                    .await
            }
        }

        // Failure path: total stays 1 even after processing 2 rows.
        let fail_source = Arc::new(UnderCountSource {
            inner: SinceSource::new(5),
            fail_after_pages: Some(1),
            pages_served: std::sync::atomic::AtomicUsize::new(0),
        });
        let op = recording_operation(fail_source, Arc::new(RecordingTarget::default()));
        let req = ReindexRequest::for_types(["Patient"]).with_batch_size(2);
        let job = op
            .start(named_tenant("default-no-lift-fail"), req.clone(), None)
            .await
            .unwrap();
        let failed = await_finished(&op, &job).await;
        assert_eq!(failed.status, ReindexStatus::Failed);
        assert_eq!(failed.processed_resources, 2);
        assert_eq!(
            failed.total_resources, 1,
            "default failed run must not lift total_resources"
        );

        // Cancel + late in-flight write path: total stays 1.
        let cancel_source = Arc::new(UnderCountSource {
            inner: SinceSource::new(5),
            fail_after_pages: None,
            pages_served: std::sync::atomic::AtomicUsize::new(0),
        });
        let target = GatedRecordingTarget::new(1);
        let op = recording_operation(cancel_source, target.clone());
        let (job, exit) = op
            .start_tracked(named_tenant("default-no-lift-cancel"), req, None)
            .await
            .unwrap();
        target.paused.notified().await;
        op.cancel(&job).await.unwrap();
        target.release.notify_one();
        let _ = exit.await;
        let cancelled = op.get_progress(&job).await.unwrap();
        assert_eq!(cancelled.status, ReindexStatus::Cancelled);
        assert!(cancelled.processed_resources >= 2);
        assert_eq!(
            cancelled.total_resources, 1,
            "default cancelled run must not lift total_resources"
        );
    }

    #[tokio::test]
    async fn the_hook_sizes_a_time_scoped_rebuild_with_source_estimate_when_opted_in() {
        let source = CountingSource::with_estimate(Some(10));
        let target = GatedRecordingTarget::new(0);
        let op = estimated_operation(source.clone(), target.clone());
        let hook = ReindexOnFinish::new(op.clone());
        hook.reindex_types_with_context(
            &named_tenant("hook-est"),
            vec!["Patient".to_string()],
            since_context("m-est", Some(at(7))),
        )
        .await;
        target.paused.notified().await;
        let mid_jobs = op.list_jobs();
        assert_eq!(mid_jobs.len(), 1);
        assert_eq!(
            mid_jobs[0].total_resources, 10,
            "opt-in hook must report the source estimate while running"
        );
        target.release.notify_one();

        await_automatic_idle(&op).await;
        await_jobs_finished(&op).await;
        assert_eq!(source.count_calls(), 0);
        assert_eq!(source.estimate_calls(), 1);
        let jobs = op.list_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].total_resources, 3);
        assert_eq!(jobs[0].processed_resources, 3);
        assert_eq!(*target.inner.written.lock(), ["p7", "p8", "p9"]);
    }

    #[tokio::test]
    async fn default_time_scoped_run_uses_exact_count_not_source_estimate() {
        // With `estimate_total` unset (false), a time-scoped run counts its
        // resources up front and never calls `estimate_resources`.
        let source = CountingSource::with_estimate(Some(17));
        let target = GatedRecordingTarget::new(1);
        let op = recording_operation(source.clone(), target.clone());
        assert!(!op.estimate_total());
        let job = op
            .start(named_tenant("default-exact"), window_request(7), None)
            .await
            .unwrap();
        target.paused.notified().await;
        let mid = op.get_progress(&job).await.unwrap();
        assert_eq!(mid.status, ReindexStatus::InProgress);
        assert_eq!(
            mid.total_resources, 3,
            "default path must report the exact count from page 1"
        );
        assert_eq!(source.count_calls(), 1);
        assert_eq!(source.estimate_calls(), 0);
        target.release.notify_one();

        let done = await_finished(&op, &job).await;
        assert_eq!(done.status, ReindexStatus::Completed, "{done:?}");
        assert_eq!(done.total_resources, 3);
        assert_eq!(done.processed_resources, 3);
        assert_eq!(source.count_calls(), 1);
        assert_eq!(source.estimate_calls(), 0);
    }

    #[tokio::test]
    async fn default_hook_uses_exact_count_when_estimate_total_unset() {
        let source = CountingSource::with_estimate(Some(17));
        let target = GatedRecordingTarget::new(0);
        let op = recording_operation(source.clone(), target.clone());
        let hook = ReindexOnFinish::new(op.clone());
        hook.reindex_types_with_context(
            &named_tenant("hook-default-exact"),
            vec!["Patient".to_string()],
            since_context("m-default", Some(at(7))),
        )
        .await;
        target.paused.notified().await;
        let mid_jobs = op.list_jobs();
        assert_eq!(mid_jobs.len(), 1);
        assert_eq!(
            mid_jobs[0].total_resources, 3,
            "default hook must report the exact count"
        );
        target.release.notify_one();

        await_automatic_idle(&op).await;
        await_jobs_finished(&op).await;
        assert_eq!(source.count_calls(), 1);
        assert_eq!(source.estimate_calls(), 0);
    }

    #[tokio::test]
    async fn default_time_scoped_run_preserves_base_prefetch_and_skips_covers_all_probe() {
        struct PrefetchAndPartitionSpy {
            inner: Arc<dyn ReindexSource>,
            base_prefetch: bool,
            opt_in_prefetch: bool,
            prefetch_calls: Arc<std::sync::atomic::AtomicUsize>,
            partition_calls: Arc<std::sync::atomic::AtomicUsize>,
            covers_all_calls: Arc<std::sync::atomic::AtomicUsize>,
        }

        #[async_trait]
        impl ReindexSource for PrefetchAndPartitionSpy {
            async fn list_resource_types(
                &self,
                tenant: &TenantContext,
            ) -> StorageResult<Vec<String>> {
                self.inner.list_resource_types(tenant).await
            }

            async fn count_resources(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
            ) -> StorageResult<u64> {
                self.inner.count_resources(tenant, resource_type).await
            }

            async fn fetch_resources_page(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                cursor: Option<&str>,
                limit: u32,
            ) -> StorageResult<ResourcePage> {
                self.inner
                    .fetch_resources_page(tenant, resource_type, cursor, limit)
                    .await
            }

            fn may_prefetch_page(&self, _cursor: &str) -> bool {
                self.base_prefetch
            }

            fn may_prefetch_time_scoped_page(&self, _cursor: &str) -> bool {
                self.base_prefetch || self.opt_in_prefetch
            }

            async fn covers_all_since(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _since: DateTime<Utc>,
            ) -> StorageResult<Option<bool>> {
                self.covers_all_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(true))
            }

            async fn fetch_resources_page_ahead(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                cursor: &str,
                limit: u32,
                max_bytes: u64,
            ) -> StorageResult<Option<ResourcePage>> {
                self.prefetch_calls.fetch_add(1, Ordering::SeqCst);
                self.inner
                    .fetch_resources_page_capped(
                        tenant,
                        resource_type,
                        Some(cursor),
                        limit,
                        max_bytes,
                    )
                    .await
                    .map(Some)
            }

            async fn stream_partitions(
                self: Arc<Self>,
                _tenant: &TenantContext,
                _resource_type: &str,
                _streams: usize,
                _min_per_stream: u64,
            ) -> StorageResult<Vec<Arc<dyn ReindexSource>>> {
                self.partition_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }

            fn with_updated_since(
                self: Arc<Self>,
                since: DateTime<Utc>,
            ) -> StorageResult<Arc<dyn ReindexSource>> {
                Ok(Arc::new(Self {
                    inner: self.inner.clone().with_updated_since(since)?,
                    base_prefetch: self.base_prefetch,
                    opt_in_prefetch: self.opt_in_prefetch,
                    prefetch_calls: self.prefetch_calls.clone(),
                    partition_calls: self.partition_calls.clone(),
                    covers_all_calls: self.covers_all_calls.clone(),
                }))
            }
        }

        struct CompletionSpyTarget {
            inner: RecordingTarget,
            completed_calls: Arc<std::sync::atomic::AtomicUsize>,
            max_streams: usize,
        }

        #[async_trait]
        impl ReindexTarget for CompletionSpyTarget {
            async fn delete_search_entries(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                resource_id: &str,
            ) -> StorageResult<u64> {
                self.inner
                    .delete_search_entries(tenant, resource_type, resource_id)
                    .await
            }

            async fn clear_search_index(&self, tenant: &TenantContext) -> StorageResult<u64> {
                self.inner.clear_search_index(tenant).await
            }

            async fn clear_search_index_for_types(
                &self,
                tenant: &TenantContext,
                resource_types: Option<&[String]>,
            ) -> StorageResult<u64> {
                self.inner
                    .clear_search_index_for_types(tenant, resource_types)
                    .await
            }

            async fn write_search_entries(
                &self,
                tenant: &TenantContext,
                resource: &StoredResource,
            ) -> StorageResult<usize> {
                self.inner.write_search_entries(tenant, resource).await
            }

            fn max_streams(&self) -> usize {
                self.max_streams
            }

            async fn reindex_run_completed(
                &self,
                _tenant: &TenantContext,
                _coverage: ReindexCoverage<'_>,
            ) {
                self.completed_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        // 1. Without the opt-in, a PostgreSQL-like source (`may_prefetch_page == false`,
        //    `may_prefetch_time_scoped_page == true`): zero prefetch, zero
        //    `stream_partitions`, zero `covers_all_since` probes, and zero
        //    whole-type `reindex_run_completed` notifications.
        let pg_prefetch = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pg_partitions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pg_covers_all = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pg_completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pg_spy = Arc::new(PrefetchAndPartitionSpy {
            inner: Arc::new(SinceSource::new(10)),
            base_prefetch: false,
            opt_in_prefetch: true,
            prefetch_calls: pg_prefetch.clone(),
            partition_calls: pg_partitions.clone(),
            covers_all_calls: pg_covers_all.clone(),
        });
        let pg_target = Arc::new(CompletionSpyTarget {
            inner: RecordingTarget::default(),
            completed_calls: pg_completed.clone(),
            max_streams: 4,
        });
        let op = Arc::new(ReindexOperation::with_parts(
            pg_spy,
            vec![pg_target.clone() as Arc<dyn ReindexTarget>],
            Arc::new(crate::search::TenantSearchRegistries::base_only()),
        ));
        assert!(!op.time_scoped_parallel());
        let job = op
            .start(
                named_tenant("since-default-pg"),
                window_request(3).with_streams(4),
                None,
            )
            .await
            .unwrap();
        let done = await_finished(&op, &job).await;
        assert_eq!(done.status, ReindexStatus::Completed, "{done:?}");
        assert_eq!(done.processed_resources, 7);
        assert_eq!(pg_prefetch.load(Ordering::SeqCst), 0);
        assert_eq!(pg_partitions.load(Ordering::SeqCst), 0);
        assert_eq!(
            pg_covers_all.load(Ordering::SeqCst),
            0,
            "default time-scoped run must not probe covers_all_since"
        );
        assert_eq!(
            pg_completed.load(Ordering::SeqCst),
            0,
            "default time-scoped run must not fire whole-type reindex_run_completed"
        );
        assert_eq!(
            *pg_target.inner.written.lock(),
            ["p3", "p4", "p5", "p6", "p7", "p8", "p9"]
        );

        // 2. Without the opt-in, a MongoDB-like source (`may_prefetch_page == true`):
        //    prefetch still runs, while `covers_all_since` and
        //    `stream_partitions` stay gated off.
        let mongo_prefetch = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mongo_partitions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mongo_covers_all = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mongo_spy = Arc::new(PrefetchAndPartitionSpy {
            inner: Arc::new(SinceSource::new(10)),
            base_prefetch: true,
            opt_in_prefetch: true,
            prefetch_calls: mongo_prefetch.clone(),
            partition_calls: mongo_partitions.clone(),
            covers_all_calls: mongo_covers_all.clone(),
        });
        let op_mongo = recording_operation(mongo_spy, Arc::new(RecordingTarget::default()));
        let job_mongo = op_mongo
            .start(
                named_tenant("since-default-mongo"),
                window_request(3).with_streams(4),
                None,
            )
            .await
            .unwrap();
        let done_mongo = await_finished(&op_mongo, &job_mongo).await;
        assert_eq!(
            done_mongo.status,
            ReindexStatus::Completed,
            "{done_mongo:?}"
        );
        assert!(
            mongo_prefetch.load(Ordering::SeqCst) > 0,
            "sources that prefetched on base (e.g. MongoDB whole-type since) must still prefetch by default"
        );
        assert_eq!(mongo_partitions.load(Ordering::SeqCst), 0);
        assert_eq!(mongo_covers_all.load(Ordering::SeqCst), 0);

        // 3. Opting into time_scoped_parallel enables PG prefetch, stream_partitions,
        //    covers_all_since probe, and whole-type completion notification.
        let opt_prefetch = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opt_partitions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opt_covers_all = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opt_completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opt_spy = Arc::new(PrefetchAndPartitionSpy {
            inner: Arc::new(SinceSource::new(10)),
            base_prefetch: false,
            opt_in_prefetch: true,
            prefetch_calls: opt_prefetch.clone(),
            partition_calls: opt_partitions.clone(),
            covers_all_calls: opt_covers_all.clone(),
        });
        let opt_target = Arc::new(CompletionSpyTarget {
            inner: RecordingTarget::default(),
            completed_calls: opt_completed.clone(),
            max_streams: 4,
        });
        let op_par = Arc::new(
            ReindexOperation::with_parts(
                opt_spy,
                vec![opt_target as Arc<dyn ReindexTarget>],
                Arc::new(crate::search::TenantSearchRegistries::base_only()),
            )
            .with_time_scoped_parallel(true),
        );
        let job2 = op_par
            .start(
                named_tenant("since-optin-par"),
                window_request(3).with_streams(4),
                None,
            )
            .await
            .unwrap();
        let done2 = await_finished(&op_par, &job2).await;
        assert_eq!(done2.status, ReindexStatus::Completed, "{done2:?}");
        assert!(opt_prefetch.load(Ordering::SeqCst) > 0);
        assert!(opt_partitions.load(Ordering::SeqCst) > 0);
        assert!(opt_covers_all.load(Ordering::SeqCst) > 0);
        assert_eq!(opt_completed.load(Ordering::SeqCst), 1);
    }

    async fn await_jobs_finished(op: &ReindexOperation) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !op.list_jobs().iter().all(|p| p.status.is_finished()) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reindex jobs did not finish");
    }

    // ------------------------------------------------------------------
    // Checkpoints: an interrupted automatic rebuild continues (#4342)
    // ------------------------------------------------------------------

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum LedgerEvent {
        Begin,
        /// Types done at the time of the save.
        Save(Vec<String>),
        Finished(String),
        Clear,
    }

    /// A ledger that keeps one checkpoint per tenant, like a real store. It is
    /// shared by the "servers" of a restart test.
    #[derive(Default)]
    struct CheckpointLedger {
        stored: parking_lot::Mutex<HashMap<String, ReindexCheckpoint>>,
        events: parking_lot::Mutex<Vec<LedgerEvent>>,
        /// Every progress saved, in order.
        saves: parking_lot::Mutex<Vec<CheckpointProgress>>,
        /// Another server takes the checkpoint over right after the first save.
        steal: AtomicBool,
        /// Clearing a marker fails.
        keep_markers: AtomicBool,
        /// How many more reads of the checkpoint fail.
        failing_loads: std::sync::atomic::AtomicUsize,
    }

    const CP_TENANT: &str = "checkpointed";

    impl CheckpointLedger {
        fn stored(&self) -> Option<ReindexCheckpoint> {
            self.stored.lock().get(CP_TENANT).cloned()
        }

        fn events(&self) -> Vec<LedgerEvent> {
            self.events.lock().clone()
        }

        fn put(&self, checkpoint: ReindexCheckpoint) {
            self.stored.lock().insert(CP_TENANT.to_string(), checkpoint);
        }

        async fn await_that(&self, what: &str, holds: impl Fn(&Self) -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !holds(self) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{what}: {:?}", self.events()));
        }

        async fn await_finished(&self, manifest: &str) {
            let event = LedgerEvent::Finished(manifest.to_string());
            self.await_that("marker never cleared", |l| l.events().contains(&event))
                .await;
        }

        async fn await_gone(&self) {
            self.await_that("checkpoint never removed", |l| {
                l.stored().is_none() && l.events().contains(&LedgerEvent::Clear)
            })
            .await;
        }
    }

    #[async_trait]
    impl DeferredReindexLedger for CheckpointLedger {
        async fn rebuild_finished(&self, _: &TenantContext, manifest_id: &str) -> bool {
            self.events
                .lock()
                .push(LedgerEvent::Finished(manifest_id.to_string()));
            !self.keep_markers.load(Ordering::SeqCst)
        }

        async fn load_checkpoint(
            &self,
            tenant: &TenantContext,
        ) -> StorageResult<Option<ReindexCheckpoint>> {
            #[allow(deprecated)]
            let failing =
                self.failing_loads
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    });
            if failing.is_ok() {
                return Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::ConnectionFailed {
                        backend_name: "test".to_string(),
                        message: "the database system is starting up".to_string(),
                    },
                ));
            }
            Ok(self.stored.lock().get(tenant.tenant_id().as_str()).cloned())
        }

        async fn begin_checkpoint(
            &self,
            tenant: &TenantContext,
            checkpoint: &ReindexCheckpoint,
            continues: Option<&str>,
        ) -> StorageResult<bool> {
            let mut stored = self.stored.lock();
            let owner = stored
                .get(tenant.tenant_id().as_str())
                .map(|c| &c.run_id[..]);
            if continues.is_some() && continues != owner {
                return Ok(false);
            }
            self.events.lock().push(LedgerEvent::Begin);
            stored.insert(tenant.tenant_id().to_string(), checkpoint.clone());
            Ok(true)
        }

        async fn save_checkpoint(
            &self,
            tenant: &TenantContext,
            run_id: &str,
            progress: &CheckpointProgress,
        ) -> StorageResult<bool> {
            let mut stored = self.stored.lock();
            let Some(row) = stored
                .get_mut(tenant.tenant_id().as_str())
                .filter(|row| row.run_id == run_id)
            else {
                return Ok(false);
            };
            row.progress = progress.clone();
            let types: BTreeSet<_> = progress
                .streams
                .iter()
                .map(|s| s.resource_type.clone())
                .filter(|t| progress.is_type_done(t))
                .collect();
            self.events
                .lock()
                .push(LedgerEvent::Save(types.into_iter().collect()));
            self.saves.lock().push(progress.clone());
            if self.steal.load(Ordering::SeqCst) {
                row.run_id = "another-server".to_string();
            }
            Ok(true)
        }

        async fn clear_checkpoint(
            &self,
            tenant: &TenantContext,
            run_id: &str,
        ) -> StorageResult<()> {
            let mut stored = self.stored.lock();
            if stored
                .get(tenant.tenant_id().as_str())
                .is_some_and(|row| row.run_id == run_id)
            {
                stored.remove(tenant.tenant_id().as_str());
                self.events.lock().push(LedgerEvent::Clear);
            }
            Ok(())
        }
    }

    type Fetches = Arc<parking_lot::Mutex<Vec<(String, Option<String>)>>>;

    /// `p0..` of any type, `p{i}` stored at minute `i`, that can be scoped by
    /// time and by id. Cursors are positions in the view. Logs every fetch.
    #[derive(Clone)]
    struct LoggedSource {
        ids: Vec<String>,
        fetches: Fetches,
        prefetch: bool,
        /// Refuse any cursor, as a source of another format would.
        reject_cursors: bool,
        /// Split points; asking for them without any set is a test failure.
        boundaries: Option<Vec<String>>,
    }

    impl LoggedSource {
        fn new(n: usize) -> Self {
            Self {
                ids: (0..n).map(|i| format!("p{i}")).collect(),
                fetches: Fetches::default(),
                prefetch: false,
                reject_cursors: false,
                boundaries: None,
            }
        }

        fn fetched(&self) -> Vec<(String, Option<String>)> {
            self.fetches.lock().clone()
        }

        fn view(&self, keep: impl Fn(usize, &str) -> bool) -> Arc<dyn ReindexSource> {
            let ids = self
                .ids
                .iter()
                .enumerate()
                .filter(|(i, id)| keep(*i, id))
                .map(|(_, id)| id.clone())
                .collect();
            Arc::new(Self {
                ids,
                ..self.clone()
            })
        }
    }

    #[async_trait]
    impl ReindexSource for LoggedSource {
        async fn list_resource_types(&self, _: &TenantContext) -> StorageResult<Vec<String>> {
            Ok(vec!["Patient".to_string()])
        }

        async fn count_resources(&self, _: &TenantContext, _: &str) -> StorageResult<u64> {
            Ok(self.ids.len() as u64)
        }

        fn may_prefetch_page(&self, _: &str) -> bool {
            self.prefetch
        }

        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            self.fetches
                .lock()
                .push((resource_type.to_string(), cursor.map(str::to_string)));
            if self.reject_cursors && cursor.is_some_and(|c| c.starts_with("old")) {
                return Err(crate::error::StorageError::Search(
                    crate::error::SearchError::InvalidCursor {
                        cursor: cursor.unwrap_or_default().to_string(),
                    },
                ));
            }
            let start: usize = cursor.map_or(0, |c| c.parse().unwrap());
            let end = (start + limit as usize).min(self.ids.len());
            Ok(ResourcePage {
                resources: self.ids[start..end]
                    .iter()
                    .map(|id| {
                        StoredResource::new(
                            resource_type,
                            id,
                            tenant.tenant_id().clone(),
                            serde_json::json!({"resourceType": resource_type, "id": id}),
                            helios_fhir::FhirVersion::default(),
                        )
                    })
                    .collect(),
                next_cursor: (end < self.ids.len()).then(|| end.to_string()),
                skipped: Vec::new(),
            })
        }

        async fn fetch_resources_by_ids(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            ids: &[String],
        ) -> StorageResult<Vec<StoredResource>> {
            Ok(ids
                .iter()
                .map(|id| {
                    StoredResource::new(
                        resource_type,
                        id,
                        tenant.tenant_id().clone(),
                        serde_json::json!({"resourceType": resource_type, "id": id}),
                        helios_fhir::FhirVersion::default(),
                    )
                })
                .collect())
        }

        fn with_updated_since(
            self: Arc<Self>,
            since: DateTime<Utc>,
        ) -> StorageResult<Arc<dyn ReindexSource>> {
            Ok(self.view(|minute, _| at(minute as u32) >= since))
        }

        async fn id_range_boundaries(
            &self,
            _: &TenantContext,
            _: &str,
            _: usize,
            _: u64,
        ) -> StorageResult<Vec<String>> {
            Ok(self
                .boundaries
                .clone()
                .expect("a resumed type must not be split again"))
        }

        fn with_id_range(
            self: Arc<Self>,
            range: ReindexIdRange,
        ) -> StorageResult<Arc<dyn ReindexSource>> {
            Ok(self.view(|_, id| range.contains(id)))
        }
    }

    /// Records what it writes, holds every page until it gets a permit, and
    /// has dirty markers.
    struct CheckpointTarget {
        inner: RecordingTarget,
        permits: Semaphore,
        streams: usize,
        dirty: Vec<i64>,
        cleared_dirty: parking_lot::Mutex<Vec<i64>>,
        bulk_begun: std::sync::atomic::AtomicUsize,
        bulk_restored: std::sync::atomic::AtomicUsize,
        /// What it says about its index; `Err` when it cannot be asked.
        index: parking_lot::Mutex<Result<Option<IndexState>, ()>>,
    }

    impl CheckpointTarget {
        fn new(permits: usize) -> Self {
            Self {
                inner: RecordingTarget::default(),
                permits: Semaphore::new(permits),
                streams: 1,
                dirty: vec![100],
                cleared_dirty: parking_lot::Mutex::default(),
                bulk_begun: std::sync::atomic::AtomicUsize::new(0),
                bulk_restored: std::sync::atomic::AtomicUsize::new(0),
                index: parking_lot::Mutex::new(Ok(None)),
            }
        }

        fn written(&self) -> Vec<String> {
            self.inner.written.lock().clone()
        }
    }

    #[async_trait]
    impl ReindexTarget for CheckpointTarget {
        fn max_streams(&self) -> usize {
            self.streams
        }

        fn wants_page_yield(&self) -> bool {
            false
        }

        async fn delete_search_entries(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<u64> {
            Ok(0)
        }

        async fn write_search_entries(
            &self,
            tenant: &TenantContext,
            resource: &StoredResource,
        ) -> StorageResult<usize> {
            self.inner.write_search_entries(tenant, resource).await
        }

        async fn write_search_entries_page(
            &self,
            tenant: &TenantContext,
            resources: &[StoredResource],
        ) -> Vec<StorageResult<usize>> {
            self.permits.acquire().await.expect("open gate").forget();
            let mut outcomes = Vec::new();
            for resource in resources {
                outcomes.push(self.write_search_entries(tenant, resource).await);
            }
            outcomes
        }

        async fn clear_search_index(&self, _: &TenantContext) -> StorageResult<u64> {
            Ok(0)
        }

        async fn clear_search_index_for_types(
            &self,
            _: &TenantContext,
            _: Option<&[String]>,
        ) -> StorageResult<u64> {
            Ok(0)
        }

        async fn index_state(
            &self,
            _: &TenantContext,
            _: &str,
        ) -> StorageResult<Option<IndexState>> {
            self.index.lock().clone().map_err(|()| {
                crate::error::StorageError::Backend(crate::error::BackendError::Unavailable {
                    backend_name: "index".to_string(),
                    message: "down".to_string(),
                })
            })
        }

        async fn begin_bulk_index_rebuild(&self) -> StorageResult<()> {
            self.bulk_begun.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn restore_bulk_indexes(&self) -> StorageResult<()> {
            self.bulk_restored.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn capture_dirty_index_snapshot(
            &self,
            _: &TenantContext,
            _: ReindexCoverage<'_>,
            _: Option<DateTime<Utc>>,
        ) -> Vec<i64> {
            self.dirty.clone()
        }

        async fn clear_dirty_index_snapshot(&self, _: &TenantContext, ids: &[i64]) {
            self.cleared_dirty.lock().extend(ids);
        }
    }

    const PLENTY: usize = 1000;

    /// One server over a store: its manager and its hook, saving after every
    /// page.
    struct Server {
        op: Arc<ReindexOperation>,
        hook: ReindexOnFinish,
    }

    impl Server {
        fn new(
            source: &LoggedSource,
            target: &Arc<CheckpointTarget>,
            ledger: &Arc<CheckpointLedger>,
        ) -> Self {
            Self::saving_every(source, target, ledger, Duration::ZERO)
        }

        fn saving_every(
            source: &LoggedSource,
            target: &Arc<CheckpointTarget>,
            ledger: &Arc<CheckpointLedger>,
            every: Duration,
        ) -> Self {
            let op = Arc::new(
                ReindexOperation::with_parts(
                    Arc::new(source.clone()),
                    vec![target.clone()],
                    Arc::new(crate::search::TenantSearchRegistries::base_only()),
                )
                .with_checkpoint_interval(every),
            );
            let hook = ReindexOnFinish::new(op.clone())
                .with_batch_size(2)
                .with_streams(2)
                .with_ledger(ledger.clone());
            Self { op, hook }
        }

        async fn fire(&self, manifest: &str, types: &[&str], since: Option<DateTime<Utc>>) {
            self.hook
                .reindex_types_with_context(
                    &named_tenant(CP_TENANT),
                    types.iter().map(|t| t.to_string()).collect(),
                    since_context(manifest, since),
                )
                .await;
        }

        fn only_job(&self) -> ReindexProgress {
            let jobs = self.op.list_jobs();
            assert_eq!(jobs.len(), 1);
            jobs[0].clone()
        }
    }

    fn base_fingerprint() -> String {
        let registries = crate::search::TenantSearchRegistries::base_only();
        let registry = registries.for_tenant(CP_TENANT);
        let registry = registry.read();
        checkpoint_fingerprint(&registry, 1, env!("CARGO_PKG_VERSION"))
    }

    /// A checkpoint an earlier server left behind.
    fn left_behind(
        types: &[&str],
        since: Option<DateTime<Utc>>,
        manifests: &[&str],
        streams: Vec<StreamCheckpoint>,
    ) -> ReindexCheckpoint {
        ReindexCheckpoint {
            run_id: "dead-server".to_string(),
            scope: CheckpointScope::new(
                types.iter().map(|t| t.to_string()),
                since,
                manifests.iter().map(|m| m.to_string()).collect(),
                base_fingerprint(),
                vec![vec![7]],
            ),
            progress: CheckpointProgress {
                streams,
                ..Default::default()
            },
        }
    }

    fn walked(resource_type: &str, cursor: Option<&str>, processed: u64) -> StreamCheckpoint {
        StreamCheckpoint {
            cursor: cursor.map(str::to_string),
            done: cursor.is_none(),
            processed,
            ..StreamCheckpoint::new(resource_type, 0, CheckpointWalk::Whole)
        }
    }

    fn fetch(resource_type: &str, cursor: Option<&str>) -> (String, Option<String>) {
        (resource_type.to_string(), cursor.map(str::to_string))
    }

    #[tokio::test]
    async fn an_interrupted_rebuild_continues_from_its_last_written_page() {
        let ledger = Arc::new(CheckpointLedger::default());
        // The first server writes two of its three pages and hangs on the last.
        let before = LoggedSource::new(6);
        let hung = Arc::new(CheckpointTarget::new(2));
        let first = Server::new(&before, &hung, &ledger);
        first.fire("m-1", &["Patient"], Some(at(0))).await;
        ledger
            .await_that("second page never saved", |l| l.saves.lock().len() == 2)
            .await;
        let stored = ledger.stored().unwrap();
        assert_eq!(
            stored.progress.streams,
            vec![walked("Patient", Some("4"), 4)]
        );
        assert_eq!(stored.scope.dirty_snapshots, vec![vec![100]]);

        // The next server's floor is later; the walk keeps the original one.
        let after = LoggedSource::new(6);
        let target = Arc::new(CheckpointTarget {
            dirty: vec![100, 200],
            ..CheckpointTarget::new(PLENTY)
        });
        let second = Server::new(&after, &target, &ledger);
        second.fire("m-1", &["Patient"], Some(at(1))).await;
        ledger.await_gone().await;

        assert_eq!(after.fetched(), vec![fetch("Patient", Some("4"))]);
        assert_eq!(target.written(), vec!["p4", "p5"]);
        let job = second.only_job();
        assert_eq!(job.status, ReindexStatus::Completed);
        assert_eq!((job.processed_resources, job.total_resources), (6, 6));
        assert_eq!(job.updated_since, Some(at(0).to_rfc3339()));
        assert_eq!(
            *target.cleared_dirty.lock(),
            vec![100],
            "a marker newer than the original snapshot survives"
        );
        assert_eq!(
            ledger.events()[3..],
            [
                LedgerEvent::Begin,
                LedgerEvent::Save(vec!["Patient".to_string()]),
                LedgerEvent::Finished("m-1".to_string()),
                LedgerEvent::Clear,
            ],
            "done, then the marker, then the checkpoint"
        );
    }

    /// After a power cut the store may still be starting when the rebuild asks for
    /// its checkpoint. One that never answers does not hold the rebuild back.
    #[tokio::test]
    async fn a_checkpoint_that_cannot_be_read_at_first_is_still_continued() {
        for (failing, first_page) in [(3, Some("4")), (usize::MAX, None)] {
            let ledger = Arc::new(CheckpointLedger::default());
            ledger.put(left_behind(
                &["Patient"],
                None,
                &["m-1"],
                vec![walked("Patient", Some("4"), 4)],
            ));
            ledger.failing_loads.store(failing, Ordering::SeqCst);
            let source = LoggedSource::new(6);
            let target = Arc::new(CheckpointTarget::new(PLENTY));
            let server = Server::new(&source, &target, &ledger);
            server.fire("m-1", &["Patient"], None).await;
            ledger.await_finished("m-1").await;
            assert_eq!(source.fetched()[0], fetch("Patient", first_page));
        }
    }

    #[tokio::test]
    async fn a_prefetched_page_does_not_move_the_stored_cursor() {
        let ledger = Arc::new(CheckpointLedger::default());
        let source = LoggedSource {
            prefetch: true,
            ..LoggedSource::new(8)
        };
        let target = Arc::new(CheckpointTarget::new(1));
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], None).await;
        ledger
            .await_that("the third page was never prefetched", |_| {
                source.fetched().contains(&fetch("Patient", Some("4")))
            })
            .await;
        let stored = ledger.stored().unwrap();
        assert_eq!(
            stored.progress.streams,
            vec![walked("Patient", Some("2"), 2)]
        );
    }

    #[tokio::test]
    async fn saves_are_spaced_but_the_first_page_and_the_end_are_not_delayed() {
        let ledger = Arc::new(CheckpointLedger::default());
        let source = LoggedSource::new(10);
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let server = Server::saving_every(&source, &target, &ledger, Duration::from_secs(3600));
        server.fire("m-1", &["Patient"], None).await;
        ledger.await_gone().await;
        let saves = ledger.saves.lock().clone();
        assert_eq!(saves.len(), 2);
        assert_eq!(saves[0].streams, vec![walked("Patient", Some("2"), 2)]);
        assert_eq!(saves[1].streams, vec![walked("Patient", None, 10)]);
    }

    #[tokio::test]
    async fn finished_types_are_not_read_again() {
        let ledger = Arc::new(CheckpointLedger::default());
        ledger.put(left_behind(
            &["Condition", "Patient"],
            None,
            &["m-1"],
            vec![walked("Condition", None, 4)],
        ));
        let source = LoggedSource {
            boundaries: Some(Vec::new()),
            ..LoggedSource::new(4)
        };
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Condition", "Patient"], None).await;
        ledger.await_gone().await;
        assert_eq!(
            source.fetched(),
            vec![fetch("Patient", None), fetch("Patient", Some("2"))]
        );
        assert_eq!(server.only_job().processed_resources, 8);
        assert_eq!(*target.cleared_dirty.lock(), vec![7]);
    }

    /// The marker's clear was lost with the power: the rebuild is recognized as
    /// done, reads nothing, drops no index, builds those an earlier run could
    /// not, and clears the marker.
    #[tokio::test]
    async fn a_finished_rebuild_with_its_marker_still_set_only_clears_the_marker() {
        let ledger = Arc::new(CheckpointLedger::default());
        ledger.put(left_behind(
            &["Patient"],
            None,
            &["m-1"],
            vec![walked("Patient", None, 6)],
        ));
        let source = LoggedSource::new(6);
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let mut server = Server::new(&source, &target, &ledger);
        server.hook = server.hook.with_bulk_index_rebuild(true);
        server.fire("m-1", &["Patient"], Some(at(3))).await;
        ledger.await_gone().await;
        assert!(source.fetched().is_empty());
        assert!(target.written().is_empty());
        assert_eq!(target.bulk_begun.load(Ordering::SeqCst), 0);
        assert_eq!(target.bulk_restored.load(Ordering::SeqCst), 1);
        assert!(
            ledger
                .events()
                .contains(&LedgerEvent::Finished("m-1".to_string()))
        );
        let job = server.only_job();
        assert_eq!(job.status, ReindexStatus::Completed);
        assert_eq!((job.processed_resources, job.total_resources), (6, 6));
    }

    #[tokio::test]
    async fn the_checkpoint_stays_while_the_marker_could_not_be_cleared() {
        let ledger = Arc::new(CheckpointLedger::default());
        ledger.keep_markers.store(true, Ordering::SeqCst);
        let source = LoggedSource::new(2);
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], Some(at(0))).await;
        ledger.await_finished("m-1").await;
        await_automatic_idle(&server.op).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(ledger.stored().unwrap().progress.is_type_done("Patient"));
    }

    /// A restart would skip a resource left behind the cursor and call the
    /// rebuild clean, so the stored cursor stays before it.
    #[tokio::test]
    async fn a_transient_failure_freezes_the_stored_cursor() {
        let ledger = Arc::new(CheckpointLedger::default());
        let source = LoggedSource::new(8);
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        target.inner.transient_once.lock().insert("p3".to_string());
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], Some(at(0))).await;
        ledger.await_gone().await;

        let saves = ledger.saves.lock().clone();
        assert_eq!(saves.len(), 1, "nothing is saved past the failed page");
        assert_eq!(saves[0].streams, vec![walked("Patient", Some("2"), 2)]);
        // The run itself went on, and its retry covered only the resource.
        let written = target.written();
        assert_eq!(written.len(), 9);
        assert_eq!(written.last().unwrap(), "p3");
        assert_eq!(server.op.list_jobs().len(), 2);
    }

    #[tokio::test]
    async fn permanent_failures_before_the_cursor_are_not_forgotten() {
        let ledger = Arc::new(CheckpointLedger::default());
        ledger.put(left_behind(
            &["Patient"],
            None,
            &["m-1"],
            vec![StreamCheckpoint {
                failed: 1,
                ..walked("Patient", Some("4"), 4)
            }],
        ));
        let source = LoggedSource::new(6);
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], None).await;
        ledger.await_gone().await;
        let job = server.only_job();
        assert!(job.has_only_permanent_errors());
        assert_eq!(job.error_count(), 1);
        assert!(target.cleared_dirty.lock().is_empty());
        assert!(target.inner.completed.lock().is_empty());
    }

    #[tokio::test]
    async fn stored_id_ranges_are_reused() {
        let ledger = Arc::new(CheckpointLedger::default());
        let range = |stream, start: Option<&str>, end: Option<&str>, cursor: Option<&str>| {
            StreamCheckpoint {
                stream,
                walk: CheckpointWalk::IdRange {
                    start: start.map(str::to_string),
                    end: end.map(str::to_string),
                },
                ..walked("Patient", cursor, 2)
            }
        };
        ledger.put(left_behind(
            &["Patient"],
            None,
            &["m-1"],
            vec![
                range(0, None, Some("p2"), None),
                range(1, Some("p2"), None, Some("2")),
            ],
        ));
        // No `boundaries`: splitting the type again panics.
        let source = LoggedSource::new(6);
        let target = Arc::new(CheckpointTarget {
            streams: 2,
            ..CheckpointTarget::new(PLENTY)
        });
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], None).await;
        ledger.await_gone().await;
        assert_eq!(source.fetched(), vec![fetch("Patient", Some("2"))]);
        assert_eq!(target.written(), vec!["p4", "p5"]);
        assert_eq!(server.only_job().processed_resources, 6);
    }

    #[tokio::test]
    async fn a_split_type_stores_one_cursor_per_range() {
        let ledger = Arc::new(CheckpointLedger::default());
        let source = LoggedSource {
            boundaries: Some(vec!["p4".to_string()]),
            ..LoggedSource::new(8)
        };
        let target = Arc::new(CheckpointTarget {
            streams: 2,
            ..CheckpointTarget::new(PLENTY)
        });
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], None).await;
        ledger.await_gone().await;
        let last = ledger.saves.lock().last().cloned().unwrap();
        assert_eq!(last.streams.len(), 2);
        assert!(last.streams.iter().all(|s| s.done && s.processed == 4));
        assert_eq!(
            last.streams[1].walk,
            CheckpointWalk::IdRange {
                start: Some("p4".to_string()),
                end: None
            }
        );
    }

    #[tokio::test]
    async fn a_checkpoint_of_other_work_is_discarded() {
        let base = || {
            left_behind(
                &["Patient"],
                Some(at(1)),
                &["m-1"],
                vec![walked("Patient", Some("2"), 2)],
            )
        };
        let mut other_parameters = base();
        other_parameters.scope.fingerprint = "older".to_string();
        for (why, stored, manifest, since) in [
            ("another manifest", base(), "m-9", Some(at(1))),
            ("other parameters", other_parameters, "m-1", Some(at(1))),
            ("an earlier floor", base(), "m-1", Some(at(0))),
        ] {
            let ledger = Arc::new(CheckpointLedger::default());
            ledger.put(stored);
            let source = LoggedSource::new(4);
            let target = Arc::new(CheckpointTarget::new(PLENTY));
            let server = Server::new(&source, &target, &ledger);
            server.fire(manifest, &["Patient"], since).await;
            ledger.await_gone().await;
            assert_eq!(source.fetched()[0], fetch("Patient", None), "{why}");
            let job = server.only_job();
            assert_eq!(job.processed_resources, job.total_resources, "{why}");
            assert_eq!(*target.cleared_dirty.lock(), vec![100], "{why}");
        }
    }

    /// An index with one shard.
    fn index(identity: &str, written: i64, reached: i64) -> IndexState {
        IndexState {
            identity: identity.to_string(),
            written: BTreeMap::from([("0".to_string(), written)]),
            reached: BTreeMap::from([("0".to_string(), reached)]),
        }
    }

    /// A rebuild whose index goes back while it runs finishes, but the pages it
    /// counted before that must not be skipped by another one.
    #[tokio::test]
    async fn an_index_that_goes_back_during_a_rebuild_drops_its_checkpoint() {
        let ledger = Arc::new(CheckpointLedger::default());
        let target = Arc::new(CheckpointTarget {
            index: parking_lot::Mutex::new(Ok(Some(index("a", 5, 5)))),
            ..CheckpointTarget::new(1)
        });
        let server = Server::new(&LoggedSource::new(6), &target, &ledger);
        server.fire("m-1", &["Patient"], None).await;
        ledger
            .await_that("first page never saved", |l| l.saves.lock().len() == 1)
            .await;

        *target.index.lock() = Ok(Some(index("a", 3, 3)));
        target.permits.add_permits(1);
        ledger.await_gone().await;
        *target.index.lock() = Ok(Some(index("a", 8, 8)));
        target.permits.add_permits(PLENTY);
        ledger.await_finished("m-1").await;
        assert_eq!(ledger.saves.lock().len(), 1);
        assert_eq!(server.only_job().processed_resources, 6);
    }

    /// Not being able to ask which index a type goes to costs the progress of
    /// that type, not of the ones before it.
    #[tokio::test]
    async fn a_type_whose_index_could_not_be_asked_is_the_only_one_repeated() {
        let ledger = Arc::new(CheckpointLedger::default());
        let target = Arc::new(CheckpointTarget {
            index: parking_lot::Mutex::new(Ok(Some(index("a", 5, 5)))),
            ..CheckpointTarget::new(1)
        });
        let source = LoggedSource::new(4);
        let first = Server::new(&source, &target, &ledger);
        first.fire("m-1", &["Condition", "Patient"], None).await;
        ledger
            .await_that("first page never saved", |l| l.saves.lock().len() == 1)
            .await;

        *target.index.lock() = Err(());
        target.permits.add_permits(1);
        ledger
            .await_that("the second type never started", |_| {
                source.fetched().contains(&fetch("Patient", None))
            })
            .await;
        *target.index.lock() = Ok(Some(index("a", 7, 7)));
        target.permits.add_permits(1);
        ledger
            .await_that("the checkpoint was not kept", |l| l.saves.lock().len() == 2)
            .await;
        assert_eq!(
            ledger.stored().unwrap().progress.streams,
            vec![walked("Condition", None, 4)]
        );

        let source = LoggedSource::new(4);
        let after = Arc::new(CheckpointTarget {
            index: parking_lot::Mutex::new(Ok(Some(index("a", 7, 7)))),
            ..CheckpointTarget::new(PLENTY)
        });
        let second = Server::new(&source, &after, &ledger);
        second.fire("m-1", &["Condition", "Patient"], None).await;
        ledger.await_gone().await;
        assert_eq!(
            source.fetched(),
            vec![fetch("Patient", None), fetch("Patient", Some("2"))]
        );
        assert_eq!(second.only_job().processed_resources, 8);
    }

    /// An index the checkpoint's store does not hold can be lost on its own. One
    /// that cannot be asked fails the run and costs no progress.
    #[tokio::test]
    async fn a_checkpoint_is_continued_only_over_the_index_it_describes() {
        for (before, after, continued) in [
            (
                Some(index("a", 5, 9)),
                Ok(Some(index("a", 5, 5))),
                Some(true),
            ),
            (
                Some(index("a", 5, 9)),
                Ok(Some(index("a", 4, 4))),
                Some(false),
            ),
            (
                Some(index("a", 5, 9)),
                Ok(Some(index("b", 5, 5))),
                Some(false),
            ),
            (None, Ok(Some(index("a", 5, 5))), Some(false)),
            (Some(index("a", 5, 9)), Ok(None), Some(false)),
            (Some(index("a", 5, 9)), Err(()), None),
        ] {
            let ledger = Arc::new(CheckpointLedger::default());
            let hung = Arc::new(CheckpointTarget {
                index: parking_lot::Mutex::new(Ok(before)),
                ..CheckpointTarget::new(1)
            });
            let first = Server::new(&LoggedSource::new(4), &hung, &ledger);
            first.fire("m-1", &["Patient"], None).await;
            ledger
                .await_that("first page never saved", |l| l.saves.lock().len() == 1)
                .await;
            let stored = ledger.stored().unwrap();

            let source = LoggedSource::new(4);
            let target = Arc::new(CheckpointTarget {
                index: parking_lot::Mutex::new(after.clone()),
                dirty: vec![200],
                ..CheckpointTarget::new(PLENTY)
            });
            let second = Server::new(&source, &target, &ledger);
            second.fire("m-1", &["Patient"], None).await;
            let Some(continued) = continued else {
                await_automatic_idle(&second.op).await;
                assert!(source.fetched().is_empty());
                assert_eq!(ledger.stored(), Some(stored));
                continue;
            };
            ledger.await_gone().await;
            let (cursor, dirty) = if continued {
                (Some("2"), 100)
            } else {
                (None, 200)
            };
            assert_eq!(source.fetched()[0], fetch("Patient", cursor), "{after:?}");
            assert_eq!(*target.cleared_dirty.lock(), vec![dirty], "{after:?}");
            assert_eq!(second.only_job().processed_resources, 4, "{after:?}");
        }
    }

    /// Two commits of one version may extract different entries.
    #[tokio::test]
    async fn only_the_same_build_continues_a_checkpoint() {
        for (build, first_cursor) in [("1.0 (git aaa)", Some("2")), ("1.0 (git bbb)", None)] {
            let ledger = Arc::new(CheckpointLedger::default());
            let mut stored = left_behind(
                &["Patient"],
                Some(at(0)),
                &["m-1"],
                vec![walked("Patient", Some("2"), 2)],
            );
            let registries = Arc::new(crate::search::TenantSearchRegistries::base_only());
            stored.scope.fingerprint = checkpoint_fingerprint(
                &registries.for_tenant(CP_TENANT).read(),
                1,
                "1.0 (git aaa)",
            );
            ledger.put(stored);
            let source = LoggedSource::new(4);
            let op = ReindexOperation::with_parts(
                Arc::new(source.clone()),
                vec![Arc::new(CheckpointTarget::new(PLENTY))],
                registries,
            )
            .with_build_id(build);
            ReindexOnFinish::new(Arc::new(op))
                .with_batch_size(2)
                .with_ledger(ledger.clone())
                .reindex_types_with_context(
                    &named_tenant(CP_TENANT),
                    vec!["Patient".to_string()],
                    since_context("m-1", Some(at(0))),
                )
                .await;
            ledger.await_gone().await;
            assert_eq!(
                source.fetched()[0],
                fetch("Patient", first_cursor),
                "{build}"
            );
        }
    }

    /// `clearOnly` on a target that does not keep the checkpoint itself, as an
    /// Elasticsearch secondary: what the checkpoint counts is gone, so it goes.
    #[tokio::test]
    async fn clear_only_discards_the_checkpoint_of_an_interrupted_rebuild() {
        for (request, kept) in [
            (
                ReindexRequest::for_types(["Observation"]).clear_only(),
                false,
            ),
            (ReindexRequest::all().clear_only(), false),
            (ReindexRequest::all(), true),
        ] {
            let ledger = Arc::new(CheckpointLedger::default());
            ledger.put(left_behind(
                &["Patient"],
                Some(at(0)),
                &["m-1"],
                vec![walked("Patient", Some("2"), 2)],
            ));
            let target = Arc::new(CheckpointTarget::new(PLENTY));
            let server = Server::new(&LoggedSource::new(4), &target, &ledger);
            let (_, exit) = server
                .op
                .start_tracked(named_tenant(CP_TENANT), request, None)
                .await
                .unwrap();
            exit.await.unwrap();
            assert_eq!(server.only_job().status, ReindexStatus::Completed);
            assert_eq!(ledger.stored().is_some(), kept);
        }
    }

    #[tokio::test]
    async fn a_cursor_the_source_rejects_restarts_the_stream() {
        let ledger = Arc::new(CheckpointLedger::default());
        ledger.put(left_behind(
            &["Patient"],
            Some(at(0)),
            &["m-1"],
            vec![walked("Patient", Some("old-format"), 2)],
        ));
        let source = LoggedSource {
            reject_cursors: true,
            ..LoggedSource::new(4)
        };
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], Some(at(0))).await;
        ledger.await_gone().await;
        assert_eq!(target.written(), vec!["p0", "p1", "p2", "p3"]);
        assert_eq!(server.only_job().processed_resources, 4);
    }

    /// Losing the checkpoint (another server took it over, or a purge removed
    /// it) costs the run nothing but its saves.
    #[tokio::test]
    async fn a_run_that_loses_its_checkpoint_stops_saving_and_finishes() {
        let ledger = Arc::new(CheckpointLedger::default());
        ledger.steal.store(true, Ordering::SeqCst);
        let source = LoggedSource::new(8);
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], Some(at(0))).await;
        ledger.await_finished("m-1").await;
        assert_eq!(ledger.saves.lock().len(), 1);
        assert_eq!(target.written().len(), 8);
        assert_eq!(server.only_job().status, ReindexStatus::Completed);
        assert_eq!(*target.cleared_dirty.lock(), vec![100]);
    }

    /// Manifests rebuilt together come back one by one: the first resumes the
    /// rebuild, and the others find it done.
    #[tokio::test]
    async fn the_checkpoint_serves_every_manifest_it_names() {
        let ledger = Arc::new(CheckpointLedger::default());
        ledger.put(left_behind(
            &["Condition", "Patient"],
            Some(at(0)),
            &["m-1", "m-2"],
            vec![walked("Patient", Some("2"), 2)],
        ));
        let source = LoggedSource::new(4);
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let server = Server::new(&source, &target, &ledger);
        server.fire("m-1", &["Patient"], Some(at(0))).await;
        ledger
            .await_that("m-1 was never recorded as finished", |l| {
                l.stored()
                    .is_some_and(|c| c.progress.finished_manifests.contains("m-1"))
            })
            .await;
        assert!(
            target.cleared_dirty.lock().is_empty(),
            "Condition is still owed, and the snapshot covers it"
        );
        server
            .fire("m-2", &["Condition", "Patient"], Some(at(2)))
            .await;
        ledger.await_gone().await;
        assert_eq!(
            source.fetched(),
            vec![
                fetch("Patient", Some("2")),
                fetch("Condition", None),
                fetch("Condition", Some("2")),
            ]
        );
        assert_eq!(*target.cleared_dirty.lock(), vec![7]);
    }

    /// A start enqueues the manifests one by one, and the driver may only look
    /// once all are pending. The interrupted rebuild still continues, and what
    /// the other manifest owes is walked from its beginning.
    #[tokio::test]
    async fn a_manifest_the_checkpoint_does_not_name_waits_for_the_resumed_rebuild() {
        for since in [Some(at(0)), None] {
            let ledger = Arc::new(CheckpointLedger::default());
            ledger.put(left_behind(
                &["Patient"],
                since,
                &["m-1"],
                vec![walked("Patient", Some("2"), 2)],
            ));
            let source = LoggedSource::new(4);
            let target = Arc::new(CheckpointTarget::new(PLENTY));
            let server = Server::new(&source, &target, &ledger);
            // The driver is a task of this same thread: it does not run between
            // these two.
            server.fire("m-1", &["Patient"], since).await;
            server.fire("m-2", &["Condition", "Patient"], since).await;
            ledger.await_finished("m-2").await;
            await_automatic_idle(&server.op).await;
            assert_eq!(
                source.fetched(),
                vec![
                    fetch("Patient", Some("2")),
                    fetch("Condition", None),
                    fetch("Condition", Some("2")),
                    fetch("Patient", None),
                    fetch("Patient", Some("2")),
                ]
            );
            assert_eq!(server.op.list_jobs().len(), 2);
            let finished: Vec<_> = ledger
                .events()
                .into_iter()
                .filter(|event| matches!(event, LedgerEvent::Finished(_)))
                .collect();
            assert_eq!(
                finished,
                [
                    LedgerEvent::Finished("m-1".to_string()),
                    LedgerEvent::Finished("m-2".to_string()),
                ]
            );
        }
    }

    /// The same for a manifest small enough to be rebuilt by id: its resources
    /// may be behind the cursor, so the resumed walk does not cover them.
    #[tokio::test]
    async fn resources_queued_next_to_a_resumed_rebuild_are_still_rebuilt() {
        for since in [Some(at(0)), None] {
            let ledger = Arc::new(CheckpointLedger::default());
            ledger.put(left_behind(
                &["Patient"],
                since,
                &["m-1"],
                vec![walked("Patient", Some("2"), 2)],
            ));
            let source = LoggedSource::new(4);
            let target = Arc::new(CheckpointTarget::new(PLENTY));
            let server = Server::new(&source, &target, &ledger);
            server.fire("m-1", &["Patient"], since).await;
            server
                .hook
                .reindex_resources_with_context(
                    &named_tenant(CP_TENANT),
                    vec![ResourceRef::new("Patient", "p0")],
                    since_context("m-2", None),
                )
                .await;
            ledger.await_finished("m-2").await;
            await_automatic_idle(&server.op).await;
            assert_eq!(source.fetched(), vec![fetch("Patient", Some("2"))]);
            assert_eq!(target.written(), vec!["p2", "p3", "p0"]);
        }
    }

    #[tokio::test]
    async fn a_generation_without_a_manifest_stores_no_checkpoint() {
        let ledger = Arc::new(CheckpointLedger::default());
        let source = LoggedSource::new(4);
        let target = Arc::new(CheckpointTarget::new(PLENTY));
        let server = Server::new(&source, &target, &ledger);
        server
            .hook
            .reindex_types(&named_tenant(CP_TENANT), vec!["Observation".to_string()])
            .await;
        await_automatic_idle(&server.op).await;
        assert_eq!(target.written().len(), 4);
        assert!(ledger.events().is_empty());
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod page_limit_tests {
    use super::*;
    use crate::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
    use crate::core::ResourceStorage;
    use crate::tenant::{TenantId, TenantPermissions};
    use std::sync::Mutex;

    struct LimitRecordingSource {
        inner: Arc<SqliteBackend>,
        limits: Mutex<Vec<u32>>,
    }

    #[async_trait]
    impl ReindexSource for LimitRecordingSource {
        async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
            self.inner.list_resource_types(tenant).await
        }
        async fn count_resources(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
        ) -> StorageResult<u64> {
            self.inner.count_resources(tenant, resource_type).await
        }
        async fn fetch_resources_page(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
        ) -> StorageResult<ResourcePage> {
            self.limits.lock().unwrap().push(limit);
            self.inner
                .fetch_resources_page(tenant, resource_type, cursor, limit)
                .await
        }
        async fn fetch_resources_page_capped(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            cursor: Option<&str>,
            limit: u32,
            max_bytes: u64,
        ) -> StorageResult<ResourcePage> {
            self.limits.lock().unwrap().push(limit);
            self.inner
                .fetch_resources_page_capped(tenant, resource_type, cursor, limit, max_bytes)
                .await
        }
    }

    #[tokio::test]
    async fn paging_passes_at_least_one_as_the_page_limit() {
        let backend = Arc::new(
            SqliteBackend::with_config(":memory:", SqliteBackendConfig::default()).unwrap(),
        );
        backend.init_schema().unwrap();
        let tenant = TenantContext::new(
            TenantId::new("tenant-page-limit"),
            TenantPermissions::full_access(),
        );
        for i in 0..3 {
            backend
                .create_or_update(
                    &tenant,
                    "Patient",
                    &format!("p{i}"),
                    serde_json::json!({"resourceType": "Patient", "id": format!("p{i}")}),
                    helios_fhir::FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        let source = Arc::new(LimitRecordingSource {
            inner: backend.clone(),
            limits: Mutex::new(Vec::new()),
        });
        let operation = ReindexOperation::with_parts(
            source.clone(),
            vec![backend.clone() as Arc<dyn ReindexTarget>],
            backend.tenant_registries().clone(),
        );
        let request = ReindexRequest::for_types(["Patient"]).with_batch_size(0);
        let job_id = operation.start(tenant, request, None).await.unwrap();
        let progress = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let progress = operation.get_progress(&job_id).await.unwrap();
                if progress.status.is_finished() {
                    break progress;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("job did not finish");
        assert_eq!(progress.status, ReindexStatus::Completed);
        assert_eq!(progress.processed_resources, 3);
        let limits = source.limits.lock().unwrap();
        assert!(!limits.is_empty());
        assert!(limits.iter().all(|&l| l == 1), "{limits:?}");
    }
}

#[cfg(test)]
mod reindex_page_stats_tests {
    use super::ReindexPageStats;
    use std::time::Duration;

    #[test]
    fn db_wait_or_busy_falls_back_to_delete_plus_insert() {
        let stats = ReindexPageStats {
            delete: Duration::from_millis(12),
            insert: Duration::from_millis(88),
            ..ReindexPageStats::default()
        };
        assert_eq!(stats.db_wait_or_busy(), Duration::from_millis(100));

        let measured = ReindexPageStats {
            delete: Duration::from_millis(12),
            insert: Duration::from_millis(88),
            db_wait: Some(Duration::from_millis(40)),
            ..ReindexPageStats::default()
        };
        assert_eq!(measured.db_wait_or_busy(), Duration::from_millis(40));
    }

    #[test]
    fn accumulate_merges_db_wait_as_effective_waits_before_adding_delete_and_insert() {
        // (None, None) stays None.
        let mut a = ReindexPageStats::default();
        let b = ReindexPageStats::default();
        a.accumulate(&b);
        assert_eq!(a.db_wait, None);

        // Some(x) merged with a writer that never measured db_wait (its delete
        // and insert are its effective wait) adds the two effective waits,
        // computed BEFORE delete/insert themselves are added into `a`.
        let mut a = ReindexPageStats {
            db_wait: Some(Duration::from_millis(30)),
            delete: Duration::from_millis(1),
            insert: Duration::from_millis(2),
            ..ReindexPageStats::default()
        };
        let b = ReindexPageStats {
            db_wait: None,
            delete: Duration::from_millis(5),
            insert: Duration::from_millis(7),
            ..ReindexPageStats::default()
        };
        a.accumulate(&b);
        assert_eq!(a.db_wait, Some(Duration::from_millis(30 + 5 + 7)));
        assert_eq!(a.delete, Duration::from_millis(1 + 5));
        assert_eq!(a.insert, Duration::from_millis(2 + 7));

        // The reverse pairing (self=None, other=Some) is not exercised by the
        // case above, and it is the one where getting the order wrong is
        // actually observable: self's effective wait must be read as its
        // OWN delete+insert (1+2=3ms) BEFORE those fields are mutated by the
        // `+=` lines below. Doing it the wrong way around (adding delete/
        // insert into `a` first, then computing `db_wait_or_busy` from the
        // already-mutated `self`) would give 25ms (6+9+10) instead of 13ms.
        let mut a = ReindexPageStats {
            db_wait: None,
            delete: Duration::from_millis(1),
            insert: Duration::from_millis(2),
            ..ReindexPageStats::default()
        };
        let b = ReindexPageStats {
            db_wait: Some(Duration::from_millis(10)),
            delete: Duration::from_millis(5),
            insert: Duration::from_millis(7),
            ..ReindexPageStats::default()
        };
        a.accumulate(&b);
        assert_eq!(
            a.db_wait,
            Some(Duration::from_millis(13)),
            "3ms (a's own delete+insert) + 10ms (b's measured db_wait)"
        );
        assert_eq!(a.delete, Duration::from_millis(6));
        assert_eq!(a.insert, Duration::from_millis(9));
    }

    #[test]
    fn accumulate_still_adds_sub_batches_and_pool_sub_batches() {
        let mut a = ReindexPageStats {
            sub_batches: 3,
            pool_sub_batches: 2,
            ..ReindexPageStats::default()
        };
        let b = ReindexPageStats {
            sub_batches: 4,
            pool_sub_batches: 1,
            ..ReindexPageStats::default()
        };
        a.accumulate(&b);
        assert_eq!(a.sub_batches, 7);
        assert_eq!(a.pool_sub_batches, 3);
    }
}
