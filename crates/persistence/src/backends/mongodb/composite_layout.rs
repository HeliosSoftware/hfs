//! Completeness marker for the `tuple_code` of token+quantity composite rows.
//!
//! The quantity row of a token+quantity composite group carries the codes of
//! its group's token row as `tuple_code`, and `idx_search_composite_tuple_qty`
//! answers `code=X AND value>N` with one range scan. That is only correct when
//! EVERY quantity row in scope carries `tuple_code`: a row written by an
//! earlier binary has none, and would silently vanish from results. Row
//! presence cannot prove completeness, so the planner requires a marker.
//!
//! A marker is a `search_layout` document written when a `$reindex` that
//! rebuilt every resource of its scope completes with no error
//! ([`crate::search::ReindexCoverage`]):
//! * per tenant (`_id = "<tenant>|composite_tuple_code_v2"`) for a run over
//!   every type, `bulkIndexRebuild` included;
//! * per tenant and type (`_id = "<tenant>|<type>|composite_tuple_code_v2"`)
//!   for a run named by types.
//!
//! There is deliberately no all-tenant marker for a database that was empty at
//! boot: a dump restored after that boot, an older replica of a mixed fleet, or
//! a tool that writes rows directly would all write rows without `tuple_code`
//! behind it, and nothing would ever notice.
//!
//! A tenant that holds neither marker nor a negative result is checked in the
//! background instead (#3438): the first composite search that finds nothing
//! keeps pair validation and starts the same coverage check a `$reindex` runs
//! ([`MongoBackend::composite_tuple_codes_complete`]): at most one per tenant
//! at a time, and one at a time on this instance (the others queue for its
//! slot and read `search_layout` again once they get it). A clean tenant gets
//! the tenant marker through the same writes and purge re-read as the
//! `$reindex` hook. A tenant with rows the tuple path would miss gets a
//! negative result (`_id = "<tenant>|composite_tuple_unstamped_v2"`), so later
//! searches do not scan again; a `$reindex` of the tenant that completes with
//! no error over whole types deletes it. The check is skipped while the
//! recorded generation is below [`COMPOSITE_TUPLE_GENERATION`], and on a
//! database upgraded from such a generation, which carries the block document
//! `_id = "*|composite_tuple_auto_blocked"`: an instance of the older binary
//! may still be writing rows without `tuple_code`. The block expires by itself
//! `MongoBackendConfig::composite_tuple_auto_block_hours` (default 24) after
//! its `blocked_at`, by the clock of the instance that reads it, on the
//! assumption that the rolling upgrade has replaced every older instance by
//! then ([`block_in_force`]); an operator may delete it sooner. A block with no
//! `blocked_at` (inserted by hand) and any block under a grace of `0` stay
//! until deleted. An expired block is left in place: it is ignored, and the
//! builder's next upgrade over an older generation refreshes its
//! `blocked_at`. The block is read again after the check's writes, which are
//! removed when a block in force appeared meanwhile
//! ([`remove_markers_written_under_the_block`]).
//! `MongoBackendConfig::composite_tuple_auto_check` turns the check off.
//!
//! A marker is trusted only while the recorded `search_index` generation is at
//! least [`COMPOSITE_TUPLE_GENERATION`]. A binary that predates `tuple_code`
//! records its own, lower generation when it boots, so:
//! * a running instance stops trusting the markers once an older instance
//!   booted (within [`MARKER_TTL`]);
//! * the builder of this binary, on a database recorded below that generation
//!   (a rollback and a return), deletes every marker right before it records
//!   the current generation again, from the same read of the recorded
//!   generation ([`drop_untrusted_tuple_markers`]), and records nothing when
//!   it cannot delete them.
//!
//! Reads are cached per tenant and type for [`MARKER_TTL`]; any error reads as
//! "not complete", the pair-validation path.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mongodb::bson::{Document, doc};

use super::backend::MongoBackend;
use super::composite_search::TUPLE_CODE_FIELD;
use super::search_index_catalog::{COMPOSITE_TUPLE_GENERATION, SEARCH_INDEX_COLLECTION};
use crate::error::StorageResult;
use crate::search::ReindexCoverage;
use crate::types::SearchParamType;

pub(super) const LAYOUT_COLLECTION: &str = "search_layout";
/// `_v2`: the length-prefixed `tuple_code` forms. A marker of the first,
/// `|`-separated forms is never read.
const LAYOUT_COMPOSITE_TUPLE_CODE: &str = "composite_tuple_code_v2";
/// `layout` of the negative result of a background coverage check: the tenant
/// holds quantity rows the tuple path would miss.
const LAYOUT_COMPOSITE_TUPLE_UNSTAMPED: &str = "composite_tuple_unstamped_v2";
/// `layout` and `_id` of the database-wide document that stops background
/// coverage checks on a database upgraded from a generation without
/// `tuple_code`. No tenant id starts with `*|`, and it has no `tenant_id`, so
/// a tenant purge leaves it.
const LAYOUT_COMPOSITE_TUPLE_AUTO_BLOCKED: &str = "composite_tuple_auto_blocked";
const AUTO_BLOCK_ID: &str = "*|composite_tuple_auto_blocked";
const MARKER_TTL: Duration = Duration::from_secs(30);
/// How long a background check that could not settle the tenant waits
/// before this instance tries the tenant again: an error, an empty or purged
/// tenant, an untrusted generation, the upgrade block (found at the start or
/// after the writes), a panic or a cancelled task.
const COVERAGE_RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// How many times the background check tries to delete what it wrote once
/// it finds the upgrade block, before reporting the error.
const BLOCK_REMOVAL_ATTEMPTS: u32 = 3;
/// Background coverage checks that run at once on one instance: each scans a
/// whole tenant, so the others queue rather than compete with searches.
const MAX_CONCURRENT_COVERAGE_CHECKS: usize = 1;

fn tenant_marker_id(tenant_id: &str) -> String {
    format!("{tenant_id}|{LAYOUT_COMPOSITE_TUPLE_CODE}")
}

fn unstamped_result_id(tenant_id: &str) -> String {
    format!("{tenant_id}|{LAYOUT_COMPOSITE_TUPLE_UNSTAMPED}")
}

fn type_marker_id(tenant_id: &str, resource_type: &str) -> String {
    format!("{tenant_id}|{resource_type}|{LAYOUT_COMPOSITE_TUPLE_CODE}")
}

/// Whether markers can be trusted under the recorded `search_index`
/// generation (`None`: never recorded).
fn markers_trusted(recorded_generation: Option<i32>) -> bool {
    recorded_generation.is_some_and(|generation| generation >= COMPOSITE_TUPLE_GENERATION)
}

