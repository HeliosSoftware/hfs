//! Post-boot builder for the generation-4 `search_index` indexes (#1059,
//! #1084, #1160, #1391). Also moves any contained rows still sitting in
//! `search_index` (a pre-#1160 database) into `search_index_contained`,
//! ahead of any index build, in every [`IndexBuildMode`].

use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// How `SearchIndexBuilder` runs relative to boot. Read from
/// `HFS_MONGODB_INDEX_BUILD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexBuildMode {
    /// Spawn the builder after boot and return immediately (default).
    #[default]
    Background,
    /// Await the builder before boot completes. Tests and small databases.
    Inline,
    /// Inspect and warn only. The operator builds out of band.
    Off,
}

impl FromStr for IndexBuildMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "background" => Ok(Self::Background),
            "inline" => Ok(Self::Inline),
            "off" => Ok(Self::Off),
            other => Err(format!(
                "HFS_MONGODB_INDEX_BUILD must be one of background, inline, off; got {other:?}"
            )),
        }
    }
}

impl IndexBuildMode {
    /// Reads `HFS_MONGODB_INDEX_BUILD` from the process environment: absent
    /// means [`IndexBuildMode::default`] (`Background`), present but invalid
    /// is the same error message [`FromStr`] produces. The single place this
    /// variable is parsed, so every caller (`MongoBackend::from_env` and the
    /// `hfs` binary) agrees on what "invalid" means.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var("HFS_MONGODB_INDEX_BUILD") {
            Ok(raw) => raw.parse::<IndexBuildMode>(),
            Err(_) => Ok(IndexBuildMode::default()),
        }
    }
}

#[cfg(test)]
mod mode_tests {
    use super::*;

    #[test]
    fn parses_the_three_modes_case_insensitively() {
        assert_eq!(
            "background".parse::<IndexBuildMode>(),
            Ok(IndexBuildMode::Background)
        );
        assert_eq!(
            " Inline ".parse::<IndexBuildMode>(),
            Ok(IndexBuildMode::Inline)
        );
        assert_eq!("OFF".parse::<IndexBuildMode>(), Ok(IndexBuildMode::Off));
        assert!("sometimes".parse::<IndexBuildMode>().is_err());
    }

    #[test]
    fn default_is_background() {
        assert_eq!(IndexBuildMode::default(), IndexBuildMode::Background);
    }
}

use std::time::Duration;

use futures::stream::{self, StreamExt, TryStreamExt};
use mongodb::{
    Database,
    bson::{Bson, Document, doc},
};

use crate::error::{BackendError, StorageError, StorageResult};

use super::schema::{
    contained_rows_moved, drop_index_if_present, get_reference_normalize_last_id,
    get_search_index_boot_record, get_search_index_generation, references_normalized,
    set_contained_rows_moved, set_reference_normalize_last_id, set_references_normalized,
    set_search_index_empty_at_generation, set_search_index_generation,
};
use super::search_index_catalog::{
    COMPOSITE_TUPLE_INDEX, DATE_RANGE_GENERATION, IndexBuild, QUANTITY_RANGE_GENERATION,
    SEARCH_DATE_END_INDEX, SEARCH_INDEX_COLLECTION, SEARCH_INDEX_CONTAINED_COLLECTION,
    SEARCH_INDEX_GENERATION, SEARCH_QUANTITY_HIGH_INDEX, SEARCH_QUANTITY_RANGE_INDEX,
    SUPERSEDED_COMPOSITE_TUPLE_INDEX, SearchIndexSpec, create_indexes_command, current_specs,
    superseded_composite_tuple_spec, superseded_contained_spec, superseded_date_v2_spec,
    superseded_v1_specs,
};
use crate::types::{absolute_reference_target, strip_reference_version};

/// What one run of the builder did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildOutcome {
    /// Every background spec present and ready, no superseded index left.
    UpToDate,
    /// Built the named indexes and dropped the named superseded ones.
    Built {
        /// Names of the background specs that were created.
        created: Vec<String>,
        /// Names of the superseded indexes that were dropped (generation-1
        /// value indexes, `idx_search_date_v2`, the old contained index).
        dropped: Vec<String>,
    },
    /// `IndexBuildMode::Off`: these background specs are not ready; nothing changed.
    Skipped {
        /// Names of the background specs that are missing or still building.
        missing: Vec<String>,
    },
    /// The run stopped. Nothing was dropped. The message is what was logged.
    Failed {
        /// What was logged.
        message: String,
    },
}

/// How long to wait between `listIndexes` polls while another process's
/// build of one of our names is in progress.
pub(super) const IN_PROGRESS_POLL: Duration = Duration::from_secs(30);

/// Bound on how long `run_inner` waits for a *foreign* build (another
/// process's `createIndexes`, or a `buildUUID` that never clears) of one of
/// our generation-2 names. Our own `createIndexes` in step 2 is not subject
/// to this: that one command is bounded by a single collection scan and is
/// awaited directly, not through this poll loop. Six hours is generous for
/// even a very large collection scan and still short enough that `inline`
/// mode (which awaits this from `init_schema`) does not hang boot forever
/// (I3).
pub(super) const IN_PROGRESS_MAX_WAIT: Duration = Duration::from_secs(6 * 60 * 60);

/// Page size for [`SearchIndexBuilder::move_contained_rows`]. Small enough
/// that a crash mid-move only replays one page's worth of work on the next
/// boot, large enough that moving even a sizeable backlog of contained rows
/// takes few round trips.
const MOVE_PAGE: usize = 1_000;

/// Page size for [`SearchIndexBuilder::normalize_reference_rows`] (#2394).
const NORMALIZE_PAGE: usize = 1_000;

/// The reference backfill records its `_id` checkpoint every this many
/// pages. A crash replays at most this many pages, which is harmless: the
/// rewrite is idempotent.
const NORMALIZE_CHECKPOINT_PAGES: usize = 10;

/// Concurrent `update_many` calls per page in the reference backfill.
const NORMALIZE_UPDATE_CONCURRENCY: usize = 8;

/// `listIndexes` option keys, beyond `v`/`key`/`name`/`partialFilterExpression`,
/// that change query results or index maintenance if present on a
/// generation-2 name: `unique` and `sparse` change which documents the index
/// admits, `expireAfterSeconds` deletes rows, `collation` changes string
/// comparison (and therefore sort order and equality), `hidden` removes the
/// index from planner consideration, `wildcardProjection`/`storageEngine`
/// change what the index covers or how it is stored, and `weights`/
/// `default_language` are text-index-only options that have no place on a
/// key/partial-filter index at all. Any of these on our name means a person
/// (or a script) built something under it that is not what the catalog
/// describes (I2).
const EXTRA_OPTION_KEYS: [&str; 9] = [
    "unique",
    "sparse",
    "expireAfterSeconds",
    "collation",
    "hidden",
    "wildcardProjection",
    "storageEngine",
    "weights",
    "default_language",
];

/// One `listIndexes` reading, classified against the catalog.
#[derive(Debug, Default)]
struct Inspection {
    /// Background specs absent from the collection.
    missing: Vec<SearchIndexSpec>,
    /// Our names that exist but carry a `buildUUID`: someone else is building them.
    in_progress: Vec<String>,
    /// Our names that exist with a different key, partial filter, or extra option.
    conflicting: Vec<(String, ListedIndex)>,
    /// Superseded names still present: generation-1 index names, the
    /// generation-2 `idx_search_date_v2` (#1391), plus the generation-2
    /// `search_index` contained-row index name if it is still there.
    superseded_present: Vec<String>,
    /// Generation 6's `idx_search_composite_tuple_qty` is present with its
    /// catalog spec, visible and not building (#3438): the tuple search can
    /// still read it while generation 9's index is missing.
    superseded_tuple_index_ready: bool,
}

impl Inspection {
    fn from_existing(existing: &[ListedIndex]) -> Self {
        let mut inspection = Inspection::default();
        for spec in current_specs()
            .into_iter()
            .filter(|s| s.build == IndexBuild::Background)
        {
            match existing.iter().find(|d| d.name == spec.name) {
                None => inspection.missing.push(spec),
                Some(actual) => match classify_spec(&spec, actual) {
                    SpecStatus::Conflicting => inspection
                        .conflicting
                        .push((spec.name.to_string(), actual.clone())),
                    SpecStatus::InProgress => inspection.in_progress.push(spec.name.to_string()),
                    SpecStatus::Ready => {}
                },
            }
        }
        inspection.superseded_present = superseded_present(existing);
        let superseded_tuple = superseded_composite_tuple_spec();
        inspection.superseded_tuple_index_ready = existing.iter().any(|actual| {
            actual.name == superseded_tuple.name
                && classify_spec(&superseded_tuple, actual) == SpecStatus::Ready
        });
        inspection
    }

    /// An unavailable generation-7 date-end index, generation-8 quantity
    /// high index or generation-9 tuple index must not disable verified
    /// generation-6 plans. Every older background index still has to pass the
    /// same key, partial-filter, options and buildUUID checks as a full build.
    ///
    /// The generation-9 tuple index replaces generation 6's under a new name
    /// (#3438). While it builds, the tuple search still has the old one, which
    /// is dropped only after the build. A database with neither keeps pair
    /// validation: the tuple path is gated on
    /// [`Self::composite_tuple_search_usable`]. The tuple search hints
    /// generation 9's index once [`Self::composite_tuple_index_ready`], and
    /// generation 6's while only that one is built
    /// ([`TupleIndexFlags::tuple_hint`]); the coverage check waits for
    /// [`Self::composite_tuple_index_ready`].
    fn existing_indexes_ready(&self) -> bool {
        let additive = |name: &str| {
            name == SEARCH_DATE_END_INDEX
                || name == SEARCH_QUANTITY_HIGH_INDEX
                || name == SEARCH_QUANTITY_RANGE_INDEX
                || name == COMPOSITE_TUPLE_INDEX
        };
        self.missing.iter().all(|spec| additive(spec.name))
            && self.in_progress.iter().all(|name| additive(name))
            && self.conflicting.iter().all(|(name, _)| additive(name))
    }

    /// Whether [`COMPOSITE_TUPLE_INDEX`] is present with its exact spec,
    /// visible and not building: the condition for hinting it (#3438).
    fn composite_tuple_index_ready(&self) -> bool {
        !self
            .missing
            .iter()
            .any(|spec| spec.name == COMPOSITE_TUPLE_INDEX)
            && !self
                .in_progress
                .iter()
                .any(|name| name == COMPOSITE_TUPLE_INDEX)
            && !self
                .conflicting
                .iter()
                .any(|(name, _)| name == COMPOSITE_TUPLE_INDEX)
    }

    /// Whether some tuple index can serve the tuple search (#3438):
    /// [`COMPOSITE_TUPLE_INDEX`] ready, or generation 6's superseded one
    /// present and built. With neither, the planner keeps pair validation.
    fn composite_tuple_search_usable(&self) -> bool {
        self.composite_tuple_index_ready() || self.superseded_tuple_index_ready
    }

    fn tuple_index_readiness(&self) -> TupleIndexReadiness {
        TupleIndexReadiness {
            hint_ready: self.composite_tuple_index_ready(),
            superseded_ready: self.superseded_tuple_index_ready,
            usable: self.composite_tuple_search_usable(),
        }
    }
}

/// What one `listIndexes` reading says about the tuple indexes (#3438).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct TupleIndexReadiness {
    /// [`COMPOSITE_TUPLE_INDEX`] is present with its exact spec, visible and
    /// built: the coverage check and the tuple search may hint it.
    pub(super) hint_ready: bool,
    /// Generation 6's [`SUPERSEDED_COMPOSITE_TUPLE_INDEX`] is present with its
    /// catalog spec, visible and built: the tuple search may hint it while
    /// [`Self::hint_ready`] is not set.
    pub(super) superseded_ready: bool,
    /// That index, or generation 6's superseded one, is present and built:
    /// the planner may take the tuple path.
    pub(super) usable: bool,
}

