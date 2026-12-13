//! Shared write-path invariant test for native `resources.id` lowering.
//!
//! Lowering root FHIRPath `id` to the native `resources.id` column relies on
//! every storage write path keeping `data->>'id' == id`. This suite exercises
//! every write path (`create`, `create_or_update` PUT, `update`,
//! `conditional_create`, `begin_transaction`, `process_transaction`,
//! `$bulk-submit` `process_entries`, and `delete` + restore), checks that
//! every stored resource preserves `data.id == id`, and verifies that
//! `path: "id"`, `$this.id`, and `getResourceKey()` on the backend's
//! `SofRunner` match the in-process `helios_sof` evaluator (the engine used by
//! S3 / object-store backends).

use std::collections::BTreeSet;

use futures::StreamExt;
use helios_fhir::FhirVersion;
use helios_persistence::core::bulk_submit::{
    BulkProcessingOptions, BulkSubmitProvider, NdjsonEntry, SubmissionId,
};
use helios_persistence::core::sof_runner::{SofRunner, ViewFilters};
use helios_persistence::core::storage::{
    ConditionalCreateResult, ConditionalStorage, ResourceStorage,
};
use helios_persistence::core::transaction::{
    BundleEntry, BundleMethod, BundleProvider, Transaction, TransactionOptions, TransactionProvider,
};
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