/// Whether the block document [`AUTO_BLOCK_ID`] still stops the background
/// check at `now`: while `blocked_at + grace_hours > now`. A block without a
/// `blocked_at` date (an operator's hand-written block) and any block under a
/// grace of `0` never expire.
///
/// `now` is this instance's clock and `blocked_at` the clock of the instance
/// that wrote the block, not the MongoDB server's: a skew between them only
/// moves the expiry by that much, against a grace counted in hours.
fn block_in_force(
    blocked_at: Option<mongodb::bson::DateTime>,
    grace_hours: u64,
    now: mongodb::bson::DateTime,
) -> bool {
    let Some(blocked_at) = blocked_at else {
        return true;
    };
    if grace_hours == 0 {
        return true;
    }
    let grace_ms = i64::try_from(grace_hours.saturating_mul(3_600_000)).unwrap_or(i64::MAX);
    blocked_at.timestamp_millis().saturating_add(grace_ms) > now.timestamp_millis()
}

/// Whether the block document `block` (read with its `blocked_at`) is in
/// force under `grace_hours` now; logs once per `blocked_at` value on this
/// instance when it is found expired. A `blocked_at` that is not a date reads
/// as absent: the block stays.
fn block_doc_in_force(block: &mongodb::bson::RawDocument, grace_hours: u64) -> bool {
    let blocked_at = block.get_datetime("blocked_at").ok();
    if block_in_force(blocked_at, grace_hours, mongodb::bson::DateTime::now()) {
        return true;
    }
    static LOGGED_BLOCKED_AT: std::sync::atomic::AtomicI64 =
        std::sync::atomic::AtomicI64::new(i64::MIN);
    if let Some(blocked_at) = blocked_at
        && LOGGED_BLOCKED_AT.swap(
            blocked_at.timestamp_millis(),
            std::sync::atomic::Ordering::Relaxed,
        ) != blocked_at.timestamp_millis()
    {
        tracing::info!(
            blocked_at = %blocked_at,
            grace_hours,
            "`{AUTO_BLOCK_ID}` has expired (HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS): \
             background tuple_code checks run again; the document is left in place"
        );
    }
    false
}

/// Called by the `search_index` builder right before it records
/// [`COMPOSITE_TUPLE_GENERATION`] or later over `recorded`, the generation it
/// read for that record: a database recorded below it (or never recorded) was
/// last booted by a binary that writes rows without `tuple_code`, or has not
/// finished a build of this one, so every marker goes. Deciding from the same
/// read the record replaces leaves no window in which an older binary records
/// its generation and writes rows the markers would then cover. An error is
/// returned, not logged: the builder must not record a generation that trusts
/// markers it could not delete. The tenants they held need a `$reindex` to
/// use `idx_search_composite_tuple_qty` again.
///
/// A database recorded at a lower generation (an upgrade, or a return after a
/// rollback) also gets the block document [`AUTO_BLOCK_ID`], with a fresh
/// `blocked_at`: instances of the older binary may still be writing rows
/// without `tuple_code`, so no tenant is marked by the background check until
/// the block expires ([`block_in_force`]) or an operator deletes it. A
/// database never recorded (`None`, a new one) gets none. Negative results are
/// left in place: they only keep pair validation.
pub(super) async fn drop_untrusted_tuple_markers(
    db: &mongodb::Database,
    recorded: Option<i32>,
) -> StorageResult<()> {
    if markers_trusted(recorded) {
        return Ok(());
    }
    if let Some(generation) = recorded {
        db.collection::<Document>(LAYOUT_COLLECTION)
            .update_one(
                doc! { "_id": AUTO_BLOCK_ID },
                doc! { "$set": {
                    "layout": LAYOUT_COMPOSITE_TUPLE_AUTO_BLOCKED,
                    "recorded_generation": generation,
                    "blocked_at": mongodb::bson::DateTime::now(),
                } },
            )
            .upsert(true)
            .await
            .map_err(|e| {
                super::storage::internal_error(format!(
                    "Failed to block the background tuple_code check before recording \
                     generation {COMPOSITE_TUPLE_GENERATION}: {e}"
                ))
            })?;
        tracing::info!(
            recorded_generation = generation,
            "upgraded from a search_index generation without tuple_code: background \
             tuple_code checks stay off until `{AUTO_BLOCK_ID}` in `{LAYOUT_COLLECTION}` \
             expires (HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS after its blocked_at, \
             default 24; 0 = never) or is deleted (once no older instance runs); `$reindex` \
             still marks each tenant"
        );
    }
    let deleted = db
        .collection::<Document>(LAYOUT_COLLECTION)
        .delete_many(doc! { "layout": LAYOUT_COMPOSITE_TUPLE_CODE })
        .await
        .map_err(|e| {
            super::storage::internal_error(format!(
                "Failed to remove the tuple_code markers before recording generation \
                 {COMPOSITE_TUPLE_GENERATION}: {e}"
            ))
        })?;
    if deleted.deleted_count > 0 {
        tracing::warn!(
            recorded_generation = ?recorded,
            markers = deleted.deleted_count,
            "search_index was last recorded below generation {COMPOSITE_TUPLE_GENERATION}, so \
             rows without tuple_code may exist: removed the tuple_code markers; token+quantity \
             composite searches use pair validation until `$reindex` rebuilds each tenant or, \
             once `{AUTO_BLOCK_ID}` expires or is deleted, the background check marks it"
        );
    } else if recorded.is_some() {
        tracing::info!(
            recorded_generation = ?recorded,
            "token+quantity composite searches use pair validation until `$reindex` \
             rebuilds each tenant or, once `{AUTO_BLOCK_ID}` expires or is deleted, the \
             background check marks it (rows written before generation {COMPOSITE_TUPLE_GENERATION} \
             have no tuple_code)"
        );
    }
    Ok(())
}

/// What `search_layout` says about the `tuple_code` of one tenant and type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TupleCoverage {
    /// A trusted marker: the tuple path may serve the search.
    Complete,
    /// Pair validation, and no background check: a negative result, the
    /// upgrade block, a marker under an untrusted generation, or an error.
    KnownIncomplete,
    /// Nothing recorded: pair validation, and a background check may settle it.
    Unknown,
}

/// What one read of `search_layout` found for a tenant and type, before the
/// generation is applied to a marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutFound {
    Marker,
    Negative,
    Blocked,
    Nothing,
}

/// Classifies the `_id`s one read returned. A marker wins over a negative
/// result (a `$reindex` that marked the tenant while a background check wrote
/// its negative), and both over the database-wide block.
fn classify_layout(found: &HashSet<String>, tenant_id: &str, resource_type: &str) -> LayoutFound {
    if found.contains(&tenant_marker_id(tenant_id))
        || found.contains(&type_marker_id(tenant_id, resource_type))
    {
        LayoutFound::Marker
    } else if found.contains(&unstamped_result_id(tenant_id)) {
        LayoutFound::Negative
    } else if found.contains(AUTO_BLOCK_ID) {
        LayoutFound::Blocked
    } else {
        LayoutFound::Nothing
    }
}

/// Per tenant and type TTL cache of the [`TupleCoverage`] read.
#[derive(Default)]
pub(super) struct MarkerCache(
    parking_lot::Mutex<HashMap<(String, String), (Instant, TupleCoverage)>>,
);

