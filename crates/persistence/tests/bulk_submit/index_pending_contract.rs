// Shared #1125 deferred-rebuild marker regressions (#1283), run against every
// backend whose job store records it. The including module aliases the
// library as `persistence`.
use persistence::core::bulk_submit::{
    BulkProcessingOptions, BulkSubmitProvider, StreamingBulkSubmitProvider, SubmissionId,
};
use persistence::core::bulk_submit_worker::{
    ManifestLease, PendingReindex, ResumedRebuilds, SubmitClaimStrategy, SubmitWorkerStorage,
    clear_empty_pending_reindex,
};
use persistence::core::{DeferredReindexScoping, ManifestPublicationStatus, fire_deferred_reindex};
use persistence::core::{PurgableStorage, ResourceStorage, WorkerId};
use persistence::search::{
    CheckpointProgress, CheckpointScope, CheckpointWalk, ReindexCheckpoint, ReindexOnFinish,
    ReindexOperation, ReindexRequest, ReindexStatus, ReindexableStorage, StreamCheckpoint,
    TenantSearchRegistries,
};
use persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use std::sync::Arc;
use std::time::Duration;

/// Claims until `worker` holds `manifest_id` of `submission`. Other suites may
/// share the store, so any other manifest claimed on the way is released back
/// to `pending` rather than left leased.
async fn claim_manifest<B>(
    backend: &B,
    worker: &WorkerId,
    submission: &SubmissionId,
    manifest_id: &str,
) -> ManifestLease
where
    B: SubmitClaimStrategy,
{
    let mut held = Vec::new();
    let mut reached = None;
    for _ in 0..256 {
        let Some(lease) = backend
            .claim_next_manifest(worker, Duration::from_secs(300))
            .await
            .unwrap()
        else {
            break;
        };
        if &lease.submission_id == submission && lease.manifest_id == manifest_id {
            reached = Some(lease);
            break;
        }
        held.push(lease);
    }
    for lease in held {
        backend.release(lease).await.unwrap();
    }
    reached.expect("the fixture's manifest is claimable")
}

/// A manifest turns terminal and records the rebuild it owes in one step, also
/// when it failed, and drops the checkpoint that names it. A publication whose
/// lease is gone records nothing (#4342).
pub async fn publication_records_the_owed_rebuild<B>(
    backend: &B,
    tenant: &TenantContext,
    stores_types: bool,
) where
    B: BulkSubmitProvider + SubmitClaimStrategy + SubmitWorkerStorage,
{
    let submission = SubmissionId::generate("publication-owes");
    backend
        .create_submission(tenant, &submission, None)
        .await
        .unwrap();
    let failed = ManifestPublicationStatus::Failed {
        error_message: "one file was missing".to_string(),
    };
    let types = vec!["Patient".to_string()];
    for (name, terminal, owed) in [
        ("completed", ManifestPublicationStatus::Completed, true),
        ("failed", failed, true),
        ("nothing-owed", ManifestPublicationStatus::Completed, false),
    ] {
        let url = format!("http://provider/{name}.json");
        let manifest_id = backend
            .add_manifest(tenant, &submission, Some(&url), None)
            .await
            .unwrap()
            .manifest_id;
        let worker = WorkerId::new(format!("publication-owes-{}", uuid::Uuid::new_v4()));
        let lease = claim_manifest(backend, &worker, &submission, &manifest_id).await;
        let stored = checkpoint("run", &[&manifest_id]);
        backend
            .begin_reindex_checkpoint(tenant, &stored, None)
            .await
            .unwrap();
        let index_pending = owed.then_some(&types[..]);

        let stale = ManifestLease {
            fencing_token: lease.fencing_token + 1,
            ..lease.clone()
        };
        backend
            .publish_manifest_artifacts(&stale, &[], terminal.clone(), index_pending)
            .await
            .expect_err("the lease is not held");
        assert!(pending_for(backend, &manifest_id).await.is_none());

        backend
            .publish_manifest_artifacts(&lease, &[], terminal, index_pending)
            .await
            .unwrap();
        let pending = pending_for(backend, &manifest_id).await;
        assert_eq!(pending.is_some(), owed, "{name}");
        if let Some(pending) = pending {
            if stores_types {
                assert_eq!(pending.resource_types, types, "{name}");
            }
            assert_eq!(backend.load_reindex_checkpoint(tenant).await.unwrap(), None);
        }
    }
}

