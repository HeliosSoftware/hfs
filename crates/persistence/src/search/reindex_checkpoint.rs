//! Durable progress of an automatic (deferred) search-index rebuild, so a
//! restart continues it instead of starting over (#4342).
//!
//! The rebuild a bulk-submit manifest owes already survives a restart as the
//! manifest's `index_pending` marker (#1125), but the marker says nothing about
//! how far the rebuild got. A [`ReindexCheckpoint`] does. There is at most
//! **one per tenant**, because a tenant runs one automatic generation at a time,
//! and it has two parts that change at different rates:
//!
//! - [`CheckpointScope`], written once when a run begins: what the rebuild
//!   covers, and what must still hold for its progress to be usable.
//! - [`CheckpointProgress`], rewritten as pages land: one [`StreamCheckpoint`]
//!   per page stream of every type the rebuild has reached.
//!
//! # What a store has to guarantee
//!
//! A store keeps the row or document of a tenant as `run_id` plus the two parts,
//! each as the JSON of [`ReindexCheckpoint::encode_scope`] and
//! [`ReindexCheckpoint::encode_progress`]; [`ReindexCheckpoint::decode`] reads
//! them back.
//!
//! - `begin` replaces the tenant's checkpoint, whoever owned it, in one atomic
//!   write. It is the only call that creates a row. A run that continues a
//!   checkpoint names the `run_id` it read, and then `begin` only takes over
//!   from that run: whatever deleted the checkpoint since then must win.
//! - `save` updates the progress **only where `run_id` still matches** and
//!   reports whether it did. It must never insert: a tenant purge or another
//!   server taking the rebuild over removes the row under a running job, and an
//!   upsert would bring it back.
//! - `clear` deletes only where `run_id` still matches.
//! - Whatever invalidates the progress deletes the checkpoint: a tenant purge,
//!   clearing the search index (of any type: the whole checkpoint goes),
//!   purging a type, and marking a manifest named by the scope as pending again
//!   (its resources may have been rewritten behind the cursor). A `clearOnly`
//!   run also discards the checkpoint itself, for index targets that live
//!   elsewhere (Elasticsearch).
//!
//! Progress may lag behind the index but never lead it. The driver calls `save`
//! only after the index rows it describes were written, so a store that keeps
//! both in one database needs nothing more: a crash loses the tail of its log,
//! and the progress is the later write.
//!
//! An index that lives elsewhere can also be lost, or go back in time, on its
//! own. A type's entry in [`CheckpointProgress::indexes`] says which physical
//! index its pages went to and how many writes that index had seen by then
//! ([`ReindexTarget::index_state`](super::ReindexTarget::index_state)); a run
//! does not continue over another index, nor over one that has seen fewer. It is
//! read again for every save, after the pages the save describes were written.
//! This notices an index that was deleted, recreated or restored from a
//! snapshot, one whose data directory was put back from an older copy, and one
//! that lost acknowledged writes in a crash. It does not notice an index that
//! lost writes and took at least as many new ones before anything compared the
//! two, nor documents someone deleted.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::registry::SearchParameterRegistry;

/// Version of the stored JSON. A checkpoint of another version is ignored, and
/// the rebuild starts over.
const CHECKPOINT_FORMAT: u32 = 1;

/// What a checkpointed rebuild covers. Fixed for the life of the checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointScope {
    /// Version of this structure and of the progress stored next to it.
    format: u32,
    /// The types the rebuild set out to cover.
    pub resource_types: BTreeSet<String>,
    /// The `last_updated` floor every type is walked from; `None` walks them
    /// whole.
    pub since: Option<DateTime<Utc>>,
    /// Every manifest whose resources were all stored before the rebuild
    /// began. The progress says nothing about any other manifest.
    pub manifest_ids: BTreeSet<String>,
    /// What the index entries were extracted with ([`checkpoint_fingerprint`]).
    pub fingerprint: String,
    /// The `search_index_dirty` marker ids captured before the first page, one
    /// list per writer. A resumed run clears these and not newer ones, which
    /// may stand for writes behind its cursor.
    pub dirty_snapshots: Vec<Vec<i64>>,
}

impl CheckpointScope {
    /// Creates the scope of a rebuild that is about to begin.
    pub fn new(
        resource_types: impl IntoIterator<Item = String>,
        since: Option<DateTime<Utc>>,
        manifest_ids: BTreeSet<String>,
        fingerprint: String,
        dirty_snapshots: Vec<Vec<i64>>,
    ) -> Self {
        Self {
            format: CHECKPOINT_FORMAT,
            resource_types: resource_types.into_iter().collect(),
            since,
            manifest_ids,
            fingerprint,
            dirty_snapshots,
        }
    }
}