impl MarkerCache {
    fn get(&self, tenant_id: &str, resource_type: &str) -> Option<TupleCoverage> {
        let map = self.0.lock();
        map.get(&(tenant_id.to_string(), resource_type.to_string()))
            .filter(|(at, _)| at.elapsed() < MARKER_TTL)
            .map(|(_, coverage)| *coverage)
    }

    fn put(&self, tenant_id: &str, resource_type: &str, coverage: TupleCoverage) {
        self.0.lock().insert(
            (tenant_id.to_string(), resource_type.to_string()),
            (Instant::now(), coverage),
        );
    }

    fn forget_tenant(&self, tenant_id: &str) {
        self.0.lock().retain(|(tenant, _), _| tenant != tenant_id);
    }
}

/// The background coverage checks of this instance: at most one per tenant at
/// a time, one running on the instance while the others queue for its slot
/// ([`MAX_CONCURRENT_COVERAGE_CHECKS`]), and none for a tenant whose last
/// check could not settle it until [`COVERAGE_RETRY_AFTER`] has passed.
pub(super) struct CoverageChecks {
    state: parking_lot::Mutex<CoverageCheckState>,
    /// Woken each time a check ends; see [`Self::settled`].
    idle: tokio::sync::Notify,
    /// The running slots; a claimed check waits for one before its first read.
    slots: Arc<tokio::sync::Semaphore>,
}

impl Default for CoverageChecks {
    fn default() -> Self {
        Self {
            state: parking_lot::Mutex::default(),
            idle: tokio::sync::Notify::new(),
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_COVERAGE_CHECKS)),
        }
    }
}

#[derive(Default)]
struct CoverageCheckState {
    running: HashSet<String>,
    retry_at: HashMap<String, Instant>,
}

impl CoverageChecks {
    /// Claims the check of `tenant_id`, or `None` when one is running or the
    /// tenant waits for its retry. The guard releases it when dropped, also
    /// when the task panics or is cancelled; unless the check marked it
    /// settled, the tenant then waits [`COVERAGE_RETRY_AFTER`].
    fn begin(self: &Arc<Self>, tenant_id: &str) -> Option<CoverageCheckGuard> {
        let mut state = self.state.lock();
        if state
            .retry_at
            .get(tenant_id)
            .is_some_and(|at| Instant::now() < *at)
        {
            return None;
        }
        if !state.running.insert(tenant_id.to_string()) {
            return None;
        }
        state.retry_at.remove(tenant_id);
        Some(CoverageCheckGuard {
            checks: Arc::clone(self),
            tenant_id: tenant_id.to_string(),
            settled: false,
        })
    }

    /// Forgets the retry wait of `tenant_id` (a purge or a `$reindex` changed
    /// what a check would find).
    fn forget_tenant(&self, tenant_id: &str) {
        self.state.lock().retry_at.remove(tenant_id);
    }

    fn running(&self) -> usize {
        self.state.lock().running.len()
    }

    /// Returns once no check is running.
    async fn settled(&self) {
        loop {
            let mut idle = std::pin::pin!(self.idle.notified());
            // Registered before the read, so a check that ends in between
            // still wakes this wait.
            idle.as_mut().enable();
            if self.running() == 0 {
                return;
            }
            idle.await;
        }
    }
}

struct CoverageCheckGuard {
    checks: Arc<CoverageChecks>,
    tenant_id: String,
    /// Set when the check settled the tenant (marker, negative result, or
    /// already recorded); otherwise the drop makes the tenant wait
    /// [`COVERAGE_RETRY_AFTER`], also after a panic or a cancelled task.
    settled: bool,
}

impl Drop for CoverageCheckGuard {
    fn drop(&mut self) {
        {
            let mut state = self.checks.state.lock();
            state.running.remove(&self.tenant_id);
            if !self.settled {
                state.retry_at.insert(
                    self.tenant_id.clone(),
                    Instant::now() + COVERAGE_RETRY_AFTER,
                );
            }
        }
        self.checks.idle.notify_waiters();
    }
}

/// How a background coverage check ended.
#[derive(Debug, PartialEq, Eq)]
enum CoverageCheckOutcome {
    /// The tenant marker was written and kept.
    Marked,
    /// The negative result was written and kept, naming these types.
    Unstamped(Vec<String>),
    /// What it wrote was removed again: the tenant holds no resource (empty,
    /// or purged while the check ran).
    TenantGone,
    /// The recorded generation does not trust markers.
    Untrusted(Option<i32>),
    /// The database carries [`AUTO_BLOCK_ID`]: found at the start, or after
    /// the writes, with what was written removed.
    Blocked,
    /// `search_layout` already held the tenant marker or the negative result
    /// when the check got its slot (another instance or a `$reindex`).
    AlreadySettled,
}

impl MongoBackend {
    /// Whether every token+quantity quantity row of `resource_type` in
    /// `tenant_id` carries `tuple_code`.
    ///
    /// When `search_layout` records nothing for the tenant, this answers
    /// `false` at once and starts a background coverage check
    /// ([`Self::spawn_composite_coverage_check`]); the search is not delayed.
    pub(super) async fn composite_tuple_codes_complete(
        &self,
        tenant_id: &str,
        resource_type: &str,
    ) -> bool {
        match self
            .composite_tuple_coverage(tenant_id, resource_type)
            .await
        {
            TupleCoverage::Complete => true,
            TupleCoverage::KnownIncomplete => false,
            TupleCoverage::Unknown => {
                self.spawn_composite_coverage_check(tenant_id);
                false
            }
        }
    }

    /// The cached [`TupleCoverage`] of `tenant_id` and `resource_type`, or one
    /// read of `search_layout` (plus a read of the generation when it finds a
    /// marker). An error reads as [`TupleCoverage::KnownIncomplete`].
    async fn composite_tuple_coverage(
        &self,
        tenant_id: &str,
        resource_type: &str,
    ) -> TupleCoverage {
        if let Some(cached) = self.composite_marker_cache.get(tenant_id, resource_type) {
            return cached;
        }
        let coverage = match self.get_database().await {
            Ok(db) => read_tuple_coverage(
                &db,
                tenant_id,
                resource_type,
                self.config().composite_tuple_auto_block_hours,
            )
            .await
            .unwrap_or(TupleCoverage::KnownIncomplete),
            Err(_) => TupleCoverage::KnownIncomplete,
        };
        self.composite_marker_cache
            .put(tenant_id, resource_type, coverage);
        coverage
    }

