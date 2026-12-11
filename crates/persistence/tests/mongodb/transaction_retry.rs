//! #1586: a transaction bundle that the server aborts with a
//! `TransientTransactionError` (`WriteConflict` and its kin) is re-run by the
//! backend instead of failing the whole request with a 400.
//!
//! Child module of the `mongodb_tests` root — `use super::*;` reaches its
//! private harness (`create_tenant`, `create_backend_with_app_name`,
//! `count_docs`, `transactions_required`, plus `Document`/`doc`/`json`/
//! `FhirVersion`, all imported at the test-crate root), the same arrangement as
//! `tests/mongodb/reindex_pipeline.rs`.
//!
//! Every test drives the server's `failCommand` failpoint, scoped to the
//! backend's `appName`, through a bundle of one Patient and one Observation that
//! references it by `urn:uuid`. `create_backend_with_app_name` forces
//! `retryWrites=false`; retryable writes do not apply inside a transaction, so
//! this only keeps the driver's own commit retry from muddying the counts.
//!
//! The 365 tests use the default admission room (4,000 entries), where the
//! 2-entry Bundle shares the room and does not run alone, so they are the
//! evidence that a shared Bundle's eviction rollback is replayed; they must keep
//! the default gate. The lone-Bundle tests at the end of the file (#1895) use a
//! 1 x 2 gate, where the same Bundle holds the whole room. The commit-time 388
//! tests (#1991) run on both gates: the default one, and the 1 x 2 gate, where
//! the Bundle runs alone and defers its search rows. Since #1975 the 1 x 2 gate's
//! default threshold makes that 2-entry Bundle defer, so each lone-Bundle test
//! also has an `inline` twin with the deferral off (#2037), which is the path a
//! Bundle below the threshold takes. The ledger-write wording tests at the end
//! fail the ledger's own insert (#2037).

use super::*;

use crate::bulk_submit::FailPoint;

const PATIENT_URN: &str = "urn:uuid:txn-retry-patient";

/// A Patient created under [`PATIENT_URN`], then an Observation whose
/// `subject` is that urn — so the second entry's reference is rewritten to the
/// id the backend assigned to the first (the state a replay must not reuse).
fn patient_and_observation() -> Vec<BundleEntry> {
    vec![
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({
                "resourceType": "Patient",
                "name": [{"family": "TxnRetry"}]
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            criteria: None,
            full_url: Some(PATIENT_URN.to_string()),
            update_only: false,
        },
        BundleEntry {
            method: BundleMethod::Post,
            url: "Observation".to_string(),
            resource: Some(json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
                "subject": {"reference": PATIENT_URN}
            })),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            criteria: None,
            full_url: Some("urn:uuid:txn-retry-observation".to_string()),
            update_only: false,
        },
    ]
}

/// A one-entry Bundle that creates an active SearchParameter on Patient with
/// the search `code` and a url of its own (#2304).
fn search_parameter_post(code: &str) -> Vec<BundleEntry> {
    vec![BundleEntry {
        method: BundleMethod::Post,
        url: "SearchParameter".to_string(),
        resource: Some(json!({
            "resourceType": "SearchParameter",
            "url": format!("http://example.org/fhir/SearchParameter/{code}"),
            "name": code,
            "status": "active",
            "code": code,
            "base": ["Patient"],
            "type": "string",
            "expression": "Patient.name.where(use='nickname').given"
        })),
        full_url: Some(format!("urn:uuid:{code}")),
        ..BundleEntry::default()
    }]
}

/// The failpoint's `data` for a `failCommand` that fails `command` with the
/// labelled transient `WriteConflict` the server raises for a lost race.
fn write_conflict_on(command: &str) -> Document {
    doc! {
        "failCommands": [command],
        "errorCode": 112,
        "errorLabels": ["TransientTransactionError"],
    }
}

/// The failpoint's `data` for a `commitTransaction` that *applies* and then
/// reports a write-concern failure (`WriteConcernFailed`, 64) — which the
/// driver labels `UnknownTransactionCommitResult`: the commit may have landed.
fn commit_with_unknown_result() -> Document {
    doc! {
        "failCommands": ["commitTransaction"],
        "writeConcernError": {
            "code": 64,
            "codeName": "WriteConcernFailed",
            "errmsg": "waiting for replication timed out",
            "errInfo": { "wtimeout": true },
        },
    }
}

/// Like [`commit_with_unknown_result`], but with a write-concern error code
/// (`UnknownReplWriteConcern`, 79) outside the driver's
/// `UnknownTransactionCommitResult` set `{50, 64, 91}` and not a retryable-write
/// code either, so the driver puts no label on the error at all. The commit
/// still applied: a write-concern error is reported *after* the write, so it
/// is just as unknown as the labelled kind.
fn commit_with_unlabelled_write_concern_error() -> Document {
    doc! {
        "failCommands": ["commitTransaction"],
        "writeConcernError": {
            "code": 79,
            "codeName": "UnknownReplWriteConcern",
            "errmsg": "No write concern mode named 'bogus' found in replica set configuration",
        },
    }
}

/// True when the topology cannot run transactions and the test must skip
/// (only possible against an external standalone `HFS_TEST_MONGODB_URL`); a
/// harness-owned replica set that reports it is a failure, as everywhere else.
fn topology_lacks_transactions(result: &Result<BundleResult, TransactionError>) -> bool {
    if !matches!(
        result,
        Err(TransactionError::UnsupportedIsolationLevel { .. })
    ) {
        return false;
    }
    assert!(
        !transactions_required(),
        "the harness's own Mongo container is a replica set and must support transactions"
    );
    eprintln!("Skipping (MongoDB topology does not support transactions)");
    true
}

/// `(resources, history)` document counts for `tenant_id`.
async fn stored_counts(backend: &MongoBackend, tenant_id: &str) -> (u64, u64) {
    let filter = doc! { "tenant_id": tenant_id };
    (
        count_docs(backend, "resources", filter.clone()).await,
        count_docs(backend, "resource_history", filter).await,
    )
}

/// The lone-Bundle tests below run on a 1 x 2 gate, where the default
/// threshold for deferring a Bundle's search rows (#1975) is the gate's room of
/// two entries, so their 2-entry Bundle takes the deferred path, and again with
/// the deferral off, where it stays inline (`LonePath`). Whatever the outcome,
/// nothing deferred may be left behind: an aborted attempt takes its ledger
/// document and its `search_rows_pending` markers with it, a committed Bundle
/// clears both after writing its rows, and an inline Bundle never has either.
async fn assert_nothing_deferred_left(backend: &MongoBackend, tenant_id: &str) {
    assert_eq!(
        super::deferred_search_index::ledger_count(backend).await,
        0,
        "no search_index_pending ledger document is left"
    );
    assert_eq!(
        super::deferred_search_index::marker_count(backend, tenant_id).await,
        0,
        "no resource carries search_rows_pending"
    );
}

/// The `Patient` and `Observation` rows the bundle left behind, read straight
/// from the resources collection (not through the backend, so no failpoint and
/// no cache can colour the answer).
async fn stored_resources(
    backend: &MongoBackend,
    tenant_id: &str,
    resource_type: &str,
) -> Vec<Document> {
    use futures::TryStreamExt;
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("raw client for transaction_retry assertions");
    client
        .database(&backend.config().database_name)
        .collection::<Document>("resources")
        .find(doc! { "tenant_id": tenant_id, "resource_type": resource_type })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap()
}