/// The tuple-index readiness the backend shares with its builder (#3438):
/// set by every builder inspection, by the background coverage check's own
/// inspection, and cleared by a coverage check or a tuple search whose hint
/// the server rejected. Clones share the flags.
#[derive(Debug, Clone, Default)]
pub(super) struct TupleIndexFlags {
    hint_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    superseded_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    usable: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl TupleIndexFlags {
    pub(super) fn publish(&self, readiness: TupleIndexReadiness) {
        self.set_hint_ready(readiness.hint_ready);
        self.set_superseded_ready(readiness.superseded_ready);
        self.set_usable(readiness.usable);
    }

    /// The index the tuple search hints (#3438): [`COMPOSITE_TUPLE_INDEX`]
    /// when it is ready, else generation 6's
    /// [`SUPERSEDED_COMPOSITE_TUPLE_INDEX`] when that one is known built (an
    /// upgrade whose generation-9 build is still running), else none, and the
    /// planner chooses.
    pub(super) fn tuple_hint(&self) -> Option<&'static str> {
        if self.hint_ready() {
            Some(COMPOSITE_TUPLE_INDEX)
        } else if self.superseded_ready() {
            Some(SUPERSEDED_COMPOSITE_TUPLE_INDEX)
        } else {
            None
        }
    }

    /// Clears the flag behind `index` after the server rejected a hint of it
    /// (the index was dropped or hidden since the last inspection), so later
    /// searches stop hinting it until an inspection publishes it again.
    /// Returns whether `index` is one of the tuple indexes.
    pub(super) fn clear_rejected(&self, index: &str) -> bool {
        if index == COMPOSITE_TUPLE_INDEX {
            self.set_hint_ready(false);
        } else if index == SUPERSEDED_COMPOSITE_TUPLE_INDEX {
            self.set_superseded_ready(false);
        } else {
            return false;
        }
        true
    }