    /// Starts the background coverage check of `tenant_id` unless it is
    /// turned off, search runs elsewhere, a check of the tenant is running on
    /// this instance, or its last one could not settle it recently. The claim
    /// is taken before this returns, so a caller that then waits for
    /// [`Self::wait_for_composite_coverage_checks`] sees the check.
    fn spawn_composite_coverage_check(&self, tenant_id: &str) {
        if !self.config().composite_tuple_auto_check || self.is_search_offloaded() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(mut guard) = self.composite_coverage_checks.begin(tenant_id) else {
            return;
        };
        let backend = self.clone();
        runtime.spawn(async move {
            let Ok(_slot) = Arc::clone(&backend.composite_coverage_checks.slots)
                .acquire_owned()
                .await
            else {
                return;
            };
            let tenant_id = guard.tenant_id.clone();
            let outcome = backend.check_composite_coverage(&tenant_id).await;
            match &outcome {
                Ok(CoverageCheckOutcome::Marked) => tracing::info!(
                    tenant_id,
                    "every token+quantity composite quantity row of the tenant carries \
                     tuple_code: recorded the tuple_code marker without `$reindex`"
                ),
                Ok(CoverageCheckOutcome::Unstamped(types)) => tracing::info!(
                    tenant_id,
                    resource_types = ?types,
                    "the tenant holds token+quantity composite quantity rows without \
                     tuple_code: its composite searches keep pair validation until \
                     `$reindex` rebuilds it"
                ),
                Ok(CoverageCheckOutcome::TenantGone) => tracing::debug!(
                    tenant_id,
                    "tuple_code coverage check: the tenant holds no resource"
                ),
                Ok(CoverageCheckOutcome::Untrusted(recorded)) => tracing::debug!(
                    tenant_id,
                    recorded_generation = ?recorded,
                    "tuple_code coverage check skipped: generation below \
                     {COMPOSITE_TUPLE_GENERATION}"
                ),
                Ok(CoverageCheckOutcome::Blocked) => tracing::debug!(
                    tenant_id,
                    "tuple_code coverage check skipped: `{AUTO_BLOCK_ID}` is present and has \
                     not expired"
                ),
                Ok(CoverageCheckOutcome::AlreadySettled) => tracing::debug!(
                    tenant_id,
                    "tuple_code coverage check skipped: search_layout already records the tenant"
                ),
                Err(e) => tracing::warn!(
                    tenant_id,
                    error = %e,
                    "tuple_code coverage check failed: the tenant keeps pair validation"
                ),
            }
            guard.settled = matches!(
                outcome,
                Ok(CoverageCheckOutcome::Marked
                    | CoverageCheckOutcome::Unstamped(_)
                    | CoverageCheckOutcome::AlreadySettled)
            );
            drop(guard);
        });
    }

    /// The background check of `tenant_id`, run once it holds its slot: one
    /// read of `search_layout` for the upgrade block and for a marker or
    /// negative result recorded while it queued; then the coverage check of a
    /// `$reindex` over every type, then the tenant marker or the negative
    /// result. After the writes it reads the block again (removing them when
    /// it appeared, [`remove_markers_written_under_the_block`]) and the
    /// tenant's resources against a concurrent tenant purge (#2310). Writes
    /// nothing under an untrusted generation or the upgrade block.
    async fn check_composite_coverage(
        &self,
        tenant_id: &str,
    ) -> StorageResult<CoverageCheckOutcome> {
        let db = self.get_database().await?;
        let recorded = super::schema::get_search_index_generation(&db).await?;
        if !markers_trusted(recorded) {
            return Ok(CoverageCheckOutcome::Untrusted(recorded));
        }
        let grace_hours = self.config().composite_tuple_auto_block_hours;
        let found = read_layout_ids(
            &db,
            vec![
                tenant_marker_id(tenant_id),
                unstamped_result_id(tenant_id),
                AUTO_BLOCK_ID.to_string(),
            ],
            grace_hours,
        )
        .await?;
        if found.contains(AUTO_BLOCK_ID) {
            return Ok(CoverageCheckOutcome::Blocked);
        }
        if !found.is_empty() {
            self.composite_marker_cache.forget_tenant(tenant_id);
            return Ok(CoverageCheckOutcome::AlreadySettled);
        }
        let mut written = Vec::new();
        let checked = self
            .write_verified_markers(&db, tenant_id, ReindexCoverage::Tenant, &mut written)
            .await;
        let checked = match checked {
            Ok(unstamped) if !unstamped.is_empty() => {
                let id = unstamped_result_id(tenant_id);
                // Listed before the write: a failed write may still land.
                written.push(id.clone());
                self.upsert_unstamped_result(&db, id, tenant_id, &unstamped)
                    .await
                    .map(|()| unstamped)
            }
            other => other,
        };
        // Also after a failed write: the documents written before it count.
        let blocked =
            remove_markers_written_under_the_block(&db, tenant_id, &written, grace_hours).await;
        let settled = remove_markers_of_a_purged_tenant(&db, tenant_id, &written).await;
        self.composite_marker_cache.forget_tenant(tenant_id);
        let unstamped = checked?;
        if blocked? {
            return Ok(CoverageCheckOutcome::Blocked);
        }
        if settled? {
            return Ok(CoverageCheckOutcome::TenantGone);
        }
        Ok(if unstamped.is_empty() {
            CoverageCheckOutcome::Marked
        } else {
            CoverageCheckOutcome::Unstamped(unstamped)
        })
    }

    /// Returns once no background coverage check of this instance is running.
    /// For tests: a search that started one has claimed it before it returns.
    #[doc(hidden)]
    pub async fn wait_for_composite_coverage_checks(&self) {
        self.composite_coverage_checks.settled().await;
    }