/// The server aborts the transaction with a `TransientTransactionError` at the
/// first write. The backend re-runs the bundle and the request succeeds: both
/// resources stored once, both with a history row, and the failpoint fired
/// exactly once — the second run was clean.
///
/// Before #1586 the labelled error was flattened into `BackendError::Internal`
/// and reached the client as `BundleError` -> 400 `processing`.
#[tokio::test]
async fn a_transient_abort_on_insert_is_replayed_and_the_bundle_commits() {
    let app = "fp-txn-retry-insert";
    let Some(backend) = create_backend_with_app_name("txn_retry_insert", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-insert");
    let Some(fail_point) =
        FailPoint::enable(app, write_conflict_on("insert"), doc! { "times": 1 }).await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    let bundle = result.expect("a transient abort is replayed; the bundle must commit");
    assert_eq!(bundle.entries.len(), 2);
    assert!(bundle.entries.iter().all(|entry| entry.status == 201));
    assert_eq!(entered, 1, "the failpoint fires once; the replay is clean");
    assert_eq!(
        stored_counts(&backend, "txn-retry-insert").await,
        (2, 2),
        "one Patient and one Observation, each with one history row"
    );
}

/// The transaction is aborted at *commit*, after every entry ran. By then the
/// Observation's `urn:uuid` reference has been rewritten to the first attempt's
/// Patient id, so a replay that reuses the mutated entries would point the
/// Observation at a Patient that was rolled back. The Observation must
/// reference the Patient that was actually committed.
#[tokio::test]
async fn a_transient_abort_on_commit_replays_from_the_original_entries() {
    let app = "fp-txn-retry-commit";
    let Some(backend) = create_backend_with_app_name("txn_retry_commit", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-commit");
    let Some(fail_point) = FailPoint::enable(
        app,
        write_conflict_on("commitTransaction"),
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    let bundle = result.expect("a transient abort at commit is replayed; the bundle must commit");
    assert_eq!(entered, 1);
    assert_eq!(stored_counts(&backend, "txn-retry-commit").await, (2, 2));

    let patients = stored_resources(&backend, "txn-retry-commit", "Patient").await;
    let observations = stored_resources(&backend, "txn-retry-commit", "Observation").await;
    assert_eq!(patients.len(), 1);
    assert_eq!(observations.len(), 1);
    let patient_id = patients[0].get_str("id").unwrap();
    let subject = observations[0]
        .get_document("data")
        .unwrap()
        .get_document("subject")
        .unwrap()
        .get_str("reference")
        .unwrap();
    assert_eq!(
        subject,
        format!("Patient/{patient_id}"),
        "the Observation must reference the committed Patient, not the rolled-back one"
    );

    // The result the caller sees agrees with what was stored.
    let location = bundle.entries[0].location.as_deref().unwrap();
    assert_eq!(extract_resource_id_from_location(location), patient_id);
}

/// A server that keeps aborting the transaction is not retried forever: after
/// the policy's attempts the request ends as `TransactionError::Transient`
/// (a retryable 503 for the client), nothing is committed, and the failpoint
/// fired once per attempt.
#[tokio::test]
async fn a_transaction_that_keeps_aborting_gives_up_as_transient() {
    let app = "fp-txn-retry-exhausted";
    let Some(backend) = create_backend_with_app_name("txn_retry_exhausted", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-exhausted");
    let Some(fail_point) =
        FailPoint::enable(app, write_conflict_on("insert"), doc! { "times": 100 }).await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::Transient { attempts, reason }) => {
            assert_eq!(attempts, 3, "the bundle policy allows three attempts");
            assert!(
                reason.contains("112") || reason.contains("WriteConflict"),
                "the log-only reason keeps the driver detail: {reason}"
            );
        }
        other => panic!("expected TransactionError::Transient, got {other:?}"),
    }
    assert_eq!(entered, 3, "one failpoint hit per attempt");
    assert_eq!(
        stored_counts(&backend, "txn-retry-exhausted").await,
        (0, 0),
        "an exhausted transaction leaves nothing behind"
    );
}

/// Regression guard: an error with no `TransientTransactionError` label is a
/// real failure and is not retried — the request still ends as a `BundleError`
/// naming the entry, with the failpoint hit exactly once.
#[tokio::test]
async fn a_non_transient_error_is_not_retried() {
    let app = "fp-txn-retry-nonlabelled";
    let Some(backend) = create_backend_with_app_name("txn_retry_nonlabelled", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-nonlabelled");
    let Some(fail_point) = FailPoint::enable(
        app,
        doc! { "failCommands": ["insert"], "errorCode": 2 },
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::BundleError { index, .. }) => assert_eq!(index, 0),
        other => panic!("expected TransactionError::BundleError, got {other:?}"),
    }
    assert_eq!(entered, 1, "an unlabelled error is not retried");
    assert_eq!(
        stored_counts(&backend, "txn-retry-nonlabelled").await,
        (0, 0)
    );
}

/// #1837: a transaction whose own write set does not fit WiredTiger's cache
/// fails with `TransactionTooLargeForCache` (388). No replay can fit it, so the
/// bundle ends at once as `TransactionError::TooLargeForCache`, not the
/// `BundleError` (400) it was, with the failpoint hit exactly once and nothing
/// stored. The server sends 388 unlabelled. The labelled run pins that the code
/// outranks a `TransientTransactionError` label.
#[tokio::test]
async fn a_transaction_too_large_for_cache_is_not_retried() {
    let app = "fp-txn-too-large-for-cache";
    let Some(backend) = create_backend_with_app_name("txn_too_large_for_cache", app).await else {
        return;
    };
    let tenant = create_tenant("txn-too-large-for-cache");
    for data in [
        doc! { "failCommands": ["insert"], "errorCode": 388 },
        doc! { "failCommands": ["insert"], "errorCode": 388, "errorLabels": ["TransientTransactionError"] },
    ] {
        let Some(fail_point) = FailPoint::enable(app, data, doc! { "times": 100 }).await else {
            return;
        };
        let result = backend
            .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
            .await;
        let entered = fail_point.off_and_count().await;
        if topology_lacks_transactions(&result) {
            return;
        }
        match result {
            Err(TransactionError::TooLargeForCache {
                entries,
                cause,
                reason,
            }) => {
                assert_eq!(entries, 2);
                assert_eq!(
                    cause,
                    TooLargeForCacheCause::WriteSetTooLarge,
                    "388 is the write-set cause, labelled or not"
                );
                assert!(
                    reason.contains("388"),
                    "the log-only reason keeps the driver detail: {reason}"
                );
            }
            other => panic!("expected TransactionError::TooLargeForCache, got {other:?}"),
        }
        assert_eq!(
            entered, 1,
            "a transaction too large for the cache is not replayed"
        );
        assert_eq!(
            stored_counts(&backend, "txn-too-large-for-cache").await,
            (0, 0)
        );
    }
}

/// #1991: a `commitTransaction` refused with 388 ends exactly as a 388 on an
/// entry write: `TooLargeForCache` with the Bundle's entry count, one
/// `commitTransaction` sent (the commit is not re-sent and the Bundle is not
/// replayed, which would send another) and nothing stored. The labelled run pins
/// that the code outranks a `TransientTransactionError` label. A 388 carrying
/// `UnknownTransactionCommitResult` is the one case where the commit may have
/// applied, so it stays on the unknown path.
#[tokio::test]
async fn a_commit_too_large_for_cache_is_neither_re_sent_nor_replayed() {
    let app = "fp-txn-commit-too-large";
    let Some(backend) = create_backend_with_app_name("txn_commit_too_large", app).await else {
        return;
    };
    let tenant = create_tenant("txn-commit-too-large");
    for data in [
        doc! { "failCommands": ["commitTransaction"], "errorCode": 388 },
        doc! { "failCommands": ["commitTransaction"], "errorCode": 388, "errorLabels": ["TransientTransactionError"] },
    ] {
        let Some(fail_point) = FailPoint::enable(app, data, doc! { "times": 100 }).await else {
            return;
        };
        let result = backend
            .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
            .await;
        let entered = fail_point.off_and_count().await;
        if topology_lacks_transactions(&result) {
            return;
        }
        match result {
            Err(TransactionError::TooLargeForCache {
                cause,
                entries,
                reason,
            }) => {
                assert_eq!(
                    cause,
                    TooLargeForCacheCause::WriteSetTooLarge,
                    "a commit-time 388 is the write-set cause, labelled or not"
                );
                assert_eq!(entries, 2);
                assert!(
                    reason.starts_with("Commit failed: "),
                    "the reason says the 388 came at the commit: {reason}"
                );
                assert!(
                    reason.contains("388"),
                    "the log-only reason keeps the driver detail: {reason}"
                );
            }
            other => panic!("expected TransactionError::TooLargeForCache, got {other:?}"),
        }
        assert_eq!(
            entered, 1,
            "one commitTransaction: the commit is not re-sent and the Bundle is not replayed"
        );
        assert_eq!(
            stored_counts(&backend, "txn-commit-too-large").await,
            (0, 0)
        );
    }

    let Some(fail_point) = FailPoint::enable(
        app,
        doc! {
            "failCommands": ["commitTransaction"],
            "errorCode": 388,
            "errorLabels": ["UnknownTransactionCommitResult"],
        },
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }
    match result {
        Err(TransactionError::CommitOutcomeUnknown { .. }) => {}
        other => panic!("expected TransactionError::CommitOutcomeUnknown, got {other:?}"),
    }
    assert_eq!(
        entered, 3,
        "the commit runs once and is retried twice; the entries are not re-run"
    );
    assert_eq!(
        stored_counts(&backend, "txn-commit-too-large").await,
        (0, 0)
    );
}

/// The commit is applied but its acknowledgement is not (`UnknownTransactionCommitResult`).
/// Re-running the entries would apply the bundle twice — every POST gets a
/// fresh id, so nothing would collide — so only the *commit* is retried.
/// Exactly one Patient and one Observation must exist afterwards.
#[tokio::test]
async fn an_unknown_commit_result_retries_the_commit_not_the_entries() {
    let app = "fp-txn-retry-unknown-commit";
    let Some(backend) = create_backend_with_app_name("txn_retry_unknown_commit", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-unknown-commit");
    let Some(fail_point) =
        FailPoint::enable(app, commit_with_unknown_result(), doc! { "times": 1 }).await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    let bundle = result.expect("the commit is retried and acknowledged");
    assert_eq!(bundle.entries.len(), 2);
    assert_eq!(entered, 1);
    assert_eq!(
        stored_counts(&backend, "txn-retry-unknown-commit").await,
        (2, 2),
        "a replay of the entries would have stored the bundle twice"
    );
}

/// When the commit's outcome stays unknown through every commit retry, the
/// answer is `CommitOutcomeUnknown` — not `RolledBack`, which would tell the
/// client nothing was applied when the commit did land — and the entries are
/// still not re-run.
#[tokio::test]
async fn a_commit_that_stays_unknown_is_reported_as_unknown_not_rolled_back() {
    let app = "fp-txn-retry-unknown-exhausted";
    let Some(backend) = create_backend_with_app_name("txn_retry_unknown_exhausted", app).await
    else {
        return;
    };
    let tenant = create_tenant("txn-retry-unknown-exhausted");
    let Some(fail_point) =
        FailPoint::enable(app, commit_with_unknown_result(), doc! { "times": 100 }).await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::CommitOutcomeUnknown { reason }) => {
            assert!(
                !reason.is_empty(),
                "the log-only reason carries the driver detail"
            );
        }
        other => panic!("expected TransactionError::CommitOutcomeUnknown, got {other:?}"),
    }
    assert_eq!(entered, 3, "the commit runs once and is retried twice");
    assert_eq!(
        stored_counts(&backend, "txn-retry-unknown-exhausted").await,
        (2, 2),
        "the first commit applied; the entries were not re-run"
    );
}

/// How long each held commit of the #2320 tests takes: the failpoint's
/// `blockTimeMS`.
const HELD_COMMIT_MS: i64 = 2_000;

/// The Bundle deadline of the #2320 tests, in milliseconds. `w`, the time from
/// the call to the first commit, is not bounded: in the full suite it was about
/// 1.1 s, and the first held commit took 2379 ms (the deadline WARN line read
/// `slowest_commit_ms=2379 time_left_ms=2286`). So whether the first re-send fits depends
/// on load: it fits when `w + 2c <= 5.8 s`, where `c` is the commit time. What
/// holds for any `w`: the first commit is always sent, and a second re-send never
/// fits, because after two holds at most 1.8 s is left, which is less than the 2 s
/// a held commit takes. So the Bundle sends one or two commits, fewer than the
/// budget's three. The exact "one re-send, then stop" arithmetic is pinned with
/// paused time by the unit test
/// `transient_abort_tests::a_bundle_commit_is_not_re_sent_when_the_deadline_leaves_no_time`
/// in storage.rs.
const BUNDLE_DEADLINE_MS: u64 = 5_800;

/// [`commit_with_unknown_result`] with each reply held for [`HELD_COMMIT_MS`], so
/// that a commit that applied takes a known time. The failpoint counts a held
/// `writeConcernError` command twice.
fn held_commit_with_unknown_result() -> Document {
    let mut data = commit_with_unknown_result();
    data.insert("blockConnection", true);
    data.insert("blockTimeMS", HELD_COMMIT_MS);
    data
}

/// A Bundle whose commit stays unknown stops sending the commit at
/// `bundle_transaction_deadline` (#2320): the first commit and at most one
/// re-send, not the budget's three. The answer is `CommitOutcomeUnknown` (the
/// `500` that tells the client to read before retrying), not a timeout, and the
/// entries are not re-run. Each held commit applied the Bundle once, so it is
/// stored once.
#[tokio::test]
async fn a_commit_that_stays_unknown_stops_re_sending_at_the_bundle_deadline() {
    let app = "fp-2320-bundle-deadline";
    let defaults = MongoBackendConfig::default();
    let Some(backend) = create_backend_with_app_name_and_gate(
        "txn_retry_unknown_deadline",
        app,
        defaults.max_concurrent_transaction_bundles,
        defaults.transaction_bundle_weight_entries,
        |config| {
            config.bundle_transaction_deadline =
                Some(std::time::Duration::from_millis(BUNDLE_DEADLINE_MS));
        },
    )
    .await
    else {
        return;
    };
    let tenant = create_tenant("txn-retry-unknown-deadline");
    let Some(fail_point) = FailPoint::enable(
        app,
        held_commit_with_unknown_result(),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let started = std::time::Instant::now();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let elapsed = started.elapsed();
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    let commits = entered / 2;
    assert!(
        entered % 2 == 0 && (1..=2).contains(&commits),
        "one or two held commits (each counted twice by the failpoint), fewer than the \
         budget's three; entered {entered}, took {elapsed:?}"
    );
    match result {
        Err(TransactionError::CommitOutcomeUnknown { reason }) => {
            assert!(
                reason.contains(&format!("after {commits} attempts"))
                    && reason.contains("deadline"),
                "the reason names the {commits} commit(s) sent and the deadline: {reason}"
            );
        }
        other => panic!("expected TransactionError::CommitOutcomeUnknown, got {other:?}"),
    }
    assert!(
        elapsed < std::time::Duration::from_millis(BUNDLE_DEADLINE_MS + 5_000),
        "a hang guard; the failpoint count carries the check: took {elapsed:?}"
    );
    assert_eq!(
        stored_counts(&backend, "txn-retry-unknown-deadline").await,
        (2, 2),
        "the first commit applied; the entries were not re-run"
    );
}

/// The control of
/// [`a_commit_that_stays_unknown_stops_re_sending_at_the_bundle_deadline`]: the
/// same held commits with no deadline (the default) are sent three times, as
/// before #2320.
#[tokio::test]
async fn a_held_commit_that_stays_unknown_without_a_deadline_is_re_sent_twice() {
    let app = "fp-2320-bundle-no-deadline";
    let Some(backend) = create_backend_with_app_name("txn_retry_unknown_no_deadline", app).await
    else {
        return;
    };
    assert_eq!(backend.config().bundle_transaction_deadline, None);
    let tenant = create_tenant("txn-retry-unknown-no-deadline");
    let Some(fail_point) = FailPoint::enable(
        app,
        held_commit_with_unknown_result(),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let started = std::time::Instant::now();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let elapsed = started.elapsed();
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    assert_eq!(
        entered,
        3 * 2,
        "three held commits, each counted twice by the failpoint; took {elapsed:?}"
    );
    match result {
        Err(TransactionError::CommitOutcomeUnknown { reason }) => {
            assert!(
                reason.contains("3 attempts") && !reason.contains("deadline"),
                "the budget ran out, not a deadline: {reason}"
            );
        }
        other => panic!("expected TransactionError::CommitOutcomeUnknown, got {other:?}"),
    }
    assert_eq!(
        stored_counts(&backend, "txn-retry-unknown-no-deadline").await,
        (2, 2),
        "the first commit applied; the entries were not re-run"
    );
}

/// A deadline far longer than three unheld commits, so that the budget alone
/// decides how many commits are sent (#2320).
const GENEROUS_DEADLINE_MS: u64 = 120_000;

/// The control for a deadline that is set: without holds every commit is
/// milliseconds long, so the check `slowest <= time_left` always passes and the
/// budget alone decides, as in
/// [`a_commit_that_stays_unknown_is_reported_as_unknown_not_rolled_back`]. It
/// fails if a deadline that is set suppressed re-sends (entered 1) (#2320).
#[tokio::test]
async fn a_commit_that_stays_unknown_under_a_generous_deadline_is_re_sent_twice() {
    let app = "fp-2320-bundle-generous";
    let defaults = MongoBackendConfig::default();
    let Some(backend) = create_backend_with_app_name_and_gate(
        "txn_retry_unknown_generous",
        app,
        defaults.max_concurrent_transaction_bundles,
        defaults.transaction_bundle_weight_entries,
        |config| {
            config.bundle_transaction_deadline =
                Some(std::time::Duration::from_millis(GENEROUS_DEADLINE_MS));
        },
    )
    .await
    else {
        return;
    };
    let tenant = create_tenant("txn-retry-unknown-generous");
    let Some(fail_point) =
        FailPoint::enable(app, commit_with_unknown_result(), doc! { "times": 100 }).await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    assert_eq!(
        entered, 3,
        "a deadline that is set but has room still lets both re-sends through"
    );
    match result {
        Err(TransactionError::CommitOutcomeUnknown { reason }) => {
            assert!(
                reason.contains("3 attempts") && !reason.contains("deadline"),
                "the budget ran out, not a deadline: {reason}"
            );
        }
        other => panic!("expected TransactionError::CommitOutcomeUnknown, got {other:?}"),
    }
    assert_eq!(
        stored_counts(&backend, "txn-retry-unknown-generous").await,
        (2, 2),
        "the first commit applied; the entries were not re-run"
    );
}

/// A Bundle with a SearchParameter entry whose commit stays unknown still
/// reloads the tenant's SearchParameter cache, because the commit may have
/// stored the parameter (#2304). The Bundle is answered as unknown, as before:
/// it gets no settling read. The staged changes of the failed attempt are lost
/// on this path, so the reload is decided from the entries.
#[tokio::test]
async fn a_bundle_with_a_search_parameter_whose_commit_stays_unknown_reloads_the_cache() {
    let app = "fp-2304-bundle-sp-unknown";
    let Some(backend) = create_backend_with_app_name("wcu_bundle_sp_unknown", app).await else {
        return;
    };
    let tenant = create_tenant("wcu-bundle-sp-unknown");
    let Some(fail_point) =
        FailPoint::enable(app, commit_with_unknown_result(), doc! { "times": 100 }).await
    else {
        return;
    };

    let result = backend
        .process_transaction(
            &tenant,
            search_parameter_post("txn-wcu-nickname"),
            FhirVersion::default(),
        )
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::CommitOutcomeUnknown { .. }) => {}
        other => panic!("expected TransactionError::CommitOutcomeUnknown, got {other:?}"),
    }
    assert_eq!(entered, 3, "the commit runs once and is retried twice");
    assert_eq!(
        count_docs(
            &backend,
            "resources",
            doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": "SearchParameter",
            }
        )
        .await,
        1,
        "the first commit applied"
    );
    assert!(
        backend
            .search_param_registry(&tenant)
            .read()
            .get_param("Patient", "txn-wcu-nickname")
            .is_some(),
        "the unknown commit reloaded the SearchParameter cache"
    );
}