    pub(super) fn superseded_ready(&self) -> bool {
        self.superseded_ready
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn set_superseded_ready(&self, ready: bool) {
        self.superseded_ready
            .store(ready, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn hint_ready(&self) -> bool {
        self.hint_ready.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn usable(&self) -> bool {
        self.usable.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn set_hint_ready(&self, ready: bool) {
        self.hint_ready
            .store(ready, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn set_usable(&self, usable: bool) {
        self.usable
            .store(usable, std::sync::atomic::Ordering::Release);
    }
}

/// One `listIndexes` of `search_index`, for the tuple indexes only (#3438):
/// what the background coverage check reads when its flag says the index is
/// not ready, so an index built while this process runs (by an operator in
/// `HFS_MONGODB_INDEX_BUILD=off`) is picked up without a restart. The same
/// classification as the builder's ([`classify_spec`]).
pub(super) async fn inspect_tuple_indexes(
    database: &Database,
) -> StorageResult<TupleIndexReadiness> {
    Ok(inspect_search_index(database)
        .await?
        .tuple_index_readiness())
}

/// Raw `listIndexes` of `search_index`, classified against the catalog.
async fn inspect_search_index(database: &Database) -> StorageResult<Inspection> {
    let reply = match database
        .run_command(list_indexes_command(SEARCH_INDEX_COLLECTION))
        .await
    {
        Ok(reply) => reply,
        // NamespaceNotFound (26): the collection has never been written.
        // Every background spec is then "missing" and the build is instant.
        Err(e) if is_namespace_not_found(&e) => {
            return Ok(Inspection {
                missing: current_specs()
                    .into_iter()
                    .filter(|s| s.build == IndexBuild::Background)
                    .collect(),
                ..Default::default()
            });
        }
        Err(e) => return Err(e.into()),
    };
    let existing = listed_indexes(&reply, SEARCH_INDEX_COLLECTION)?;
    Ok(Inspection::from_existing(&existing))
}

/// One `listIndexes` `firstBatch` entry, normalised to the fields this module
/// cares about, regardless of whether the server reported it "ready" (fields
/// at the top level) or "in progress" (fields nested under `spec`, alongside
/// a top-level `buildUUID` — only reported when the command carries
/// `includeBuildUUIDs: true`). See [`listed_indexes`].
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ListedIndex {
    pub(super) name: String,
    pub(super) key: Document,
    pub(super) partial: Option<Document>,
    pub(super) in_progress: bool,
    /// Names of any [`EXTRA_OPTION_KEYS`] present on this entry (or its
    /// `spec`). Non-empty means a generation-2 name is conflicting even when
    /// its key and partial filter match the catalog (I2).
    pub(super) extra_options: Vec<String>,
}

impl ListedIndex {
    /// Hidden from the query planner, so a query cannot hint it. `listIndexes`
    /// reports `hidden` only on a hidden index.
    pub(super) fn is_hidden(&self) -> bool {
        self.extra_options.iter().any(|key| key == "hidden")
    }
}

/// What `search_index` held when this process booted (#2268), read by
/// [`SearchIndexBuilder::rows_at_boot`] before `init_schema` spawns the
/// builder, so before any write of this boot can land. `record_if_needed`
/// decides the #1391 reminder from this, not from a count taken when it
/// records: in `background` mode the server takes writes while the build runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RowsAtBoot {
    /// No row predates [`DATE_RANGE_GENERATION`]: `search_index` was empty, or a
    /// boot of that generation or later found it empty while no generation was
    /// recorded (`search_indexes.empty_at_generation`).
    NoEarlierRows,
    /// `search_index` held rows; any of them may predate #1391.
    Present,
    /// [`DATE_RANGE_GENERATION`] or a later generation was already recorded, so
    /// this database has no #1391 reminder due, even when it moves to a newer
    /// generation (#2274): nothing was counted.
    DateRangesRecorded,
    /// The boot-time read failed, so whether earlier rows exist is unknown.
    Unknown { reason: String },
}

/// The answer `rows_at_boot` has without counting `search_index`, or `None`
/// when it must count. `empty_at_generation` counts only while no generation is
/// recorded: a rollback binary records its own generation, and may have written
/// rows without `value_date_end`. Keyed to [`DATE_RANGE_GENERATION`], not the
/// current generation: only a database below it can hold date rows without
/// `value_date_end` (#2274).
fn rows_at_boot_without_count(
    recorded: Option<i32>,
    empty_at_generation: Option<i32>,
) -> Option<RowsAtBoot> {
    match recorded {
        Some(generation) if generation >= DATE_RANGE_GENERATION => {
            Some(RowsAtBoot::DateRangesRecorded)
        }
        None if empty_at_generation
            .is_some_and(|generation| generation >= DATE_RANGE_GENERATION) =>
        {
            Some(RowsAtBoot::NoEarlierRows)
        }
        _ => None,
    }
}

/// Classifies the boot-time count of `search_index`, and says whether to record
/// `empty_at_generation`: only for an empty collection with no generation
/// recorded, the state a restart before the first record would otherwise take
/// for an upgrade. A failed count records nothing, so the next boot counts again.
fn classify_boot_count(recorded: Option<i32>, count: Result<u64, String>) -> (RowsAtBoot, bool) {
    match count {
        Ok(0) => (RowsAtBoot::NoEarlierRows, recorded.is_none()),
        Ok(_) => (RowsAtBoot::Present, false),
        Err(reason) => (RowsAtBoot::Unknown { reason }, false),
    }
}

/// What `record_if_needed` logs about date rows written before #1391.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DateRowsNotice {
    Silent,
    /// The #1391 reminder to run `$reindex`.
    Reindex,
    /// The boot-time read failed: say so, and name `$reindex` for an upgraded
    /// database.
    ReindexIfUpgraded {
        reason: String,
    },
}

/// Only on a transition from below [`DATE_RANGE_GENERATION`] (`recorded`: the
/// generation recorded before this record, `None` when never). A later
/// transition, such as 4 to 5, has no date rows to reindex (#2274). And only for
/// rows that were in `search_index` at boot: rows this boot wrote while its
/// build ran are not old rows (#2268).
fn date_rows_notice(recorded: Option<i32>, at_boot: &RowsAtBoot) -> DateRowsNotice {
    if !recorded.is_none_or(|generation| generation < DATE_RANGE_GENERATION) {
        return DateRowsNotice::Silent;
    }
    match at_boot {
        RowsAtBoot::Present => DateRowsNotice::Reindex,
        RowsAtBoot::Unknown { reason } => DateRowsNotice::ReindexIfUpgraded {
            reason: reason.clone(),
        },
        RowsAtBoot::NoEarlierRows | RowsAtBoot::DateRangesRecorded => DateRowsNotice::Silent,
    }
}

/// Whether `record_if_needed` logs the #2602 reminder: only on a transition
/// from a recorded generation below [`QUANTITY_RANGE_GENERATION`]. A database
/// with no generation recorded is new (or its rows are covered by the date
/// reminder's own boot read), and a `Range` produced no quantity row before
/// #2602, so a database already at the generation has nothing to reindex.
fn quantity_range_reindex_reminder(recorded: Option<i32>) -> bool {
    recorded.is_some_and(|generation| generation < QUANTITY_RANGE_GENERATION)
}

/// Sets `value_quantity_high = value_quantity_value` on every quantity row
/// that has no high yet (#2602), in one server-side `update_many` per
/// collection. Idempotent: a row that has a high is not selected, so it is
/// safe to rerun after a failure and a no-op on a database written by this
/// version. A `Quantity` or `Age` is a point, so this is exactly what
/// the writer stores for one.
pub(super) fn quantity_high_backfill_filter() -> Document {
    doc! {
        "value_quantity_value": { "$exists": true },
        "value_quantity_high": { "$exists": false },
    }
}

/// The pipeline update paired with [`quantity_high_backfill_filter`].
pub(super) fn quantity_high_backfill_update() -> Vec<Document> {
    vec![doc! { "$set": { "value_quantity_high": "$value_quantity_value" } }]
}

/// Rows rewritten per `update_many` by the `value_quantity_high` backfill.
const QUANTITY_HIGH_BACKFILL_BATCH: usize = 10_000;

/// Attempts per batch before the backfill gives up and returns the error.
const QUANTITY_HIGH_BACKFILL_ATTEMPTS: u32 = 4;

/// Backfills `value_quantity_high = value_quantity_value` (#2602) in `_id`
/// order, `batch_size` rows at a time, logging progress per batch. A failed
/// batch is retried with a growing pause before the error is returned.
/// Idempotent: a row that has a high no longer matches the filter, so a
/// second run modifies nothing and a stored high is never overwritten.
/// Returns the number of rows modified.
pub(super) async fn backfill_quantity_high_batched(
    database: &Database,
    batch_size: usize,
) -> StorageResult<u64> {
    let mut total = 0u64;
    for collection in [SEARCH_INDEX_COLLECTION, SEARCH_INDEX_CONTAINED_COLLECTION] {
        let coll = database.collection::<Document>(collection);
        // The pass runs at every boot, so a clean collection must cost one
        // `find_one` and no update.
        if !quantity_high_stale_row_exists(&coll).await? {
            continue;
        }
        let mut last_id: Option<Bson> = None;
        loop {
            let mut attempt = 0u32;
            let step = loop {
                attempt += 1;
                match backfill_quantity_high_batch(&coll, last_id.as_ref(), batch_size).await {
                    Ok(step) => break step,
                    Err(e) if attempt < QUANTITY_HIGH_BACKFILL_ATTEMPTS => {
                        tracing::warn!(
                            collection,
                            attempt,
                            error = %e,
                            "quantity high backfill batch failed; retrying"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(
                            200 * u64::from(attempt),
                        ))
                        .await;
                    }
                    Err(e) => return Err(e),
                }
            };
            let Some((upper, modified)) = step else {
                break;
            };
            total += modified;
            last_id = Some(upper);
            tracing::info!(
                collection,
                rows_so_far = total,
                "quantity high backfill progress"
            );
        }
    }
    Ok(total)
}

/// Whether `coll` holds a quantity row with no `value_quantity_high`: one
/// `find_one` with the backfill filter, no hint (a whole-collection filter
/// without a tenant prefix is cheaper as a collection scan than an index scan).
pub(super) async fn quantity_high_stale_row_exists(
    coll: &mongodb::Collection<Document>,
) -> StorageResult<bool> {
    Ok(coll
        .find_one(quantity_high_backfill_filter())
        .projection(doc! { "_id": 1 })
        .await?
        .is_some())
}

/// One batch: the next `batch_size` unfilled quantity rows after `after`, in
/// `_id` order. `None` when there are none left; otherwise the batch's last
/// `_id` and the rows modified.
async fn backfill_quantity_high_batch(
    coll: &mongodb::Collection<Document>,
    after: Option<&Bson>,
    batch_size: usize,
) -> StorageResult<Option<(Bson, u64)>> {
    use futures::stream::TryStreamExt;

    let mut filter = quantity_high_backfill_filter();
    if let Some(after) = after {
        filter.insert("_id", doc! { "$gt": after.clone() });
    }
    let ids: Vec<Bson> = coll
        .find(filter)
        .sort(doc! { "_id": 1 })
        .limit(batch_size as i64)
        .projection(doc! { "_id": 1 })
        .await?
        .map_ok(|d| d.get("_id").cloned().unwrap_or(Bson::Null))
        .try_collect()
        .await?;
    let (Some(first), Some(last)) = (ids.first().cloned(), ids.last().cloned()) else {
        return Ok(None);
    };
    // The batch is the next matching rows in `_id` order, so the range holds
    // exactly them; the filter keeps a concurrently written row out.
    let mut update_filter = quantity_high_backfill_filter();
    update_filter.insert("_id", doc! { "$gte": first, "$lte": last.clone() });
    let result = coll
        .update_many(update_filter, quantity_high_backfill_update())
        .await?;
    Ok(Some((last, result.modified_count)))
}

pub(super) struct SearchIndexBuilder {
    database: Database,
    mode: IndexBuildMode,
    rows_at_boot: RowsAtBoot,
    /// Published to `MongoBackend` once the reference backfill is complete
    /// (#2394). `None` in tests that do not care.
    references_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Independent readiness of the pre-generation-7 indexes, after the
    /// existing maintenance steps. None in builder-only tests.
    existing_readiness_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Readiness of the tuple indexes (#3438), set on every inspection. None
    /// in builder-only tests.
    tuple_index_flags: Option<TupleIndexFlags>,
}

impl SearchIndexBuilder {
    pub(super) fn new(database: Database, mode: IndexBuildMode, rows_at_boot: RowsAtBoot) -> Self {
        Self {
            database,
            mode,
            rows_at_boot,
            references_flag: None,
            existing_readiness_flag: None,
            tuple_index_flags: None,
        }
    }

    /// Sets the flag [`Self::normalize_reference_rows`] raises when the
    /// `value_reference` backfill is complete.
    pub(super) fn with_references_flag(
        mut self,
        flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.references_flag = Some(flag);
        self
    }

    pub(super) fn with_existing_readiness_flag(
        mut self,
        flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.existing_readiness_flag = Some(flag);
        self
    }

    /// Sets the flags each inspection sets to what it found of the tuple
    /// indexes (#3438).
    pub(super) fn with_tuple_index_flags(mut self, flags: TupleIndexFlags) -> Self {
        self.tuple_index_flags = Some(flags);
        self
    }

    fn publish_existing_readiness(&self, ready: bool) {
        if let Some(flag) = &self.existing_readiness_flag {
            flag.store(ready, std::sync::atomic::Ordering::Release);
        }
    }

    /// Prime an already-maintained database before serving. A database still
    /// needing either correctness backfill waits for run_inner to finish it.
    /// The recorded index generation is deliberately not readiness evidence.
    pub(super) async fn prime_existing_readiness(&self) -> StorageResult<()> {
        self.publish_existing_readiness(false);
        if contained_rows_moved(&self.database).await?
            && references_normalized(&self.database).await?
        {
            self.inspect().await?;
        }
        Ok(())
    }

    /// What `search_index` held at boot (#2268). `init_schema` awaits this
    /// before it spawns the builder, so no write of this boot is counted.
    /// Records `empty_at_generation` for an empty collection with no generation
    /// recorded. Never fails: an error becomes [`RowsAtBoot::Unknown`], since
    /// all this decides is a log line.
    pub(super) async fn rows_at_boot(database: &Database) -> RowsAtBoot {
        let (recorded, empty_at_generation) = match get_search_index_boot_record(database).await {
            Ok(record) => record,
            Err(e) => {
                return RowsAtBoot::Unknown {
                    reason: format!("reading schema_version failed: {}", e.kind),
                };
            }
        };
        if let Some(rows) = rows_at_boot_without_count(recorded, empty_at_generation) {
            return rows;
        }
        // Collection metadata, no scan; a collection that does not exist counts 0.
        let count = database
            .collection::<Document>(SEARCH_INDEX_COLLECTION)
            .estimated_document_count()
            .await
            .map_err(|e| format!("counting search_index failed: {}", e.kind));
        let (rows, record_empty) = classify_boot_count(recorded, count);
        if record_empty
            && let Err(e) =
                set_search_index_empty_at_generation(database, SEARCH_INDEX_GENERATION).await
        {
            tracing::warn!(
                error = %e,
                "could not record that search_index was empty at boot; a restart before the first \
                 build records generation {SEARCH_INDEX_GENERATION} may log the #1391 reindex reminder"
            );
        }
        rows
    }

    /// Inspect, build, drop, record. Never returns an `Err`: every failure is
    /// logged and reported as `BuildOutcome::Failed`, because this runs
    /// detached from boot and nothing is waiting to handle an error.
    pub(super) async fn run(self) -> BuildOutcome {
        match self.run_inner().await {
            Ok(outcome) => outcome,
            Err(e) => {
                let message =
                    format!("search_index generation-{SEARCH_INDEX_GENERATION} build failed: {e}");
                tracing::error!(error = %e, "{message}");
                BuildOutcome::Failed { message }
            }
        }
    }

    async fn run_inner(&self) -> StorageResult<BuildOutcome> {
        // A correctness fix, not an index build: runs in every mode,
        // including `off`, and ahead of everything else below (#1160).
        // Bounded by the number of contained rows, which is small on every
        // deployment, so this never meaningfully delays boot even in
        // `inline` mode.
        // Wrap the move's own errors with a distinguishing prefix: this
        // whole function's errors are otherwise reported by `run`'s
        // catch-all as "search_index generation-N build failed: ...", which
        // would mislabel a move failure as an index-build failure.
        let moved = self.move_contained_rows().await.map_err(|e| {
            StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message: format!("contained-row move failed: {e}"),
                source: Some(Box::new(e)),
            })
        })?;
        if moved > 0 {
            tracing::info!(
                moved,
                "moved contained search_index rows to search_index_contained"
            );
        }

        // Same class of fix as the move above: runs in every mode, ahead of
        // the index work, and wraps its errors so `run` does not report them
        // as an index-build failure (#2394).
        let normalized = self.normalize_reference_rows().await.map_err(|e| {
            StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message: format!("reference normalization failed: {e}"),
                source: Some(Box::new(e)),
            })
        })?;
        if normalized > 0 {
            tracing::info!(
                normalized,
                "normalized value_reference rows in search_index / search_index_contained"
            );
        }

        // #2602: a quantity row without `value_quantity_high` fails every
        // comparison on it. Runs at EVERY boot, in every mode (including
        // `off`), not only while the generation is unrecorded: a pre-#2602
        // instance that is still running keeps writing such rows, and this
        // pass is the detector. A clean database pays one `find_one` per
        // collection. A failure is retried per batch and then returned.
        self.heal_quantity_high().await?;

        let mut inspection = self.inspect().await?;

        if !inspection.conflicting.is_empty() {
            let names: Vec<String> = inspection
                .conflicting
                .iter()
                .map(|(n, _)| n.clone())
                .collect();
            for (name, actual) in &inspection.conflicting {
                let expected_spec = current_specs().into_iter().find(|s| s.name == name);
                let expected_keys = expected_spec.as_ref().map(|s| s.keys.clone());
                let expected_partial = expected_spec.as_ref().and_then(|s| s.partial.clone());
                tracing::error!(
                    index = %name,
                    expected_keys = ?expected_keys,
                    expected_partial = ?expected_partial,
                    actual = ?actual,
                    "search_index index exists under a generation-2 name with a different spec; \
                     refusing to build or drop anything. Drop or rename it by hand."
                );
            }
            let message = format!(
                "conflicting index spec under generation-2 name(s): {}",
                names.join(", ")
            );
            return Ok(BuildOutcome::Failed { message });
        }

        if self.mode == IndexBuildMode::Off {
            return match off_mode_decision(&inspection) {
                None => {
                    self.record_if_needed().await?;
                    Ok(BuildOutcome::UpToDate)
                }
                Some(outcome) => Ok(outcome),
            };
        }

        // Someone else (another HFS process, or an operator's mongosh) is
        // building one of our names: wait for it rather than issue a second
        // build of the same index. Bounded (I3): in `inline` mode this is
        // awaited by `init_schema`, so an unbounded wait on a foreign build
        // that is stuck (or a `buildUUID` that never clears) would hang
        // boot forever with no way out.
        let wait_started = std::time::Instant::now();
        while !inspection.in_progress.is_empty() {
            if wait_started.elapsed() >= IN_PROGRESS_MAX_WAIT {
                let message = format!(
                    "gave up waiting for a foreign build of search_index index(es) {:?} after {} minutes; nothing was built or dropped",
                    inspection.in_progress,
                    IN_PROGRESS_MAX_WAIT.as_secs() / 60
                );
                tracing::error!("{message}");
                return Ok(BuildOutcome::Failed { message });
            }
            tracing::info!(indexes = ?inspection.in_progress, "waiting for in-progress search_index builds");
            tokio::time::sleep(IN_PROGRESS_POLL).await;
            inspection = self.inspect().await?;
        }

        let mut created = Vec::new();
        if !inspection.missing.is_empty() {
            let refs: Vec<&SearchIndexSpec> = inspection.missing.iter().collect();
            let names: Vec<&str> = refs.iter().map(|s| s.name).collect();
            tracing::info!(indexes = ?names, "building generation-{SEARCH_INDEX_GENERATION} search_index indexes in one collection scan");
            let started = std::time::Instant::now();
            self.database
                .run_command(create_indexes_command(&refs))
                .await?;
            tracing::info!(indexes = ?names, elapsed_s = started.elapsed().as_secs(), "generation-{SEARCH_INDEX_GENERATION} search_index build complete");
            created = names.into_iter().map(String::from).collect();
            inspection = self.inspect().await?;
            if !inspection.missing.is_empty() || !inspection.in_progress.is_empty() {
                let message = format!(
                    "createIndexes returned but generation-{SEARCH_INDEX_GENERATION} indexes are still missing or in progress: {:?} / {:?}",
                    inspection
                        .missing
                        .iter()
                        .map(|s| s.name)
                        .collect::<Vec<_>>(),
                    inspection.in_progress
                );
                tracing::error!("{message}");
                return Ok(BuildOutcome::Failed { message });
            }
        }

        let mut dropped = Vec::new();
        let collection = self
            .database
            .collection::<Document>(SEARCH_INDEX_COLLECTION);
        for name in &inspection.superseded_present {
            drop_index_if_present(&collection, name).await?;
            dropped.push(name.clone());
        }

        self.record_if_needed().await?;

        if created.is_empty() && dropped.is_empty() {
            tracing::info!(
                "search_index indexes are at generation {SEARCH_INDEX_GENERATION}; nothing to do"
            );
            Ok(BuildOutcome::UpToDate)
        } else {
            Ok(BuildOutcome::Built { created, dropped })
        }
    }

    /// The every-boot pass: heals rows without `value_quantity_high`, warns
    /// with the count when it is above zero (an old writer is active) and logs
    /// a `debug!` otherwise. Returns the count.
    async fn heal_quantity_high(&self) -> StorageResult<u64> {
        let backfilled = self.backfill_quantity_high().await.map_err(|e| {
            StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message: format!("quantity high backfill failed: {e}"),
                source: Some(Box::new(e)),
            })
        })?;
        if backfilled > 0 {
            tracing::warn!(
                rows = backfilled,
                "set value_quantity_high on quantity rows that had none; an instance older than \
                 #2602 is probably still writing to this database (stop it)"
            );
        } else {
            tracing::debug!(rows = 0, "no quantity rows lack value_quantity_high");
        }
        Ok(backfilled)
    }