/// A marker that names no type is cleared if the manifest stored nothing, and
/// stays if it did (#4342).
pub async fn a_marker_without_types_is_cleared_unless_something_was_stored<B>(
    backend: &B,
    tenant: &TenantContext,
) where
    B: StreamingBulkSubmitProvider + SubmitClaimStrategy + SubmitWorkerStorage,
{
    for stored in [false, true] {
        let submission = SubmissionId::generate("no-types");
        backend
            .create_submission(tenant, &submission, None)
            .await
            .unwrap();
        let manifest_id = backend
            .add_manifest(tenant, &submission, Some("http://provider/n.json"), None)
            .await
            .unwrap()
            .manifest_id;
        let worker = WorkerId::new("no-types");
        let lease = claim_manifest(backend, &worker, &submission, &manifest_id).await;
        if stored {
            backend
                .process_ndjson_stream(
                    tenant,
                    &submission,
                    &manifest_id,
                    "Patient",
                    Box::new(std::io::Cursor::new(
                        b"{\"resourceType\":\"Patient\",\"id\":\"no-types\"}\n".to_vec(),
                    )),
                    &BulkProcessingOptions::new().with_file_url("http://provider/P.ndjson"),
                )
                .await
                .unwrap();
        }
        backend
            .mark_manifest_index_pending(&lease, &[])
            .await
            .unwrap();
        backend.finish_manifest(&lease).await.unwrap();
        let mut pending = pending_for(backend, &manifest_id).await.unwrap();
        // SQLite finds the types of a manifest that stored something.
        assert!(stored || pending.resource_types.is_empty());
        pending.resource_types.clear();

        clear_empty_pending_reindex(backend, &pending).await;
        assert_eq!(pending_for(backend, &manifest_id).await.is_some(), stored);
    }
}

/// The fixture's entry in the startup listing. Other suites may share the
/// store, so the listing is searched rather than expected to hold only it.
async fn pending_for<B>(backend: &B, manifest_id: &str) -> Option<PendingReindex>
where
    B: SubmitWorkerStorage,
{
    backend
        .list_manifests_awaiting_reindex(10_000)
        .await
        .unwrap()
        .into_iter()
        .find(|pending| pending.manifest_id == manifest_id)
}