/// How a page stream walks its type, so the same walk can be set up again. A
/// cursor means nothing to any other walk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum CheckpointWalk {
    /// The type on one stream (from the scope's floor, if it has one).
    Whole,
    /// Resource ids `start <= id < end`. The bounds are stored because
    /// computing them again would give different ones once the data changed.
    IdRange {
        /// First id (included), or `None` for no lower bound.
        start: Option<String>,
        /// Where the range stops (not included), or `None` for no upper bound.
        end: Option<String>,
    },
    /// A partition only its source can describe. It cannot be set up again, so
    /// the type restarts unless every one of its streams is done.
    Opaque,
}

/// Progress of one page stream of one type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamCheckpoint {
    /// The type being rebuilt.
    pub resource_type: String,
    /// Position of the stream within its type, from 0.
    pub stream: u32,
    /// The walk [`Self::cursor`] belongs to.
    pub walk: CheckpointWalk,
    /// The source's own token for the first page not known to be indexed.
    /// `None` starts from the beginning.
    pub cursor: Option<String>,
    /// Whether the stream was walked to its end with nothing left to retry.
    pub done: bool,
    /// Resources before the cursor.
    pub processed: u64,
    /// Of those, failures that are permanent. They are carried over so a
    /// resumed run does not report itself clean.
    pub failed: u64,
}

impl StreamCheckpoint {
    /// A stream that has not written a page yet.
    pub fn new(resource_type: impl Into<String>, stream: u32, walk: CheckpointWalk) -> Self {
        Self {
            resource_type: resource_type.into(),
            stream,
            walk,
            cursor: None,
            done: false,
            processed: 0,
            failed: 0,
        }
    }
}

/// What a writer with an index of its own says about it, so that a rebuild can
/// tell whether the pages it wrote are still there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexState {
    /// Names the physical index: the same for as long as it exists, restarts
    /// included, and never used again for another one.
    pub identity: String,
    /// For each shard, the number of the last write a crash of the index is not
    /// supposed to undo. The numbers only grow while the index is intact.
    pub written: BTreeMap<String, i64>,
    /// For each shard, the number of the last write it holds right now. A crash
    /// may undo the most recent ones, so this is compared and never stored.
    #[serde(skip)]
    pub reached: BTreeMap<String, i64>,
}

impl IndexState {
    /// Whether the index still holds every write it had when it answered
    /// `earlier`.
    fn continues(&self, earlier: &Self) -> bool {
        self.identity == earlier.identity
            && earlier
                .written
                .iter()
                .all(|(shard, written)| self.reached.get(shard).is_some_and(|r| r >= written))
    }
}

/// The states of the indexes a type is written to, by the writer's position.
pub(crate) type IndexStates = BTreeMap<usize, IndexState>;

/// How far a checkpointed rebuild got.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointProgress {
    /// Every stream of every type reached so far. The streams of a type are
    /// always all present or all absent.
    pub streams: Vec<StreamCheckpoint>,
    /// Manifests of the scope whose marker is already cleared. Once all are,
    /// the checkpoint has served its purpose and is deleted.
    #[serde(default)]
    pub finished_manifests: BTreeSet<String>,
    /// The indexes each type reached is written to, by the writer's position,
    /// for the writers that keep theirs elsewhere. A type without any has no
    /// entry.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub indexes: BTreeMap<String, BTreeMap<usize, IndexState>>,
}