    /// Backfill of `value_quantity_high` (#2602), run at every boot, over `search_index`
    /// and `search_index_contained`. Returns the number of rows rewritten.
    async fn backfill_quantity_high(&self) -> StorageResult<u64> {
        backfill_quantity_high_batched(&self.database, QUANTITY_HIGH_BACKFILL_BATCH).await
    }

    async fn record_if_needed(&self) -> StorageResult<()> {
        let recorded = get_search_index_generation(&self.database).await?;
        if recorded != Some(SEARCH_INDEX_GENERATION) {
            if quantity_range_reindex_reminder(recorded) {
                tracing::warn!(
                    from_generation = ?recorded,
                    to_generation = SEARCH_INDEX_GENERATION,
                    "a Range indexed before #2602 produced no quantity row, so Condition onset-age \
                     and abatement-age, and context-quantity, will not match it until it is \
                     reindexed; run `$reindex` (Quantity and Age rows are not affected)"
                );
            }
            // The one moment an upgrade is visible: once this generation is
            // recorded, this branch is not taken again. `date_rows_notice`
            // gives the #1391 reminder only on a transition from below
            // `DATE_RANGE_GENERATION` (#2274). It decides from what
            // `search_index` held at boot, not from a count taken now: in
            // `background` mode this boot's own writes are already in the
            // collection (#2268). `DateRangesRecorded` boots do no count.
            match date_rows_notice(recorded, &self.rows_at_boot) {
                DateRowsNotice::Silent => {}
                DateRowsNotice::Reindex => {
                    tracing::warn!(
                        from_generation = ?recorded,
                        to_generation = SEARCH_INDEX_GENERATION,
                        "search_index date rows written before #1391 have no value_date_end and will \
                         not match date searches with the eq, ne, gt, ge, le, eb or ap prefixes until \
                         they are reindexed, and a Period indexed before #1391 is still two \
                         independent point rows, so even lt and sa compare each of its ends on its \
                         own until then; run `$reindex` to rebuild them (rows written by this \
                         version are not affected)"
                    );
                }
                DateRowsNotice::ReindexIfUpgraded { reason } => {
                    tracing::warn!(
                        from_generation = ?recorded,
                        to_generation = SEARCH_INDEX_GENERATION,
                        error = %reason,
                        "could not tell whether search_index held rows before this boot, so date rows \
                         written before #1391 may be present: if this database was upgraded from a version \
                         before #1391, run `$reindex` so date searches match them (rows written by this \
                         version are not affected)"
                    );
                }
            }
            // From the same read as this record: a rollback may have written
            // rows without `tuple_code` that the markers would cover once
            // this generation is recorded. Fails closed (`composite_layout`).
            super::composite_layout::drop_untrusted_tuple_markers(&self.database, recorded).await?;
            set_search_index_generation(&self.database, SEARCH_INDEX_GENERATION).await?;
        }
        Ok(())
    }

    /// Raw `listIndexes`, because the driver's `IndexModel` does not expose
    /// `buildUUID`, which is how an in-progress build is recognised.
    ///
    /// `listIndexes` may page for collections with very many indexes; ours
    /// has at most 21, well under the default batch, so `firstBatch` is
    /// complete.
    async fn inspect(&self) -> StorageResult<Inspection> {
        let inspection = self.inspect_specs().await;
        self.publish_existing_readiness(
            inspection
                .as_ref()
                .is_ok_and(Inspection::existing_indexes_ready),
        );
        if let Some(flags) = &self.tuple_index_flags {
            flags.publish(
                inspection
                    .as_ref()
                    .map(Inspection::tuple_index_readiness)
                    .unwrap_or_default(),
            );
        }
        inspection
    }

    async fn inspect_specs(&self) -> StorageResult<Inspection> {
        inspect_search_index(&self.database).await
    }

    /// One-time move of contained rows out of `search_index` (#1160). Runs
    /// in every mode: it is a correctness fix for the standard search, not
    /// an index build, and it is bounded by the number of contained rows,
    /// which is small on every deployment. Idempotent page by page, so a
    /// crash mid-way resumes on the next boot.
    async fn move_contained_rows(&self) -> StorageResult<u64> {
        if contained_rows_moved(&self.database).await? {
            return Ok(0);
        }
        let source = self
            .database
            .collection::<Document>(SEARCH_INDEX_COLLECTION);
        let target = self
            .database
            .collection::<Document>(SEARCH_INDEX_CONTAINED_COLLECTION);
        let mut moved = 0u64;
        loop {
            let mut cursor = source
                .find(doc! { "is_contained": true })
                .limit(MOVE_PAGE as i64)
                .await?;
            let mut page = Vec::with_capacity(MOVE_PAGE);
            while let Some(row) = cursor.try_next().await? {
                page.push(row);
            }
            if page.is_empty() {
                break;
            }
            let ids: Vec<Bson> = page
                .iter()
                .map(|r| {
                    r.get("_id")
                        .cloned()
                        .expect("MongoDB documents always carry _id")
                })
                .collect();
            let mut rows = page;
            for row in &mut rows {
                row.remove("is_contained");
            }
            // Keep `_id`, so a replayed page is a duplicate-key no-op.
            if let Err(e) = target.insert_many(&rows).ordered(false).await
                && !is_only_duplicate_keys(&e)
            {
                return Err(e.into());
            }
            source.delete_many(doc! { "_id": { "$in": ids } }).await?;
            moved += rows.len() as u64;
            tracing::info!(
                moved,
                "moving contained search_index rows to search_index_contained"
            );
        }
        set_contained_rows_moved(&self.database).await?;
        Ok(moved)
    }

    /// One-time rewrite of `value_reference` to its normalized form (#2394):
    /// version suffix stripped, and `value_reference_target` (`Type/id`) set
    /// for absolute URLs. Covers `search_index` and
    /// `search_index_contained`. Walks each collection by ascending `_id` in
    /// pages, computing the new values with the same helpers the writer
    /// uses, so the two cannot diverge. Idempotent (a normalized row is
    /// left alone) and resumable (an `_id` checkpoint is recorded). Runs in
    /// every mode. On completion records the marker and raises the
    /// in-memory flag. Returns the number of rows rewritten.
    async fn normalize_reference_rows(&self) -> StorageResult<u64> {
        if references_normalized(&self.database).await? {
            self.publish_references_normalized();
            return Ok(0);
        }
        let mut total = 0u64;
        for collection in [SEARCH_INDEX_COLLECTION, SEARCH_INDEX_CONTAINED_COLLECTION] {
            total += self.normalize_collection(collection).await?;
        }
        set_references_normalized(&self.database).await?;
        self.publish_references_normalized();
        Ok(total)
    }

