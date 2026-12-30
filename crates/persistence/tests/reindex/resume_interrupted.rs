//! #4342: an automatic rebuild a restart interrupted continues from its
//! checkpoint, and one that had finished is not run again.
//!
//! The restart is played inside one process. The first "server" is a
//! [`ReindexOperation`] whose source stops answering, so its run never gets any
//! further; the second is a new operation and hook over the same store, which
//! share nothing with the first but what the store kept.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use helios_persistence::core::bulk_submit_worker::{
    ManifestLease, PendingReindex, ResumedRebuilds, SubmitClaimStrategy, SubmitWorkerStorage,
    order_pending_reindexes,
};
use helios_persistence::core::{
    BulkProcessingOptions, DeferredReindexScoping, SearchProvider, StreamingBulkSubmitProvider,
    SubmissionId, WorkerId, fire_deferred_reindex,
};
use helios_persistence::error::StorageResult;
use helios_persistence::search::{
    CheckpointProgress, DeferredReindexLedger, ReindexCheckpoint, ReindexIdRange, ReindexOnFinish,
    ReindexOperation, ReindexSource, ReindexTarget, ResourcePage, TenantSearchRegistries,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_persistence::types::{
    SearchParamType, SearchParameter, SearchQuery, SearchValue, StoredResource,
};
use parking_lot::Mutex;

const PATIENTS: usize = 8;
const PAGE: u32 = 2;
const TIMEOUT: Duration = Duration::from_secs(60);

/// The cursors a source was read with, the read it never answers, and what
/// happens in the store while the source is counted.
#[derive(Default)]
struct Reads {
    cursors: Mutex<Vec<Option<String>>>,
    /// The ids asked for by name, one entry per read.
    named: Mutex<Vec<Vec<String>>>,
    hang_on: Option<usize>,
    /// The manifests name their resources, as small ones do.
    by_id: bool,
    /// The rebuild has no time floor, so it walks its types whole.
    no_floor: bool,
    /// The rebuild drops the value indexes and builds them at its end.
    bulk_index_rebuild: bool,
    /// The manifests have just been ingested; no server was restarted.
    live: bool,
    /// Every refresh of the planner statistics, and whether it was forced.
    refreshes: Mutex<Vec<bool>>,
    hang_on_forced_refresh: bool,
    hung: tokio::sync::Notify,
    during_count: tokio::sync::Mutex<Option<futures::future::BoxFuture<'static, ()>>>,
}

impl Reads {
    fn hanging_on(read: usize) -> Arc<Self> {
        Arc::new(Self {
            hang_on: Some(read),
            ..Default::default()
        })
    }
}

/// A real source, or a view of one, that reports its page reads to [`Reads`].
/// Unlike `clear_interrupted::InterruptibleSource` it keeps the time-scoped
/// view, which is the walk a large automatic rebuild takes.
struct TrackedSource {
    inner: Arc<dyn ReindexSource>,
    reads: Arc<Reads>,
}

impl TrackedSource {
    fn view(&self, inner: Arc<dyn ReindexSource>) -> Arc<dyn ReindexSource> {
        Arc::new(Self {
            inner,
            reads: self.reads.clone(),
        })
    }
}

#[async_trait::async_trait]
impl ReindexSource for TrackedSource {
    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        self.inner.list_resource_types(tenant).await
    }

    async fn count_resources(&self, tenant: &TenantContext, t: &str) -> StorageResult<u64> {
        if let Some(event) = self.reads.during_count.lock().await.take() {
            event.await;
        }
        self.inner.count_resources(tenant, t).await
    }

    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage> {
        let read = {
            let mut cursors = self.reads.cursors.lock();
            cursors.push(cursor.map(str::to_string));
            cursors.len()
        };
        if self.reads.hang_on == Some(read) {
            self.reads.hung.notify_one();
            std::future::pending::<()>().await;
        }
        self.inner
            .fetch_resources_page(tenant, resource_type, cursor, limit)
            .await
    }

    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        let read = {
            let mut named = self.reads.named.lock();
            named.push(ids.to_vec());
            named.len()
        };
        if self.reads.hang_on == Some(read) {
            self.reads.hung.notify_one();
            std::future::pending::<()>().await;
        }
        self.inner
            .fetch_resources_by_ids(tenant, resource_type, ids)
            .await
    }

    fn with_id_range(
        self: Arc<Self>,
        range: ReindexIdRange,
    ) -> StorageResult<Arc<dyn ReindexSource>> {
        Ok(self.view(self.inner.clone().with_id_range(range)?))
    }

    fn with_updated_since(
        self: Arc<Self>,
        since: DateTime<Utc>,
    ) -> StorageResult<Arc<dyn ReindexSource>> {
        Ok(self.view(self.inner.clone().with_updated_since(since)?))
    }

    async fn refresh_planner_statistics(&self, force: bool) {
        self.reads.refreshes.lock().push(force);
        if force && self.reads.hang_on_forced_refresh {
            self.reads.hung.notify_one();
            std::future::pending::<()>().await;
        }
        self.inner.refresh_planner_statistics(force).await;
    }
}

