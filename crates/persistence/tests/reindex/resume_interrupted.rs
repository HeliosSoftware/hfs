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
    ManifestLease, PendingReindex, SubmitClaimStrategy, SubmitWorkerStorage,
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

/// The cursors a source was read with, and the read it never answers.
#[derive(Default)]
struct Reads {
    cursors: Mutex<Vec<Option<String>>>,
    hang_on: Option<usize>,
    hung: tokio::sync::Notify,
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
}

/// The store as the ledger of a server that loses power right after a rebuild:
/// the marker's clear never reaches the disk.
struct LostClear<B> {
    store: Arc<B>,
    finished: tokio::sync::Notify,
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
    ) -> StorageResult<bool> {
        self.store
            .begin_reindex_checkpoint(tenant, checkpoint)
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

fn tenant(prefix: &str) -> TenantContext {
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
            format!("{{\"resourceType\":\"Patient\",\"id\":\"p{i}\",\"gender\":\"female\"}}\n")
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

/// What a starting server does with the rebuild `manifest_id` owes, on an
/// operation of its own that reads through `reads`.
async fn start_server<B>(
    backend: &Arc<B>,
    registries: &Arc<TenantSearchRegistries>,
    ledger: Arc<dyn DeferredReindexLedger>,
    reads: &Arc<Reads>,
    manifest_id: &str,
) where
    B: StreamingBulkSubmitProvider + SubmitWorkerStorage + ReindexSource + ReindexTarget + 'static,
{
    let source = Arc::new(TrackedSource {
        inner: backend.clone(),
        reads: reads.clone(),
    });
    let operation = Arc::new(ReindexOperation::with_parts(
        source,
        vec![backend.clone()],
        registries.clone(),
    ));
    let hook = ReindexOnFinish::new(operation)
        .with_batch_size(PAGE)
        .with_ledger(ledger);
    backend.clear_orphaned_reindex_checkpoints().await.unwrap();
    let pending =
        order_pending_reindexes(backend.as_ref(), owed(&**backend, manifest_id).await).await;
    assert_eq!(pending.len(), 1, "the rebuild is still owed");
    for manifest in pending {
        fire_deferred_reindex(
            backend.as_ref(),
            &hook,
            &manifest.tenant,
            &manifest.submission,
            &manifest.manifest_id,
            manifest.resource_types,
            manifest.added_at,
            DeferredReindexScoping {
                since_margin: Duration::from_secs(60),
                // By type and time, as a manifest too large to list its ids.
                ids_max: 0,
            },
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
/// a checkpoint; the next one reads on from it and completes the index.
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
    let tenant = tenant("resume-interrupted");
    let manifest_id = seed(&*backend, &tenant).await;
    assert_eq!(found(&*backend, &tenant).await, 0, "indexing was deferred");

    let first = Reads::hanging_on(3);
    start_server(&backend, &registries, backend.clone(), &first, &manifest_id).await;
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
    assert!(!stream.done && stream.cursor.is_some(), "{stream:?}");
    assert!(
        (1..=indexed as u64).contains(&stream.processed),
        "the checkpoint never leads the index: {stream:?}"
    );

    let second = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        backend.clone(),
        &second,
        &manifest_id,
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
    let tenant = tenant("resume-finished");
    let manifest_id = seed(&*backend, &tenant).await;

    let ledger = Arc::new(LostClear {
        store: backend.clone(),
        finished: tokio::sync::Notify::new(),
    });
    let first = Arc::new(Reads::default());
    start_server(&backend, &registries, ledger.clone(), &first, &manifest_id).await;
    tokio::time::timeout(TIMEOUT, ledger.finished.notified())
        .await
        .expect("the first server finishes the rebuild");
    assert!(!first.cursors.lock().is_empty());
    assert_eq!(found(&*backend, &tenant).await, PATIENTS);

    let second = Arc::new(Reads::default());
    start_server(
        &backend,
        &registries,
        backend.clone(),
        &second,
        &manifest_id,
    )
    .await;
    wait_settled(&*backend, &tenant, &manifest_id).await;

    assert_eq!(*second.cursors.lock(), [], "nothing was read again");
    assert_eq!(found(&*backend, &tenant).await, PATIENTS);
}