/// A write-concern error on the commit says the commit *applied* but was not
/// acknowledged as the write concern demands — whatever its code or label. Code
/// 79 is outside the driver's `UnknownTransactionCommitResult` set, so the driver
/// leaves the error unlabelled; the backend used to read an unlabelled commit
/// failure as "rolled back" and report that to a client whose bundle was in fact
/// stored. It must take the unknown-result path instead: retry the commit only,
/// and never re-run the entries (which would store every POST a second time).
#[tokio::test]
async fn an_unlabelled_write_concern_error_on_commit_retries_the_commit_not_the_entries() {
    let app = "fp-txn-retry-wc79";
    let Some(backend) = create_backend_with_app_name("txn_retry_wc79", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-wc79");
    let Some(fail_point) = FailPoint::enable(
        app,
        commit_with_unlabelled_write_concern_error(),
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    let bundle = result.expect("the commit is retried and acknowledged");
    assert_eq!(bundle.entries.len(), 2);
    assert_eq!(entered, 1, "the failpoint fires once; the retry is clean");
    assert_eq!(
        stored_counts(&backend, "txn-retry-wc79").await,
        (2, 2),
        "each resource exactly once: a replay of the entries would store the bundle twice"
    );
    assert_eq!(
        stored_resources(&backend, "txn-retry-wc79", "Patient")
            .await
            .len(),
        1
    );
    assert_eq!(
        stored_resources(&backend, "txn-retry-wc79", "Observation")
            .await
            .len(),
        1
    );
}

/// The same write-concern error on every commit: the answer is
/// `CommitOutcomeUnknown`, never `RolledBack` — the bundle was stored — and the
/// entries are still not re-run.
#[tokio::test]
async fn an_unlabelled_write_concern_error_that_persists_is_reported_as_unknown_not_rolled_back() {
    let app = "fp-txn-retry-wc79-exhausted";
    let Some(backend) = create_backend_with_app_name("txn_retry_wc79_exhausted", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-wc79-exhausted");
    let Some(fail_point) = FailPoint::enable(
        app,
        commit_with_unlabelled_write_concern_error(),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::CommitOutcomeUnknown { reason }) => {
            assert!(
                !reason.is_empty(),
                "the log-only reason carries the driver detail"
            );
        }
        other => panic!("expected TransactionError::CommitOutcomeUnknown, got {other:?}"),
    }
    assert_eq!(entered, 3, "the commit runs once and is retried twice");
    assert_eq!(
        stored_counts(&backend, "txn-retry-wc79-exhausted").await,
        (2, 2),
        "the first commit applied; the entries were not re-run"
    );
}

/// The failpoint's `data` for a `failCommand` that fails `command` with code 365
/// (`TemporarilyUnavailable`) and, unlike [`write_conflict_on`], **no**
/// `errorLabels`. This is the eviction rollback of #1700: under WiredTiger cache
/// pressure the server rolled the commit back with "oldest pinned transaction ID
/// rolled back for eviction" and sent no `TransientTransactionError` label.
fn temporarily_unavailable_on(command: &str) -> Document {
    doc! {
        "failCommands": [command],
        "errorCode": 365,
    }
}

/// #1700: the commit is rolled back with an unlabelled code 365. Nothing
/// committed, so the backend replays the bundle from its original entries and
/// the request succeeds, with each resource stored exactly once.
///
/// Before the fix the unlabelled commit failure read as a plain rollback and
/// reached the client as a 500.
#[tokio::test]
async fn an_unlabelled_code_365_commit_failure_is_replayed_and_the_bundle_commits() {
    let app = "fp-txn-retry-commit-365";
    let Some(backend) = create_backend_with_app_name("txn_retry_commit_365", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-commit-365");
    let Some(fail_point) = FailPoint::enable(
        app,
        temporarily_unavailable_on("commitTransaction"),
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    let bundle = result.expect("a code 365 commit failure is replayed; the bundle must commit");
    assert_eq!(bundle.entries.len(), 2);
    assert!(bundle.entries.iter().all(|entry| entry.status == 201));
    assert_eq!(entered, 1, "the failpoint fires once; the replay is clean");
    assert_eq!(
        stored_counts(&backend, "txn-retry-commit-365").await,
        (2, 2),
        "one Patient and one Observation, each with one history row"
    );
    assert_eq!(
        stored_resources(&backend, "txn-retry-commit-365", "Patient")
            .await
            .len(),
        1
    );
    assert_eq!(
        stored_resources(&backend, "txn-retry-commit-365", "Observation")
            .await
            .len(),
        1
    );
}

/// #1700: a server that keeps rolling the commit back with code 365 is not
/// retried forever. After the policy's attempts the request ends as
/// `TransactionError::Transient` (503 + Retry-After), nothing is committed, and
/// the failpoint fired once per attempt.
#[tokio::test]
async fn a_code_365_commit_failure_that_persists_gives_up_as_transient() {
    let app = "fp-txn-retry-commit-365-exhausted";
    let Some(backend) = create_backend_with_app_name("txn_retry_commit_365_exhausted", app).await
    else {
        return;
    };
    let tenant = create_tenant("txn-retry-commit-365-exhausted");
    let Some(fail_point) = FailPoint::enable(
        app,
        temporarily_unavailable_on("commitTransaction"),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::Transient { attempts, reason }) => {
            assert_eq!(attempts, 3, "the bundle policy allows three attempts");
            assert!(
                reason.contains("365") || reason.contains("TemporarilyUnavailable"),
                "the log-only reason keeps the driver detail: {reason}"
            );
        }
        other => panic!("expected TransactionError::Transient, got {other:?}"),
    }
    assert_eq!(entered, 3, "one failpoint hit per attempt");
    assert_eq!(
        stored_counts(&backend, "txn-retry-commit-365-exhausted").await,
        (0, 0),
        "an exhausted transaction leaves nothing behind"
    );
}

/// #1700, entry side: an entry's write failing with an unlabelled code 365 did
/// not commit either, so the bundle is replayed the same way. The server may or
/// may not label this code on an entry's reply; the backend must not depend on
/// it.
#[tokio::test]
async fn an_unlabelled_code_365_on_an_entry_write_is_replayed_and_the_bundle_commits() {
    let app = "fp-txn-retry-insert-365";
    let Some(backend) = create_backend_with_app_name("txn_retry_insert_365", app).await else {
        return;
    };
    let tenant = create_tenant("txn-retry-insert-365");
    let Some(fail_point) = FailPoint::enable(
        app,
        temporarily_unavailable_on("insert"),
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    let bundle = result.expect("a code 365 entry failure is replayed; the bundle must commit");
    assert_eq!(bundle.entries.len(), 2);
    assert_eq!(entered, 1, "the failpoint fires once; the replay is clean");
    assert_eq!(
        stored_counts(&backend, "txn-retry-insert-365").await,
        (2, 2),
        "one Patient and one Observation, each with one history row"
    );
}

/// A backend like [`create_backend_with_app_name`] with an admission room of
/// `limit` standard Bundles of `weight_entries` entries each (#1895). With
/// limit 1 and weight 2, [`patient_and_observation`]'s two entries hold the
/// whole room. `configure` adjusts the config just before the backend is built.
pub(super) async fn create_backend_with_app_name_and_gate(
    test_name: &str,
    app_name: &str,
    limit: usize,
    weight_entries: usize,
    configure: impl FnOnce(&mut MongoBackendConfig),
) -> Option<MongoBackend> {
    let connection_string = shared_mongo::connection_string().await?;
    let connection_string = append_query_param(&connection_string, "retryWrites=false");
    let mut config = MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name(test_name),
        app_name: Some(app_name.to_string()),
        data_dir: Some(repo_data_dir()),
        max_concurrent_transaction_bundles: limit,
        transaction_bundle_weight_entries: weight_entries,
        settle_read_max_time_ms: TEST_SETTLE_READ_MAX_TIME_MS,
        ..Default::default()
    };
    configure(&mut config);
    build_backend(config).await
}

/// A scoped (not global) subscriber for one test that records the backend's
/// WARN lines into a fresh buffer, so the #1895 tests can assert on what the
/// replay loop logged. `set_default` is thread-local and never replaces the
/// process-wide subscriber, which `capture_walk_logs` owns; that is safe here
/// because `#[tokio::test]` is current-thread and the bundle loop emits its
/// events on the test thread. Keep the guard alive until the log assertions
/// are done.
fn capture_bundle_warnings() -> (
    &'static std::sync::Mutex<Vec<u8>>,
    tracing::dispatcher::DefaultGuard,
) {
    // So the first capturing test of a run does not lose events to a callsite
    // that another test's thread hit first (#2037).
    super::deferred_search_index::keep_two_dispatchers_registered();
    let buf: &'static std::sync::Mutex<Vec<u8>> =
        Box::leak(Box::new(std::sync::Mutex::new(Vec::new())));
    let writer = tracing_test::internal::MockWriter::new(buf);
    let dispatch = tracing_test::internal::get_subscriber(
        writer,
        "helios_persistence::backends::mongodb::storage=warn",
    );
    let guard = tracing::dispatcher::set_default(&dispatch);
    (buf, guard)
}

/// The captured lines that contain `needle`.
fn captured_lines(buf: &std::sync::Mutex<Vec<u8>>, needle: &str) -> Vec<String> {
    let buf = buf.lock().unwrap();
    String::from_utf8_lossy(&buf)
        .lines()
        .filter(|line| line.contains(needle))
        .map(str::to_string)
        .collect()
}

/// The WARN the replay loop logs when it ends a lone eviction rollback.
const LONE_NOT_RETRYING: &str = "while running alone; not retrying:";

/// The WARN the replay loop logs before it replays a Bundle.
const TRANSIENT_RETRYING: &str = "aborted by a transient mongodb error; retrying:";

/// The path a lone-Bundle test sends its Bundle down (#2037).
///
/// The lone-Bundle tests run on a 1 x 2 gate, where the 2-entry Bundle holds the
/// whole admission room. The default threshold for deferring a Bundle's search
/// rows (#1975) is the room in entries, so on that gate the Bundle takes the
/// deferred path: a ledger inside the transaction and the rows after the commit.
/// Since #1975 that was the only path these tests ran. The inline path (no
/// ledger, the rows inside the transaction) is what runs below the threshold and
/// when search is offloaded, and it gets the same tests with the deferral off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LonePath {
    /// The default threshold: the Bundle defers its rows.
    Deferred,
    /// `transaction_bundle_deferred_index_entries = Some(0)`: it never does.
    Inline,
}

impl LonePath {
    /// Names the database, tenant and failpoint scope of a test on this path.
    fn label(self) -> &'static str {
        match self {
            LonePath::Deferred => "deferred",
            LonePath::Inline => "inline",
        }
    }
}

/// A backend on the 1 x 2 gate for a lone-Bundle test, on `path`. It checks
/// that the backend takes that path, so a change of the default threshold cannot
/// flip a test to the other path unnoticed: the deferred threshold is the room's
/// two entries, the inline path has none.
async fn lone_backend(
    test: &str,
    app: &str,
    path: LonePath,
    configure: impl FnOnce(&mut MongoBackendConfig),
) -> Option<MongoBackend> {
    let backend = create_backend_with_app_name_and_gate(test, app, 1, 2, |config| {
        if path == LonePath::Inline {
            config.transaction_bundle_deferred_index_entries = Some(0);
        }
        configure(config);
    })
    .await?;
    assert_eq!(
        backend.deferred_search_index_min_entries(),
        match path {
            LonePath::Deferred => Some(2),
            LonePath::Inline => None,
        },
        "the {} lone-Bundle test must take the {} path",
        path.label(),
        path.label()
    );
    Some(backend)
}

/// No post-commit step ran on `backend`: a lone Bundle that aborted never
/// reached one, and an inline Bundle never has one.
fn assert_no_step_ran(backend: &MongoBackend) {
    assert_eq!(
        backend.deferred_index_step_totals(),
        helios_persistence::backends::mongodb::DeferredIndexStepTotals::default(),
        "no post-commit step ran"
    );
}

/// The `search_index` and `search_index_contained` rows of the tenant: none
/// where a lone Bundle aborted, whatever path it took.
async fn assert_no_search_rows_left(backend: &MongoBackend, tenant_id: &str) {
    let filter = doc! { "tenant_id": tenant_id };
    assert_eq!(
        count_docs(backend, "search_index", filter.clone()).await
            + count_docs(backend, "search_index_contained", filter).await,
        0,
        "a rolled-back transaction leaves no search row"
    );
}

/// #1895: a Bundle that holds the whole admission room ran alone, so a
/// cache-pressure rollback at commit (code 365) is its own write set meeting the
/// cache and a replay would meet it again. It ends after one attempt as
/// `TooLargeForCache`, the outcome error 388 already has, with the lone-eviction
/// cause (#1993), and frees the room.
async fn lone_eviction_at_commit_is_not_replayed(path: LonePath) {
    let label = path.label();
    let app = format!("fp-txn-lone-evict-commit-{label}");
    let tenant_id = format!("txn-lone-evict-commit-{label}");
    let Some(backend) = lone_backend(
        &format!("txn_lone_evict_commit_{label}"),
        &app,
        path,
        |_| {},
    )
    .await
    else {
        return;
    };
    let tenant = create_tenant(&tenant_id);
    let Some(fail_point) = FailPoint::enable(
        &app,
        temporarily_unavailable_on("commitTransaction"),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let (logs, _guard) = capture_bundle_warnings();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::TooLargeForCache {
            entries,
            cause,
            reason,
        }) => {
            assert_eq!(entries, 2);
            assert_eq!(
                cause,
                TooLargeForCacheCause::LoneEviction,
                "a lone eviction rollback is not the write-set cause"
            );
            assert!(
                reason.contains("365") || reason.contains("TemporarilyUnavailable"),
                "the log-only reason keeps the driver detail: {reason}"
            );
            assert!(
                reason.starts_with(
                    "Commit rolled back for eviction while the Bundle ran alone; not replayed: Commit failed: "
                ),
                "the reason names the commit and says the Bundle ran alone: {reason}"
            );
        }
        other => panic!("expected TransactionError::TooLargeForCache, got {other:?}"),
    }
    assert_eq!(entered, 1, "a lone eviction rollback is not replayed");
    let lone = captured_lines(logs, LONE_NOT_RETRYING);
    assert_eq!(lone.len(), 1, "one not-retrying WARN: {lone:?}");
    for field in [
        "lone=true",
        "attempt=1",
        "entries=2",
        "error_code=365",
        "failed_at=\"commit\"",
    ] {
        assert!(lone[0].contains(field), "missing {field}: {}", lone[0]);
    }
    assert!(
        !lone[0].contains("failed_entry="),
        "a commit-time rollback has no failed entry: {}",
        lone[0]
    );
    let retries = captured_lines(logs, TRANSIENT_RETRYING);
    assert!(retries.is_empty(), "no retrying WARN: {retries:?}");
    assert_eq!(
        stored_counts(&backend, &tenant_id).await,
        (0, 0),
        "a rolled-back transaction leaves nothing behind"
    );
    assert_nothing_deferred_left(&backend, &tenant_id).await;
    assert_no_search_rows_left(&backend, &tenant_id).await;
    assert_no_step_ran(&backend);
}