    /// Holds the running slot of the background coverage checks until the
    /// permit drops. For tests: checks claimed meanwhile queue before their
    /// first read.
    #[doc(hidden)]
    pub async fn hold_composite_coverage_check_slot(&self) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(&self.composite_coverage_checks.slots)
            .acquire_owned()
            .await
            .expect("the coverage check slots are never closed")
    }

    /// Records that every row of `coverage` in `tenant_id` now carries
    /// `tuple_code`, after checking it: a scope that still holds a quantity row
    /// the planner would miss (written during the `$reindex` by an older
    /// instance, or by a path that does not stamp) gets no marker, with a
    /// warning. For a run over every type that means no tenant marker at all.
    ///
    /// A tenant purge can run, on any instance, before or while the run's
    /// hook writes, and would leave the marker behind for a tenant id that
    /// may be reused. [`remove_markers_of_a_purged_tenant`] settles that once
    /// the markers are written.
    ///
    /// A run that reaches this hook (no error, whole types) also deletes the
    /// tenant's negative result of a background check: the rows it found may
    /// have been rebuilt, so the next composite search may check again.
    pub(super) async fn record_composite_tuple_codes_complete(
        &self,
        tenant_id: &str,
        coverage: ReindexCoverage<'_>,
    ) -> StorageResult<()> {
        let db = self.get_database().await?;
        let mut written = Vec::new();
        let wrote = self
            .write_verified_markers(&db, tenant_id, coverage, &mut written)
            .await
            .map(|unstamped| {
                if !unstamped.is_empty() {
                    warn_unstamped(tenant_id, &unstamped);
                }
            });
        // Also after a failed write: the markers written before it count.
        let settled = remove_markers_of_a_purged_tenant(&db, tenant_id, &written)
            .await
            .map(|_| ());
        let cleared = db
            .collection::<Document>(LAYOUT_COLLECTION)
            .delete_one(doc! { "_id": unstamped_result_id(tenant_id) })
            .await
            .map(|_| ())
            .map_err(|e| {
                super::storage::internal_error(format!(
                    "Failed to remove the negative tuple_code result: {e}"
                ))
            });
        self.composite_marker_cache.forget_tenant(tenant_id);
        self.composite_coverage_checks.forget_tenant(tenant_id);
        wrote.and(settled).and(cleared)
    }

    /// The marker writes of [`Self::record_composite_tuple_codes_complete`]
    /// and of the background check, each after its scope was checked;
    /// `written` collects their ids. Returns the types of the scope that hold
    /// quantity rows the tuple path would miss (for [`ReindexCoverage::Tenant`],
    /// a non-empty list means no tenant marker); the caller reports them.
    async fn write_verified_markers(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        coverage: ReindexCoverage<'_>,
        written: &mut Vec<String>,
    ) -> StorageResult<Vec<String>> {
        match coverage {
            ReindexCoverage::Tenant => {
                let mut unstamped = Vec::new();
                for (resource_type, params) in self.token_quantity_params(tenant_id, None) {
                    if has_unstamped_quantity_rows(db, tenant_id, &resource_type, &params).await? {
                        unstamped.push(resource_type);
                    }
                }
                if unstamped.is_empty() {
                    // Listed before the write: a failed write may still land.
                    written.push(tenant_marker_id(tenant_id));
                    self.upsert_layout_marker(db, tenant_marker_id(tenant_id), tenant_id, None)
                        .await?;
                }
                Ok(unstamped)
            }
            ReindexCoverage::Types(types) => {
                let checked = self.token_quantity_params(tenant_id, Some(types));
                let mut unstamped = Vec::new();
                for resource_type in types {
                    let params = checked
                        .iter()
                        .find(|(checked_type, _)| checked_type == resource_type)
                        .map_or(&[][..], |(_, params)| params.as_slice());
                    if has_unstamped_quantity_rows(db, tenant_id, resource_type, params).await? {
                        unstamped.push(resource_type.clone());
                        continue;
                    }
                    let id = type_marker_id(tenant_id, resource_type);
                    written.push(id.clone());
                    self.upsert_layout_marker(db, id, tenant_id, Some(resource_type))
                        .await?;
                }
                Ok(unstamped)
            }
        }
    }

    /// The codes of the two-component token+quantity composites of each
    /// resource type (of `types`, or of every registered type), types without
    /// one left out: the parameters the planner reads through `tuple_code`.
    fn token_quantity_params(
        &self,
        tenant_id: &str,
        types: Option<&[String]>,
    ) -> Vec<(String, Vec<String>)> {
        let registry = self.tenant_registry(tenant_id);
        let registry = registry.read();
        let types = types.map_or_else(|| registry.resource_types(), <[String]>::to_vec);
        types
            .into_iter()
            .filter_map(|resource_type| {
                let params: Vec<String> = registry
                    .get_all_params(&resource_type)
                    .iter()
                    .filter(|param| {
                        param.param_type == SearchParamType::Composite
                            && matches!(
                                param.component.as_deref(),
                                Some([token, quantity])
                                    if registry.get_by_url(&token.definition)
                                        .is_some_and(|d| d.param_type == SearchParamType::Token)
                                    && registry.get_by_url(&quantity.definition)
                                        .is_some_and(|d| d.param_type == SearchParamType::Quantity)
                            )
                    })
                    .map(|param| param.code.clone())
                    .collect();
                (!params.is_empty()).then_some((resource_type, params))
            })
            .collect()
    }

    /// Deletes the markers and the negative result of `tenant_id` (tenant
    /// purge).
    pub(super) async fn purge_composite_tuple_markers(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
    ) -> StorageResult<()> {
        db.collection::<Document>(LAYOUT_COLLECTION)
            .delete_many(doc! { "tenant_id": tenant_id })
            .await
            .map_err(|e| {
                super::storage::internal_error(format!("Failed to purge layout markers: {e}"))
            })?;
        self.composite_marker_cache.forget_tenant(tenant_id);
        self.composite_coverage_checks.forget_tenant(tenant_id);
        Ok(())
    }

    /// Writes the negative result of a background check of `tenant_id`.
    async fn upsert_unstamped_result(
        &self,
        db: &mongodb::Database,
        id: String,
        tenant_id: &str,
        resource_types: &[String],
    ) -> StorageResult<()> {
        db.collection::<Document>(LAYOUT_COLLECTION)
            .update_one(
                doc! { "_id": id },
                doc! { "$set": {
                    "tenant_id": tenant_id,
                    "resource_type": mongodb::bson::Bson::Null,
                    "layout": LAYOUT_COMPOSITE_TUPLE_UNSTAMPED,
                    "resource_types": resource_types,
                    "checked_at": mongodb::bson::DateTime::now(),
                } },
            )
            .upsert(true)
            .await
            .map_err(|e| {
                super::storage::internal_error(format!(
                    "Failed to write the negative tuple_code result: {e}"
                ))
            })?;
        Ok(())
    }

    async fn upsert_layout_marker(
        &self,
        db: &mongodb::Database,
        id: String,
        tenant_id: &str,
        resource_type: Option<&str>,
    ) -> StorageResult<()> {
        db.collection::<Document>(LAYOUT_COLLECTION)
            .update_one(
                doc! { "_id": id },
                doc! { "$set": {
                    "tenant_id": tenant_id,
                    "resource_type": resource_type,
                    "layout": LAYOUT_COMPOSITE_TUPLE_CODE,
                    "complete_at": mongodb::bson::DateTime::now(),
                } },
            )
            .upsert(true)
            .await
            .map_err(|e| {
                super::storage::internal_error(format!("Failed to write layout marker: {e}"))
            })?;
        Ok(())
    }
}

/// One read of the four `search_layout` documents that decide the
/// [`TupleCoverage`] of `tenant_id` and `resource_type`, and of the recorded
/// generation when a marker is among them. An expired block
/// ([`block_in_force`] under `block_grace_hours`) reads as absent.
async fn read_tuple_coverage(
    db: &mongodb::Database,
    tenant_id: &str,
    resource_type: &str,
    block_grace_hours: u64,
) -> StorageResult<TupleCoverage> {
    let found = read_layout_ids(
        db,
        vec![
            tenant_marker_id(tenant_id),
            type_marker_id(tenant_id, resource_type),
            unstamped_result_id(tenant_id),
            AUTO_BLOCK_ID.to_string(),
        ],
        block_grace_hours,
    )
    .await?;
    Ok(match classify_layout(&found, tenant_id, resource_type) {
        LayoutFound::Marker => {
            if markers_trusted(super::schema::get_search_index_generation(db).await?) {
                TupleCoverage::Complete
            } else {
                TupleCoverage::KnownIncomplete
            }
        }
        LayoutFound::Negative | LayoutFound::Blocked => TupleCoverage::KnownIncomplete,
        LayoutFound::Nothing => TupleCoverage::Unknown,
    })
}