    fn publish_references_normalized(&self) {
        if let Some(flag) = &self.references_flag {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    async fn normalize_collection(&self, name: &str) -> StorageResult<u64> {
        let coll = self.database.collection::<Document>(name);
        let mut last = get_reference_normalize_last_id(&self.database, name).await?;
        let mut rewritten = 0u64;
        let mut pages = 0usize;
        loop {
            let mut filter = doc! { "value_reference": { "$exists": true } };
            if let Some(last) = &last {
                filter.insert("_id", doc! { "$gt": last.clone() });
            }
            let mut cursor = coll
                .find(filter)
                .projection(doc! { "value_reference": 1, "value_reference_target": 1 })
                .sort(doc! { "_id": 1 })
                .limit(NORMALIZE_PAGE as i64)
                .await?;
            let mut page = Vec::with_capacity(NORMALIZE_PAGE);
            while let Some(row) = cursor.try_next().await? {
                page.push(row);
            }
            let Some(page_last) = page.last().and_then(|r| r.get("_id").cloned()) else {
                break;
            };
            let full_page = page.len() == NORMALIZE_PAGE;

            // Group the rows that need a rewrite by their new values.
            let mut groups: std::collections::HashMap<(String, Option<String>), Vec<Bson>> =
                std::collections::HashMap::new();
            for row in &page {
                let Ok(old) = row.get_str("value_reference") else {
                    continue;
                };
                let new_value = strip_reference_version(old);
                let target = absolute_reference_target(old);
                let current_target = row.get_str("value_reference_target").ok();
                if new_value == old && target.as_deref() == current_target {
                    continue;
                }
                if let Some(id) = row.get("_id") {
                    groups
                        .entry((new_value.to_string(), target))
                        .or_default()
                        .push(id.clone());
                }
            }
            let updates: Vec<(Document, Document)> = groups
                .into_iter()
                .map(|((value, target), ids)| {
                    let mut set = doc! { "value_reference": value };
                    let mut update = Document::new();
                    match target {
                        Some(t) => {
                            set.insert("value_reference_target", t);
                        }
                        None => {
                            update.insert("$unset", doc! { "value_reference_target": "" });
                        }
                    }
                    update.insert("$set", set);
                    (doc! { "_id": { "$in": ids } }, update)
                })
                .collect();
            let results: Vec<u64> = stream::iter(updates)
                .map(|(filter, update)| {
                    let coll = coll.clone();
                    async move {
                        let r = coll.update_many(filter, update).await?;
                        Ok::<u64, StorageError>(r.modified_count)
                    }
                })
                .buffer_unordered(NORMALIZE_UPDATE_CONCURRENCY)
                .try_collect()
                .await?;
            rewritten += results.iter().sum::<u64>();

            last = Some(page_last);
            pages += 1;
            if pages.is_multiple_of(NORMALIZE_CHECKPOINT_PAGES)
                && let Some(last) = &last
            {
                set_reference_normalize_last_id(&self.database, name, last.clone()).await?;
                tracing::info!(
                    collection = name,
                    rewritten,
                    "normalizing value_reference rows"
                );
            }
            if !full_page {
                break;
            }
        }
        if let Some(last) = last {
            set_reference_normalize_last_id(&self.database, name, last).await?;
        }
        Ok(rewritten)
    }
}

/// The superseded names present in `existing` (a `search_index`
/// `listIndexes` reading): the generation-1 value indexes, the generation-2
/// `idx_search_date_v2` (#1391), the generation-6
/// `idx_search_composite_tuple_qty` (#3438), and the generation-2
/// contained-row index. Pure so it is unit-testable without a live server.
fn superseded_present(existing: &[ListedIndex]) -> Vec<String> {
    let mut present: Vec<String> = superseded_v1_specs()
        .into_iter()
        .chain(std::iter::once(superseded_date_v2_spec()))
        .chain(std::iter::once(superseded_composite_tuple_spec()))
        .filter(|old| existing.iter().any(|d| d.name == old.name))
        .map(|old| old.name.to_string())
        .collect();
    if contained_spec_superseded(existing) {
        present.push(superseded_contained_spec().name.to_string());
    }
    present
}

/// True when `existing` (a `search_index` `listIndexes` reading) carries the
/// generation-2 partial index under the superseded contained name (#1160):
/// same name as [`superseded_contained_spec`] and a `partialFilterExpression`
/// present. The current, non-superseded index of that name lives on
/// `search_index_contained` and is never in a `search_index` `listIndexes`
/// reply, so this can never mistake the current index for the superseded one.
/// Pure so it is unit-testable without a live server.
fn contained_spec_superseded(existing: &[ListedIndex]) -> bool {
    let contained = superseded_contained_spec();
    existing
        .iter()
        .any(|d| d.name == contained.name && d.partial.is_some())
}

/// True when `e` is a driver `InsertMany` error whose every per-document
/// write error is a duplicate key (11000) — i.e. every row in the batch was
/// already inserted by an earlier, interrupted attempt at the same page — and
/// no write concern error accompanies it. Any other shape (a page-level
/// error, a write error with a different code, or a write concern error) is
/// a real failure the caller must propagate.
fn is_only_duplicate_keys(e: &mongodb::error::Error) -> bool {
    matches!(
        e.kind.as_ref(),
        mongodb::error::ErrorKind::InsertMany(insert_many)
            if insert_many
                .write_errors
                .as_ref()
                .is_some_and(|errors| errors.iter().all(|e| e.code == 11000))
                // With `ordered(false)`, a batch can report duplicate-key
                // write errors for some documents alongside a write concern
                // error for the ones that did insert; treating that as "all
                // duplicates" would let the caller delete source rows whose
                // copies were never majority-acknowledged.
                && insert_many.write_concern_error.is_none()
    )
}

/// [`IndexBuildMode::Off`]'s decision for one [`Inspection`]: `None` when
/// every background spec is ready and no superseded index remains (the
/// caller then records the generation and reports `UpToDate`); otherwise
/// warns about missing or building specs and every superseded name — including
/// `idx_search_contained` once [`SearchIndexBuilder::inspect`] marks it
/// superseded (#1160) — and reports `Skipped`. Never builds or drops
/// anything. Pure apart from the `tracing` calls, so it is unit-testable
/// without a live server.
fn off_mode_decision(inspection: &Inspection) -> Option<BuildOutcome> {
    if inspection.missing.is_empty()
        && inspection.in_progress.is_empty()
        && inspection.superseded_present.is_empty()
    {
        return None;
    }
    for spec in &inspection.missing {
        tracing::warn!(
            index = spec.name,
            "HFS_MONGODB_INDEX_BUILD=off: generation-{SEARCH_INDEX_GENERATION} search_index index is missing; \
             build it with crates/persistence/mongodb/search-index-v2.mongosh.js"
        );
    }
    for name in &inspection.in_progress {
        tracing::warn!(
            index = %name,
            "HFS_MONGODB_INDEX_BUILD=off: search_index index is still building; \
             leaving the build incomplete until the index is usable"
        );
    }
    for name in &inspection.superseded_present {
        tracing::warn!(
            index = %name,
            "HFS_MONGODB_INDEX_BUILD=off: {name} is a superseded search_index index; \
             drop it with db.search_index.dropIndex(\"{name}\")"
        );
    }
    Some(BuildOutcome::Skipped {
        missing: inspection
            .missing
            .iter()
            .map(|s| s.name.to_string())
            .chain(inspection.in_progress.iter().cloned())
            .collect(),
    })
}

/// The `listIndexes` command this module sends. `includeBuildUUIDs: true` is
/// required for the server to report `buildUUID` on an index whose build is
/// still running — without it, an in-progress build looks identical to a
/// finished one and the wait loop in `run_inner` never fires.
pub(super) fn list_indexes_command(collection: &str) -> Document {
    doc! { "listIndexes": collection, "includeBuildUUIDs": true }
}

/// Normalises every `cursor.firstBatch` entry of a `listIndexes` reply
/// (issued with `includeBuildUUIDs: true`, see [`list_indexes_command`]) into
/// a [`ListedIndex`].
///
/// A finished index reports `name`/`key`/`partialFilterExpression` at the
/// entry's top level. An index whose build is still running reports none of
/// those at the top level at all — instead they are nested under a `spec`
/// sub-document, alongside a top-level `buildUUID`:
/// `{ "spec": { "v": 2, "key": {...}, "name": "...", "partialFilterExpression": {...} }, "buildUUID": <uuid> }`.
/// Reading `name`/`key` from the entry's top level unconditionally — as an
/// earlier version of this function did — silently misses every in-progress
/// index (it never matches its catalog spec by name, so it is reported
/// `missing` instead of `in_progress`), which left the wait loop in
/// `run_inner` dead code.
pub(super) fn listed_indexes(
    reply: &Document,
    collection: &str,
) -> StorageResult<Vec<ListedIndex>> {
    let no_first_batch = || {
        StorageError::Backend(BackendError::Internal {
            backend_name: "mongodb".to_string(),
            message: format!(
                "listIndexes reply for {collection} had no cursor.firstBatch: {reply:?}"
            ),
            source: None,
        })
    };
    let batch = reply
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_array("firstBatch").ok())
        .ok_or_else(no_first_batch)?;

    let mut out = Vec::with_capacity(batch.len());
    for entry in batch.iter().filter_map(|b| b.as_document()) {
        // A top-level `buildUUID` means "in progress" whichever shape the
        // rest of the entry takes: the nested-`spec` shape is the common
        // case, but nothing in the `listIndexes` contract says a server
        // could not report a top-level `buildUUID` alongside top-level
        // `name`/`key` too. Treating that as "not in progress" (as an
        // earlier version of this function did when no `spec` was present)
        // would classify it ready and let generation-1 be dropped mid-build
        // (the MUST-FIX deferred minor from the review).
        let in_progress = entry.contains_key("buildUUID");
        let source = match entry.get_document("spec") {
            Ok(spec) => spec,
            Err(_) => entry,
        };
        let no_field = |field: &str| {
            StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message: format!("listIndexes entry for {collection} had no {field}: {entry:?}"),
                source: None,
            })
        };
        let name = source
            .get_str("name")
            .map_err(|_| no_field("name"))?
            .to_string();
        let key = source
            .get_document("key")
            .map_err(|_| no_field("key"))?
            .clone();
        let partial = source.get_document("partialFilterExpression").ok().cloned();
        let extra_options = EXTRA_OPTION_KEYS
            .iter()
            .filter(|key| source.contains_key(**key))
            .map(|key| key.to_string())
            .collect();
        out.push(ListedIndex {
            name,
            key,
            partial,
            in_progress,
            extra_options,
        });
    }
    Ok(out)
}

/// Recursively converts `Int32`/`Int64` values to `Double`, so a catalog spec
/// built from `1_i32` literals compares equal to the same index as MongoDB
/// (or mongosh) reports it back, which uses doubles for bare numeric
/// literals. Used only for the conflict comparison in `inspect`; the actual
/// `createIndexes` command still sends the catalog's native integer types.
fn normalize_numbers(doc: &Document) -> Document {
    let mut out = Document::new();
    for (k, v) in doc.iter() {
        out.insert(k, normalize_bson(v));
    }
    out
}

fn normalize_bson(value: &Bson) -> Bson {
    match value {
        Bson::Int32(i) => Bson::Double(f64::from(*i)),
        Bson::Int64(i) => Bson::Double(*i as f64),
        Bson::Document(d) => Bson::Document(normalize_numbers(d)),
        Bson::Array(arr) => Bson::Array(arr.iter().map(normalize_bson).collect()),
        other => other.clone(),
    }
}

pub(super) fn is_namespace_not_found(error: &mongodb::error::Error) -> bool {
    matches!(error.kind.as_ref(), mongodb::error::ErrorKind::Command(c) if c.code == 26)
}

/// How one `listIndexes` entry compares to the generation-2 spec it is named
/// for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpecStatus {
    /// Different key, different partial filter, or an [`EXTRA_OPTION_KEYS`]
    /// option present (I2) — a person built something under our name.
    Conflicting,
    /// Same key and partial filter, no extra options, but still building.
    InProgress,
    /// Same key and partial filter, no extra options, build finished.
    Ready,
}

/// Classifies one existing index against the catalog spec it is named for.
/// Pure and side-effect-free so the conflict rule (I2, and the key/partial
/// comparison it already had) is unit-testable without a live server.
pub(super) fn classify_spec(spec: &SearchIndexSpec, actual: &ListedIndex) -> SpecStatus {
    // Numeric literals from mongosh land as doubles even when the catalog
    // spec's keys/partial filter are `1_i32`; normalise before comparing so
    // a pre-built database (e.g. from the shipped mongosh script) is never
    // reported as a conflict.
    let same_keys = normalize_numbers(&actual.key) == normalize_numbers(&spec.keys);
    let same_partial = actual.partial.as_ref().map(normalize_numbers)
        == spec.partial.as_ref().map(normalize_numbers);
    if !(same_keys && same_partial && actual.extra_options.is_empty()) {
        SpecStatus::Conflicting
    } else if actual.in_progress {
        SpecStatus::InProgress
    } else {
        SpecStatus::Ready
    }
}

#[cfg(test)]
mod builder_tests {
    use super::*;