#[tokio::test]
async fn a_lone_bundle_rolled_back_for_eviction_at_commit_is_not_replayed() {
    lone_eviction_at_commit_is_not_replayed(LonePath::Deferred).await;
}

/// #2037: the same on the inline path.
#[tokio::test]
async fn an_inline_lone_bundle_rolled_back_for_eviction_at_commit_is_not_replayed() {
    lone_eviction_at_commit_is_not_replayed(LonePath::Inline).await;
}

/// #1895, entry side: the same, with the rollback arriving on an entry's write.
async fn lone_eviction_on_an_entry_write_is_not_replayed(path: LonePath) {
    let label = path.label();
    let app = format!("fp-txn-lone-evict-insert-{label}");
    let tenant_id = format!("txn-lone-evict-insert-{label}");
    let Some(backend) = lone_backend(
        &format!("txn_lone_evict_insert_{label}"),
        &app,
        path,
        |_| {},
    )
    .await
    else {
        return;
    };
    let tenant = create_tenant(&tenant_id);
    let Some(fail_point) = FailPoint::enable(
        &app,
        temporarily_unavailable_on("insert"),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let (logs, _guard) = capture_bundle_warnings();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::TooLargeForCache {
            entries,
            cause,
            reason,
        }) => {
            assert_eq!(entries, 2);
            assert_eq!(
                cause,
                TooLargeForCacheCause::LoneEviction,
                "a lone eviction rollback is not the write-set cause"
            );
            assert!(
                reason.contains("365") || reason.contains("TemporarilyUnavailable"),
                "the log-only reason keeps the driver detail: {reason}"
            );
            assert!(
                reason.starts_with("Entry "),
                "the reason names the failed entry: {reason}"
            );
            assert!(
                reason.contains(
                    " rolled back for eviction while the Bundle ran alone; not replayed: Entry processing failed: "
                ),
                "the reason says the Bundle ran alone: {reason}"
            );
        }
        other => panic!("expected TransactionError::TooLargeForCache, got {other:?}"),
    }
    assert_eq!(entered, 1, "a lone eviction rollback is not replayed");
    let lone = captured_lines(logs, LONE_NOT_RETRYING);
    assert_eq!(lone.len(), 1, "one not-retrying WARN: {lone:?}");
    for field in [
        "lone=true",
        "attempt=1",
        "entries=2",
        "error_code=365",
        "failed_entry=",
        "failed_at=\"entry\"",
    ] {
        assert!(lone[0].contains(field), "missing {field}: {}", lone[0]);
    }
    let retries = captured_lines(logs, TRANSIENT_RETRYING);
    assert!(retries.is_empty(), "no retrying WARN: {retries:?}");
    assert_eq!(
        stored_counts(&backend, &tenant_id).await,
        (0, 0),
        "a rolled-back transaction leaves nothing behind"
    );
    assert_nothing_deferred_left(&backend, &tenant_id).await;
    assert_no_search_rows_left(&backend, &tenant_id).await;
    assert_no_step_ran(&backend);
}