/// The store as the ledger of a server that loses power right after a rebuild:
/// the marker's clear never reaches the disk.
struct LostClear<B> {
    store: Arc<B>,
    finished: tokio::sync::Notify,
}

impl<B> LostClear<B> {
    fn over(store: &Arc<B>) -> Arc<Self> {
        Arc::new(Self {
            store: store.clone(),
            finished: tokio::sync::Notify::new(),
        })
    }

    async fn await_finished(&self) {
        tokio::time::timeout(TIMEOUT, self.finished.notified())
            .await
            .expect("the server finishes the rebuild");
    }
}

#[async_trait::async_trait]
impl<B: SubmitWorkerStorage> DeferredReindexLedger for LostClear<B> {
    async fn rebuild_finished(&self, _tenant: &TenantContext, _manifest_id: &str) -> bool {
        self.finished.notify_one();
        false
    }

    async fn load_checkpoint(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<Option<ReindexCheckpoint>> {
        self.store.load_reindex_checkpoint(tenant).await
    }

    async fn begin_checkpoint(
        &self,
        tenant: &TenantContext,
        checkpoint: &ReindexCheckpoint,
        continues: Option<&str>,
    ) -> StorageResult<bool> {
        self.store
            .begin_reindex_checkpoint(tenant, checkpoint, continues)
            .await
    }

    async fn save_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
        progress: &CheckpointProgress,
    ) -> StorageResult<bool> {
        self.store
            .save_reindex_checkpoint(tenant, run_id, progress)
            .await
    }
}

pub fn tenant(prefix: &str) -> TenantContext {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    TenantContext::new(
        TenantId::new(format!("{prefix}-{suffix}")),
        TenantPermissions::full_access(),
    )
}

/// Claims the fixture's manifest. A store shared with other suites may hold
/// older ones; those are given back.
async fn claim<B: SubmitClaimStrategy>(backend: &B, manifest_id: &str) -> ManifestLease {
    let worker = WorkerId::new(format!("resume-{}", uuid::Uuid::new_v4()));
    let mut others = Vec::new();
    let lease = loop {
        let lease = backend
            .claim_next_manifest(&worker, Duration::from_secs(300))
            .await
            .unwrap()
            .expect("the fixture's manifest is claimable");
        if lease.manifest_id == manifest_id {
            break lease;
        }
        others.push(lease);
    };
    for other in others {
        backend.release(other).await.unwrap();
    }
    lease
}

/// Ingests [`PATIENTS`] through a finished manifest whose indexing was
/// deferred, and marks the rebuild it owes. Returns the manifest's id.
async fn seed<B>(backend: &B, tenant: &TenantContext) -> String
where
    B: StreamingBulkSubmitProvider + SubmitClaimStrategy + SubmitWorkerStorage,
{
    seed_ids(backend, tenant, "p").await
}