/// Which of the `search_layout` documents `ids` exist: one read. The block
/// [`AUTO_BLOCK_ID`] counts only while it is in force under
/// `block_grace_hours` ([`block_in_force`]); an expired one is left out.
async fn read_layout_ids(
    db: &mongodb::Database,
    ids: Vec<String>,
    block_grace_hours: u64,
) -> StorageResult<HashSet<String>> {
    let read_error = |e: mongodb::error::Error| {
        super::storage::internal_error(format!("Failed to read the tuple_code markers: {e}"))
    };
    let mut cursor = db
        .collection::<Document>(LAYOUT_COLLECTION)
        .find(doc! { "_id": { "$in": ids } })
        .projection(doc! { "_id": 1, "blocked_at": 1 })
        .await
        .map_err(read_error)?;
    let mut found = HashSet::new();
    while cursor.advance().await.map_err(read_error)? {
        let current = cursor.current();
        if let Ok(id) = current.get_str("_id") {
            if id == AUTO_BLOCK_ID && !block_doc_in_force(current, block_grace_hours) {
                continue;
            }
            found.insert(id.to_string());
        }
    }
    Ok(found)
}

/// Whether `resource_type` of `tenant_id` holds a quantity row of one of the
/// token+quantity composites `params` without `tuple_code` whose group has a
/// token row with a code: a row the tuple path would miss. A group whose token
/// rows carry no code (a `CodeableConcept` with only `text`) is legitimately
/// left unstamped and is not counted.
///
/// Cost: the first stage reads `idx_search_quantity_v2` over
/// `(tenant_id, resource_type, param_name)` and fetches each quantity row of
/// those parameters to test `tuple_code` (no index can find an absent field
/// under the partial `idx_search_composite_tuple_qty`); each unstamped row then
/// costs one point lookup on `idx_search_composite`, and the first one with a
/// coded token row ends the scan. So at most one document read per composite
/// quantity value of the scope, on two routes:
/// * the `$reindex` hook, once per completed run that just rewrote every one
///   of those rows: a fraction of the reindex itself;
/// * the background check, once per tenant the planner finds unrecorded, one
///   at a time per instance; a clean tenant is the worst case (nothing stops
///   the scan early), and it is then marked, so the scan does not repeat
///   until a purge or a rollback deletes the marker.
///
/// The aggregate carries the comment `hfs:composite_tuple_coverage_check`, so
/// the profiler and `currentOp` name it.
async fn has_unstamped_quantity_rows(
    db: &mongodb::Database,
    tenant_id: &str,
    resource_type: &str,
    params: &[String],
) -> StorageResult<bool> {
    if params.is_empty() {
        return Ok(false);
    }
    let pipeline = vec![
        doc! { "$match": {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "param_name": { "$in": params },
            "value_quantity_value": { "$exists": true },
            "composite_group": { "$exists": true },
            TUPLE_CODE_FIELD: { "$exists": false },
        } },
        doc! { "$lookup": {
            "from": SEARCH_INDEX_COLLECTION,
            "let": {
                "id": "$resource_id",
                "param": "$param_name",
                "group": "$composite_group",
            },
            "pipeline": [
                { "$match": {
                    "tenant_id": tenant_id,
                    "resource_type": resource_type,
                    "value_token_code": { "$exists": true },
                    "$expr": { "$and": [
                        { "$eq": ["$resource_id", "$$id"] },
                        { "$eq": ["$param_name", "$$param"] },
                        { "$eq": ["$composite_group", "$$group"] },
                    ] },
                } },
                { "$limit": 1 },
                { "$project": { "_id": 1 } },
            ],
            "as": "token",
        } },
        doc! { "$match": { "token.0": { "$exists": true } } },
        doc! { "$limit": 1 },
        doc! { "$project": { "_id": 1 } },
    ];
    let mut cursor = db
        .collection::<Document>(SEARCH_INDEX_COLLECTION)
        .aggregate(pipeline)
        .comment("hfs:composite_tuple_coverage_check")
        .await
        .map_err(|e| {
            super::storage::internal_error(format!("Failed to check tuple_code coverage: {e}"))
        })?;
    cursor.advance().await.map_err(|e| {
        super::storage::internal_error(format!("Failed to check tuple_code coverage: {e}"))
    })
}

/// Removes the markers just `written` for `tenant_id` when the tenant holds no
/// document in `resources` any more: a tenant purge ran, and nothing else will
/// delete them.
///
/// The read comes after the marker writes, the same proof a `$reindex` page
/// and a `$bulk-submit` batch use against a purge (#2310).
/// `purge_tenant_data` deletes the tenant's `resources` before its markers. A
/// read that finds any document of the tenant ran before that delete was done,
/// so the marker writes before it ran before the delete of the markers, which
/// removes them. A read that finds nothing removes them here. Read on the
/// primary with read concern `local` (see
/// [`super::bulk_submit::primary_selection`]).
///
/// A tenant that is simply empty loses its marker too. That only costs it the
/// tuple path until its next `$reindex` or background check; pair validation
/// is correct.
///
/// Returns whether it removed them.
async fn remove_markers_of_a_purged_tenant(
    db: &mongodb::Database,
    tenant_id: &str,
    written: &[String],
) -> StorageResult<bool> {
    if written.is_empty() {
        return Ok(false);
    }
    let present = db
        .collection::<Document>(MongoBackend::RESOURCES_COLLECTION)
        .find_one(doc! { "tenant_id": tenant_id })
        .projection(doc! { "_id": 1 })
        .selection_criteria(super::bulk_submit::primary_selection())
        .read_concern(mongodb::options::ReadConcern::local())
        .await
        .map_err(|e| {
            super::storage::internal_error(format!(
                "Failed to check the tenant before keeping its tuple_code markers: {e}"
            ))
        });
    // An unanswered read is treated as a purge: dropping a marker is safe.
    if matches!(present, Ok(Some(_))) {
        return Ok(false);
    }
    db.collection::<Document>(LAYOUT_COLLECTION)
        .delete_many(doc! { "_id": { "$in": written } })
        .await
        .map_err(|e| {
            super::storage::internal_error(format!(
                "Failed to remove the tuple_code markers of a purged tenant: {e}"
            ))
        })?;
    tracing::info!(
        tenant_id,
        markers = ?written,
        "found no resource of the tenant after writing its tuple_code layout (a tenant purge \
         ran) or could not check: removed what was written"
    );
    present.map(|_| true)
}