#[tokio::test]
async fn a_lone_bundle_rolled_back_for_eviction_on_an_entry_write_is_not_replayed() {
    lone_eviction_on_an_entry_write_is_not_replayed(LonePath::Deferred).await;
}

/// #2037: the same on the inline path.
#[tokio::test]
async fn an_inline_lone_bundle_rolled_back_for_eviction_on_an_entry_write_is_not_replayed() {
    lone_eviction_on_an_entry_write_is_not_replayed(LonePath::Inline).await;
}

/// #1895: only the eviction rollback is not replayed. A lone Bundle that keeps
/// losing a plain `WriteConflict` (the failpoint's message names no eviction)
/// is a lost race, which a replay can win, so it is still replayed up to the
/// policy's three attempts.
async fn lone_bundle_that_keeps_losing_plain_write_conflicts_is_still_replayed(path: LonePath) {
    let label = path.label();
    let app = format!("fp-txn-lone-conflict-{label}");
    let tenant_id = format!("txn-lone-conflict-{label}");
    let Some(backend) =
        lone_backend(&format!("txn_lone_conflict_{label}"), &app, path, |_| {}).await
    else {
        return;
    };
    let tenant = create_tenant(&tenant_id);
    let Some(fail_point) =
        FailPoint::enable(&app, write_conflict_on("insert"), doc! { "times": 100 }).await
    else {
        return;
    };

    let (logs, _guard) = capture_bundle_warnings();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::Transient { attempts, .. }) => {
            assert_eq!(attempts, 3, "the bundle policy allows three attempts");
        }
        other => panic!("expected TransactionError::Transient, got {other:?}"),
    }
    assert_eq!(entered, 3, "one failpoint hit per attempt");
    let lone = captured_lines(logs, LONE_NOT_RETRYING);
    assert!(lone.is_empty(), "no not-retrying WARN: {lone:?}");
    let retries = captured_lines(logs, TRANSIENT_RETRYING);
    assert_eq!(
        retries.len(),
        2,
        "two replays between three attempts: {retries:?}"
    );
    for line in &retries {
        assert!(line.contains("error_code=112"), "{line}");
        assert!(line.contains("failed_at=\"entry\""), "{line}");
    }
    assert_eq!(
        stored_counts(&backend, &tenant_id).await,
        (0, 0),
        "an exhausted transaction leaves nothing behind"
    );
    assert_nothing_deferred_left(&backend, &tenant_id).await;
    assert_no_search_rows_left(&backend, &tenant_id).await;
    assert_no_step_ran(&backend);
}