/// With every command on the checkpoints refused for lack of privileges,
/// publishing records the marker, and `clearOnly` and purges succeed (#4342).
#[allow(dead_code)]
pub async fn refused_checkpoints_break_nothing<B>(
    backend: &Arc<B>,
    registries: Arc<TenantSearchRegistries>,
    tenant: &TenantContext,
) where
    B: BulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + PurgableStorage
        + ReindexableStorage
        + 'static,
{
    let submission = SubmissionId::generate("refused-checkpoints");
    backend
        .create_submission(tenant, &submission, None)
        .await
        .unwrap();
    let manifest_id = backend
        .add_manifest(tenant, &submission, Some("http://provider/r.json"), None)
        .await
        .unwrap()
        .manifest_id;
    let worker = WorkerId::new("refused-checkpoints");
    let lease = claim_manifest(&**backend, &worker, &submission, &manifest_id).await;
    let types = ["Patient".to_string()];
    backend
        .publish_manifest_artifacts(
            &lease,
            &[],
            ManifestPublicationStatus::Completed,
            Some(&types),
        )
        .await
        .unwrap();
    assert!(pending_for(&**backend, &manifest_id).await.is_some());

    let operation = Arc::new(ReindexOperation::new(backend.clone(), registries));
    let _hook = ReindexOnFinish::new(operation.clone()).with_ledger(backend.clone());
    let job = operation
        .start(tenant.clone(), ReindexRequest::all().clear_only(), None)
        .await
        .unwrap();
    let status = loop {
        let status = operation.get_progress(&job).await.unwrap().status;
        if !status.is_running() {
            break status;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(status, ReindexStatus::Completed);
    backend.purge_all(tenant, "Patient").await.unwrap();
    backend
        .purge_tenant_data(tenant.tenant_id().as_str())
        .await
        .unwrap();
}

/// A marked manifest is what a restarted server finds and re-fires, for the
/// tenant and submission it was ingested under; clearing it from another
/// tenant does nothing, and clearing it from its own removes it (#1283).
///
/// `stores_types` is whether the backend keeps the types it was marked with.
/// SQLite derives them from the manifest's entry results instead, and this
/// fixture ingests none.
pub async fn marked_manifest_is_listed_until_cleared<B>(
    backend: &B,
    tenant: &TenantContext,
    stores_types: bool,
) where
    B: BulkSubmitProvider + SubmitClaimStrategy + SubmitWorkerStorage,
{
    assert!(backend.records_index_pending());

    let submission = SubmissionId::generate("index-pending-contract");
    backend
        .create_submission(tenant, &submission, None)
        .await
        .unwrap();
    let manifest_id = backend
        .add_manifest(
            tenant,
            &submission,
            Some("http://provider/index-pending.json"),
            None,
        )
        .await
        .unwrap()
        .manifest_id;
    assert!(
        pending_for(backend, &manifest_id).await.is_none(),
        "a manifest owes no rebuild until it is marked"
    );

    let worker = WorkerId::new(format!("index-pending-{}", uuid::Uuid::new_v4()));
    let lease = claim_manifest(backend, &worker, &submission, &manifest_id).await;
    let types = vec!["Patient".to_string(), "Observation".to_string()];
    backend
        .mark_manifest_index_pending(&lease, &types)
        .await
        .unwrap();
    backend.release(lease).await.unwrap();

    let pending = pending_for(backend, &manifest_id)
        .await
        .expect("a marked manifest is listed for the next startup");
    assert_eq!(pending.tenant.tenant_id(), tenant.tenant_id());
    assert_eq!(pending.submission, submission);
    if stores_types {
        assert_eq!(
            pending.resource_types,
            vec!["Observation".to_string(), "Patient".to_string()],
            "the listing returns the marked types, sorted"
        );
    }

    let other = TenantContext::new(
        TenantId::new(format!("{}-other", tenant.tenant_id().as_str())),
        TenantPermissions::full_access(),
    );
    backend
        .clear_manifest_index_pending(&other, &manifest_id)
        .await
        .unwrap();
    assert!(
        pending_for(backend, &manifest_id).await.is_some(),
        "another tenant cannot clear the marker"
    );

    backend
        .clear_manifest_index_pending(tenant, &manifest_id)
        .await
        .unwrap();
    assert!(
        pending_for(backend, &manifest_id).await.is_none(),
        "a cleared manifest is not re-fired"
    );
    backend
        .clear_manifest_index_pending(tenant, &manifest_id)
        .await
        .expect("clearing twice is a no-op");
}

/// A rebuild that finishes clears the marker of the manifest that owed it,
/// when the job store is the hook's ledger, so the next startup re-fires
/// nothing (#3271). This is the startup resume in miniature: list what is
/// owed, fire it through the hook, and the listing is empty afterwards.
///
/// The fixture ingests nothing, so the rebuild has no resource to walk and
/// finishes at once; what is under test is that finishing reaches the store.
pub async fn finished_rebuild_clears_the_marker<B>(
    backend: Arc<B>,
    registries: Arc<TenantSearchRegistries>,
    tenant: &TenantContext,
) where
    B: BulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + ReindexableStorage
        + 'static,
{
    let submission = SubmissionId::generate("index-pending-ledger");
    backend
        .create_submission(tenant, &submission, None)
        .await
        .unwrap();
    let manifest_id = backend
        .add_manifest(
            tenant,
            &submission,
            Some("http://provider/index-pending-ledger.json"),
            None,
        )
        .await
        .unwrap()
        .manifest_id;
    let worker = WorkerId::new(format!("index-pending-ledger-{}", uuid::Uuid::new_v4()));
    let lease = claim_manifest(backend.as_ref(), &worker, &submission, &manifest_id).await;
    backend
        .mark_manifest_index_pending(&lease, &["Patient".to_string()])
        .await
        .unwrap();
    backend.release(lease).await.unwrap();
    let pending = pending_for(backend.as_ref(), &manifest_id)
        .await
        .expect("a marked manifest is listed for the next startup");

    let operation = Arc::new(ReindexOperation::new(backend.clone(), registries));
    let hook = ReindexOnFinish::new(operation).with_ledger(backend.clone());
    fire_deferred_reindex(
        backend.as_ref(),
        &hook,
        &pending.tenant,
        &pending.submission,
        &pending.manifest_id,
        vec!["Patient".to_string()],
        pending.added_at,
        DeferredReindexScoping {
            since_margin: Duration::from_secs(60),
            ids_max: 0,
        },
        Some(&ResumedRebuilds::new(1)),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(60), async {
        while pending_for(backend.as_ref(), &manifest_id).await.is_some() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a finished rebuild clears the marker it owed");
}

/// A checkpoint of `run_id` over `manifest_ids`, with one Patient stream.
fn checkpoint(run_id: &str, manifest_ids: &[&str]) -> ReindexCheckpoint {
    ReindexCheckpoint {
        run_id: run_id.to_string(),
        scope: CheckpointScope::new(
            ["Patient".to_string()],
            chrono::DateTime::from_timestamp(1_790_000_000, 123_456_000),
            manifest_ids.iter().map(|id| id.to_string()).collect(),
            "fingerprint".to_string(),
            vec![vec![1, 2]],
        ),
        progress: progress("2026-01-01T00:00:00+00:00|p-1", 3),
    }
}

fn progress(cursor: &str, processed: u64) -> CheckpointProgress {
    let mut stream = StreamCheckpoint::new("Patient", 0, CheckpointWalk::Whole);
    stream.cursor = Some(cursor.to_string());
    stream.processed = processed;
    CheckpointProgress {
        streams: vec![stream],
        ..Default::default()
    }
}

/// What the rebuild driver relies on to resume (#4342): only the run that owns
/// a tenant's checkpoint changes it, only `begin` creates it, no tenant touches
/// another's, and whatever invalidates the progress deletes it.
///
/// It removes orphaned checkpoints store-wide, so nothing else may be using the
/// store's checkpoints meanwhile.
pub async fn checkpoint_is_owned_isolated_and_invalidated<B>(backend: &B, tenant: &TenantContext)
where
    B: BulkSubmitProvider
        + SubmitClaimStrategy
        + SubmitWorkerStorage
        + ResourceStorage
        + PurgableStorage,
{
    let other = TenantContext::new(
        TenantId::new(format!("{}-other", tenant.tenant_id().as_str())),
        TenantPermissions::full_access(),
    );
    let load =
        async |tenant: &TenantContext| backend.load_reindex_checkpoint(tenant).await.unwrap();
    let begin = async |tenant: &TenantContext, checkpoint: &ReindexCheckpoint| {
        assert!(
            backend
                .begin_reindex_checkpoint(tenant, checkpoint, None)
                .await
                .unwrap(),
            "this backend keeps checkpoints"
        );
    };
    let save = async |run_id: &str, progress: &CheckpointProgress| {
        backend
            .save_reindex_checkpoint(tenant, run_id, progress)
            .await
            .unwrap()
    };
    let later = progress("2026-01-02T00:00:00+00:00|p-9", 9);

    assert!(!save("run-1", &later).await);
    assert_eq!(load(tenant).await, None, "a save never creates one");

    // Round trip, then a takeover that fences the first owner out.
    let theirs = checkpoint("run-other", &["m-1"]);
    begin(&other, &theirs).await;
    let first = checkpoint("run-1", &["m-1"]);
    begin(tenant, &first).await;
    assert_eq!(load(tenant).await, Some(first));
    let second = checkpoint("run-2", &["m-1", "m-2"]);
    begin(tenant, &second).await;
    assert!(!save("run-1", &later).await, "run-1 lost it");
    assert_eq!(load(tenant).await, Some(second.clone()));
    assert!(save("run-2", &later).await);

    // A run that continues what it read takes over only from that run, and
    // never brings back a checkpoint that is gone.
    let continues = async |checkpoint: &ReindexCheckpoint, from: &str| {
        backend
            .begin_reindex_checkpoint(tenant, checkpoint, Some(from))
            .await
            .unwrap()
    };
    let third = checkpoint("run-3", &["m-1", "m-2"]);
    assert!(!continues(&third, "run-1").await, "run-1 lost it");
    assert_eq!(load(tenant).await.unwrap().run_id, "run-2");
    assert!(continues(&third, "run-2").await);
    assert_eq!(load(tenant).await, Some(third));
    assert!(continues(&second, "run-3").await);
    assert!(save("run-2", &later).await);
    assert_eq!(
        load(tenant).await,
        Some(ReindexCheckpoint {
            progress: later.clone(),
            ..second.clone()
        })
    );
    backend
        .clear_reindex_checkpoint(tenant, "run-1")
        .await
        .unwrap();
    assert!(load(tenant).await.is_some(), "only its owner clears it");
    backend
        .clear_reindex_checkpoint(tenant, "run-2")
        .await
        .unwrap();
    assert_eq!(load(tenant).await, None);
    assert!(!continues(&second, "run-2").await, "it was cleared");
    assert_eq!(load(tenant).await, None);
    assert_eq!(load(&other).await, Some(theirs.clone()));

    // Marking a manifest it names as pending again.
    let submission = SubmissionId::generate("reindex-checkpoint");
    backend
        .create_submission(tenant, &submission, None)
        .await
        .unwrap();
    let manifest_id = backend
        .add_manifest(
            tenant,
            &submission,
            Some("http://provider/reindex-checkpoint.json"),
            None,
        )
        .await
        .unwrap()
        .manifest_id;
    let worker = WorkerId::new(format!("reindex-checkpoint-{}", uuid::Uuid::new_v4()));
    let lease = claim_manifest(backend, &worker, &submission, &manifest_id).await;
    let types = ["Patient".to_string()];
    let unrelated = checkpoint("run-3", &["m-1"]);
    begin(tenant, &unrelated).await;
    backend
        .mark_manifest_index_pending(&lease, &types)
        .await
        .unwrap();
    assert_eq!(load(tenant).await, Some(unrelated));
    let named = checkpoint("run-4", &["m-1", &manifest_id]);
    begin(tenant, &named).await;
    begin(&other, &named).await;
    backend
        .mark_manifest_index_pending(&lease, &types)
        .await
        .unwrap();
    assert_eq!(load(tenant).await, None, "its progress is void");
    assert_eq!(load(&other).await, Some(named.clone()));

    // Startup keeps the checkpoint of a tenant that still owes a rebuild.
    begin(tenant, &named).await;
    assert!(backend.clear_orphaned_reindex_checkpoints().await.unwrap() >= 1);
    assert_eq!(load(tenant).await, Some(named.clone()));
    assert_eq!(load(&other).await, None, "nothing would resume this one");
    backend.release(lease).await.unwrap();

    // Purging a type takes the whole checkpoint.
    backend.purge_all(tenant, "Patient").await.unwrap();
    assert_eq!(load(tenant).await, None);
    begin(tenant, &named).await;

    // A purge under a running rebuild, whose next save must not bring it back.
    begin(&other, &theirs).await;
    backend
        .purge_tenant_data(tenant.tenant_id().as_str())
        .await
        .unwrap();
    assert_eq!(load(tenant).await, None);
    assert!(!save("run-4", &later).await);
    assert_eq!(load(tenant).await, None);
    assert_eq!(load(&other).await, Some(theirs));
    backend
        .clear_reindex_checkpoint(&other, "run-other")
        .await
        .unwrap();
}