impl CheckpointProgress {
    /// The streams of `resource_type`.
    pub fn streams_of<'a>(
        &'a self,
        resource_type: &'a str,
    ) -> impl Iterator<Item = &'a StreamCheckpoint> + 'a {
        self.streams
            .iter()
            .filter(move |stream| stream.resource_type == resource_type)
    }

    /// Whether `resource_type` was rebuilt to its end.
    pub fn is_type_done(&self, resource_type: &str) -> bool {
        let mut streams = self.streams_of(resource_type).peekable();
        streams.peek().is_some() && streams.all(|stream| stream.done)
    }

    /// The streams `resource_type` can be continued on: it is neither done nor
    /// untouched, and every one of its walks can be set up again.
    pub(crate) fn resumable_streams(&self, resource_type: &str) -> Option<Vec<StreamCheckpoint>> {
        let streams: Vec<_> = self.streams_of(resource_type).cloned().collect();
        let advanced = streams.iter().any(|s| s.done || s.cursor.is_some());
        let done = streams.iter().all(|s| s.done);
        let opaque = streams.iter().any(|s| s.walk == CheckpointWalk::Opaque);
        (advanced && !done && !opaque).then_some(streams)
    }

    /// The types reached so far.
    pub(crate) fn types(&self) -> BTreeSet<&str> {
        self.streams
            .iter()
            .map(|stream| stream.resource_type.as_str())
            .collect()
    }

    /// Whether `indexes` still hold what was written of `resource_type`.
    pub(crate) fn is_held_by(&self, resource_type: &str, indexes: &IndexStates) -> bool {
        let empty = IndexStates::new();
        let recorded = self.indexes.get(resource_type).unwrap_or(&empty);
        recorded.keys().eq(indexes.keys())
            && indexes
                .iter()
                .all(|(writer, index)| index.continues(&recorded[writer]))
    }

    /// Records the indexes `resource_type` is written to.
    pub(crate) fn set_indexes(&mut self, resource_type: &str, indexes: IndexStates) {
        if indexes.is_empty() {
            self.indexes.remove(resource_type);
        } else {
            self.indexes.insert(resource_type.to_string(), indexes);
        }
    }

    /// Replaces the streams of `resource_type`.
    pub(crate) fn set_streams(&mut self, resource_type: &str, streams: Vec<StreamCheckpoint>) {
        self.streams
            .retain(|stream| stream.resource_type != resource_type);
        self.streams.extend(streams);
    }

    pub(crate) fn stream_mut(
        &mut self,
        resource_type: &str,
        stream: u32,
    ) -> Option<&mut StreamCheckpoint> {
        self.streams
            .iter_mut()
            .find(|s| s.stream == stream && s.resource_type == resource_type)
    }
}

/// The durable progress of a tenant's automatic rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReindexCheckpoint {
    /// The run that owns the checkpoint. A run that resumes it takes it over
    /// under an id of its own, which stops the previous owner's saves.
    pub run_id: String,
    /// What the rebuild covers.
    pub scope: CheckpointScope,
    /// How far it got.
    pub progress: CheckpointProgress,
}

impl ReindexCheckpoint {
    /// The scope as a store keeps it.
    pub fn encode_scope(&self) -> serde_json::Result<String> {
        serde_json::to_string(&self.scope)
    }

    /// The progress as a store keeps it.
    pub fn encode_progress(progress: &CheckpointProgress) -> serde_json::Result<String> {
        serde_json::to_string(progress)
    }

    /// Reads back what a store kept. `None` when this build cannot read it: a
    /// checkpoint only saves work, so an unreadable one counts as absent rather
    /// than failing the rebuild.
    pub fn decode(run_id: impl Into<String>, scope: &str, progress: &str) -> Option<Self> {
        let scope: CheckpointScope = serde_json::from_str(scope).ok()?;
        if scope.format != CHECKPOINT_FORMAT {
            return None;
        }
        Some(Self {
            run_id: run_id.into(),
            scope,
            progress: serde_json::from_str(progress).ok()?,
        })
    }

    /// Whether the rebuild covers `manifest_id`, so marking that manifest as
    /// pending again invalidates it.
    pub fn names_manifest(&self, manifest_id: &str) -> bool {
        self.scope.manifest_ids.contains(manifest_id)
    }

    /// Why a rebuild of `manifests` from `since` cannot continue from here, or
    /// `None` when it can.
    pub(crate) fn discard_reason(
        &self,
        manifests: &BTreeSet<String>,
        fingerprint: &str,
        since: Option<DateTime<Utc>>,
    ) -> Option<&'static str> {
        // A manifest that finished ingesting after the rebuild began may have
        // written resources behind the cursor.
        if !manifests.is_subset(&self.scope.manifest_ids) {
            return Some("the rebuild covers a manifest the checkpoint does not");
        }
        if self.scope.fingerprint != fingerprint {
            return Some("the search parameters or the server build changed");
        }
        match (self.scope.since, since) {
            (None, _) => None,
            (Some(stored), Some(since)) if stored <= since => None,
            _ => Some("the rebuild starts earlier than the checkpoint did"),
        }
    }
}