#[tokio::test]
async fn a_lone_bundle_that_keeps_losing_plain_write_conflicts_is_still_replayed() {
    lone_bundle_that_keeps_losing_plain_write_conflicts_is_still_replayed(LonePath::Deferred).await;
}

/// #2037: the same on the inline path.
#[tokio::test]
async fn an_inline_lone_bundle_that_keeps_losing_plain_write_conflicts_is_still_replayed() {
    lone_bundle_that_keeps_losing_plain_write_conflicts_is_still_replayed(LonePath::Inline).await;
}

/// #1895, #2037: a lone Bundle that loses one plain `WriteConflict` is replayed
/// and the replay commits, so its resources are stored once. This is the
/// replayed lone Bundle that finally commits: on the inline path its rows were
/// written inside the transaction (no ledger, no marker, no post-commit step) and
/// an ordinary search finds it at once; on the deferred path the step wrote them
/// before the call returned, and it counts as one complete step.
async fn lone_bundle_that_loses_one_plain_write_conflict_commits_on_the_replay(path: LonePath) {
    let label = path.label();
    let app = format!("fp-txn-lone-replayed-{label}");
    let tenant_id = format!("txn-lone-replayed-{label}");
    let Some(backend) =
        lone_backend(&format!("txn_lone_replayed_{label}"), &app, path, |_| {}).await
    else {
        return;
    };
    let tenant = create_tenant(&tenant_id);
    let Some(fail_point) =
        FailPoint::enable(&app, write_conflict_on("insert"), doc! { "times": 1 }).await
    else {
        return;
    };

    let (logs, _guard) = capture_bundle_warnings();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    let bundle = result.expect("a lone Bundle that lost one plain conflict commits on the replay");
    assert_eq!(bundle.entries.len(), 2);
    assert!(bundle.entries.iter().all(|entry| entry.status == 201));
    assert_eq!(entered, 1, "the failpoint fires once; the replay is clean");
    let lone = captured_lines(logs, LONE_NOT_RETRYING);
    assert!(lone.is_empty(), "no not-retrying WARN: {lone:?}");
    assert_eq!(
        captured_lines(logs, TRANSIENT_RETRYING).len(),
        1,
        "one replay"
    );
    assert_eq!(
        stored_counts(&backend, &tenant_id).await,
        (2, 2),
        "one Patient and one Observation, each with one history row"
    );
    assert_nothing_deferred_left(&backend, &tenant_id).await;

    // An ordinary parameter finds the Patient as soon as the call returns.
    let found = backend
        .search(
            &tenant,
            &SearchQuery::new("Patient").with_parameter(SearchParameter {
                name: "family".to_string(),
                param_type: SearchParamType::String,
                modifier: None,
                values: vec![SearchValue::eq("TxnRetry")],
                chain: vec![],
                components: vec![],
            }),
        )
        .await
        .expect("search")
        .resources
        .items
        .len();
    assert_eq!(found, 1, "the Patient is searchable at once");
    let rows = count_docs(&backend, "search_index", doc! { "tenant_id": &tenant_id }).await
        + count_docs(
            &backend,
            "search_index_contained",
            doc! { "tenant_id": &tenant_id },
        )
        .await;
    assert!(rows > 0, "the committed Bundle has search rows");

    let step = backend.deferred_index_step_totals();
    match path {
        LonePath::Inline => assert_no_step_ran(&backend),
        LonePath::Deferred => assert_eq!(
            (step.steps, step.incomplete, step.rows),
            (1, 0, rows),
            "one complete step wrote every row: {step:?}"
        ),
    }
}