    fn ready_background_indexes() -> Vec<ListedIndex> {
        current_specs()
            .into_iter()
            .filter(|spec| spec.build == IndexBuild::Background)
            .map(|spec| ListedIndex {
                name: spec.name.to_string(),
                key: spec.keys,
                partial: spec.partial,
                in_progress: false,
                extra_options: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn existing_index_readiness_ignores_only_the_additive_date_end_quantity_high_and_tuple_indexes()
    {
        let additive = |name: &str| {
            name == SEARCH_DATE_END_INDEX
                || name == SEARCH_QUANTITY_HIGH_INDEX
                || name == SEARCH_QUANTITY_RANGE_INDEX
                || name == COMPOSITE_TUPLE_INDEX
        };
        let ready = ready_background_indexes();
        assert!(Inspection::from_existing(&ready).existing_indexes_ready());
        assert!(Inspection::from_existing(&ready).composite_tuple_index_ready());
        for name in ready.iter().map(|index| index.name.as_str()) {
            let mut missing = ready.clone();
            missing.retain(|index| index.name != name);
            assert_eq!(
                Inspection::from_existing(&missing).existing_indexes_ready(),
                additive(name),
                "missing {name}"
            );
            assert_eq!(
                Inspection::from_existing(&missing).composite_tuple_index_ready(),
                name != COMPOSITE_TUPLE_INDEX,
                "missing {name}"
            );
            // No generation-6 index here: usable only through generation 9's.
            assert_eq!(
                Inspection::from_existing(&missing).composite_tuple_search_usable(),
                name != COMPOSITE_TUPLE_INDEX,
                "missing {name}"
            );
            for defect in ["keys", "partial", "hidden", "building"] {
                let mut changed = ready.clone();
                let index = changed.iter_mut().find(|index| index.name == name).unwrap();
                match defect {
                    "keys" => index.key = doc! { "resource_id": 1 },
                    "partial" => index.partial = None,
                    "hidden" => index.extra_options.push("hidden".into()),
                    "building" => index.in_progress = true,
                    _ => unreachable!(),
                }
                assert_eq!(
                    Inspection::from_existing(&changed).existing_indexes_ready(),
                    additive(name),
                    "{defect}: {name}"
                );
                assert_eq!(
                    Inspection::from_existing(&changed).composite_tuple_index_ready(),
                    name != COMPOSITE_TUPLE_INDEX,
                    "{defect}: {name}"
                );
            }
        }
        assert!(!Inspection::from_existing(&[]).existing_indexes_ready());
        assert!(!Inspection::from_existing(&[]).composite_tuple_index_ready());
        assert!(!Inspection::from_existing(&[]).composite_tuple_search_usable());
    }

    /// #3438: the tuple search is usable through generation 9's index, or
    /// through generation 6's while it is present and built; with neither
    /// (or the old one hidden, building or re-keyed) it is not.
    #[test]
    fn the_tuple_search_is_usable_through_either_tuple_index() {
        let old = superseded_composite_tuple_spec();
        let old_listed = ListedIndex {
            name: old.name.to_string(),
            key: old.keys.clone(),
            partial: old.partial.clone(),
            in_progress: false,
            extra_options: Vec::new(),
        };
        let mut without_new = ready_background_indexes();
        without_new.retain(|index| index.name != COMPOSITE_TUPLE_INDEX);
        let readiness =
            |existing: &[ListedIndex]| Inspection::from_existing(existing).tuple_index_readiness();
        assert_eq!(
            readiness(&without_new),
            TupleIndexReadiness {
                hint_ready: false,
                superseded_ready: false,
                usable: false
            }
        );
        let mut with_old = without_new.clone();
        with_old.push(old_listed.clone());
        assert_eq!(
            readiness(&with_old),
            TupleIndexReadiness {
                hint_ready: false,
                superseded_ready: true,
                usable: true
            }
        );
        for defect in ["keys", "hidden", "building"] {
            let mut changed = old_listed.clone();
            match defect {
                "keys" => changed.key = doc! { "resource_id": 1 },
                "hidden" => changed.extra_options.push("hidden".into()),
                "building" => changed.in_progress = true,
                _ => unreachable!(),
            }
            let mut existing = without_new.clone();
            existing.push(changed);
            assert_eq!(
                readiness(&existing),
                TupleIndexReadiness::default(),
                "{defect}"
            );
        }
        let mut both = ready_background_indexes();
        both.push(old_listed);
        assert_eq!(
            readiness(&both),
            TupleIndexReadiness {
                hint_ready: true,
                superseded_ready: true,
                usable: true
            }
        );
    }

    /// #3438: the shared flags publish both readings and a cleared hint
    /// leaves the usable flag alone.
    #[test]
    fn tuple_index_flags_publish_and_clear() {
        let flags = TupleIndexFlags::default();
        let clone = flags.clone();
        assert!(!flags.hint_ready() && !flags.usable());
        flags.publish(TupleIndexReadiness {
            hint_ready: true,
            superseded_ready: false,
            usable: true,
        });
        assert!(clone.hint_ready() && clone.usable());
        clone.set_hint_ready(false);
        assert!(!flags.hint_ready() && flags.usable());
    }

    /// #3438: the tuple search hints generation 9's index when it is ready,
    /// generation 6's while only that one is built, and nothing otherwise; a
    /// rejected hint clears only the flag of the index it named.
    #[test]
    fn the_tuple_hint_follows_the_flags_and_a_rejection_clears_one() {
        let flags = TupleIndexFlags::default();
        assert_eq!(flags.tuple_hint(), None);
        flags.publish(TupleIndexReadiness {
            hint_ready: false,
            superseded_ready: true,
            usable: true,
        });
        assert_eq!(flags.tuple_hint(), Some(SUPERSEDED_COMPOSITE_TUPLE_INDEX));
        flags.publish(TupleIndexReadiness {
            hint_ready: true,
            superseded_ready: true,
            usable: true,
        });
        assert_eq!(flags.tuple_hint(), Some(COMPOSITE_TUPLE_INDEX));

        assert!(!flags.clear_rejected("idx_search_composite"));
        assert_eq!(flags.tuple_hint(), Some(COMPOSITE_TUPLE_INDEX));
        assert!(flags.clear_rejected(COMPOSITE_TUPLE_INDEX));
        assert_eq!(flags.tuple_hint(), Some(SUPERSEDED_COMPOSITE_TUPLE_INDEX));
        assert!(flags.clear_rejected(SUPERSEDED_COMPOSITE_TUPLE_INDEX));
        assert_eq!(flags.tuple_hint(), None);
        // The tuple path itself stays on: it runs unhinted until the next
        // inspection.
        assert!(flags.usable());
    }

    /// #3438: generation 6's tuple index is superseded by name, and the
    /// generation-9 one (the same keys under a new name) is not.
    #[test]
    fn superseded_present_includes_the_generation6_tuple_index() {
        let mut existing = ready_background_indexes();
        assert!(superseded_present(&existing).is_empty());
        let old = superseded_composite_tuple_spec();
        existing.push(ListedIndex {
            name: old.name.to_string(),
            key: old.keys,
            partial: old.partial,
            in_progress: false,
            extra_options: Vec::new(),
        });
        assert_eq!(
            superseded_present(&existing),
            vec!["idx_search_composite_tuple_qty".to_string()]
        );
        // Ready with the old index beside it: an upgrade mid-way.
        let inspection = Inspection::from_existing(&existing);
        assert!(inspection.existing_indexes_ready());
        assert!(inspection.composite_tuple_index_ready());
    }

    #[test]
    fn list_indexes_command_includes_build_uuids() {
        let cmd = list_indexes_command(SEARCH_INDEX_COLLECTION);
        assert_eq!(cmd.get_str("listIndexes"), Ok(SEARCH_INDEX_COLLECTION));
        assert_eq!(cmd.get_bool("includeBuildUUIDs"), Ok(true));
    }

    #[test]
    fn normalize_numbers_treats_ints_and_doubles_as_equal() {
        let ints = doc! { "a": 1_i32, "b": { "c": 2_i64 } };
        let doubles = doc! { "a": 1.0, "b": { "c": 2.0 } };
        assert_eq!(normalize_numbers(&ints), normalize_numbers(&doubles));
    }

    #[test]
    fn listed_indexes_normalises_ready_in_progress_and_legacy_shapes() {
        let reply = doc! {
            "cursor": {
                "firstBatch": [
                    // A finished index: fields at the entry's top level.
                    {
                        "v": 2,
                        "key": { "tenant_id": 1 },
                        "name": "idx_search_string_v2",
                        "partialFilterExpression": { "value_string": { "$exists": true } },
                    },
                    // An in-progress build (only reported this way because
                    // the command carries `includeBuildUUIDs: true`): fields
                    // nested under `spec`, no top-level name/key at all.
                    {
                        "spec": {
                            "v": 2,
                            "key": { "tenant_id": 1 },
                            "name": "idx_search_date_v2",
                        },
                        "buildUUID": "test-build-uuid",
                    },
                    // A legacy/generation-1-shaped entry carrying a top-level
                    // `buildUUID` with no `spec` wrapper. Nothing in the
                    // `listIndexes` contract rules this out, and treating it
                    // as "not in progress" (an earlier version of this
                    // function did, by hard-coding `false` in this branch)
                    // would classify it ready and let generation-1 be
                    // dropped while it is still building (the MUST-FIX
                    // deferred minor from the review).
                    {
                        "v": 2,
                        "key": { "tenant_id": 1 },
                        "name": "idx_search_string",
                        "buildUUID": "legacy-shape-build-uuid",
                    },
                ],
            },
        };

        let listed = listed_indexes(&reply, SEARCH_INDEX_COLLECTION).expect("listed_indexes");
        assert_eq!(
            listed,
            vec![
                ListedIndex {
                    name: "idx_search_string_v2".to_string(),
                    key: doc! { "tenant_id": 1 },
                    partial: Some(doc! { "value_string": { "$exists": true } }),
                    in_progress: false,
                    extra_options: Vec::new(),
                },
                ListedIndex {
                    name: "idx_search_date_v2".to_string(),
                    key: doc! { "tenant_id": 1 },
                    partial: None,
                    in_progress: true,
                    extra_options: Vec::new(),
                },
                ListedIndex {
                    name: "idx_search_string".to_string(),
                    key: doc! { "tenant_id": 1 },
                    partial: None,
                    in_progress: true,
                    extra_options: Vec::new(),
                },
            ]
        );
    }

    /// #1391: the reminder is for an upgrade with rows to reindex, once, and
    /// (#2268) only for rows that were there at boot.
    #[test]
    fn date_rows_notice_reminds_only_for_rows_present_at_boot() {
        let date_ranges = DATE_RANGE_GENERATION;
        // Never recorded, rows present at boot: a database from before generations.
        assert_eq!(
            date_rows_notice(None, &RowsAtBoot::Present),
            DateRowsNotice::Reindex
        );
        // Every earlier generation, rows present at boot.
        for generation in 1..date_ranges {
            assert_eq!(
                date_rows_notice(Some(generation), &RowsAtBoot::Present),
                DateRowsNotice::Reindex,
                "generation {generation}"
            );
        }
        // #2268: rows exist by the time the generation is recorded, but none
        // did at boot, so every one was written by this version.
        assert_eq!(
            date_rows_notice(None, &RowsAtBoot::NoEarlierRows),
            DateRowsNotice::Silent
        );
        assert_eq!(
            date_rows_notice(Some(date_ranges - 1), &RowsAtBoot::NoEarlierRows),
            DateRowsNotice::Silent
        );
        assert_eq!(
            date_rows_notice(None, &RowsAtBoot::DateRangesRecorded),
            DateRowsNotice::Silent
        );
        // At or past the date-range generation (including a later transition,
        // or a database from a later binary): silent on every boot.
        assert_eq!(
            date_rows_notice(Some(date_ranges), &RowsAtBoot::Present),
            DateRowsNotice::Silent
        );
        assert_eq!(
            date_rows_notice(Some(date_ranges + 1), &RowsAtBoot::Present),
            DateRowsNotice::Silent
        );
    }

    /// #2268: a failed boot read is neither the reminder nor silence.
    #[test]
    fn date_rows_notice_hedges_when_the_boot_read_failed() {
        let date_ranges = DATE_RANGE_GENERATION;
        let unknown = RowsAtBoot::Unknown {
            reason: "boom".to_string(),
        };
        assert_eq!(
            date_rows_notice(None, &unknown),
            DateRowsNotice::ReindexIfUpgraded {
                reason: "boom".to_string()
            }
        );
        assert_eq!(
            date_rows_notice(Some(date_ranges - 1), &unknown),
            DateRowsNotice::ReindexIfUpgraded {
                reason: "boom".to_string()
            }
        );
        assert_eq!(
            date_rows_notice(Some(date_ranges), &unknown),
            DateRowsNotice::Silent
        );
    }

    #[test]
    fn rows_at_boot_without_count_needs_no_count_only_when_the_answer_is_known() {
        let date_ranges = DATE_RANGE_GENERATION;
        assert_eq!(
            rows_at_boot_without_count(Some(date_ranges), None),
            Some(RowsAtBoot::DateRangesRecorded)
        );
        assert_eq!(
            rows_at_boot_without_count(Some(date_ranges + 1), Some(date_ranges)),
            Some(RowsAtBoot::DateRangesRecorded)
        );
        assert_eq!(
            rows_at_boot_without_count(None, Some(date_ranges)),
            Some(RowsAtBoot::NoEarlierRows)
        );
        assert_eq!(
            rows_at_boot_without_count(None, Some(date_ranges + 1)),
            Some(RowsAtBoot::NoEarlierRows)
        );
        assert_eq!(rows_at_boot_without_count(None, None), None);
        assert_eq!(
            rows_at_boot_without_count(None, Some(date_ranges - 1)),
            None
        );
        // The marker is ignored once a generation is recorded.
        assert_eq!(
            rows_at_boot_without_count(Some(date_ranges - 1), Some(date_ranges)),
            None
        );
    }

    #[test]
    fn classify_boot_count_marks_only_an_empty_collection_with_no_generation() {
        let date_ranges = DATE_RANGE_GENERATION;
        assert_eq!(
            classify_boot_count(None, Ok(0)),
            (RowsAtBoot::NoEarlierRows, true)
        );
        // A recorded generation (any, here one below the date-range generation)
        // never writes the empty marker.
        assert_eq!(
            classify_boot_count(Some(date_ranges - 1), Ok(0)),
            (RowsAtBoot::NoEarlierRows, false)
        );
        assert_eq!(
            classify_boot_count(None, Ok(7)),
            (RowsAtBoot::Present, false)
        );
        assert_eq!(
            classify_boot_count(None, Err("x".to_string())),
            (
                RowsAtBoot::Unknown {
                    reason: "x".to_string()
                },
                false
            )
        );
    }

    /// #2274: the reminder belongs to the generation that added `value_date_end`
    /// (4), not to the current one. A database recorded at 4 moving to a later
    /// generation (5 is hypothetical today) has nothing to reindex.
    #[test]
    fn a_transition_past_the_date_range_generation_logs_no_reminder() {
        // Pinned: the generation of #1391 never moves.
        assert_eq!(DATE_RANGE_GENERATION, 4);
        // Recorded at 4: no boot count is needed, whatever generation comes next.
        assert_eq!(
            rows_at_boot_without_count(Some(4), None),
            Some(RowsAtBoot::DateRangesRecorded)
        );
        assert_eq!(
            date_rows_notice(Some(4), &RowsAtBoot::DateRangesRecorded),
            DateRowsNotice::Silent
        );
        // Silent even if rows were counted, or the read failed.
        assert_eq!(
            date_rows_notice(Some(4), &RowsAtBoot::Present),
            DateRowsNotice::Silent
        );
        assert_eq!(
            date_rows_notice(
                Some(4),
                &RowsAtBoot::Unknown {
                    reason: "boom".into()
                }
            ),
            DateRowsNotice::Silent
        );
        // A generation-4 empty marker still spares a later binary the count.
        assert_eq!(
            rows_at_boot_without_count(None, Some(4)),
            Some(RowsAtBoot::NoEarlierRows)
        );
        // A pre-#1391 database that jumps past 4 is still reminded.
        assert_eq!(
            date_rows_notice(Some(3), &RowsAtBoot::Present),
            DateRowsNotice::Reindex
        );
        assert_eq!(rows_at_boot_without_count(Some(3), None), None);
    }

    #[test]
    fn listed_indexes_errors_loudly_without_cursor_first_batch() {
        let reply = doc! { "ok": 1.0 };
        assert!(listed_indexes(&reply, SEARCH_INDEX_COLLECTION).is_err());
    }

    #[test]
    fn listed_indexes_collects_extra_options_beyond_key_and_partial() {
        let reply = doc! {
            "cursor": {
                "firstBatch": [
                    {
                        "v": 2,
                        "key": { "tenant_id": 1, "value_date": 1 },
                        "name": "idx_search_date_v2",
                        "partialFilterExpression": { "value_date": { "$exists": true } },
                        "collation": { "locale": "en" },
                    },
                ],
            },
        };

        let listed = listed_indexes(&reply, SEARCH_INDEX_COLLECTION).expect("listed_indexes");
        assert_eq!(listed[0].extra_options, vec!["collation".to_string()]);
    }

    /// I2: an index that matches the catalog's key and partial filter
    /// exactly but carries an extra option (here `collation`) must still be
    /// classified `Conflicting`, not `Ready` — a collation difference
    /// changes string comparison results, so serving off it silently would
    /// be a correctness bug, not just a performance one.
    #[test]
    fn classify_spec_treats_matching_index_with_extra_option_as_conflicting() {
        let spec = current_specs()
            .into_iter()
            .find(|s| s.name == "idx_search_date_v3")
            .expect("idx_search_date_v3 is in the catalog");

        let actual = ListedIndex {
            name: spec.name.to_string(),
            key: spec.keys.clone(),
            partial: spec.partial.clone(),
            in_progress: false,
            extra_options: vec!["collation".to_string()],
        };

        assert_eq!(classify_spec(&spec, &actual), SpecStatus::Conflicting);
    }

    #[test]
    fn classify_spec_ready_when_key_partial_match_and_no_extra_options() {
        let spec = current_specs()
            .into_iter()
            .find(|s| s.name == "idx_search_date_v3")
            .expect("idx_search_date_v3 is in the catalog");

        let actual = ListedIndex {
            name: spec.name.to_string(),
            key: spec.keys.clone(),
            partial: spec.partial.clone(),
            in_progress: false,
            extra_options: Vec::new(),
        };

        assert_eq!(classify_spec(&spec, &actual), SpecStatus::Ready);
    }

    /// #1160: a listed `idx_search_contained` with a `partialFilterExpression`
    /// is the generation-2 shape still sitting on `search_index` — it must be
    /// classified superseded so the builder drops it once the rows it used to
    /// serve have moved to `search_index_contained`.
    #[test]
    fn superseded_present_includes_the_generation2_contained_index() {
        let contained = superseded_contained_spec();
        let existing = vec![ListedIndex {
            name: contained.name.to_string(),
            key: contained.keys.clone(),
            partial: contained.partial.clone(),
            in_progress: false,
            extra_options: Vec::new(),
        }];

        assert!(contained_spec_superseded(&existing));
    }

    /// The *current* `idx_search_contained` (generation 3, no partial filter,
    /// on `search_index_contained`) never appears in a `search_index`
    /// `listIndexes` reply in the first place, but even a same-named plain
    /// index with no partial filter must not be mistaken for the superseded
    /// generation-2 shape.
    #[test]
    fn contained_spec_not_superseded_without_a_partial_filter() {
        let contained = superseded_contained_spec();
        let existing = vec![ListedIndex {
            name: contained.name.to_string(),
            key: contained.keys.clone(),
            partial: None,
            in_progress: false,
            extra_options: Vec::new(),
        }];

        assert!(!contained_spec_superseded(&existing));
    }

    /// #1391: once `idx_search_date_v3` is current, a listed
    /// `idx_search_date_v2` is superseded (dropped once the generation-4 set
    /// is ready), while the current value indexes never are.
    #[test]
    fn superseded_present_includes_the_generation2_date_index() {
        let listed = |spec: SearchIndexSpec| ListedIndex {
            name: spec.name.to_string(),
            key: spec.keys,
            partial: spec.partial,
            in_progress: false,
            extra_options: Vec::new(),
        };
        let mut existing: Vec<ListedIndex> = current_specs().into_iter().map(listed).collect();
        existing.push(listed(superseded_date_v2_spec()));

        assert_eq!(
            superseded_present(&existing),
            vec!["idx_search_date_v2".to_string()]
        );
    }

    #[test]
    fn off_mode_warns_about_the_contained_index_and_drops_nothing() {
        let inspection = Inspection {
            missing: Vec::new(),
            in_progress: Vec::new(),
            conflicting: Vec::new(),
            superseded_present: vec!["idx_search_contained".to_string()],
            superseded_tuple_index_ready: false,
        };

        assert_eq!(
            off_mode_decision(&inspection),
            Some(BuildOutcome::Skipped { missing: vec![] })
        );
    }

    #[test]
    fn off_mode_does_not_complete_while_an_exact_spec_is_still_building() {
        for name in [SEARCH_DATE_END_INDEX, "idx_search_date_v3"] {
            let entries: Vec<Document> = ready_background_indexes()
                .into_iter()
                .map(|index| {
                    let building = index.name == name;
                    let spec = doc! {
                        "name": index.name,
                        "key": index.key,
                        "partialFilterExpression": index.partial.unwrap(),
                    };
                    if building {
                        doc! { "spec": spec, "buildUUID": "unfinished-build" }
                    } else {
                        spec
                    }
                })
                .collect();
            let listed = listed_indexes(
                &doc! { "cursor": { "firstBatch": entries } },
                SEARCH_INDEX_COLLECTION,
            )
            .unwrap();
            let inspection = Inspection::from_existing(&listed);
            assert!(inspection.missing.is_empty());
            assert_eq!(inspection.in_progress, vec![name.to_string()]);
            assert_eq!(
                off_mode_decision(&inspection),
                Some(BuildOutcome::Skipped {
                    missing: vec![name.to_string()],
                })
            );
        }
    }

    #[test]
    fn off_mode_decision_is_none_when_nothing_missing_or_superseded() {
        let inspection = Inspection::default();
        assert_eq!(off_mode_decision(&inspection), None);
    }
}

/// `record_if_needed` against a real server (`HFS_TEST_MONGODB_URL`; skipped
/// without it unless `HFS_TEST_REQUIRE_MONGODB` is set): the `tuple_code`
/// markers it must delete before it records the current generation.
#[cfg(test)]
mod tuple_marker_record_tests {
    use super::*;

    const MARKER: &str = "t|composite_tuple_code_v2";

    /// A fresh database on the test server, `None` (and a skip line) without
    /// one. The caller drops it.
    pub(super) async fn scratch_database(label: &str) -> Option<Database> {
        let Ok(uri) = std::env::var("HFS_TEST_MONGODB_URL") else {
            if std::env::var("HFS_TEST_REQUIRE_MONGODB").is_ok_and(|value| !value.is_empty()) {
                panic!("{label}: HFS_TEST_MONGODB_URL unset");
            }
            eprintln!("Skipping {label}: HFS_TEST_MONGODB_URL unset");
            return None;
        };
        let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
        Some(client.database(&format!(
            "hfs_tuple_record_{}",
            uuid::Uuid::new_v4().simple()
        )))
    }

    /// A database whose recorded generation is `generation` and which holds
    /// one tenant marker, as a binary of this generation left it.
    async fn seed(database: &Database, generation: i32) {
        database
            .collection::<Document>("schema_version")
            .insert_one(doc! {
                "_id": "schema_version",
                "search_indexes": { "generation": generation },
            })
            .await
            .unwrap();
        database
            .collection::<Document>("search_layout")
            .insert_one(doc! {
                "_id": MARKER,
                "tenant_id": "t",
                "resource_type": Bson::Null,
                "layout": "composite_tuple_code_v2",
            })
            .await
            .unwrap();
    }

    fn builder(database: &Database) -> SearchIndexBuilder {
        SearchIndexBuilder::new(
            database.clone(),
            IndexBuildMode::Off,
            RowsAtBoot::DateRangesRecorded,
        )
    }

    async fn marker_count(database: &Database) -> u64 {
        database
            .collection::<Document>("search_layout")
            .count_documents(doc! { "_id": MARKER })
            .await
            .unwrap()
    }

    /// N1: this binary booted while generation 6 was recorded, so nothing at
    /// boot touched the markers; then an older binary booted, recorded its own
    /// generation (5 for #2394, 4 before it) and wrote rows without
    /// `tuple_code`. When this builder records 6 the markers must already be
    /// gone, or they would cover those rows for good.
    #[tokio::test]
    async fn recording_over_an_older_generation_deletes_the_markers_first() {
        for older in [4, 5] {
            let Some(database) = scratch_database("recording_over_an_older_generation").await
            else {
                return;
            };
            seed(&database, older).await;

            builder(&database).record_if_needed().await.unwrap();

            let recorded = get_search_index_generation(&database).await.unwrap();
            let markers = marker_count(&database).await;
            database.drop().await.unwrap();
            assert_eq!(recorded, Some(SEARCH_INDEX_GENERATION));
            assert_eq!(
                markers, 0,
                "a marker survived the record of generation {SEARCH_INDEX_GENERATION} over {older}"
            );
        }
    }

    /// The markers of a database already at this generation are kept.
    #[tokio::test]
    async fn recording_nothing_new_keeps_the_markers() {
        let Some(database) = scratch_database("recording_nothing_new").await else {
            return;
        };
        seed(&database, SEARCH_INDEX_GENERATION).await;

        builder(&database).record_if_needed().await.unwrap();

        let markers = marker_count(&database).await;
        database.drop().await.unwrap();
        assert_eq!(markers, 1);
    }

    /// N2: when the markers cannot be deleted, the generation that would
    /// trust them is not recorded. The failure is a `search_layout` that is a
    /// view: every delete on it fails.
    #[tokio::test]
    async fn a_failed_marker_delete_records_no_generation() {
        let Some(database) = scratch_database("a_failed_marker_delete").await else {
            return;
        };
        database
            .collection::<Document>("schema_version")
            .insert_one(doc! { "_id": "schema_version", "search_indexes": { "generation": 5 } })
            .await
            .unwrap();
        database
            .run_command(doc! { "create": "search_layout", "viewOn": "absent", "pipeline": [] })
            .await
            .unwrap();

        let outcome = builder(&database).record_if_needed().await;

        let recorded = get_search_index_generation(&database).await.unwrap();
        database.drop().await.unwrap();
        assert!(outcome.is_err(), "the delete on a view must fail");
        assert_eq!(recorded, Some(5));
    }
}

/// `prime_existing_readiness` against a real server, called without `run`, so
/// the result cannot come from a builder inspection that raced ahead.
#[cfg(test)]
mod existing_readiness_prime_tests {
    use super::super::search_index_catalog::SEARCH_DATE_RANGE_INDEX;
    use super::tuple_marker_record_tests::scratch_database;
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A database a full build left with every index and both maintenance
    /// markers complete.
    async fn built_database(label: &str) -> Option<Database> {
        let database = scratch_database(label).await?;
        let outcome = SearchIndexBuilder::new(
            database.clone(),
            IndexBuildMode::Inline,
            RowsAtBoot::NoEarlierRows,
        )
        .run()
        .await;
        assert!(matches!(outcome, BuildOutcome::Built { .. }), "{outcome:?}");
        Some(database)
    }

    fn off_builder(database: &Database, flag: &Arc<AtomicBool>) -> SearchIndexBuilder {
        SearchIndexBuilder::new(
            database.clone(),
            IndexBuildMode::Off,
            RowsAtBoot::DateRangesRecorded,
        )
        .with_existing_readiness_flag(Arc::clone(flag))
    }

    async fn primed(database: &Database) -> bool {
        let flag = Arc::new(AtomicBool::new(false));
        off_builder(database, &flag)
            .prime_existing_readiness()
            .await
            .unwrap();
        flag.load(Ordering::Acquire)
    }

    async fn drop_search_index(database: &Database, name: &str) {
        database
            .collection::<Document>(SEARCH_INDEX_COLLECTION)
            .drop_index(name)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn priming_publishes_existing_indexes_while_date_end_is_missing() {
        let Some(database) = built_database("priming_with_date_end_missing").await else {
            return;
        };
        drop_search_index(&database, SEARCH_DATE_END_INDEX).await;
        let flag = Arc::new(AtomicBool::new(false));
        let builder = off_builder(&database, &flag);
        builder.prime_existing_readiness().await.unwrap();
        let primed = flag.load(Ordering::Acquire);
        // The date-end capability follows the build outcome, not this flag.
        let outcome = builder.run().await;
        database.drop().await.unwrap();
        assert!(
            primed,
            "verified existing indexes must be primed before run"
        );
        assert_eq!(
            outcome,
            BuildOutcome::Skipped {
                missing: vec![SEARCH_DATE_END_INDEX.to_string()],
            }
        );
        assert!(flag.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn priming_waits_for_both_maintenance_markers() {
        for marker in ["contained_rows_moved", "references_normalized"] {
            let Some(database) = built_database("priming_with_a_marker_unset").await else {
                return;
            };
            let field = format!("search_indexes.{marker}");
            database
                .collection::<Document>("schema_version")
                .update_one(
                    doc! { "_id": "schema_version" },
                    doc! { "$unset": { field: "" } },
                )
                .await
                .unwrap();
            let primed = primed(&database).await;
            database.drop().await.unwrap();
            assert!(!primed, "{marker} unset");
        }
    }

    #[tokio::test]
    async fn priming_rejects_a_missing_existing_index() {
        let Some(database) = built_database("priming_with_an_existing_index_missing").await else {
            return;
        };
        drop_search_index(&database, SEARCH_DATE_RANGE_INDEX).await;
        let primed = primed(&database).await;
        database.drop().await.unwrap();
        assert!(!primed);
    }
}

#[cfg(test)]
mod quantity_range_tests {
    use super::*;

    /// #2602: the reminder is given only on the way up from below the
    /// generation that stores the interval, never on a new database.
    #[test]
    fn quantity_reindex_reminder_fires_only_when_crossing_the_generation() {
        assert!(!quantity_range_reindex_reminder(None));
        assert!(quantity_range_reindex_reminder(Some(
            QUANTITY_RANGE_GENERATION - 1
        )));
        assert!(quantity_range_reindex_reminder(Some(4)));
        assert!(!quantity_range_reindex_reminder(Some(
            QUANTITY_RANGE_GENERATION
        )));
    }

    /// The backfill selects only quantity rows with no high and makes each a
    /// point, so rerunning it is a no-op.
    #[test]
    fn quantity_high_backfill_selects_unfilled_quantity_rows_and_copies_the_value() {
        assert_eq!(
            quantity_high_backfill_filter(),
            doc! {
                "value_quantity_value": { "$exists": true },
                "value_quantity_high": { "$exists": false },
            }
        );
        assert_eq!(
            quantity_high_backfill_update(),
            vec![doc! { "$set": { "value_quantity_high": "$value_quantity_value" } }]
        );
    }

    #[test]
    fn the_quantity_high_index_does_not_disable_existing_plans() {
        let existing = Inspection {
            missing: vec![
                current_specs()
                    .into_iter()
                    .find(|s| s.name == SEARCH_QUANTITY_HIGH_INDEX)
                    .unwrap(),
            ],
            ..Inspection::default()
        };
        assert!(existing.existing_indexes_ready());
    }
}

/// `backfill_quantity_high_batched` against a real server (skipped without
/// `HFS_TEST_MONGODB_URL`, see `tuple_marker_record_tests`), with a small
/// batch so several batches run.
#[cfg(test)]
mod quantity_high_backfill_tests {
    use super::tuple_marker_record_tests::scratch_database;
    use super::*;
    use futures::stream::TryStreamExt;

    const BATCH: usize = 7;

    async fn fetch(database: &Database, collection: &str, id: i32) -> Document {
        database
            .collection::<Document>(collection)
            .find_one(doc! { "_id": id })
            .await
            .unwrap()
            .unwrap()
    }

    /// 30 old quantity rows in each collection (several batches), plus a row
    /// of another type, a row that already has a high, and a row with no
    /// `value_quantity_value`.
    async fn seed(database: &Database) {
        for (collection, base) in [
            (SEARCH_INDEX_COLLECTION, 0),
            (SEARCH_INDEX_CONTAINED_COLLECTION, 1000),
        ] {
            let coll = database.collection::<Document>(collection);
            let mut rows: Vec<Document> = (0..30)
                .map(|i| doc! { "_id": base + i, "value_quantity_value": f64::from(i) + 0.5 })
                .collect();
            rows.push(doc! { "_id": base + 100, "value_string": "abc" });
            rows.push(
                doc! { "_id": base + 101, "value_quantity_value": 1.0, "value_quantity_high": 9.0 },
            );
            rows.push(doc! { "_id": base + 102, "value_quantity_unit": "mg" });
            coll.insert_many(rows).await.unwrap();
        }
    }

    async fn assert_untouched_rows(database: &Database, collection: &str, base: i32) {
        let other = fetch(database, collection, base + 100).await;
        assert!(!other.contains_key("value_quantity_high"), "{other:?}");
        let kept = fetch(database, collection, base + 101).await;
        assert_eq!(kept.get_f64("value_quantity_high").unwrap(), 9.0);
        // No `value_quantity_value` field: not a quantity row, left alone.
        let no_value = fetch(database, collection, base + 102).await;
        assert!(
            !no_value.contains_key("value_quantity_high"),
            "{no_value:?}"
        );
    }

    #[tokio::test]
    async fn backfill_fills_every_old_row_in_batches_and_is_idempotent() {
        let Some(database) = scratch_database("quantity_high_backfill").await else {
            return;
        };
        seed(&database).await;

        let first = backfill_quantity_high_batched(&database, BATCH).await;
        let second = backfill_quantity_high_batched(&database, BATCH).await;
        let mut checks = Vec::new();
        for (collection, base) in [
            (SEARCH_INDEX_COLLECTION, 0),
            (SEARCH_INDEX_CONTAINED_COLLECTION, 1000),
        ] {
            let rows: Vec<Document> = database
                .collection::<Document>(collection)
                .find(doc! { "_id": { "$gte": base, "$lt": base + 30 } })
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            checks.push((collection, base, rows));
        }
        let outcome = (first, second);
        for (collection, base, rows) in &checks {
            assert_eq!(rows.len(), 30);
            for row in rows {
                assert_eq!(
                    row.get_f64("value_quantity_high").unwrap(),
                    row.get_f64("value_quantity_value").unwrap(),
                    "{collection}: {row:?}"
                );
            }
            assert_untouched_rows(&database, collection, *base).await;
        }
        database.drop().await.unwrap();
        assert_eq!(outcome.0.unwrap(), 60, "both collections, every old row");
        assert_eq!(outcome.1.unwrap(), 0, "a second run modifies nothing");
    }

    #[tokio::test]
    async fn backfill_on_rows_without_a_quantity_value_modifies_nothing() {
        let Some(database) = scratch_database("quantity_high_backfill_none").await else {
            return;
        };
        database
            .collection::<Document>(SEARCH_INDEX_COLLECTION)
            .insert_many(vec![
                doc! { "_id": 1, "value_string": "a" },
                doc! { "_id": 2, "value_quantity_unit": "mg" },
            ])
            .await
            .unwrap();

        let modified = backfill_quantity_high_batched(&database, BATCH).await;
        let rows = database
            .collection::<Document>(SEARCH_INDEX_COLLECTION)
            .count_documents(doc! { "value_quantity_high": { "$exists": true } })
            .await
            .unwrap();
        database.drop().await.unwrap();
        assert_eq!(modified.unwrap(), 0);
        assert_eq!(rows, 0);
    }
}

/// The every-boot heal of `value_quantity_high` against a real server.
#[cfg(test)]
mod quantity_high_boot_heal_tests {
    use super::tuple_marker_record_tests::scratch_database;
    use super::*;

    fn builder(database: &Database) -> SearchIndexBuilder {
        SearchIndexBuilder::new(
            database.clone(),
            IndexBuildMode::Inline,
            RowsAtBoot::NoEarlierRows,
        )
    }

    #[tokio::test]
    async fn a_boot_heals_a_row_an_old_writer_left_and_a_clean_boot_heals_none() {
        let Some(database) = scratch_database("quantity_high_boot_heal").await else {
            return;
        };
        // Generation 8 recorded and every index built.
        let built = builder(&database).run().await;
        assert!(matches!(built, BuildOutcome::Built { .. }), "{built:?}");
        assert_eq!(
            get_search_index_generation(&database).await.unwrap(),
            Some(SEARCH_INDEX_GENERATION)
        );
        let probe = |name: &'static str| {
            let coll = database.collection::<Document>(name);
            async move { quantity_high_stale_row_exists(&coll).await.unwrap() }
        };

        // Clean database: the cheap probe finds nothing, so no update runs.
        assert!(!probe(SEARCH_INDEX_COLLECTION).await);
        assert!(!probe(SEARCH_INDEX_CONTAINED_COLLECTION).await);
        let clean = builder(&database).heal_quantity_high().await.unwrap();

        // An old writer inserts rows behind the builder's back.
        for (name, id) in [
            (SEARCH_INDEX_COLLECTION, 1),
            (SEARCH_INDEX_CONTAINED_COLLECTION, 2),
        ] {
            database
                .collection::<Document>(name)
                .insert_one(doc! { "_id": id, "value_quantity_value": 4.5 })
                .await
                .unwrap();
        }
        assert!(probe(SEARCH_INDEX_COLLECTION).await);
        assert!(probe(SEARCH_INDEX_CONTAINED_COLLECTION).await);

        let healed = builder(&database).heal_quantity_high().await.unwrap();
        let second = builder(&database).run().await;
        let after = builder(&database).heal_quantity_high().await.unwrap();
        let rows: Vec<Document> = {
            use futures::stream::TryStreamExt;
            let mut all = Vec::new();
            for name in [SEARCH_INDEX_COLLECTION, SEARCH_INDEX_CONTAINED_COLLECTION] {
                all.extend(
                    database
                        .collection::<Document>(name)
                        .find(doc! { "value_quantity_value": 4.5 })
                        .await
                        .unwrap()
                        .try_collect::<Vec<_>>()
                        .await
                        .unwrap(),
                );
            }
            all
        };
        database.drop().await.unwrap();
        assert_eq!(clean, 0);
        assert_eq!(healed, 2, "one row per collection");
        assert!(matches!(second, BuildOutcome::UpToDate), "{second:?}");
        assert_eq!(after, 0, "a second boot heals nothing");
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.get_f64("value_quantity_high").unwrap(), 4.5);
        }
    }
}