/// Identifies what index entries are extracted with: the tenant's search
/// parameters, the build of this server and the number of writers. Entries
/// written under another fingerprint may differ, so progress does not carry
/// over.
pub(crate) fn checkpoint_fingerprint(
    registry: &SearchParameterRegistry,
    writers: usize,
    build_id: &str,
) -> String {
    let mut urls = registry.all_urls();
    urls.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update(format!("{build_id}|{writers}\n"));
    for param in urls.iter().filter_map(|url| registry.get_by_url(url)) {
        let mut base = param.base.clone();
        base.sort_unstable();
        let line = serde_json::json!([
            param.url,
            param.code,
            param.param_type,
            param.expression,
            base,
            param.target,
            param.component,
            param.status,
        ]);
        hasher.update(line.to_string());
        hasher.update("\n");
    }
    format!("{:x}", hasher.finalize())
}

/// For the wrappers around a job store, which have to forward every checkpoint
/// call: the trait's defaults would drop one silently.
#[cfg(all(test, feature = "sqlite"))]
pub(crate) mod test_support {
    use super::*;
    use crate::backends::sqlite::SqliteBackend;
    use crate::core::bulk_submit_worker::SubmitWorkerStorage;
    use crate::tenant::{TenantContext, TenantId, TenantPermissions};

    /// Makes each checkpoint call on `wrapper` and checks it against `primary`,
    /// which must hold no pending manifest.
    pub(crate) async fn assert_checkpoint_calls_reach(
        wrapper: &dyn SubmitWorkerStorage,
        primary: &SqliteBackend,
    ) {
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let mut checkpoint = ReindexCheckpoint {
            run_id: "run".to_string(),
            scope: CheckpointScope::new(
                ["Patient".to_string()],
                None,
                BTreeSet::from(["m-1".to_string()]),
                "fingerprint".to_string(),
                Vec::new(),
            ),
            progress: CheckpointProgress::default(),
        };
        let stored = async || primary.load_reindex_checkpoint(&tenant).await.unwrap();

        let begun = wrapper
            .begin_reindex_checkpoint(&tenant, &checkpoint, None)
            .await;
        assert!(begun.unwrap(), "begin");
        assert_eq!(stored().await.as_ref(), Some(&checkpoint), "begin");
        let taken = wrapper
            .begin_reindex_checkpoint(&tenant, &checkpoint, Some("not the owner"))
            .await;
        assert!(!taken.unwrap(), "begin forwards the run it continues");

        checkpoint.progress.streams = vec![StreamCheckpoint {
            cursor: Some("c".to_string()),
            ..StreamCheckpoint::new("Patient", 0, CheckpointWalk::Whole)
        }];
        let saved = wrapper
            .save_reindex_checkpoint(&tenant, "run", &checkpoint.progress)
            .await;
        assert!(saved.unwrap(), "save");
        assert_eq!(stored().await.as_ref(), Some(&checkpoint), "save");
        let loaded = wrapper.load_reindex_checkpoint(&tenant).await.unwrap();
        assert_eq!(loaded.as_ref(), Some(&checkpoint), "load");

        wrapper
            .clear_reindex_checkpoint(&tenant, "run")
            .await
            .unwrap();
        assert_eq!(stored().await, None, "clear");

        primary
            .begin_reindex_checkpoint(&tenant, &checkpoint, None)
            .await
            .unwrap();
        let orphans = wrapper.clear_orphaned_reindex_checkpoints().await.unwrap();
        assert_eq!(orphans, 1, "clear_orphaned");
        assert_eq!(stored().await, None, "clear_orphaned");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{SearchParameterDefinition, SearchParameterStatus};
    use crate::types::SearchParamType;

    fn at(second: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_790_000_000 + second, 123_456_000).unwrap()
    }