#[tokio::test]
async fn a_lone_bundle_that_loses_one_plain_write_conflict_commits_on_the_replay() {
    lone_bundle_that_loses_one_plain_write_conflict_commits_on_the_replay(LonePath::Deferred).await;
}

/// #2037: the same on the inline path.
#[tokio::test]
async fn an_inline_lone_bundle_that_loses_one_plain_write_conflict_commits_on_the_replay() {
    lone_bundle_that_loses_one_plain_write_conflict_commits_on_the_replay(LonePath::Inline).await;
}

/// #1895: the lone check runs before `next_attempt_delay`, so a lone eviction
/// rollback ends as `TooLargeForCache` even when the replay budget is already
/// spent. With the check after the delay, a zero budget would end the Bundle as
/// `Transient { attempts: 1 }`.
async fn lone_eviction_with_no_replay_budget_left_still_ends_as_too_large_for_cache(
    path: LonePath,
) {
    let label = path.label();
    let app = format!("fp-txn-lone-evict-nobudget-{label}");
    let tenant_id = format!("txn-lone-evict-nobudget-{label}");
    let Some(backend) = lone_backend(
        &format!("txn_lone_evict_nobudget_{label}"),
        &app,
        path,
        |c| {
            c.bundle_transaction_budget = std::time::Duration::ZERO;
        },
    )
    .await
    else {
        return;
    };
    let tenant = create_tenant(&tenant_id);
    let Some(fail_point) = FailPoint::enable(
        &app,
        temporarily_unavailable_on("commitTransaction"),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::TooLargeForCache { entries, cause, .. }) => {
            assert_eq!(entries, 2);
            assert_eq!(cause, TooLargeForCacheCause::LoneEviction);
        }
        other => panic!("expected TransactionError::TooLargeForCache, got {other:?}"),
    }
    assert_eq!(entered, 1, "a lone eviction rollback is not replayed");
    assert_eq!(
        stored_counts(&backend, &tenant_id).await,
        (0, 0),
        "a rolled-back transaction leaves nothing behind"
    );
    assert_nothing_deferred_left(&backend, &tenant_id).await;
    assert_no_search_rows_left(&backend, &tenant_id).await;
    assert_no_step_ran(&backend);
}

#[tokio::test]
async fn a_lone_eviction_with_no_replay_budget_left_still_ends_as_too_large_for_cache() {
    lone_eviction_with_no_replay_budget_left_still_ends_as_too_large_for_cache(LonePath::Deferred)
        .await;
}

/// #2037: the same on the inline path.
#[tokio::test]
async fn an_inline_lone_eviction_with_no_replay_budget_left_still_ends_as_too_large_for_cache() {
    lone_eviction_with_no_replay_budget_left_still_ends_as_too_large_for_cache(LonePath::Inline)
        .await;
}