pub async fn run_id_invariant_suite<B>(backend: &B, runner: &dyn SofRunner, tenant: &TenantContext)
where
    B: ResourceStorage
        + ConditionalStorage
        + TransactionProvider
        + BundleProvider
        + BulkSubmitProvider,
{
    let mut live_ids: BTreeSet<String> = BTreeSet::new();

    // 1. create without `id` in body (server-generated id).
    let created_gen = backend
        .create(
            tenant,
            "Patient",
            json!({"resourceType": "Patient", "gender": "female"}),
            FhirVersion::R4,
        )
        .await
        .expect("create without id");
    assert_eq!(
        created_gen.content().get("id").and_then(Value::as_str),
        Some(created_gen.id())
    );
    live_ids.insert(created_gen.id().to_string());

    // 2. create with explicit `id`.
    let created_explicit = backend
        .create(
            tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "id-create-explicit", "gender": "male"}),
            FhirVersion::R4,
        )
        .await
        .expect("create explicit id");
    assert_eq!(created_explicit.id(), "id-create-explicit");
    live_ids.insert(created_explicit.id().to_string());

    // 3. create_or_update (PUT create) with omitted id and mismatched id.
    let (put_omitted, was_created) = backend
        .create_or_update(
            tenant,
            "Patient",
            "id-put-omitted",
            json!({"resourceType": "Patient", "gender": "other"}),
            FhirVersion::R4,
        )
        .await
        .expect("PUT create omitted id");
    assert!(was_created);
    assert_eq!(
        put_omitted.content().get("id").and_then(Value::as_str),
        Some("id-put-omitted")
    );
    live_ids.insert("id-put-omitted".to_string());

    let (put_mismatch, was_created) = backend
        .create_or_update(
            tenant,
            "Patient",
            "id-put-mismatch",
            json!({"resourceType": "Patient", "id": "wrong-body-id", "gender": "unknown"}),
            FhirVersion::R4,
        )
        .await
        .expect("PUT create mismatched id");
    assert!(was_created);
    assert_eq!(
        put_mismatch.content().get("id").and_then(Value::as_str),
        Some("id-put-mismatch")
    );
    live_ids.insert("id-put-mismatch".to_string());

    // 4. update existing resource with omitted / mismatched body id.
    let updated = backend
        .update(
            tenant,
            &put_mismatch,
            json!({"resourceType": "Patient", "id": "stale-wrong-id", "gender": "female"}),
        )
        .await
        .expect("update with mismatched body id");
    assert_eq!(
        updated.content().get("id").and_then(Value::as_str),
        Some("id-put-mismatch")
    );

    // 5. create_or_update (PUT update existing) with omitted body id.
    let (put_updated, was_created) = backend
        .create_or_update(
            tenant,
            "Patient",
            "id-put-omitted",
            json!({"resourceType": "Patient", "gender": "male"}),
            FhirVersion::R4,
        )
        .await
        .expect("PUT update omitted id");
    assert!(!was_created);
    assert_eq!(
        put_updated.content().get("id").and_then(Value::as_str),
        Some("id-put-omitted")
    );

    // 6. conditional_create (no match -> creates with generated id).
    let cond = backend
        .conditional_create(
            tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "gender": "female"
            }),
            "_id=cond-nonexistent-id",
            FhirVersion::R4,
        )
        .await
        .expect("conditional_create");
    let ConditionalCreateResult::Created(cond_created) = cond else {
        panic!("expected Created, got {cond:?}");
    };
    assert_eq!(
        cond_created.content().get("id").and_then(Value::as_str),
        Some(cond_created.id())
    );
    live_ids.insert(cond_created.id().to_string());

    // 7. Direct Transaction create + update.
    let mut tx = backend
        .begin_transaction(tenant, TransactionOptions::default())
        .await
        .expect("begin_transaction");
    let tx_created = tx
        .create(
            "Patient",
            json!({"resourceType": "Patient", "gender": "female"}),
        )
        .await
        .expect("tx create without id");
    assert_eq!(
        tx_created.content().get("id").and_then(Value::as_str),
        Some(tx_created.id())
    );
    let tx_updated = tx
        .update(
            &created_explicit,
            json!({"resourceType": "Patient", "id": "tx-wrong-id", "gender": "other"}),
        )
        .await
        .expect("tx update mismatched id");
    assert_eq!(
        tx_updated.content().get("id").and_then(Value::as_str),
        Some("id-create-explicit")
    );
    Box::new(tx).commit().await.expect("commit tx");
    live_ids.insert(tx_created.id().to_string());

    // 8. Bundle transaction (POST without id + PUT with mismatched id).
    let bundle_result = backend
        .process_transaction(
            tenant,
            vec![
                BundleEntry {
                    method: BundleMethod::Post,
                    url: "Patient".to_string(),
                    resource: Some(json!({"resourceType": "Patient", "gender": "male"})),
                    ..Default::default()
                },
                BundleEntry {
                    method: BundleMethod::Put,
                    url: "Patient/id-bundle-put".to_string(),
                    resource: Some(json!({
                        "resourceType": "Patient",
                        "id": "bundle-wrong-id",
                        "gender": "female"
                    })),
                    ..Default::default()
                },
            ],
            FhirVersion::R4,
        )
        .await
        .expect("process_transaction");
    assert_eq!(bundle_result.entries.len(), 2);
    for entry in &bundle_result.entries {
        let res = entry.resource.as_ref().expect("bundle entry resource");
        let body_id = res
            .get("id")
            .and_then(Value::as_str)
            .expect("bundle entry body id");
        if let Some(loc) = &entry.location {
            let loc_id = loc
                .trim_start_matches("Patient/")
                .split("/_history/")
                .next()
                .expect("location id");
            assert_eq!(body_id, loc_id, "bundle location must match body id");
        }
        live_ids.insert(body_id.to_string());
    }

    // 9. $bulk-submit (`process_entries`: omitted id, explicit id, update existing).
    let submission = SubmissionId::generate("id-invariant-bulk");
    backend
        .create_submission(tenant, &submission, None)
        .await
        .expect("create_submission");
    let manifest = backend
        .add_manifest(
            tenant,
            &submission,
            Some("https://example.org/id-invariant.ndjson"),
            None,
        )
        .await
        .expect("add_manifest");
    let bulk_entries = vec![
        NdjsonEntry::new(
            1,
            "Patient",
            json!({"resourceType": "Patient", "gender": "female"}),
        ),
        NdjsonEntry::new(
            2,
            "Patient",
            json!({"resourceType": "Patient", "id": "id-bulk-explicit", "gender": "male"}),
        ),
        NdjsonEntry::new(
            3,
            "Patient",
            json!({"resourceType": "Patient", "id": "id-bundle-put", "gender": "unknown"}),
        ),
    ];
    let bulk_results = backend
        .process_entries(
            tenant,
            &submission,
            &manifest.manifest_id,
            bulk_entries,
            &BulkProcessingOptions::default(),
        )
        .await
        .expect("bulk process_entries");
    assert!(
        bulk_results.iter().all(|r| r.is_success()),
        "{bulk_results:?}"
    );
    for r in &bulk_results {
        if let Some(id) = &r.resource_id {
            live_ids.insert(id.clone());
        }
    }

    // 10. Delete + restore via create_or_update (omitted body id).
    backend
        .delete(tenant, "Patient", "id-bulk-explicit")
        .await
        .expect("delete before restore");
    let (restored, _) = backend
        .create_or_update(
            tenant,
            "Patient",
            "id-bulk-explicit",
            json!({"resourceType": "Patient", "gender": "other"}),
            FhirVersion::R4,
        )
        .await
        .expect("restore deleted via PUT");
    assert_eq!(
        restored.content().get("id").and_then(Value::as_str),
        Some("id-bulk-explicit")
    );

    // Verify every live resource read back from storage satisfies data.id == id,
    // and collect raw JSON documents for the in-process S3/helios-sof oracle.
    let mut stored_docs = Vec::with_capacity(live_ids.len());
    for id in &live_ids {
        let stored = backend
            .read(tenant, "Patient", id)
            .await
            .expect("read back")
            .unwrap_or_else(|| panic!("Patient/{id} missing"));
        assert_eq!(
            stored.content().get("id").and_then(Value::as_str),
            Some(id.as_str()),
            "stored Patient/{id} broke data.id == id invariant"
        );
        stored_docs.push(stored.content().clone());
    }

    // Run a ViewDefinition comparing `path: "id"`, `$this.id`, and `getResourceKey()`
    // on the backend's in-DB runner AND against the in-process helios-sof evaluator
    // (the engine S3 backends execute).
    let view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": [{
            "column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "this_id", "path": "$this.id", "type": "id"},
                {"name": "key", "path": "getResourceKey()", "type": "id"}
            ]
        }]
    });
    let mut stream = runner
        .run_view(tenant, view.clone(), ViewFilters::default())
        .await
        .expect("run id view");
    let mut db_rows: Vec<Value> = Vec::new();
    while let Some(item) = stream.next().await {
        db_rows.push(item.expect("row"));
    }
    assert_eq!(db_rows.len(), live_ids.len());
    for row in &db_rows {
        assert_eq!(row["id"], row["this_id"], "row: {row}");
        assert_eq!(row["id"], row["key"], "row: {row}");
    }
    let db_id_set: BTreeSet<String> = db_rows
        .iter()
        .map(|r| r["id"].as_str().expect("id string").to_string())
        .collect();
    assert_eq!(db_id_set, live_ids);

    // Compare against the in-process helios-sof evaluator (S3 engine path).
    let prepared = helios_sof::parse_view_definition_for_version(view, FhirVersion::R4)
        .expect("parse ViewDefinition for in-process oracle");
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": stored_docs.into_iter().map(|r| json!({"resource": r})).collect::<Vec<_>>()
    });
    let r4_bundle: helios_fhir::r4::Bundle =
        serde_json::from_value(bundle).expect("deserialize R4 oracle bundle");
    let in_proc = helios_sof::run_view_definition_with_options(
        prepared,
        helios_sof::SofBundle::R4(r4_bundle),
        helios_sof::ContentType::Json,
        helios_sof::RunOptions::default(),
    )
    .expect("run in-process oracle");
    let oracle_rows: Vec<Value> = serde_json::from_slice(&in_proc).expect("parse oracle JSON");
    let oracle_id_set: BTreeSet<String> = oracle_rows
        .iter()
        .map(|r| r["id"].as_str().expect("oracle id").to_string())
        .collect();
    assert_eq!(
        db_id_set, oracle_id_set,
        "in-DB native id column must match in-process (S3) evaluator exactly"
    );

    // Also verify `where: id = '...'` works cleanly via native `id` column.
    let target_id = "id-put-mismatch";
    let filtered_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "where": [{"path": format!("id = '{target_id}'")}],
        "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
    });
    let mut filtered_stream = runner
        .run_view(tenant, filtered_view, ViewFilters::default())
        .await
        .expect("run filtered id view");
    let mut filtered_rows = Vec::new();
    while let Some(item) = filtered_stream.next().await {
        filtered_rows.push(item.expect("filtered row"));
    }
    assert_eq!(filtered_rows, vec![json!({"id": target_id})]);
}