/// Removes the markers and the negative result just `written` for `tenant_id`
/// when the database now carries [`AUTO_BLOCK_ID`] in force under
/// `block_grace_hours` ([`block_in_force`]): an upgrade from a generation
/// without `tuple_code` booted while the background check ran.
///
/// The read comes after the writes, the shape of
/// [`remove_markers_of_a_purged_tenant`]. The `search_index` builder
/// ([`drop_untrusted_tuple_markers`]) and an operator both write the block
/// before they delete markers. A re-read that misses the block ran before the
/// block was written, so the marker write before it ran before the builder's
/// delete of the markers, which removes it. A re-read that sees the block
/// removes the marker here. Read on the primary with read concern `local`
/// (see [`super::bulk_submit::primary_selection`]).
///
/// The proof is about markers: the builder deletes only those. A negative
/// result written after a re-read that missed the block stays; it only keeps
/// pair validation.
///
/// A re-read that finds the block expired keeps what was written: the builder
/// writes the block with a fresh `blocked_at` right before its delete, so an
/// expired block was written (and the markers of that upgrade deleted) a full
/// grace ago, the time this setting grants the older instances to be gone. A
/// grace of `0` never expires, so there is no zero-length window.
///
/// Returns whether it removed them; an unanswered read removes them and
/// returns the error. The delete is tried [`BLOCK_REMOVAL_ATTEMPTS`] times,
/// since a marker wins over the block when searches read the layout.
async fn remove_markers_written_under_the_block(
    db: &mongodb::Database,
    tenant_id: &str,
    written: &[String],
    block_grace_hours: u64,
) -> StorageResult<bool> {
    if written.is_empty() {
        return Ok(false);
    }
    let present = db
        .collection::<mongodb::bson::RawDocumentBuf>(LAYOUT_COLLECTION)
        .find_one(doc! { "_id": AUTO_BLOCK_ID })
        .projection(doc! { "_id": 1, "blocked_at": 1 })
        .selection_criteria(super::bulk_submit::primary_selection())
        .read_concern(mongodb::options::ReadConcern::local())
        .await
        .map_err(|e| {
            super::storage::internal_error(format!(
                "Failed to read the tuple_code check block before keeping the tenant's \
                 tuple_code layout: {e}"
            ))
        });
    // An unanswered read is treated as a block: dropping a marker is safe.
    // An expired block is treated as absent.
    match &present {
        Ok(None) => return Ok(false),
        Ok(Some(block)) if !block_doc_in_force(block, block_grace_hours) => return Ok(false),
        _ => {}
    }
    // A marker wins over the block when searches classify the layout, so a
    // marker this delete fails to remove would be trusted: try a few times
    // before giving up (the error is then logged by the caller).
    let mut attempt = 0;
    loop {
        attempt += 1;
        match db
            .collection::<Document>(LAYOUT_COLLECTION)
            .delete_many(doc! { "_id": { "$in": written } })
            .await
        {
            Ok(_) => break,
            Err(e) if attempt < BLOCK_REMOVAL_ATTEMPTS => {
                tracing::warn!(
                    tenant_id,
                    attempt,
                    error = %e,
                    "could not remove the tuple_code layout written under the check block; \
                     retrying"
                );
                tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
            }
            Err(e) => {
                return Err(super::storage::internal_error(format!(
                    "Failed to remove the tuple_code layout written under the check block \
                     after {attempt} attempts: {e}"
                )));
            }
        }
    }
    tracing::info!(
        tenant_id,
        markers = ?written,
        "found `{AUTO_BLOCK_ID}` after writing the tenant's tuple_code layout (an upgrade \
         booted meanwhile) or could not check: removed what was written"
    );
    present.map(|_| true)
}