/// #1991 on the 1 x 2 gate, where the 2-entry Bundle holds the whole admission
/// room and defers its search rows (#1975). A 388 at the commit is not a lone
/// eviction rollback: the Bundle ends at once as `TooLargeForCache`, with no lone
/// WARN and no replay, the ledger aborts with the transaction, and the room is
/// freed for the next Bundle.
#[tokio::test]
async fn a_lone_deferred_bundle_whose_commit_is_too_large_for_cache_ends_at_once_and_frees_the_room()
 {
    let app = "fp-txn-lone-commit-too-large";
    let Some(backend) =
        create_backend_with_app_name_and_gate("txn_lone_commit_too_large", app, 1, 2, |_| {}).await
    else {
        return;
    };
    let tenant = create_tenant("txn-lone-commit-too-large");
    let Some(fail_point) = FailPoint::enable(
        app,
        doc! { "failCommands": ["commitTransaction"], "errorCode": 388 },
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let (logs, _guard) = capture_bundle_warnings();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::TooLargeForCache {
            cause,
            entries,
            reason,
        }) => {
            assert_eq!(
                cause,
                TooLargeForCacheCause::WriteSetTooLarge,
                "a lone Bundle's commit-time 388 is the write-set cause, never a lone eviction"
            );
            assert_eq!(entries, 2);
            assert!(
                reason.starts_with("Commit failed: "),
                "the reason says the 388 came at the commit: {reason}"
            );
            assert!(
                reason.contains("388"),
                "the log-only reason keeps the driver detail: {reason}"
            );
        }
        other => panic!("expected TransactionError::TooLargeForCache, got {other:?}"),
    }
    assert_eq!(
        entered, 1,
        "one commitTransaction: the commit is not re-sent and the Bundle is not replayed"
    );
    let lone = captured_lines(logs, LONE_NOT_RETRYING);
    assert!(
        lone.is_empty(),
        "a 388 is not a lone eviction rollback: {lone:?}"
    );
    let retries = captured_lines(logs, TRANSIENT_RETRYING);
    assert!(retries.is_empty(), "no retrying WARN: {retries:?}");
    assert_eq!(
        stored_counts(&backend, "txn-lone-commit-too-large").await,
        (0, 0),
        "a rolled-back transaction leaves nothing behind"
    );
    assert_nothing_deferred_left(&backend, "txn-lone-commit-too-large").await;

    // The failpoint is off. A leaked admission room would block the next
    // Bundle's `acquire_many(2)` for good.
    let retry = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        backend.process_transaction(&tenant, patient_and_observation(), FhirVersion::default()),
    )
    .await
    .expect("the admission room was released after the 388");
    let bundle = retry.expect("with the failpoint off the Bundle commits");
    assert_eq!(bundle.entries.len(), 2);
    assert!(bundle.entries.iter().all(|entry| entry.status == 201));
    assert_eq!(
        stored_counts(&backend, "txn-lone-commit-too-large").await,
        (2, 2)
    );
    assert_nothing_deferred_left(&backend, "txn-lone-commit-too-large").await;
}

/// A `failCommand` that fails every `insert` into the deferred-index ledger of
/// `backend`'s database with `error_code`, and no other insert (#2037): the
/// server's `namespace` field limits it to that collection, so the Bundle's own
/// entries and their history rows go in as usual and the failure falls on the
/// ledger's `insert_many`, the last write before the commit.
fn ledger_insert_fails_with(backend: &MongoBackend, error_code: i32) -> Document {
    doc! {
        "failCommands": ["insert"],
        "namespace": format!("{}.search_index_pending", backend.config().database_name),
        "errorCode": error_code,
    }
}

/// #2037: a lone deferred Bundle whose ledger `insert_many` is rolled back for
/// cache pressure (code 365) is a lone eviction like any other, and ends the
/// same way (`TooLargeForCache`, `LoneEviction`, not replayed). Its log-only
/// reason names the ledger write: the failure fell after the last entry and
/// before the commit, so it is neither `Commit ...` nor an `Entry N ...` (the
/// Bundle's entry count used to be passed as an entry index).
#[tokio::test]
async fn a_lone_deferred_bundle_rolled_back_for_eviction_at_its_ledger_write_names_the_ledger() {
    let app = "fp-txn-lone-ledger-evict";
    let tenant_id = "txn-lone-ledger-evict";
    let Some(backend) =
        lone_backend("txn_lone_ledger_evict", app, LonePath::Deferred, |_| {}).await
    else {
        return;
    };
    let tenant = create_tenant(tenant_id);
    let Some(fail_point) = FailPoint::enable(
        app,
        ledger_insert_fails_with(&backend, 365),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let (logs, _guard) = capture_bundle_warnings();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::TooLargeForCache {
            entries,
            cause,
            reason,
        }) => {
            assert_eq!(entries, 2);
            assert_eq!(
                cause,
                TooLargeForCacheCause::LoneEviction,
                "a lone eviction rollback is not the write-set cause"
            );
            assert!(
                reason.starts_with(
                    "Deferred search index ledger write rolled back for eviction while the \
                     Bundle ran alone; not replayed: Deferred search index ledger write failed: "
                ),
                "the reason names the ledger write and says the Bundle ran alone: {reason}"
            );
            assert!(
                reason.contains("365") || reason.contains("TemporarilyUnavailable"),
                "the log-only reason keeps the driver detail: {reason}"
            );
            for blamed in ["Commit", "Entry "] {
                assert!(
                    !reason.contains(blamed),
                    "a ledger failure does not blame {blamed:?}: {reason}"
                );
            }
        }
        other => panic!("expected TransactionError::TooLargeForCache, got {other:?}"),
    }
    assert_eq!(
        entered, 1,
        "only the ledger insert met the failpoint, once: a lone eviction is not replayed"
    );
    let lone = captured_lines(logs, LONE_NOT_RETRYING);
    assert_eq!(lone.len(), 1, "one not-retrying WARN: {lone:?}");
    for field in [
        "lone=true",
        "attempt=1",
        "entries=2",
        "error_code=365",
        "failed_at=\"ledger\"",
    ] {
        assert!(lone[0].contains(field), "missing {field}: {}", lone[0]);
    }
    assert!(
        !lone[0].contains("failed_entry="),
        "a ledger failure has no failed entry: {}",
        lone[0]
    );
    let retries = captured_lines(logs, TRANSIENT_RETRYING);
    assert!(retries.is_empty(), "no retrying WARN: {retries:?}");
    assert_eq!(
        stored_counts(&backend, tenant_id).await,
        (0, 0),
        "a rolled-back transaction leaves nothing behind"
    );
    assert_nothing_deferred_left(&backend, tenant_id).await;
    assert_no_search_rows_left(&backend, tenant_id).await;
    assert_no_step_ran(&backend);
}

/// #2037: the same Bundle with a 388 at its ledger write is the write-set cause,
/// not a lone eviction, and its reason says the ledger write too.
#[tokio::test]
async fn a_lone_deferred_bundle_whose_ledger_write_is_too_large_for_cache_names_the_ledger() {
    let app = "fp-txn-lone-ledger-388";
    let tenant_id = "txn-lone-ledger-388";
    let Some(backend) = lone_backend("txn_lone_ledger_388", app, LonePath::Deferred, |_| {}).await
    else {
        return;
    };
    let tenant = create_tenant(tenant_id);
    let Some(fail_point) = FailPoint::enable(
        app,
        ledger_insert_fails_with(&backend, 388),
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let (logs, _guard) = capture_bundle_warnings();
    let result = backend
        .process_transaction(&tenant, patient_and_observation(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if topology_lacks_transactions(&result) {
        return;
    }

    match result {
        Err(TransactionError::TooLargeForCache {
            entries,
            cause,
            reason,
        }) => {
            assert_eq!(entries, 2);
            assert_eq!(cause, TooLargeForCacheCause::WriteSetTooLarge);
            assert!(
                reason.starts_with("Deferred search index ledger write failed: "),
                "the reason names the ledger write: {reason}"
            );
            assert!(
                reason.contains("388"),
                "the log-only reason keeps the driver detail: {reason}"
            );
            for blamed in ["Commit", "Entry "] {
                assert!(
                    !reason.contains(blamed),
                    "a ledger failure does not blame {blamed:?}: {reason}"
                );
            }
        }
        other => panic!("expected TransactionError::TooLargeForCache, got {other:?}"),
    }
    assert_eq!(entered, 1, "a 388 is not replayed");
    assert!(
        captured_lines(logs, LONE_NOT_RETRYING).is_empty(),
        "a 388 is not a lone eviction rollback"
    );
    assert!(captured_lines(logs, TRANSIENT_RETRYING).is_empty());
    assert_eq!(stored_counts(&backend, tenant_id).await, (0, 0));
    assert_nothing_deferred_left(&backend, tenant_id).await;
    assert_no_search_rows_left(&backend, tenant_id).await;
    assert_no_step_ran(&backend);
}