/// [`seed`] with resource ids that start with `prefix`.
async fn seed_ids<B>(backend: &B, tenant: &TenantContext, prefix: &str) -> String
where
    B: StreamingBulkSubmitProvider + SubmitClaimStrategy + SubmitWorkerStorage,
{
    let submission = SubmissionId::generate("resume-interrupted");
    backend
        .create_submission(tenant, &submission, None)
        .await
        .unwrap();
    let manifest_id = backend
        .add_manifest(
            tenant,
            &submission,
            Some("http://provider/resume.json"),
            None,
        )
        .await
        .unwrap()
        .manifest_id;
    let lease = claim(backend, &manifest_id).await;
    let lines: String = (0..PATIENTS)
        .map(|i| {
            format!(
                "{{\"resourceType\":\"Patient\",\"id\":\"{prefix}{i}\",\"gender\":\"female\"}}\n"
            )
        })
        .collect();
    let ingested = backend
        .process_ndjson_stream(
            tenant,
            &submission,
            &manifest_id,
            "Patient",
            Box::new(tokio::io::BufReader::new(std::io::Cursor::new(
                lines.into_bytes(),
            ))),
            &BulkProcessingOptions::new()
                .with_file_url("http://provider/Patient.ndjson")
                .with_defer_indexing(true),
        )
        .await
        .unwrap();
    assert_eq!(ingested.counts.success, PATIENTS as u64);
    backend.finish_manifest(&lease).await.unwrap();
    backend
        .mark_manifest_index_pending(&lease, &["Patient".to_string()])
        .await
        .unwrap();
    manifest_id
}

/// How many of the tenant's Patients a `gender=female` search finds.
async fn found<B: SearchProvider + ?Sized>(backend: &B, tenant: &TenantContext) -> usize {
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "gender".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("female")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(tenant, &query).await.unwrap();
    result.resources.items.len()
}

async fn owed<B: SubmitWorkerStorage>(backend: &B, manifest_id: &str) -> Vec<PendingReindex> {
    let mut pending = backend
        .list_manifests_awaiting_reindex(10_000)
        .await
        .unwrap();
    pending.retain(|pending| pending.manifest_id == manifest_id);
    pending
}

/// What a starting server does with the rebuilds `manifest_ids` owe, on an
/// operation of its own that reads through `reads` and writes to `writers`.
async fn start_server<B>(
    backend: &Arc<B>,
    registries: &Arc<TenantSearchRegistries>,
    writers: &[Arc<dyn ReindexTarget>],
    ledger: Arc<dyn DeferredReindexLedger>,
    reads: &Arc<Reads>,
    manifest_ids: &[&str],
) where
    B: StreamingBulkSubmitProvider + SubmitWorkerStorage + ReindexSource + ReindexTarget + 'static,
{
    let source = Arc::new(TrackedSource {
        inner: backend.clone(),
        reads: reads.clone(),
    });
    let operation = Arc::new(ReindexOperation::with_parts(
        source,
        writers.to_vec(),
        registries.clone(),
    ));
    let hook = ReindexOnFinish::new(operation)
        .with_batch_size(PAGE)
        .with_max_resources(2 * PATIENTS)
        .with_bulk_index_rebuild(reads.bulk_index_rebuild)
        .with_ledger(ledger);
    backend.clear_orphaned_reindex_checkpoints().await.unwrap();
    let mut pending = Vec::new();
    for manifest_id in manifest_ids {
        pending.extend(owed(&**backend, manifest_id).await);
    }
    assert_eq!(pending.len(), manifest_ids.len(), "still owed");
    let pending = order_pending_reindexes(backend.as_ref(), pending).await;
    let resumed = ResumedRebuilds::new(pending.len());
    for manifest in pending {
        fire_deferred_reindex(
            backend.as_ref(),
            &hook,
            &manifest.tenant,
            &manifest.submission,
            &manifest.manifest_id,
            manifest.resource_types,
            manifest.added_at.filter(|_| !reads.no_floor),
            DeferredReindexScoping {
                since_margin: Duration::from_secs(60),
                // `0` is by type and time, as a manifest too large to list its
                // ids.
                ids_max: if reads.by_id {
                    DeferredReindexScoping::default().ids_max
                } else {
                    0
                },
            },
            (!reads.live).then_some(&resumed),
        )
        .await;
    }
}