    fn manifests(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn checkpoint(since: Option<DateTime<Utc>>) -> ReindexCheckpoint {
        ReindexCheckpoint {
            run_id: "run-1".to_string(),
            scope: CheckpointScope::new(
                ["Patient".to_string()],
                since,
                manifests(&["m-1", "m-2"]),
                "fp".to_string(),
                vec![vec![1, 2], vec![]],
            ),
            progress: CheckpointProgress {
                streams: vec![StreamCheckpoint {
                    cursor: Some("c|1".to_string()),
                    processed: 7,
                    ..StreamCheckpoint::new(
                        "Patient",
                        1,
                        CheckpointWalk::IdRange {
                            start: Some("a".to_string()),
                            end: None,
                        },
                    )
                }],
                finished_manifests: manifests(&["m-2"]),
                indexes: BTreeMap::from([(
                    "Patient".to_string(),
                    BTreeMap::from([(
                        1,
                        IndexState {
                            identity: "uuid".to_string(),
                            written: BTreeMap::from([("0".to_string(), 7)]),
                            ..IndexState::default()
                        },
                    )]),
                )]),
            },
        }
    }

    #[test]
    fn a_checkpoint_survives_its_encoding_and_an_unreadable_one_is_absent() {
        let stored = checkpoint(Some(at(0)));
        let scope = stored.encode_scope().unwrap();
        let progress = ReindexCheckpoint::encode_progress(&stored.progress).unwrap();
        assert_eq!(
            ReindexCheckpoint::decode("run-1", &scope, &progress),
            Some(stored)
        );
        assert_eq!(ReindexCheckpoint::decode("run-1", "{}", &progress), None);
        assert_eq!(ReindexCheckpoint::decode("run-1", &scope, "nope"), None);
        let newer = scope.replace("\"format\":1", "\"format\":2");
        assert_ne!(newer, scope);
        assert_eq!(ReindexCheckpoint::decode("run-1", &newer, &progress), None);
    }

    #[test]
    fn a_checkpoint_is_used_only_for_work_it_covers() {
        let floored = checkpoint(Some(at(10)));
        let reason = |cp: &ReindexCheckpoint, ids: &[&str], fp: &str, since| {
            cp.discard_reason(&manifests(ids), fp, since)
        };
        assert_eq!(reason(&floored, &["m-1"], "fp", Some(at(10))), None);
        assert_eq!(reason(&floored, &["m-1", "m-2"], "fp", Some(at(20))), None);
        assert!(reason(&floored, &["m-1", "m-3"], "fp", Some(at(10))).is_some());
        assert!(reason(&floored, &["m-1"], "other", Some(at(10))).is_some());
        assert!(reason(&floored, &["m-1"], "fp", Some(at(9))).is_some());
        assert!(reason(&floored, &["m-1"], "fp", None).is_some());

        let whole = checkpoint(None);
        assert_eq!(reason(&whole, &["m-1"], "fp", Some(at(0))), None);
        assert_eq!(reason(&whole, &["m-1"], "fp", None), None);
    }

    #[test]
    fn only_a_started_type_with_known_walks_is_resumable() {
        let row = |stream, walk| StreamCheckpoint::new("Patient", stream, walk);
        let mut progress = CheckpointProgress::default();
        assert!(!progress.is_type_done("Patient"));
        assert!(progress.resumable_streams("Patient").is_none());

        progress.set_streams("Patient", vec![row(0, CheckpointWalk::Whole)]);
        assert!(progress.resumable_streams("Patient").is_none());
        progress.stream_mut("Patient", 0).unwrap().cursor = Some("c".to_string());
        assert_eq!(progress.resumable_streams("Patient").unwrap().len(), 1);

        progress.set_streams(
            "Patient",
            vec![
                row(0, CheckpointWalk::Opaque),
                row(1, CheckpointWalk::Opaque),
            ],
        );
        progress.stream_mut("Patient", 0).unwrap().done = true;
        assert!(progress.resumable_streams("Patient").is_none());
        assert!(!progress.is_type_done("Patient"));
        progress.stream_mut("Patient", 1).unwrap().done = true;
        assert!(progress.is_type_done("Patient"));
    }

    #[test]
    fn the_fingerprint_follows_what_is_extracted() {
        let registry = |expression: &str, status| {
            let mut registry = SearchParameterRegistry::new();
            for code in ["b", "a"] {
                registry
                    .register(
                        SearchParameterDefinition::new(
                            format!("http://example.org/{code}"),
                            code,
                            SearchParamType::String,
                            expression,
                        )
                        .with_base(["Patient"])
                        .with_status(status),
                    )
                    .unwrap();
            }
            registry
        };
        let active = SearchParameterStatus::Active;
        let base = checkpoint_fingerprint(&registry("Patient.name", active), 1, "build");
        assert_eq!(
            base,
            checkpoint_fingerprint(&registry("Patient.name", active), 1, "build")
        );
        assert_ne!(
            base,
            checkpoint_fingerprint(&registry("Patient.id", active), 1, "build")
        );
        assert_ne!(
            base,
            checkpoint_fingerprint(
                &registry("Patient.name", SearchParameterStatus::Retired),
                1,
                "build"
            )
        );
        assert_ne!(
            base,
            checkpoint_fingerprint(&registry("Patient.name", active), 2, "build")
        );
        assert_ne!(
            base,
            checkpoint_fingerprint(&registry("Patient.name", active), 1, "other build")
        );
    }
}