fn warn_unstamped(tenant_id: &str, resource_types: &[String]) {
    tracing::warn!(
        tenant_id,
        resource_types = ?resource_types,
        "token+quantity composite quantity rows without tuple_code remain after `$reindex` \
         (an older instance or a raw writer wrote them while it ran): no tuple_code marker \
         recorded for these types, so their composite searches keep pair validation; stop \
         the older instances and run `$reindex` again"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_are_trusted_only_at_or_past_the_tuple_generation() {
        assert!(!markers_trusted(None));
        for generation in 1..COMPOSITE_TUPLE_GENERATION {
            assert!(!markers_trusted(Some(generation)), "{generation}");
        }
        assert!(markers_trusted(Some(COMPOSITE_TUPLE_GENERATION)));
        assert!(markers_trusted(Some(COMPOSITE_TUPLE_GENERATION + 1)));
        // #2394's generation 5 predates `tuple_code`.
        assert!(!markers_trusted(Some(5)));
    }

    /// The hand-written 6 -> 5 rollback script names what this code uses.
    #[test]
    fn the_rollback_script_matches_the_names_in_the_code() {
        let script = include_str!("../../../mongodb/composite-tuple-rollback.mongosh.js");
        assert!(script.contains(&format!(
            "db.{LAYOUT_COLLECTION}.deleteMany({{ layout: \"{LAYOUT_COMPOSITE_TUPLE_CODE}\" }})"
        )));
        let index = super::super::search_index_catalog::COMPOSITE_TUPLE_INDEX;
        assert!(script.contains(&format!(
            "db.{}.dropIndex(\"{index}\")",
            SEARCH_INDEX_COLLECTION
        )));
        assert!(script.contains(&format!(
            "\"search_indexes.generation\": {COMPOSITE_TUPLE_GENERATION} }}"
        )));
        assert!(script.contains(&format!("NumberInt({})", COMPOSITE_TUPLE_GENERATION - 1)));
        assert!(script.contains("process.env.HFS_MONGODB_DATABASE"));
    }

    fn at(millis: i64) -> mongodb::bson::DateTime {
        mongodb::bson::DateTime::from_millis(millis)
    }

    const HOUR_MS: i64 = 3_600_000;

    #[test]
    fn a_block_counts_until_its_grace_has_passed() {
        let now = at(1_000 * HOUR_MS);
        // Fresh, and just inside the grace.
        assert!(block_in_force(Some(now), 24, now));
        assert!(block_in_force(
            Some(at(now.timestamp_millis() - 24 * HOUR_MS + 1)),
            24,
            now
        ));
        // Exactly at, and past, the grace.
        assert!(!block_in_force(
            Some(at(now.timestamp_millis() - 24 * HOUR_MS)),
            24,
            now
        ));
        assert!(!block_in_force(
            Some(at(now.timestamp_millis() - 25 * HOUR_MS)),
            24,
            now
        ));
        assert!(block_in_force(
            Some(at(now.timestamp_millis() - 25 * HOUR_MS)),
            48,
            now
        ));
        // A blocked_at ahead of this clock (skew) still counts.
        assert!(block_in_force(
            Some(at(now.timestamp_millis() + HOUR_MS)),
            1,
            now
        ));
        // A huge grace does not overflow.
        assert!(block_in_force(Some(at(0)), u64::MAX, now));
    }

    #[test]
    fn a_block_without_blocked_at_or_under_grace_zero_never_expires() {
        let now = at(1_000 * HOUR_MS);
        for grace in [0, 1, 24, u64::MAX] {
            assert!(block_in_force(None, grace, now), "{grace}");
        }
        assert!(block_in_force(Some(at(0)), 0, now));
        assert!(block_in_force(Some(at(i64::MIN)), 0, now));
    }

    #[test]
    fn the_block_document_reads_its_blocked_at_date() {
        let fresh = mongodb::bson::rawdoc! {
            "_id": AUTO_BLOCK_ID,
            "blocked_at": mongodb::bson::DateTime::now(),
        };
        assert!(block_doc_in_force(&fresh, 24));
        let old = mongodb::bson::rawdoc! {
            "_id": AUTO_BLOCK_ID,
            "blocked_at": at(mongodb::bson::DateTime::now().timestamp_millis() - 25 * HOUR_MS),
        };
        assert!(!block_doc_in_force(&old, 24));
        assert!(block_doc_in_force(&old, 0));
        assert!(block_doc_in_force(
            &mongodb::bson::rawdoc! { "_id": AUTO_BLOCK_ID },
            24
        ));
        // A blocked_at that is not a date reads as absent: the block stays.
        assert!(block_doc_in_force(
            &mongodb::bson::rawdoc! { "_id": AUTO_BLOCK_ID, "blocked_at": "2020-01-01" },
            24
        ));
    }

    #[test]
    fn marker_ids_keep_tenants_and_types_apart() {
        assert_eq!(tenant_marker_id("t"), "t|composite_tuple_code_v2");
        assert_eq!(
            type_marker_id("t", "Observation"),
            "t|Observation|composite_tuple_code_v2"
        );
        assert_eq!(unstamped_result_id("t"), "t|composite_tuple_unstamped_v2");
        // A tenant named like a type, or like the block, never collides.
        assert_ne!(unstamped_result_id("t"), tenant_marker_id("t"));
        assert_ne!(
            unstamped_result_id("t"),
            type_marker_id("t", "composite_tuple_unstamped_v2")
        );
        assert_eq!(
            AUTO_BLOCK_ID,
            format!("*|{LAYOUT_COMPOSITE_TUPLE_AUTO_BLOCKED}")
        );
        assert_ne!(AUTO_BLOCK_ID, tenant_marker_id("*"));
        assert_ne!(AUTO_BLOCK_ID, unstamped_result_id("*"));
    }

    fn ids(ids: &[String]) -> HashSet<String> {
        ids.iter().cloned().collect()
    }

    #[test]
    fn a_negative_result_or_the_block_never_reads_as_a_marker() {
        let (tenant, rt) = ("t", "Observation");
        assert_eq!(classify_layout(&ids(&[]), tenant, rt), LayoutFound::Nothing);
        assert_eq!(
            classify_layout(&ids(&[unstamped_result_id(tenant)]), tenant, rt),
            LayoutFound::Negative
        );
        assert_eq!(
            classify_layout(&ids(&[AUTO_BLOCK_ID.to_string()]), tenant, rt),
            LayoutFound::Blocked
        );
        assert_eq!(
            classify_layout(
                &ids(&[unstamped_result_id(tenant), AUTO_BLOCK_ID.to_string()]),
                tenant,
                rt
            ),
            LayoutFound::Negative
        );
        // Another tenant's documents say nothing about this one.
        assert_eq!(
            classify_layout(
                &ids(&[tenant_marker_id("u"), unstamped_result_id("u")]),
                tenant,
                rt
            ),
            LayoutFound::Nothing
        );
    }

    #[test]
    fn a_marker_wins_over_a_negative_result_and_the_block() {
        let (tenant, rt) = ("t", "Observation");
        for marker in [tenant_marker_id(tenant), type_marker_id(tenant, rt)] {
            assert_eq!(
                classify_layout(
                    &ids(&[
                        marker.clone(),
                        unstamped_result_id(tenant),
                        AUTO_BLOCK_ID.to_string()
                    ]),
                    tenant,
                    rt
                ),
                LayoutFound::Marker,
                "{marker}"
            );
        }
        // A marker of another type of the tenant does not count.
        assert_eq!(
            classify_layout(&ids(&[type_marker_id(tenant, "Patient")]), tenant, rt),
            LayoutFound::Nothing
        );
    }

    #[test]
    fn the_cache_keeps_the_three_states_per_tenant_and_type() {
        let cache = MarkerCache::default();
        cache.put("t", "Observation", TupleCoverage::Unknown);
        cache.put("t", "Patient", TupleCoverage::Complete);
        cache.put("u", "Observation", TupleCoverage::KnownIncomplete);
        assert_eq!(cache.get("t", "Observation"), Some(TupleCoverage::Unknown));
        assert_eq!(cache.get("t", "Patient"), Some(TupleCoverage::Complete));
        assert_eq!(
            cache.get("u", "Observation"),
            Some(TupleCoverage::KnownIncomplete)
        );
        cache.forget_tenant("t");
        assert_eq!(cache.get("t", "Observation"), None);
        assert_eq!(
            cache.get("u", "Observation"),
            Some(TupleCoverage::KnownIncomplete)
        );
    }

    #[test]
    fn one_check_per_tenant_at_a_time() {
        let checks = Arc::new(CoverageChecks::default());
        let first = checks.begin("t").expect("first claim");
        assert!(checks.begin("t").is_none(), "second claim while running");
        let other = checks.begin("u").expect("another tenant");
        assert_eq!(checks.running(), 2);
        let mut first = first;
        first.settled = true;
        drop(first);
        assert_eq!(checks.running(), 1);
        assert!(checks.begin("t").is_some(), "claim after the first ended");
        drop(other);
    }

    #[test]
    fn a_check_that_did_not_settle_waits_for_its_retry() {
        let checks = Arc::new(CoverageChecks::default());
        // Dropped unsettled: an error, a panic or a cancelled task.
        drop(checks.begin("t"));
        assert!(checks.begin("t").is_none(), "within the retry wait");
        let mut other = checks.begin("u").expect("other tenants are not held");
        other.settled = true;
        drop(other);
        assert!(checks.begin("u").is_some(), "a settled check sets no wait");
        // A `$reindex` or a purge clears the wait.
        checks.forget_tenant("t");
        assert!(checks.begin("t").is_some());
    }

    #[test]
    fn one_check_runs_at_a_time_on_an_instance() {
        let checks = CoverageChecks::default();
        assert_eq!(checks.slots.available_permits(), 1);
        let held = Arc::clone(&checks.slots).try_acquire_owned().unwrap();
        assert!(checks.slots.try_acquire().is_err(), "a second slot");
        drop(held);
        assert!(checks.slots.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn settled_waits_for_every_running_check() {
        let checks = Arc::new(CoverageChecks::default());
        checks.settled().await;
        let guard = checks.begin("t").unwrap();
        let waiter = tokio::spawn({
            let checks = Arc::clone(&checks);
            async move { checks.settled().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        drop(guard);
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("settled after the guard dropped")
            .unwrap();
    }
}