/// Waits until neither the marker nor the checkpoint is left.
async fn wait_settled<B: SubmitWorkerStorage>(
    backend: &B,
    tenant: &TenantContext,
    manifest_id: &str,
) {
    tokio::time::timeout(TIMEOUT, async {
        while !owed(backend, manifest_id).await.is_empty()
            || backend
                .load_reindex_checkpoint(tenant)
                .await
                .unwrap()
                .is_some()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("a finished rebuild leaves neither its marker nor its checkpoint");
}

/// A server that stops in the middle of a rebuild leaves part of the index and
/// a checkpoint; the next one reads on from it and completes the index, whether
/// the rebuild has a time floor or walks the type whole.
pub async fn assert_interrupted_rebuild_resumes<B>(
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + SearchProvider
        + ReindexSource
        + ReindexTarget
        + 'static,
{
    let writers: [Arc<dyn ReindexTarget>; 1] = [backend.clone()];
    for no_floor in [false, true] {
        let tenant = tenant("resume-interrupted");
        let manifest_id = seed(&*backend, &tenant).await;
        assert_eq!(found(&*backend, &tenant).await, 0, "indexing was deferred");

        let first = Arc::new(Reads {
            hang_on: Some(3),
            no_floor,
            ..Default::default()
        });
        start_server(
            &backend,
            &registries,
            &writers,
            backend.clone(),
            &first,
            &[&manifest_id],
        )
        .await;
        tokio::time::timeout(TIMEOUT, first.hung.notified())
            .await
            .expect("the first server reaches its third page");

        let indexed = found(&*backend, &tenant).await;
        assert_eq!(indexed, 2 * PAGE as usize, "two pages were written");
        let stored = backend
            .load_reindex_checkpoint(&tenant)
            .await
            .unwrap()
            .expect("the interrupted rebuild left a checkpoint");
        let [stream] = &stored.progress.streams[..] else {
            panic!("one stream of one type: {stored:?}");
        };
        assert_eq!(stored.scope.since.is_none(), no_floor);
        assert!(!stream.done && stream.cursor.is_some(), "{stream:?}");
        assert!(
            (1..=indexed as u64).contains(&stream.processed),
            "the checkpoint never leads the index: {stream:?}"
        );

        let second = Arc::new(Reads {
            no_floor,
            ..Default::default()
        });
        start_server(
            &backend,
            &registries,
            &writers,
            backend.clone(),
            &second,
            &[&manifest_id],
        )
        .await;
        wait_settled(&*backend, &tenant, &manifest_id).await;

        assert_eq!(
            second.cursors.lock().first(),
            Some(&stream.cursor),
            "the second server starts where the checkpoint says"
        );
        assert_eq!(found(&*backend, &tenant).await, PATIENTS);
    }
}

/// The retention sweep deletes a submission with its manifests, and with them
/// the only record that a rebuild is owed (#4342).
pub async fn assert_an_expired_submission_waits_for_its_rebuild<B>(backend: &B)
where
    B: StreamingBulkSubmitProvider + SubmitClaimStrategy + SubmitWorkerStorage,
{
    for aborted in [false, true] {
        let tenant = tenant("expired-pending");
        let manifest_id = seed(backend, &tenant).await;
        let submission = owed(backend, &manifest_id).await.remove(0).submission;
        if aborted {
            backend
                .abort_submission(&tenant, &submission, "test")
                .await
                .unwrap();
        } else {
            backend
                .complete_submission(&tenant, &submission)
                .await
                .unwrap();
        }
        // Another tenant may use the same id.
        let other = self::tenant("expired-idle");
        backend
            .create_submission(&other, &submission, None)
            .await
            .unwrap();
        backend
            .complete_submission(&other, &submission)
            .await
            .unwrap();
        let later = Utc::now() + chrono::Duration::hours(1);
        let listed = async |tenant: &TenantContext| {
            backend
                .list_expired_submissions(later, Duration::ZERO, 10_000)
                .await
                .unwrap()
                .iter()
                .any(|expired| {
                    expired.tenant.tenant_id() == tenant.tenant_id() && expired.id == submission
                })
        };

        assert!(listed(&other).await, "aborted: {aborted}");
        assert!(!listed(&tenant).await, "aborted: {aborted}");
        assert!(
            !backend
                .purge_submission(&tenant, &submission, later)
                .await
                .unwrap()
        );
        assert_eq!(owed(backend, &manifest_id).await.len(), 1);

        backend
            .clear_manifest_index_pending(&tenant, &manifest_id)
            .await
            .unwrap();
        assert!(listed(&tenant).await, "aborted: {aborted}");
        assert!(
            backend
                .purge_submission(&tenant, &submission, later)
                .await
                .unwrap()
        );
    }
}

/// Small manifests name their resources and keep no checkpoint, so what a stop
/// repeats is the generation it interrupted: the manifests of the ones before it
/// are finished, whatever is still queued (#4342).
pub async fn assert_a_restart_repeats_only_the_manifests_under_way<B>(
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + SearchProvider
        + ReindexSource
        + ReindexTarget
        + 'static,
{
    let writers: [Arc<dyn ReindexTarget>; 1] = [backend.clone()];
    let tenant = tenant("resume-small");
    let mut manifests = Vec::new();
    for prefix in ["a", "b", "c", "d", "e"] {
        manifests.push(seed_ids(&*backend, &tenant, prefix).await);
    }
    let all: Vec<&str> = manifests.iter().map(String::as_str).collect();

    // A generation takes two manifests, so the last page is never in the first.
    let first = Arc::new(Reads {
        by_id: true,
        hang_on: Some(5 * PATIENTS / PAGE as usize),
        ..Default::default()
    });
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &first,
        &all,
    )
    .await;
    tokio::time::timeout(TIMEOUT, first.hung.notified())
        .await
        .expect("the first server reaches its last page");
    let mut left = Vec::new();
    for manifest_id in &all {
        if !owed(&*backend, manifest_id).await.is_empty() {
            left.push(*manifest_id);
        }
    }
    assert!((1..=2).contains(&left.len()), "still owed: {left:?}");

    let second = Arc::new(Reads {
        by_id: true,
        ..Default::default()
    });
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &second,
        &left,
    )
    .await;
    for manifest_id in &left {
        wait_settled(&*backend, &tenant, manifest_id).await;
    }
    assert_eq!(
        second.named.lock().iter().flatten().count(),
        left.len() * PATIENTS
    );
    assert_eq!(found(&*backend, &tenant).await, 5 * PATIENTS);
}

/// However many tenants a start resumes, the planner statistics are forced once,
/// and again by the next start if this one stops before that is over (#4342).
#[allow(dead_code)] // Only SQLite and PostgreSQL run it.
pub async fn assert_a_start_forces_the_statistics_once<B>(
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + ReindexSource
        + ReindexTarget
        + 'static,
{
    let forced = |reads: &Reads| reads.refreshes.lock().iter().filter(|f| **f).count();
    for by_id in [true, false] {
        let mut manifests = Vec::new();
        for name in ["one", "two", "three", "one"] {
            let tenant = tenant(&format!("statistics-{name}"));
            let prefix = format!("s{}-", manifests.len());
            let manifest_id = seed_ids(&*backend, &tenant, &prefix).await;
            manifests.push((tenant, manifest_id));
        }
        let writers: [Arc<dyn ReindexTarget>; 1] = [backend.clone()];
        for hang in [true, false] {
            let mut left = Vec::new();
            for (tenant, manifest_id) in &manifests {
                if !owed(&*backend, manifest_id).await.is_empty() {
                    left.push((tenant.clone(), manifest_id.as_str()));
                }
            }
            assert!(!left.is_empty(), "the stop left nothing to resume");
            let reads = Arc::new(Reads {
                by_id,
                hang_on_forced_refresh: hang,
                ..Default::default()
            });
            let ids: Vec<&str> = left.iter().map(|(_, id)| *id).collect();
            start_server(
                &backend,
                &registries,
                &writers,
                backend.clone(),
                &reads,
                &ids,
            )
            .await;
            if hang {
                tokio::time::timeout(TIMEOUT, reads.hung.notified())
                    .await
                    .expect("the statistics are forced");
                // The other tenants end meanwhile.
                tokio::time::sleep(Duration::from_secs(1)).await;
            } else {
                for (tenant, manifest_id) in &left {
                    wait_settled(&*backend, tenant, manifest_id).await;
                }
            }
            assert_eq!(forced(&reads), 1, "by_id={by_id} hang={hang}");
        }
    }
}

/// Rebuilds one small manifest to its end, by the ids of its resources or by its
/// type, `whole` or since the manifest was registered, on a running server
/// (`live`) or a restarted one.
#[allow(dead_code)] // Only PostgreSQL keeps planner statistics.
pub async fn rebuild_one<B>(
    backend: &Arc<B>,
    registries: &Arc<TenantSearchRegistries>,
    by_id: bool,
    whole: bool,
    live: bool,
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + ReindexSource
        + ReindexTarget
        + 'static,
{
    let writers: [Arc<dyn ReindexTarget>; 1] = [backend.clone()];
    let tenant = tenant("rebuild-one");
    let manifest_id = seed_ids(&**backend, &tenant, "one").await;
    let reads = Arc::new(Reads {
        by_id,
        no_floor: whole,
        live,
        ..Default::default()
    });
    start_server(
        backend,
        registries,
        &writers,
        backend.clone(),
        &reads,
        &[&manifest_id],
    )
    .await;
    wait_settled(&**backend, &tenant, &manifest_id).await;
}

/// Another manifest that is pending next to the interrupted rebuild, and which
/// its checkpoint does not name, neither discards the progress nor is skipped.
pub async fn assert_another_pending_manifest_keeps_the_progress<B>(
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + SearchProvider
        + ReindexSource
        + ReindexTarget
        + 'static,
{
    let writers: [Arc<dyn ReindexTarget>; 1] = [backend.clone()];
    let tenant = tenant("resume-two");
    let interrupted = seed(&*backend, &tenant).await;
    let first = Reads::hanging_on(3);
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &first,
        &[&interrupted],
    )
    .await;
    tokio::time::timeout(TIMEOUT, first.hung.notified())
        .await
        .expect("the first server reaches its third page");
    let other = seed_ids(&*backend, &tenant, "q").await;
    let stored = backend
        .load_reindex_checkpoint(&tenant)
        .await
        .unwrap()
        .expect("the interrupted rebuild left a checkpoint");

    let second = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &second,
        &[&other, &interrupted],
    )
    .await;
    wait_settled(&*backend, &tenant, &interrupted).await;
    wait_settled(&*backend, &tenant, &other).await;

    assert_eq!(
        second.cursors.lock().first(),
        Some(&stored.progress.streams[0].cursor)
    );
    assert_eq!(found(&*backend, &tenant).await, 2 * PATIENTS);
}

/// A rebuild that finished but whose marker survived is owed on paper only: the
/// next server reads no page and clears the marker.
pub async fn assert_finished_rebuild_is_not_repeated<B>(
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + SearchProvider
        + ReindexSource
        + ReindexTarget
        + 'static,
{
    let writers: [Arc<dyn ReindexTarget>; 1] = [backend.clone()];
    let tenant = tenant("resume-finished");
    let manifest_id = seed(&*backend, &tenant).await;

    let ledger = LostClear::over(&backend);
    let first = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        &writers,
        ledger.clone(),
        &first,
        &[&manifest_id],
    )
    .await;
    ledger.await_finished().await;
    assert!(!first.cursors.lock().is_empty());
    assert_eq!(found(&*backend, &tenant).await, PATIENTS);

    let second = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &second,
        &[&manifest_id],
    )
    .await;
    wait_settled(&*backend, &tenant, &manifest_id).await;

    assert_eq!(*second.cursors.lock(), [], "nothing was read again");
    assert_eq!(found(&*backend, &tenant).await, PATIENTS);
}

/// The caller makes the index build at the end of a bulk index rebuild fail
/// once. The retry finds every page written, so it reads none, and must still
/// build the indexes before it clears the marker; the caller checks them.
#[allow(dead_code)] // Only PostgreSQL can make an index build fail on demand.
pub async fn assert_a_failed_index_build_is_retried<B>(
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + SearchProvider
        + ReindexSource
        + ReindexTarget
        + 'static,
{
    let writers: [Arc<dyn ReindexTarget>; 1] = [backend.clone()];
    let tenant = tenant("resume-index-build");
    let manifest_id = seed(&*backend, &tenant).await;
    let reads = Arc::new(Reads {
        no_floor: true,
        bulk_index_rebuild: true,
        ..Default::default()
    });
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &reads,
        &[&manifest_id],
    )
    .await;
    wait_settled(&*backend, &tenant, &manifest_id).await;

    assert_eq!(
        reads.cursors.lock().iter().filter(|c| c.is_none()).count(),
        1,
        "the retry reads nothing again"
    );
    assert_eq!(found(&*backend, &tenant).await, PATIENTS);
}

/// Whatever invalidates the checkpoint after a run read it, and before the run
/// takes it over, wins: here the index is cleared while the run counts its
/// types. Taking the old progress over would skip them and clear the marker
/// over an empty index.
pub async fn assert_a_checkpoint_invalidated_while_counting_is_not_resumed<B>(
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + SearchProvider
        + ReindexSource
        + ReindexTarget
        + 'static,
{
    let tenant = tenant("resume-invalidated");
    let manifest_id = seed(&*backend, &tenant).await;
    let writers: [Arc<dyn ReindexTarget>; 1] = [backend.clone()];
    let ledger = LostClear::over(&backend);
    let first = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        &writers,
        ledger.clone(),
        &first,
        &[&manifest_id],
    )
    .await;
    ledger.await_finished().await;
    assert_eq!(found(&*backend, &tenant).await, PATIENTS);

    let second = Arc::new(Reads::default());
    let cleared = (backend.clone(), tenant.clone());
    *second.during_count.lock().await = Some(Box::pin(async move {
        let (backend, tenant) = cleared;
        backend
            .clear_search_index_for_types(&tenant, Some(&["Patient".to_string()]))
            .await
            .unwrap();
    }));
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &second,
        &[&manifest_id],
    )
    .await;
    wait_settled(&*backend, &tenant, &manifest_id).await;

    assert_eq!(found(&*backend, &tenant).await, PATIENTS);
    assert_eq!(second.cursors.lock().first(), Some(&None));
}

/// A checkpoint is only as good as the index it describes, which here is
/// `index` and not the store that keeps the checkpoint: it is continued while
/// that index still holds what was written to it, also when the rebuild itself
/// created it, and dropped once `lose` took some of it away (#4342).
/// `interrupted` runs when the first server has stopped after two pages.
#[allow(dead_code)]
pub async fn assert_a_checkpoint_does_not_outlive_its_index<B, I>(
    tenant: TenantContext,
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
    index: Arc<I>,
    interrupted: impl AsyncFnOnce(),
    lose: impl AsyncFnOnce(),
) where
    B: StreamingBulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + ReindexSource
        + ReindexTarget
        + 'static,
    I: SearchProvider + ReindexTarget + 'static,
{
    let manifest_id = seed(&*backend, &tenant).await;
    let writers: [Arc<dyn ReindexTarget>; 2] = [backend.clone(), index.clone()];

    let first = Reads::hanging_on(3);
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &first,
        &[&manifest_id],
    )
    .await;
    tokio::time::timeout(TIMEOUT, first.hung.notified())
        .await
        .expect("the first server reaches its third page");
    interrupted().await;

    let ledger = LostClear::over(&backend);
    let second = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        &writers,
        ledger.clone(),
        &second,
        &[&manifest_id],
    )
    .await;
    ledger.await_finished().await;
    assert!(
        matches!(second.cursors.lock().first(), Some(Some(_))),
        "the same index continues from the checkpoint"
    );
    wait_found(&*index, &tenant, PATIENTS).await;

    let ledger = LostClear::over(&backend);
    let third = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        &writers,
        ledger.clone(),
        &third,
        &[&manifest_id],
    )
    .await;
    ledger.await_finished().await;
    assert_eq!(*third.cursors.lock(), [], "a finished type is not repeated");

    lose().await;
    let last = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        &writers,
        backend.clone(),
        &last,
        &[&manifest_id],
    )
    .await;
    wait_settled(&*backend, &tenant, &manifest_id).await;
    assert_eq!(last.cursors.lock().first(), Some(&None));
    wait_found(&*index, &tenant, PATIENTS).await;
}

/// [`found`] on an index that shows a write only after its next refresh.
async fn wait_found<I: SearchProvider>(index: &I, tenant: &TenantContext, expected: usize) {
    tokio::time::timeout(TIMEOUT, async {
        while found(index, tenant).await != expected {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("a search never found the {expected} resources"));
}
