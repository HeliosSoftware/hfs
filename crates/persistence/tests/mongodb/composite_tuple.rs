//! `tuple_code` of token+quantity composites: the quantity row of a group
//! carries the group's codes, and a `code$value` search with one code is one
//! scan of `idx_search_composite_tuple_qty_v2` instead of a pair validation,
//! once a `$reindex` has marked the tenant (or the type) complete, or a
//! background coverage check started by a composite search has (#3438).
//! Child module of the `mongodb_tests` root.
//!
//! `build_backend` turns that background check off, so every test that
//! expects pair validation until a `$reindex` keeps it; the tests of the check
//! build their backends with [`create_backend_with_auto_check`].

use super::*;
use futures::TryStreamExt;
use helios_persistence::search::{
    ReindexCoverage, ReindexOperation, ReindexProgress, ReindexRequest, ReindexStatus,
    ReindexTarget,
};

use super::composite_plan::{command_of, profiled};
use super::reindex_id_walk::wait_for_terminal;

const LOINC: &str = "http://loinc.org";
const UCUM: &str = "http://unitsofmeasure.org";
const LOCAL: &str = "http://local";
const LAYOUT: &str = "search_layout";
const MARKER_LAYOUT: &str = "composite_tuple_code_v2";
const NEGATIVE_LAYOUT: &str = "composite_tuple_unstamped_v2";
const AUTO_BLOCK_ID: &str = "*|composite_tuple_auto_blocked";

fn observation(id: &str, code: &str, value: f64) -> serde_json::Value {
    json!({
        "resourceType": "Observation", "id": id, "status": "final",
        "code": {"coding": [{"system": LOINC, "code": code}]},
        "valueQuantity": {"value": value, "unit": "cm", "system": UCUM},
    })
}

async fn raw_db(backend: &MongoBackend) -> mongodb::Database {
    raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database(&backend.config().database_name)
}

/// 40 heights (`h-00`..`h-39`, 140..179) and 20 weights with the same values
/// (`w-00`..`w-19`, 150..169). Returns the heights above 160 and every height.
async fn seed(backend: &MongoBackend, tenant: &TenantContext) -> (Vec<String>, Vec<String>) {
    let mut tall = Vec::new();
    let mut all_height = Vec::new();
    for n in 0..40 {
        let id = format!("h-{n:02}");
        let value = 140.0 + n as f64;
        backend
            .seed_create(
                tenant,
                "Observation",
                observation(&id, "8302-2", value),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        if value > 160.0 {
            tall.push(id.clone());
        }
        all_height.push(id);
    }
    // Same values under another code: the value alone must not match.
    for n in 0..20 {
        backend
            .seed_create(
                tenant,
                "Observation",
                observation(&format!("w-{n:02}"), "29463-7", 150.0 + n as f64),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    (tall, all_height)
}

async fn found(backend: &MongoBackend, tenant: &TenantContext, value: &str) -> Vec<String> {
    let mut query = code_value_quantity_query(value).with_count(100);
    query.total = Some(TotalMode::None);
    let mut ids: Vec<String> = backend
        .search(tenant, &query)
        .await
        .unwrap()
        .resources
        .items
        .iter()
        .map(|r| r.id().to_owned())
        .collect();
    ids.sort();
    ids
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

/// Removes `tuple_code` from the `tenant`'s rows, as a binary that predates it
/// would have written them; `resource_id` narrows it to one resource.
async fn unstamp(backend: &MongoBackend, tenant: &str, resource_id: Option<&str>) {
    let mut filter = doc! { "tenant_id": tenant };
    if let Some(id) = resource_id {
        filter.insert("resource_id", id);
    }
    raw_db(backend)
        .await
        .collection::<Document>("search_index")
        .update_many(filter, doc! { "$unset": { "tuple_code": "" } })
        .await
        .unwrap();
}

/// The `_id`s of the `tuple_code` markers (tenant and type), sorted. Negative
/// results and the upgrade block are other layouts: see [`negatives`] and
/// [`layout_ids`].
async fn markers(backend: &MongoBackend) -> Vec<String> {
    layout_ids(backend, doc! { "layout": MARKER_LAYOUT }).await
}

/// The `_id`s of the negative results of background coverage checks, sorted.
async fn negatives(backend: &MongoBackend) -> Vec<String> {
    layout_ids(backend, doc! { "layout": NEGATIVE_LAYOUT }).await
}

/// The sorted `_id`s of the `search_layout` documents matching `filter`.
async fn layout_ids(backend: &MongoBackend, filter: Document) -> Vec<String> {
    let mut ids: Vec<String> = raw_db(backend)
        .await
        .collection::<Document>(LAYOUT)
        .find(filter)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .iter()
        .map(|marker| marker.get_str("_id").unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

async fn set_recorded_generation(backend: &MongoBackend, generation: i32) {
    raw_db(backend)
        .await
        .collection::<Document>("schema_version")
        .update_one(
            doc! { "_id": "schema_version" },
            doc! { "$set": { "search_indexes.generation": generation } },
        )
        .await
        .unwrap();
}

/// Whether `tenant`'s `code-value-quantity` searches take the tuple path: a
/// copy of one of its quantity rows, stamped with a code no token row of its
/// group has, is found by the tuple path and never by pair validation. The
/// copy is removed again.
async fn tuple_path_used(backend: &MongoBackend, tenant: &TenantContext) -> bool {
    let db = raw_db(backend).await;
    let rows = db.collection::<Document>("search_index");
    let mut probe = rows
        .find_one(doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "param_name": "code-value-quantity",
            "value_quantity_value": { "$exists": true },
        })
        .await
        .unwrap()
        .expect("a code-value-quantity quantity row");
    probe.remove("_id");
    probe.insert("composite_group", 9_999_i32);
    probe.insert("value_quantity_value", 123_456.0);
    probe.insert("value_quantity_high", 123_456.0);
    probe.insert("tuple_code", vec![Bson::from("c:tuple-probe")]);
    let inserted = rows.insert_one(&probe).await.unwrap().inserted_id;
    let hit = !found(backend, tenant, "tuple-probe$gt123455")
        .await
        .is_empty();
    rows.delete_one(doc! { "_id": inserted }).await.unwrap();
    hit
}

/// A backend whose composite searches start the background coverage check
/// (#3438), with the post-boot `search_index` build finished so the planner
/// reaches the marker read on the first search.
async fn create_backend_with_auto_check(test_name: &str) -> Option<MongoBackend> {
    create_backend_with_auto_check_as(test_name, None).await
}

/// [`create_backend_with_auto_check`] whose connections carry `app_name`, so
/// a failpoint can be scoped to them.
async fn create_backend_with_auto_check_as(
    test_name: &str,
    app_name: Option<String>,
) -> Option<MongoBackend> {
    let connection_string = shared_mongo::connection_string().await?;
    let backend = build_backend_with_config_auto_check(MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name(test_name),
        data_dir: Some(repo_data_dir()),
        probe_timeout_ms: 10_000,
        composite_tuple_auto_check: true,
        app_name,
        ..Default::default()
    })
    .await?;
    backend.wait_for_search_index_build().await;
    Some(backend)
}

/// One composite search of `tenant`, which starts the background coverage
/// check when `search_layout` records nothing for it, then the end of every
/// check of the backend. Returns what the search found.
async fn search_and_settle(backend: &MongoBackend, tenant: &TenantContext) -> Vec<String> {
    let ids = found(backend, tenant, "8302-2$gt160").await;
    backend.wait_for_composite_coverage_checks().await;
    ids
}

/// The background coverage check's reads of `tenant`: aggregations over
/// `search_index` that look for quantity rows without `tuple_code`.
fn coverage_check_reads<'a>(operations: &'a [Document], tenant: &str) -> Vec<&'a Document> {
    operations
        .iter()
        .filter(|operation| {
            let command = command_of(operation);
            command.get_str("aggregate") == Ok("search_index")
                && command.get_array("pipeline").is_ok_and(|pipeline| {
                    pipeline
                        .first()
                        .and_then(Bson::as_document)
                        .and_then(|stage| stage.get_document("$match").ok())
                        .is_some_and(|filter| {
                            filter.get_str("tenant_id") == Ok(tenant)
                                && filter
                                    .get_document("tuple_code")
                                    .is_ok_and(|exists| exists.get_bool("$exists") == Ok(false))
                        })
                })
        })
        .collect()
}

async fn reindex(
    backend: &Arc<MongoBackend>,
    tenant: &TenantContext,
    request: ReindexRequest,
) -> ReindexProgress {
    let op = ReindexOperation::new(backend.clone(), backend.tenant_registries().clone());
    let job = op.start(tenant.clone(), request, None).await.unwrap();
    let progress = wait_for_terminal(&op, &job).await;
    assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");
    progress
}

#[tokio::test]
async fn mongodb_quantity_rows_carry_the_group_codes_and_the_tuple_index_exists() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_rows").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("composite-tuple-rows");
    seed(&backend, &tenant).await;
    let db = raw_db(&backend).await;
    let rows = db
        .collection::<Document>("search_index")
        .find(doc! {
            "tenant_id": "composite-tuple-rows", "resource_id": "h-00",
            "param_name": "code-value-quantity", "value_quantity_value": { "$exists": true },
        })
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get_array("tuple_code").unwrap(),
        &vec![
            Bson::from("c:8302-2"),
            Bson::from(format!("s{}:{LOINC}|8302-2", LOINC.len()))
        ]
    );
    // No extra rows: the token row of the group has no tuple_code.
    let token_rows = db
        .collection::<Document>("search_index")
        .count_documents(doc! {
            "tenant_id": "composite-tuple-rows", "tuple_code": { "$exists": true },
            "value_token_code": { "$exists": true },
        })
        .await
        .unwrap();
    assert_eq!(token_rows, 0);
    let indexes = db
        .collection::<Document>("search_index")
        .list_index_names()
        .await
        .unwrap();
    // Generation 9 (#3438): the re-keyed index, and not generation 6's.
    assert!(
        indexes.iter().any(|name| name == COMPOSITE_TUPLE_INDEX),
        "{indexes:?}"
    );
    assert!(
        !indexes.iter().any(|name| name == OLD_TUPLE_INDEX),
        "{indexes:?}"
    );
}

/// I2: a database that is empty at boot gets no all-tenant marker, so a row
/// written without `tuple_code` after the boot (a restored dump, an older
/// replica, a direct write) is still found. With the background check on
/// (#3438), the first composite search checks the tenant, finds that row and
/// records a negative result, never a marker.
#[tokio::test]
async fn mongodb_a_fresh_database_has_no_all_tenant_marker_and_late_rows_stay_visible() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_fresh").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("composite-tuple-fresh");
    let (tall, _) = seed(&backend, &tenant).await;
    // A row restored after the boot, without `tuple_code`.
    unstamp(&backend, "composite-tuple-fresh", Some("h-30")).await;
    assert_eq!(
        search_and_settle(&backend, &tenant).await,
        sorted(tall.clone())
    );
    assert_eq!(markers(&backend).await, Vec::<String>::new());
    assert_eq!(
        negatives(&backend).await,
        vec!["composite-tuple-fresh|composite_tuple_unstamped_v2".to_string()]
    );
    assert!(!tuple_path_used(&backend, &tenant).await);
    assert_eq!(
        found(&backend, &tenant, "8302-2$gt160").await,
        sorted(tall.clone())
    );
    assert_eq!(markers(&backend).await, Vec::<String>::new());
}

/// T1/I3: a real `$reindex` stamps rows written before `tuple_code` and marks
/// what it rebuilt in full; a range run marks nothing, a run over other types
/// does not mark Observation, and `bulkIndexRebuild` marks the tenant. The
/// marker is in place when the job reads `Completed`.
#[tokio::test]
async fn mongodb_a_real_reindex_stamps_the_rows_and_enables_the_tuple_path() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_reindex").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-reindex");
    let (tall, _) = seed(&backend, &tenant).await;
    unstamp(&backend, "composite-tuple-reindex", None).await;
    assert_eq!(
        found(&backend, &tenant, "8302-2$gt160").await,
        sorted(tall.clone())
    );
    assert!(!tuple_path_used(&backend, &tenant).await);

    // An id range rebuilds part of the type: no marker.
    reindex(
        &backend,
        &tenant,
        ReindexRequest {
            id_start: Some("h-00".into()),
            id_end: Some("h-20".into()),
            ..ReindexRequest::for_types(["Observation"])
        },
    )
    .await;
    assert_eq!(markers(&backend).await, Vec::<String>::new());

    // Another type: its own marker, not Observation's.
    reindex(&backend, &tenant, ReindexRequest::for_types(["Patient"])).await;
    assert_eq!(
        markers(&backend).await,
        vec!["composite-tuple-reindex|Patient|composite_tuple_code_v2".to_string()]
    );
    assert!(!tuple_path_used(&backend, &tenant).await);

    // Observation in full: stamped, marked, and the tuple path answers.
    reindex(
        &backend,
        &tenant,
        ReindexRequest::for_types(["Observation"]),
    )
    .await;
    assert!(
        markers(&backend)
            .await
            .contains(&"composite-tuple-reindex|Observation|composite_tuple_code_v2".to_string())
    );
    let unstamped = raw_db(&backend)
        .await
        .collection::<Document>("search_index")
        .count_documents(doc! {
            "tenant_id": "composite-tuple-reindex",
            "param_name": "code-value-quantity",
            "value_quantity_value": { "$exists": true },
            "tuple_code": { "$exists": false },
        })
        .await
        .unwrap();
    assert_eq!(unstamped, 0);
    assert!(tuple_path_used(&backend, &tenant).await);
    assert_eq!(
        found(&backend, &tenant, "8302-2$gt160").await,
        sorted(tall.clone())
    );

    // `bulkIndexRebuild` over the whole tenant marks the tenant.
    let bulk = create_tenant("composite-tuple-bulk");
    seed(&backend, &bulk).await;
    unstamp(&backend, "composite-tuple-bulk", None).await;
    reindex(
        &backend,
        &bulk,
        ReindexRequest::default().with_bulk_index_rebuild(true),
    )
    .await;
    assert!(
        markers(&backend)
            .await
            .contains(&"composite-tuple-bulk|composite_tuple_code_v2".to_string())
    );
    assert!(tuple_path_used(&backend, &bulk).await);
    assert_eq!(
        found(&backend, &bulk, "8302-2$gt160").await,
        sorted(tall.clone())
    );
}

/// A generation-6 database keeps its markers when this binary records
/// the current generation (7 in #2588, 8 in #2602): generation 6 already writes `tuple_code`, so the
/// upgrade needs no activating `$reindex`.
#[tokio::test]
async fn mongodb_generation_7_over_generation_6_keeps_the_markers() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_gen7").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-gen7");
    seed(&backend, &tenant).await;
    reindex(&backend, &tenant, ReindexRequest::default()).await;
    let before = markers(&backend).await;
    assert!(!before.is_empty());

    set_recorded_generation(&backend, 6).await;
    let upgraded = build_backend(backend.config().clone())
        .await
        .expect("upgrade boot");
    upgraded.wait_for_search_index_build().await;
    assert_eq!(markers(&upgraded).await, before);
    let generation = raw_db(&upgraded)
        .await
        .collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .unwrap()
        .get_document("search_indexes")
        .unwrap()
        .get_i32("generation")
        .unwrap();
    assert_eq!(generation, 9);
    assert!(tuple_path_used(&upgraded, &tenant).await);
}

/// Clone one real stored resource and its composite rows beyond the planner's
/// 10,000-row probe bound, under a tenant with no tuple-completeness marker.
/// This exercises the resource-batch plan without a 300,000-resource fixture.
async fn seed_broad_upgrade_page(
    db: &mongodb::Database,
    source_tenant: &TenantContext,
    target_tenant: &TenantContext,
) {
    let resources = db.collection::<Document>("resources");
    let index = db.collection::<Document>("search_index");
    let template = resources
        .find_one(doc! {
            "tenant_id": source_tenant.tenant_id().as_str(),
            "resource_type": "Observation", "id": "h-30",
        })
        .await
        .unwrap()
        .unwrap();
    let rows = index
        .find(doc! {
            "tenant_id": source_tenant.tenant_id().as_str(),
            "resource_type": "Observation", "resource_id": "h-30",
            "param_name": "code-value-quantity",
        })
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(!rows.is_empty());
    let mut resource_batch = Vec::new();
    let mut index_batch = Vec::new();
    for number in 0..10_001 {
        let id = format!("broad-{number:05}");
        let mut resource = template.clone();
        resource.remove("_id");
        resource.insert("tenant_id", target_tenant.tenant_id().as_str());
        resource.insert("id", id.as_str());
        resource.insert(
            "last_updated",
            mongodb::bson::DateTime::from_millis(1_704_067_200_000 + number),
        );
        resource
            .get_document_mut("data")
            .unwrap()
            .insert("id", id.as_str());
        resource_batch.push(resource);
        for row in &rows {
            let mut row = row.clone();
            row.remove("_id");
            row.insert("tenant_id", target_tenant.tenant_id().as_str());
            row.insert("resource_id", id.as_str());
            index_batch.push(row);
        }
        if resource_batch.len() == 1_000 || number == 10_000 {
            resources
                .insert_many(std::mem::take(&mut resource_batch))
                .await
                .unwrap();
            index
                .insert_many(std::mem::take(&mut index_batch))
                .await
                .unwrap();
        }
    }
}

/// A real generation-6-only database keeps its existing plans while date-end
/// is missing in off mode or its build fails on a conflicting specification.
/// The recorded generation remains 6; readiness comes from actual indexes.
#[tokio::test]
async fn mongodb_generation_6_plans_survive_an_unavailable_date_end_index() {
    let Some(backend) = create_backend_with_stable_probes("composite_tuple_gen6_ready").await
    else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-gen6-ready");
    let broad = create_tenant("composite-tuple-gen6-broad");
    seed(&backend, &tenant).await;
    reindex(&backend, &tenant, ReindexRequest::default()).await;
    let before = markers(&backend).await;
    assert!(!before.is_empty());
    let db = raw_db(&backend).await;
    seed_broad_upgrade_page(&db, &tenant, &broad).await;
    let index = db.collection::<Document>("search_index");
    index.drop_index("idx_search_date_end").await.unwrap();
    set_recorded_generation(&backend, 6).await;
    assert!(
        !index
            .list_index_names()
            .await
            .unwrap()
            .iter()
            .any(|name| name == "idx_search_date_end")
    );

    for failed_build in [false, true] {
        if failed_build {
            index
                .create_index(
                    mongodb::IndexModel::builder()
                        .keys(doc! { "deliberately_wrong": 1 })
                        .options(
                            mongodb::options::IndexOptions::builder()
                                .name("idx_search_date_end".to_string())
                                .build(),
                        )
                        .build(),
                )
                .await
                .unwrap();
        }
        let mut config = backend.config().clone();
        config.index_build = if failed_build {
            IndexBuildMode::Background
        } else {
            IndexBuildMode::Off
        };
        // Do not use build_backend: that helper forces Inline and waits for
        // the complete build, hiding the upgrade boundary under test.
        let upgraded = MongoBackend::new(config).unwrap();
        upgraded.initialize().await.unwrap();
        // Existing plans work before the build outcome is awaited. The
        // builder may already have inspected by now, so this does not prove
        // boot priming; `existing_readiness_prime_tests` covers that.
        assert!(tuple_path_used(&upgraded, &tenant).await);
        let outcome = upgraded.wait_for_search_index_build().await.unwrap();
        if failed_build {
            assert!(
                matches!(outcome, BuildOutcome::Failed { .. }),
                "{outcome:?}"
            );
        } else {
            assert_eq!(
                outcome,
                BuildOutcome::Skipped {
                    missing: vec!["idx_search_date_end".to_string()]
                }
            );
        }
        assert!(tuple_path_used(&upgraded, &tenant).await);
        assert_eq!(markers(&upgraded).await, before);
        let generation = db
            .collection::<Document>("schema_version")
            .find_one(doc! { "_id": "schema_version" })
            .await
            .unwrap()
            .unwrap()
            .get_document("search_indexes")
            .unwrap()
            .get_i32("generation")
            .unwrap();
        assert_eq!(generation, 6);

        let mut query = code_value_quantity_query("8302-2$gt160")
            .with_sort(SortDirective::parse("-_lastUpdated"))
            .with_count(10);
        query.total = Some(TotalMode::None);
        let (result, operations) = profiled(&db, upgraded.search(&broad, &query)).await;
        let result = result.unwrap();
        let ids: Vec<_> = result
            .resources
            .items
            .iter()
            .map(|resource| resource.id().to_string())
            .collect();
        let expected: Vec<_> = (9_991..10_001)
            .rev()
            .map(|number| format!("broad-{number:05}"))
            .collect();
        assert_eq!(ids, expected);
        assert!(result.resources.page_info.has_next);
        assert!(
            operations.iter().any(|operation| {
                let command = command_of(operation);
                command.get_str("find") == Ok("resources")
                    && command.get_str("hint") == Ok("idx_resources_type_scan")
            }),
            "the broad timestamp page must keep the resource-batch plan"
        );
    }
}

/// I1: after a rollback (an older binary records its own, lower generation and
/// writes rows without `tuple_code`) a running instance stops trusting the
/// markers, and the next boot's builder deletes them, so the rollback's rows
/// are found.
#[tokio::test]
async fn mongodb_a_rollback_invalidates_the_markers() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_rollback").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let backend = Arc::new(backend);
    let first = create_tenant("composite-tuple-rollback-a");
    let second = create_tenant("composite-tuple-rollback-b");
    let (tall, _) = seed(&backend, &first).await;
    seed(&backend, &second).await;
    reindex(&backend, &first, ReindexRequest::default()).await;
    reindex(&backend, &second, ReindexRequest::default()).await;
    assert!(tuple_path_used(&backend, &first).await);

    // The rollback binary (#2394, generation 5) boots, records its own
    // generation and writes h-30 again.
    set_recorded_generation(&backend, 5).await;
    unstamp(&backend, "composite-tuple-rollback-a", Some("h-30")).await;
    unstamp(&backend, "composite-tuple-rollback-b", Some("h-30")).await;

    // This instance: a read not served from its cache refuses the marker.
    assert!(!tuple_path_used(&backend, &second).await);
    assert_eq!(
        found(&backend, &second, "8302-2$gt160").await,
        sorted(tall.clone())
    );

    // The return to this binary: its builder deletes every marker right
    // before it records the current generation again.
    let returned = build_backend(backend.config().clone())
        .await
        .expect("second boot");
    assert_eq!(markers(&returned).await, Vec::<String>::new());
    let generation = raw_db(&returned)
        .await
        .collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .unwrap()
        .get_document("search_indexes")
        .unwrap()
        .get_i32("generation")
        .unwrap();
    assert_eq!(generation, 9);
    assert!(!tuple_path_used(&returned, &first).await);
    assert_eq!(
        found(&returned, &first, "8302-2$gt160").await,
        sorted(tall.clone())
    );
}

/// N5: a completed `$reindex` marks nothing over a quantity row without
/// `tuple_code` whose group has a coded token row (an older instance wrote it
/// while the run went on), per tenant or per type; a type without
/// token+quantity composites is still marked, and so is a tenant whose only
/// unstamped quantity rows belong to groups with no code, which are never
/// stamped.
#[tokio::test]
async fn mongodb_a_quantity_row_without_tuple_code_blocks_the_marker() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_verify").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let late = create_tenant("composite-tuple-verify-late");
    seed(&backend, &late).await;
    // Written during the run by an instance that predates `tuple_code`.
    unstamp(&backend, "composite-tuple-verify-late", Some("h-30")).await;

    backend
        .reindex_run_completed(&late, ReindexCoverage::Tenant)
        .await;
    assert_eq!(markers(&backend).await, Vec::<String>::new());
    let types = ["Observation".to_string(), "Patient".to_string()];
    backend
        .reindex_run_completed(&late, ReindexCoverage::Types(&types))
        .await;
    assert_eq!(
        markers(&backend).await,
        vec!["composite-tuple-verify-late|Patient|composite_tuple_code_v2".to_string()]
    );
    assert!(!tuple_path_used(&backend, &late).await);

    // A group whose token has no code: its quantity row is never stamped.
    let codeless = create_tenant("composite-tuple-verify-codeless");
    seed(&backend, &codeless).await;
    backend
        .seed_create(
            &codeless,
            "Observation",
            json!({
                "resourceType": "Observation", "id": "no-code", "status": "final",
                "code": {"coding": [{"system": LOINC, "display": "Body height"}]},
                "valueQuantity": {"value": 170.0, "unit": "cm", "system": UCUM},
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let unstamped = raw_db(&backend)
        .await
        .collection::<Document>("search_index")
        .count_documents(doc! {
            "tenant_id": "composite-tuple-verify-codeless",
            "param_name": "code-value-quantity",
            "value_quantity_value": { "$exists": true },
            "tuple_code": { "$exists": false },
        })
        .await
        .unwrap();
    backend
        .reindex_run_completed(&codeless, ReindexCoverage::Tenant)
        .await;
    assert!(
        markers(&backend)
            .await
            .contains(&"composite-tuple-verify-codeless|composite_tuple_code_v2".to_string()),
        "codeless group ({unstamped} unstamped quantity rows) blocked the marker"
    );
    assert!(tuple_path_used(&backend, &codeless).await);
}

/// Creates, updates and deletes of this binary while a `$reindex` runs write
/// stamped rows, so they neither block the marker nor go missing behind it.
/// The writes start right after the job does; the job pages 5 resources at a
/// time, but nothing forces an overlap, so this checks the end state.
#[tokio::test]
async fn mongodb_writes_during_a_reindex_are_stamped_and_keep_the_marker() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_concurrent").await
    else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-concurrent");
    let (tall, _) = seed(&backend, &tenant).await;
    unstamp(&backend, "composite-tuple-concurrent", None).await;

    let op = ReindexOperation::new(backend.clone(), backend.tenant_registries().clone());
    let job = op
        .start(
            tenant.clone(),
            ReindexRequest::for_types(["Observation"]).with_batch_size(5),
            None,
        )
        .await
        .unwrap();
    let mut expected: Vec<String> = tall.into_iter().filter(|id| id != "h-35").collect();
    for n in 0..10 {
        let id = format!("n-{n:02}");
        backend
            .create(
                &tenant,
                "Observation",
                observation(&id, "8302-2", 200.0 + n as f64),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        expected.push(id);
    }
    let current = backend
        .read(&tenant, "Observation", "h-05")
        .await
        .unwrap()
        .unwrap();
    backend
        .update(&tenant, &current, observation("h-05", "8302-2", 300.0))
        .await
        .unwrap();
    expected.push("h-05".to_string());
    backend
        .delete(&tenant, "Observation", "h-35")
        .await
        .unwrap();
    let progress = wait_for_terminal(&op, &job).await;
    assert_eq!(progress.status, ReindexStatus::Completed, "{progress:?}");

    assert_eq!(
        markers(&backend).await,
        vec!["composite-tuple-concurrent|Observation|composite_tuple_code_v2".to_string()]
    );
    let unstamped = raw_db(&backend)
        .await
        .collection::<Document>("search_index")
        .count_documents(doc! {
            "tenant_id": "composite-tuple-concurrent",
            "param_name": "code-value-quantity",
            "value_quantity_value": { "$exists": true },
            "tuple_code": { "$exists": false },
        })
        .await
        .unwrap();
    assert_eq!(unstamped, 0);
    assert!(tuple_path_used(&backend, &tenant).await);
    assert_eq!(
        found(&backend, &tenant, "8302-2$gt160").await,
        sorted(expected)
    );
}

/// A tenant purge that ran (on any instance) after a `$reindex` rebuilt the
/// tenant but before its hook wrote the markers leaves no marker: the hook
/// finds no resource of the tenant after writing and removes what it wrote.
/// Without that, a tenant id reused later would start out marked. The race
/// with a purge in the middle of the run is `tenant_purge_races::
/// a_tenant_purge_racing_a_reindex_job_leaves_no_rows_and_the_job_completes`.
#[tokio::test]
async fn mongodb_a_marker_written_after_a_tenant_purge_is_removed() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_purged").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let purged = create_tenant("composite-tuple-purged");
    let kept = create_tenant("composite-tuple-purge-kept");
    seed(&backend, &purged).await;
    seed(&backend, &kept).await;
    backend
        .purge_tenant_data("composite-tuple-purged")
        .await
        .unwrap();

    backend
        .reindex_run_completed(&purged, ReindexCoverage::Tenant)
        .await;
    let types = ["Observation".to_string(), "Patient".to_string()];
    backend
        .reindex_run_completed(&purged, ReindexCoverage::Types(&types))
        .await;
    // The same hook keeps the markers of a tenant that still has resources.
    backend
        .reindex_run_completed(&kept, ReindexCoverage::Tenant)
        .await;
    assert_eq!(
        markers(&backend).await,
        vec!["composite-tuple-purge-kept|composite_tuple_code_v2".to_string()]
    );
}

/// The planner's tuple read, profiled: it scans `idx_search_composite_tuple_qty_v2`
/// for a bare code and for `system|code` (`$in` over the partial index), as a
/// covered read (#3438: the `composite_group` guard proves the partial filter
/// without a fetch).
#[tokio::test]
async fn mongodb_the_tuple_path_scans_the_tuple_index() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_explain").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-explain");
    let (tall, _) = seed(&backend, &tenant).await;
    reindex(&backend, &tenant, ReindexRequest::default()).await;
    let db = raw_db(&backend).await;
    for value in ["8302-2$gt160", "http://loinc.org|8302-2$gt160"] {
        let (ids, operations) = profiled(&db, found(&backend, &tenant, value)).await;
        assert_eq!(ids, sorted(tall.clone()), "{value}");
        let tuple_reads: Vec<&Document> = operations
            .iter()
            .filter(|operation| mentions_tuple_code(&Bson::Document(command_of(operation).clone())))
            .collect();
        assert!(
            !tuple_reads.is_empty(),
            "{value}: no read filtered on tuple_code"
        );
        for read in tuple_reads {
            let plan = read.get_str("planSummary").unwrap_or_default();
            assert!(
                plan.contains("tuple_code"),
                "{value}: the tuple read used {plan}: {read}"
            );
            let docs = read
                .get_i64("docsExamined")
                .or_else(|_| read.get_i32("docsExamined").map(i64::from))
                .unwrap_or(-1);
            let keys = read
                .get_i64("keysExamined")
                .or_else(|_| read.get_i32("keysExamined").map(i64::from))
                .unwrap_or(-1);
            eprintln!("{value}: plan {plan}, keysExamined {keys}, docsExamined {docs}");
            assert_eq!(
                winning_indexes(&db, command_of(read)).await,
                vec![COMPOSITE_TUPLE_INDEX.to_string()],
                "{value}: {read}"
            );
            if command_of(read).get_str("aggregate").is_ok() {
                assert_eq!(docs, 0, "{value}: the covered tuple read fetched: {read}");
            }
        }
    }
}

/// The `find`/`aggregate` of a profiled `command`, without the fields the
/// server adds or an explain refuses.
fn replayable(command: &Document) -> Document {
    let mut replay = Document::new();
    for (key, value) in command {
        if matches!(
            key.as_str(),
            "find"
                | "filter"
                | "sort"
                | "projection"
                | "limit"
                | "skip"
                | "aggregate"
                | "pipeline"
                | "collation"
                | "let"
                | "hint"
        ) {
            replay.insert(key.clone(), value.clone());
        }
    }
    if replay.contains_key("aggregate") {
        replay.insert("cursor", doc! {});
    }
    replay
}

/// The index names of the winning plan of `command` (a profiled `find` or
/// `aggregate`), from a `queryPlanner` explain. The profiler's `planSummary`
/// names a key pattern, which generation 6's and generation 9's tuple indexes
/// share (#3438).
async fn winning_indexes(db: &mongodb::Database, command: &Document) -> Vec<String> {
    fn index_names(value: &Bson, names: &mut Vec<String>) {
        match value {
            Bson::Document(document) => {
                if let Ok(name) = document.get_str("indexName")
                    && !names.iter().any(|known| known == name)
                {
                    names.push(name.to_string());
                }
                document.values().for_each(|v| index_names(v, names));
            }
            Bson::Array(values) => values.iter().for_each(|v| index_names(v, names)),
            _ => {}
        }
    }
    let explained = db
        .run_command(doc! { "explain": replayable(command), "verbosity": "queryPlanner" })
        .await
        .unwrap();
    let root = Bson::Document(explained.clone());
    let plan = first_document(&root, "winningPlan")
        .unwrap_or_else(|| panic!("no winningPlan: {explained}"));
    let mut names = Vec::new();
    index_names(&Bson::Document(plan.clone()), &mut names);
    names
}

/// #3438: every prefix the tuple path takes (`ne` keeps pair validation)
/// implies the partial filter of `idx_search_composite_tuple_qty_v2` once the
/// planner adds the `composite_group` guard, and every tuple read hints that
/// index, so its read uses it, with and without a unit, and answers like pair
/// validation. Unhinted, the planner sometimes chose `idx_search_composite`,
/// which walks every row of the type (CI run 47335388397).
#[tokio::test]
async fn mongodb_every_tuple_prefix_reads_the_generation_9_index() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_prefixes").await else {
        eprintln!("{SKIP}");
        return;
    };
    let Some(pairs) = create_backend_with_full_registry("composite_tuple_prefixes_pairs").await
    else {
        eprintln!("{SKIP}");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-prefixes");
    seed(&backend, &tenant).await;
    seed(&pairs, &tenant).await;
    reindex(&backend, &tenant, ReindexRequest::default()).await;
    assert!(tuple_path_used(&backend, &tenant).await);
    let db = raw_db(&backend).await;
    for prefix in ["", "eq", "lt", "le", "gt", "ge", "sa", "eb", "ap"] {
        for unit in ["", "|http://unitsofmeasure.org|cm"] {
            let value = format!("8302-2${prefix}160{unit}");
            let (ids, operations) = profiled(&db, found(&backend, &tenant, &value)).await;
            assert_eq!(ids, found(&pairs, &tenant, &value).await, "{value}");
            let tuple_reads: Vec<&Document> = operations
                .iter()
                .filter(|operation| {
                    mentions_tuple_code(&Bson::Document(command_of(operation).clone()))
                })
                .collect();
            assert!(!tuple_reads.is_empty(), "{value}: no tuple read");
            for read in tuple_reads {
                assert!(
                    mentions_composite_group_guard(&Bson::Document(command_of(read).clone())),
                    "{value}: no composite_group guard: {read}"
                );
                assert_eq!(
                    command_of(read).get_str("hint"),
                    Ok(COMPOSITE_TUPLE_INDEX),
                    "{value}: the tuple read is not hinted: {read}"
                );
                assert_eq!(
                    winning_indexes(&db, command_of(read)).await,
                    vec![COMPOSITE_TUPLE_INDEX.to_string()],
                    "{value}: {read}"
                );
            }
        }
    }
}

/// `composite_group: {$exists: true}` anywhere in `value`.
fn mentions_composite_group_guard(value: &Bson) -> bool {
    match value {
        Bson::Document(document) => document.iter().any(|(key, value)| {
            (key == "composite_group"
                && value
                    .as_document()
                    .is_some_and(|guard| guard.get_bool("$exists") == Ok(true)))
                || mentions_composite_group_guard(value)
        }),
        Bson::Array(values) => values.iter().any(mentions_composite_group_guard),
        _ => false,
    }
}

fn mentions_tuple_code(value: &Bson) -> bool {
    match value {
        Bson::Document(document) => document
            .iter()
            .any(|(key, value)| key == "tuple_code" || mentions_tuple_code(value)),
        Bson::Array(values) => values.iter().any(mentions_tuple_code),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Oracle: the tuple path against pair validation on the same corpus.
// ---------------------------------------------------------------------------

/// 24 Observations over three patients: heights with a second, local coding
/// (and, on `o00`, a coding without system and one whose code holds `|`),
/// weights in kg and lb, and blood-pressure panels whose two components carry
/// values far apart, so a cross-group match would show. Two are deleted.
async fn seed_corpus(backend: &MongoBackend, tenant: &TenantContext) {
    for i in 0..24_u32 {
        let id = format!("o{i:02}");
        let mut resource = json!({
            "resourceType": "Observation", "id": id,
            "status": if i % 4 == 3 { "amended" } else { "final" },
            "subject": {"reference": format!("Patient/p{}", i % 3)},
            "effectiveDateTime": format!("2020-01-{:02}", i + 1),
        });
        match i % 3 {
            0 => {
                let mut codings = vec![
                    json!({"system": LOINC, "code": "8302-2"}),
                    json!({"system": LOCAL, "code": "L-height"}),
                ];
                if i == 0 {
                    codings.push(json!({"code": "nosys"}));
                    codings.push(json!({"code": "a|b"}));
                }
                resource["code"] = json!({ "coding": codings });
                resource["valueQuantity"] = json!({
                    "value": 150 + i * 2, "unit": "cm", "system": UCUM, "code": "cm",
                });
            }
            1 => {
                resource["code"] = json!({"coding": [{"system": LOINC, "code": "29463-7"}]});
                resource["valueQuantity"] = if i % 2 == 1 {
                    json!({"value": 50 + i, "unit": "lb", "system": UCUM, "code": "[lb_av]"})
                } else {
                    json!({"value": 50 + i, "unit": "kg", "system": UCUM, "code": "kg"})
                };
            }
            _ => {
                resource["code"] = json!({"coding": [{"system": LOINC, "code": "85354-9"}]});
                resource["component"] = json!([
                    {
                        "code": {"coding": [{"system": LOINC, "code": "8480-6"}]},
                        "valueQuantity": {"value": 100 + i, "unit": "mmHg", "system": UCUM, "code": "mm[Hg]"},
                    },
                    {
                        "code": {"coding": [{"system": LOINC, "code": "8462-4"}]},
                        "valueQuantity": {"value": 60 + i, "unit": "mmHg", "system": UCUM, "code": "mm[Hg]"},
                    },
                ]);
            }
        }
        backend
            .seed_create(tenant, "Observation", resource, FhirVersion::default())
            .await
            .unwrap();
    }
    for deleted in ["o06", "o17"] {
        backend
            .delete(tenant, "Observation", deleted)
            .await
            .unwrap();
    }
}

fn composite(name: &str, token: &str, quantity: &str, value: &str) -> SearchParameter {
    SearchParameter {
        name: name.to_string(),
        param_type: SearchParamType::Composite,
        modifier: None,
        values: vec![SearchValue::eq(value)],
        chain: vec![],
        components: vec![
            CompositeSearchComponent {
                param_type: SearchParamType::Token,
                param_name: token.to_string(),
            },
            CompositeSearchComponent {
                param_type: SearchParamType::Quantity,
                param_name: quantity.to_string(),
            },
        ],
    }
}

fn cvq(value: &str) -> SearchParameter {
    composite("code-value-quantity", "code", "value-quantity", value)
}

fn component(value: &str) -> SearchParameter {
    composite(
        "component-code-value-quantity",
        "component-code",
        "component-value-quantity",
        value,
    )
}

fn combo(value: &str) -> SearchParameter {
    composite(
        "combo-code-value-quantity",
        "combo-code",
        "combo-value-quantity",
        value,
    )
}

fn plain(name: &str, param_type: SearchParamType, value: &str) -> SearchParameter {
    SearchParameter {
        name: name.to_string(),
        param_type,
        modifier: None,
        values: vec![SearchValue::parse_for_type(value, param_type)],
        chain: vec![],
        components: vec![],
    }
}

/// Every page (3 per page) of `query`, its accurate total, and its count.
async fn answer(
    backend: &MongoBackend,
    tenant: &TenantContext,
    query: &SearchQuery,
) -> (Vec<Vec<String>>, Option<u64>, u64) {
    let mut pages = Vec::new();
    let mut first = query.clone().with_count(3);
    first.total = Some(TotalMode::Accurate);
    let mut next = first;
    let mut total = None;
    loop {
        let result = backend.search(tenant, &next).await.unwrap();
        if pages.is_empty() {
            total = result.total;
        }
        pages.push(
            result
                .resources
                .items
                .iter()
                .map(|r| r.id().to_owned())
                .collect::<Vec<_>>(),
        );
        match result.resources.page_info.next_cursor {
            Some(cursor) if pages.len() < 20 => {
                next = query.clone().with_count(3).with_cursor(cursor);
            }
            _ => break,
        }
    }
    let count = backend.search_count(tenant, query).await.unwrap();
    (pages, total, count)
}

/// The query shapes of the oracle: the three token+quantity composites with
/// every quantity prefix, units, several codings, codes without system or
/// holding `|`, combined with other parameters and sorted.
fn oracle_queries() -> Vec<(String, SearchQuery)> {
    let ucum_cm = format!("8302-2$gt100|{UCUM}|cm");
    let ucum_kg = format!("29463-7$gt55|{UCUM}|kg");
    let ucum_lb = format!("29463-7$gt0|{UCUM}|[lb_av]");
    let mut queries: Vec<(String, SearchQuery)> = [
        "8302-2$gt160",
        "http://loinc.org|8302-2$ge150",
        "http://local|L-height$lt170",
        "8302-2$ap170",
        "8302-2$eq170",
        "8302-2$170",
        "8302-2$le166",
        "8302-2$sa160",
        "8302-2$eb180",
        "8302-2$gt100||cm",
        ucum_cm.as_str(),
        ucum_kg.as_str(),
        ucum_lb.as_str(),
        "nosys$gt0",
        "http://x|nosys$gt0",
        "a|b$gt0",
        "8480-6$gt0",
        "nope$gt0",
    ]
    .into_iter()
    .map(|value| {
        (
            format!("code-value-quantity={value}"),
            SearchQuery::new("Observation").with_parameter(cvq(value)),
        )
    })
    .collect();
    for value in [
        "8462-4$gt80",
        "8480-6$gt110",
        "http://loinc.org|8462-4$lt70",
        "8462-4$gt100",
    ] {
        queries.push((
            format!("component-code-value-quantity={value}"),
            SearchQuery::new("Observation").with_parameter(component(value)),
        ));
    }
    for value in [
        "8480-6$gt110",
        "85354-9$gt0",
        "8302-2$gt160",
        "29463-7$lt60",
    ] {
        queries.push((
            format!("combo-code-value-quantity={value}"),
            SearchQuery::new("Observation").with_parameter(combo(value)),
        ));
    }
    queries.extend([
        (
            "code-value-quantity + status".to_string(),
            SearchQuery::new("Observation")
                .with_parameter(cvq("8302-2$gt150"))
                .with_parameter(plain("status", SearchParamType::Token, "final")),
        ),
        (
            "code-value-quantity + subject".to_string(),
            SearchQuery::new("Observation")
                .with_parameter(cvq("8302-2$gt150"))
                .with_parameter(plain("subject", SearchParamType::Reference, "Patient/p0")),
        ),
        (
            "code-value-quantity + date".to_string(),
            SearchQuery::new("Observation")
                .with_parameter(cvq("http://loinc.org|8302-2$gt100"))
                .with_parameter(plain("date", SearchParamType::Date, "ge2020-01-10")),
        ),
        (
            "component + subject".to_string(),
            SearchQuery::new("Observation")
                .with_parameter(component("8480-6$gt105"))
                .with_parameter(plain("subject", SearchParamType::Reference, "Patient/p2")),
        ),
        (
            "code-value-quantity + combo".to_string(),
            SearchQuery::new("Observation")
                .with_parameter(cvq("8302-2$gt150"))
                .with_parameter(combo("8302-2$lt190")),
        ),
        (
            "code-value-quantity _sort=-_id".to_string(),
            SearchQuery::new("Observation")
                .with_parameter(cvq("8302-2$gt0"))
                .with_sort(SortDirective::parse("-_id")),
        ),
        (
            "combo _sort=_id".to_string(),
            SearchQuery::new("Observation")
                .with_parameter(combo("8480-6$gt0"))
                .with_sort(SortDirective::parse("_id")),
        ),
    ]);
    queries
}

/// The tuple path (a tenant marked by a real `$reindex`) and pair validation
/// (an identical tenant without a marker) give the same pages, totals and
/// counts for every shape the planner sends to `tuple_code`: the three
/// token+quantity composites, several codings and components per resource,
/// every quantity prefix, units, codes without system or holding `|`, deleted
/// resources, `_sort`, and a composite combined with other parameters.
#[tokio::test]
async fn mongodb_tuple_path_answers_like_pair_validation() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_oracle").await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let backend = Arc::new(backend);
    let fast = create_tenant("composite-tuple-fast");
    let slow = create_tenant("composite-tuple-slow");
    seed_corpus(&backend, &fast).await;
    seed_corpus(&backend, &slow).await;
    reindex(&backend, &fast, ReindexRequest::default()).await;
    assert!(tuple_path_used(&backend, &fast).await);
    assert!(!tuple_path_used(&backend, &slow).await);

    let queries = oracle_queries();

    let mut non_empty = 0;
    for (label, query) in &queries {
        let tuple = answer(&backend, &fast, query).await;
        let pairs = answer(&backend, &slow, query).await;
        assert_eq!(tuple, pairs, "{label}");
        if tuple.2 > 0 {
            non_empty += 1;
        }
    }
    // Not vacuous: most shapes match something, and the cross-group and
    // wrong-system shapes match nothing.
    assert!(non_empty >= 20, "{non_empty} of {} matched", queries.len());
    for empty in [
        "code-value-quantity=http://x|nosys$gt0",
        "code-value-quantity=a|b$gt0",
        "code-value-quantity=8480-6$gt0",
        "component-code-value-quantity=8462-4$gt100",
    ] {
        let query = &queries.iter().find(|(label, _)| label == empty).unwrap().1;
        assert_eq!(answer(&backend, &fast, query).await.2, 0, "{empty}");
    }
}

/// What a database written by an earlier build looks like when this binary
/// (search_index generation 6) first boots on it.
#[derive(Clone, Copy, Debug)]
enum EarlierBuild {
    /// #2394 at generation 5: references normalized, no `tuple_code`, and a
    /// stray tuple marker (as an experimental generation-5 build of cq-p3
    /// left it) that must not be trusted.
    ReferencesNormalized,
    /// Generation 4 with the #2394 backfill not finished: reference rows in
    /// the pre-#2394 shape, no completion record, neither new index.
    Generation4MidBackfill,
}

const PATIENT_ABSOLUTE: &str = "http://example.org/fhir/Patient/p1/_history/2";
const PATIENT_VERSIONED: &str = "Patient/p1/_history/3";

fn referencing(id: &str, reference: &str, value: f64) -> serde_json::Value {
    let mut resource = observation(id, "8302-2", value);
    resource["subject"] = json!({ "reference": reference });
    resource
}

async fn recorded_search_indexes(db: &mongodb::Database) -> Document {
    db.collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .unwrap()
        .get_document("search_indexes")
        .unwrap()
        .clone()
}

async fn subject_reference(db: &mongodb::Database, tenant: &str, id: &str) -> Document {
    db.collection::<Document>("search_index")
        .find_one(doc! { "tenant_id": tenant, "resource_id": id, "param_name": "subject" })
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no subject row for {id}"))
}

async fn assert_references_normalized(db: &mongodb::Database, tenant: &str) {
    let absolute = subject_reference(db, tenant, "r-abs").await;
    assert_eq!(
        absolute.get_str("value_reference"),
        Ok("http://example.org/fhir/Patient/p1")
    );
    assert_eq!(absolute.get_str("value_reference_target"), Ok("Patient/p1"));
    let versioned = subject_reference(db, tenant, "r-ver").await;
    assert_eq!(versioned.get_str("value_reference"), Ok("Patient/p1"));
    assert!(!versioned.contains_key("value_reference_target"));
}

async fn unstamped_quantity_rows(db: &mongodb::Database, tenant: &str) -> u64 {
    db.collection::<Document>("search_index")
        .count_documents(doc! {
            "tenant_id": tenant,
            "param_name": "code-value-quantity",
            "value_quantity_value": { "$exists": true },
            "tuple_code": { "$exists": false },
        })
        .await
        .unwrap()
}

/// `subject=p1` and `Patient?_revinclude=Observation:subject` both reach the
/// absolute and the versioned reference.
async fn assert_references_found(backend: &MongoBackend, tenant: &TenantContext) {
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "subject".to_string(),
        param_type: SearchParamType::Reference,
        values: vec![SearchValue::eq("p1")],
        ..Default::default()
    });
    let mut ids: Vec<String> = backend
        .search(tenant, &query)
        .await
        .unwrap()
        .resources
        .items
        .iter()
        .map(|r| r.id().to_owned())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["r-abs".to_string(), "r-ver".to_string()]);

    let reverse = IncludeDirective {
        include_type: IncludeType::Revinclude,
        source_type: "Observation".to_string(),
        search_param: "subject".to_string(),
        target_type: None,
        iterate: false,
    };
    let query = SearchQuery::new("Patient").with_include(reverse);
    let result = backend.search(tenant, &query).await.unwrap();
    let mut included: Vec<String> = result
        .included
        .iter()
        .filter(|r| r.resource_type() == "Observation")
        .map(|r| r.id().to_owned())
        .collect();
    included.sort();
    assert_eq!(included, vec!["r-abs".to_string(), "r-ver".to_string()]);
}

/// Generation 6 on top of #2394's generation 5: a database an earlier build
/// left behind boots into generation 6 with no trusted marker, and a full
/// `$reindex` then marks the tenant, stamps every quantity row and keeps the
/// references normalized (the backfill and the reindex do not undo each
/// other); composite, reference and `_revinclude` searches stay correct.
async fn upgrade_from(earlier: EarlierBuild) {
    let label = format!("composite_tuple_upgrade_{earlier:?}").to_lowercase();
    let Some(backend) = create_backend_with_full_registry(&label).await else {
        eprintln!("Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant_id = "composite-tuple-upgrade";
    let tenant = create_tenant(tenant_id);
    let (mut tall, _) = seed(&backend, &tenant).await;
    backend
        .seed_create(
            &tenant,
            "Patient",
            json!({ "resourceType": "Patient", "id": "p1" }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    for (id, reference, value) in [
        ("r-abs", PATIENT_ABSOLUTE, 170.0),
        ("r-ver", PATIENT_VERSIONED, 100.0),
    ] {
        backend
            .seed_create(
                &tenant,
                "Observation",
                referencing(id, reference, value),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    tall.push("r-abs".to_string());
    let tall = sorted(tall);
    let config = backend.config().clone();
    let db = raw_db(&backend).await;
    drop(backend);

    // Put the database in the earlier build's state.
    unstamp_all(&db, tenant_id).await;
    let rows = db.collection::<Document>("search_index");
    rows.drop_index(COMPOSITE_TUPLE_INDEX).await.unwrap();
    let schema = db.collection::<Document>("schema_version");
    match earlier {
        EarlierBuild::ReferencesNormalized => {
            schema
                .update_one(
                    doc! { "_id": "schema_version" },
                    doc! { "$set": {
                        "search_indexes.generation": 5,
                        "search_indexes.references_normalized": true,
                    } },
                )
                .await
                .unwrap();
            db.collection::<Document>(LAYOUT)
                .insert_one(doc! {
                    "_id": format!("{tenant_id}|composite_tuple_code_v2"),
                    "tenant_id": tenant_id,
                    "resource_type": Bson::Null,
                    "layout": "composite_tuple_code_v2",
                })
                .await
                .unwrap();
            assert_references_normalized(&db, tenant_id).await;
        }
        EarlierBuild::Generation4MidBackfill => {
            rows.drop_index("idx_search_reference_target_v2")
                .await
                .unwrap();
            for (id, old) in [("r-abs", PATIENT_ABSOLUTE), ("r-ver", PATIENT_VERSIONED)] {
                rows.update_one(
                    doc! { "tenant_id": tenant_id, "resource_id": id, "param_name": "subject" },
                    doc! {
                        "$set": { "value_reference": old },
                        "$unset": { "value_reference_target": "" },
                    },
                )
                .await
                .unwrap();
            }
            schema
                .update_one(
                    doc! { "_id": "schema_version" },
                    doc! {
                        "$set": { "search_indexes.generation": 4 },
                        "$unset": { "search_indexes.references_normalized": "" },
                    },
                )
                .await
                .unwrap();
        }
    }

    // This binary boots on it.
    let booted = Arc::new(build_backend(config).await.expect("upgrade boot"));
    booted.wait_for_search_index_build().await;
    let record = recorded_search_indexes(&db).await;
    assert_eq!(record.get_i32("generation"), Ok(9), "{earlier:?}: {record}");
    assert_eq!(
        record.get_bool("references_normalized"),
        Ok(true),
        "{earlier:?}"
    );
    assert_eq!(markers(&booted).await, Vec::<String>::new(), "{earlier:?}");
    assert!(
        search_index_names(&db)
            .await
            .contains(&COMPOSITE_TUPLE_INDEX.to_string())
    );
    assert_references_normalized(&db, tenant_id).await;
    assert!(unstamped_quantity_rows(&db, tenant_id).await > 0);
    assert!(!tuple_path_used(&booted, &tenant).await, "{earlier:?}");
    assert_eq!(found(&booted, &tenant, "8302-2$gt160").await, tall);
    assert_references_found(&booted, &tenant).await;

    // The activating `$reindex`.
    reindex(&booted, &tenant, ReindexRequest::default()).await;
    assert_eq!(
        markers(&booted).await,
        vec![format!("{tenant_id}|composite_tuple_code_v2")],
        "{earlier:?}"
    );
    assert_eq!(unstamped_quantity_rows(&db, tenant_id).await, 0);
    assert_references_normalized(&db, tenant_id).await;
    assert_eq!(
        recorded_search_indexes(&db)
            .await
            .get_bool("references_normalized"),
        Ok(true)
    );
    assert!(tuple_path_used(&booted, &tenant).await, "{earlier:?}");
    assert_eq!(found(&booted, &tenant, "8302-2$gt160").await, tall);
    assert_references_found(&booted, &tenant).await;
    db.drop().await.unwrap();
}

async fn unstamp_all(db: &mongodb::Database, tenant: &str) {
    db.collection::<Document>("search_index")
        .update_many(
            doc! { "tenant_id": tenant },
            doc! { "$unset": { "tuple_code": "" } },
        )
        .await
        .unwrap();
}

/// The generation-9 tuple index (#3438).
const COMPOSITE_TUPLE_INDEX: &str = "idx_search_composite_tuple_qty_v2";
/// Generation 6's tuple index, superseded by [`COMPOSITE_TUPLE_INDEX`].
const OLD_TUPLE_INDEX: &str = "idx_search_composite_tuple_qty";

#[tokio::test]
async fn mongodb_generation_6_over_a_generation_5_database_with_normalized_references() {
    upgrade_from(EarlierBuild::ReferencesNormalized).await;
}

#[tokio::test]
async fn mongodb_generation_6_over_a_generation_4_database_mid_reference_backfill() {
    upgrade_from(EarlierBuild::Generation4MidBackfill).await;
}

// ---------------------------------------------------------------------------
// #3438: the background coverage check turns the tuple path on without a
// `$reindex`, under the guarantee the `$reindex` marker gives.
// ---------------------------------------------------------------------------

const SKIP: &str = "Skipping composite_tuple (requires Docker or HFS_TEST_MONGODB_URL)";

/// Another instance of `backend`'s database: a new boot, with its own caches
/// and its own record of background checks.
async fn reboot(backend: &MongoBackend) -> MongoBackend {
    let rebooted = build_backend_with_config_auto_check(backend.config().clone())
        .await
        .expect("second boot");
    rebooted.wait_for_search_index_build().await;
    rebooted
}

/// A1: a database loaded with plain writes and never reindexed. The first
/// composite search keeps pair validation and checks the tenant in the
/// background; once the check finds every quantity row stamped, it records
/// the tenant marker and later searches scan `idx_search_composite_tuple_qty_v2`,
/// with the same pages, totals and counts as pair validation on an identical
/// database that never turns the path on.
#[tokio::test]
async fn mongodb_a_database_loaded_without_reindex_turns_the_tuple_path_on() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto").await else {
        eprintln!("{SKIP}");
        return;
    };
    let Some(pairs) = create_backend_with_full_registry("composite_tuple_auto_pairs").await else {
        eprintln!("{SKIP}");
        return;
    };
    let tenant = create_tenant("composite-tuple-auto");
    seed_corpus(&backend, &tenant).await;
    seed_corpus(&pairs, &tenant).await;
    assert_eq!(markers(&backend).await, Vec::<String>::new());

    let db = raw_db(&backend).await;
    let (first, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    assert!(
        !coverage_check_reads(&operations, "composite-tuple-auto").is_empty(),
        "the first composite search started no coverage check"
    );
    assert_eq!(first, found(&pairs, &tenant, "8302-2$gt160").await);
    assert_eq!(
        markers(&backend).await,
        vec!["composite-tuple-auto|composite_tuple_code_v2".to_string()]
    );
    assert_eq!(negatives(&backend).await, Vec::<String>::new());

    // The plan: the tuple reads scan the tuple index (the only index keyed
    // on `tuple_code`), for a bare code and for `system|code`.
    for value in ["8302-2$gt160", "http://loinc.org|8302-2$gt160"] {
        let (ids, operations) = profiled(&db, found(&backend, &tenant, value)).await;
        assert_eq!(ids, found(&pairs, &tenant, value).await, "{value}");
        let tuple_reads: Vec<&Document> = operations
            .iter()
            .filter(|operation| mentions_tuple_code(&Bson::Document(command_of(operation).clone())))
            .collect();
        assert!(
            !tuple_reads.is_empty(),
            "{value}: no read filtered on tuple_code"
        );
        for read in tuple_reads {
            let plan = read.get_str("planSummary").unwrap_or_default();
            assert!(
                plan.contains("tuple_code"),
                "{value}: the tuple read used {plan}, not {COMPOSITE_TUPLE_INDEX}: {read}"
            );
        }
    }
    assert!(tuple_path_used(&backend, &tenant).await);
    // The reference database stays on pair validation: the switch is off.
    assert!(!tuple_path_used(&pairs, &tenant).await);
    assert_eq!(markers(&pairs).await, Vec::<String>::new());

    let queries = oracle_queries();
    let mut non_empty = 0;
    for (label, query) in &queries {
        let tuple = answer(&backend, &tenant, query).await;
        let pair = answer(&pairs, &tenant, query).await;
        assert_eq!(tuple, pair, "{label}");
        if tuple.2 > 0 {
            non_empty += 1;
        }
    }
    assert!(non_empty >= 20, "{non_empty} of {} matched", queries.len());
}

/// A2: a tenant holding a quantity row without `tuple_code` gets no marker
/// from the background check, but a negative result naming the type, and its
/// searches still find that row; a clean tenant of the same database is
/// marked.
#[tokio::test]
async fn mongodb_the_background_check_does_not_mark_a_tenant_with_unstamped_rows() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_unstamped").await
    else {
        eprintln!("{SKIP}");
        return;
    };
    let clean = create_tenant("composite-tuple-auto-clean");
    let late = create_tenant("composite-tuple-auto-late");
    let (tall, _) = seed(&backend, &clean).await;
    seed(&backend, &late).await;
    unstamp(&backend, "composite-tuple-auto-late", Some("h-30")).await;

    assert_eq!(
        search_and_settle(&backend, &clean).await,
        sorted(tall.clone())
    );
    assert_eq!(
        search_and_settle(&backend, &late).await,
        sorted(tall.clone())
    );
    assert_eq!(
        markers(&backend).await,
        vec!["composite-tuple-auto-clean|composite_tuple_code_v2".to_string()]
    );
    assert_eq!(
        negatives(&backend).await,
        vec!["composite-tuple-auto-late|composite_tuple_unstamped_v2".to_string()]
    );
    let negative = raw_db(&backend)
        .await
        .collection::<Document>(LAYOUT)
        .find_one(doc! { "_id": "composite-tuple-auto-late|composite_tuple_unstamped_v2" })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        negative.get_str("tenant_id"),
        Ok("composite-tuple-auto-late")
    );
    assert_eq!(
        negative.get_array("resource_types").unwrap(),
        &vec![Bson::from("Observation")]
    );
    assert!(tuple_path_used(&backend, &clean).await);
    assert!(!tuple_path_used(&backend, &late).await);
    assert_eq!(
        found(&backend, &late, "8302-2$gt160").await,
        sorted(tall.clone())
    );
}

/// A3: the negative result is persisted: later searches, on this instance
/// and on a new one, read it and do not scan the tenant again. A `$reindex`
/// stamps the rows, marks the tenant and deletes the negative result.
#[tokio::test]
async fn mongodb_the_negative_result_is_kept_until_a_reindex() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_negative").await
    else {
        eprintln!("{SKIP}");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-auto-negative");
    let (tall, _) = seed(&backend, &tenant).await;
    unstamp(&backend, "composite-tuple-auto-negative", Some("h-30")).await;
    let db = raw_db(&backend).await;

    let (ids, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    assert_eq!(ids, sorted(tall.clone()));
    assert!(!coverage_check_reads(&operations, "composite-tuple-auto-negative").is_empty());
    assert_eq!(
        negatives(&backend).await,
        vec!["composite-tuple-auto-negative|composite_tuple_unstamped_v2".to_string()]
    );

    let (ids, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    assert_eq!(ids, sorted(tall.clone()));
    let again = coverage_check_reads(&operations, "composite-tuple-auto-negative");
    assert!(again.is_empty(), "scanned the tenant again: {again:?}");

    let other = reboot(&backend).await;
    let (ids, operations) = profiled(&db, search_and_settle(&other, &tenant)).await;
    assert_eq!(ids, sorted(tall.clone()));
    let again = coverage_check_reads(&operations, "composite-tuple-auto-negative");
    assert!(again.is_empty(), "a new instance scanned again: {again:?}");

    reindex(&backend, &tenant, ReindexRequest::default()).await;
    assert_eq!(negatives(&backend).await, Vec::<String>::new());
    assert_eq!(
        markers(&backend).await,
        vec!["composite-tuple-auto-negative|composite_tuple_code_v2".to_string()]
    );
    assert!(tuple_path_used(&backend, &tenant).await);
    assert_eq!(
        found(&backend, &tenant, "8302-2$gt160").await,
        sorted(tall.clone())
    );
}

/// A4: concurrent composite searches of one unmarked tenant start one check:
/// they read the tenant exactly as often as one search of an identical
/// tenant does.
#[tokio::test]
async fn mongodb_concurrent_searches_start_one_coverage_check() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_single").await else {
        eprintln!("{SKIP}");
        return;
    };
    let alone = create_tenant("composite-tuple-auto-alone");
    let crowd = create_tenant("composite-tuple-auto-crowd");
    let (tall, _) = seed(&backend, &alone).await;
    seed(&backend, &crowd).await;
    let db = raw_db(&backend).await;

    let (_, operations) = profiled(&db, search_and_settle(&backend, &alone)).await;
    let one_check = coverage_check_reads(&operations, "composite-tuple-auto-alone").len();
    assert!(one_check > 0, "one search started no check");

    let (results, operations) = profiled(&db, async {
        let results =
            futures::future::join_all((0..8).map(|_| found(&backend, &crowd, "8302-2$gt160")))
                .await;
        backend.wait_for_composite_coverage_checks().await;
        results
    })
    .await;
    for ids in results {
        assert_eq!(ids, sorted(tall.clone()));
    }
    assert_eq!(
        coverage_check_reads(&operations, "composite-tuple-auto-crowd").len(),
        one_check,
        "8 concurrent searches checked the tenant more than once"
    );
    assert_eq!(
        markers(&backend).await,
        vec![
            "composite-tuple-auto-alone|composite_tuple_code_v2".to_string(),
            "composite-tuple-auto-crowd|composite_tuple_code_v2".to_string(),
        ]
    );
}

/// A5: a tenant purge that wins the race with the background check leaves
/// nothing in `search_layout` for the tenant (#2310): the check, held before
/// its first read until the purge is done, writes the marker and then finds
/// no resource when it re-reads `resources`. A purge after a check settled
/// the tenant deletes its negative result. A tenant with no resource is never
/// marked either, and is not scanned again within the retry wait; another
/// tenant is marked as usual.
#[tokio::test]
async fn mongodb_a_tenant_purge_during_the_coverage_check_leaves_no_marker() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_purge").await else {
        eprintln!("{SKIP}");
        return;
    };
    let purged = create_tenant("composite-tuple-auto-purged");
    let kept = create_tenant("composite-tuple-auto-kept");
    let empty = create_tenant("composite-tuple-auto-empty");
    let late = create_tenant("composite-tuple-auto-late-purge");
    seed(&backend, &purged).await;
    seed(&backend, &kept).await;
    seed(&backend, &late).await;
    unstamp(&backend, "composite-tuple-auto-late-purge", Some("h-30")).await;

    // The search claims the check before it returns; the held slot keeps it
    // queued until the purge is done, so the purge wins.
    let slot = backend.hold_composite_coverage_check_slot().await;
    found(&backend, &purged, "8302-2$gt160").await;
    backend
        .purge_tenant_data("composite-tuple-auto-purged")
        .await
        .unwrap();
    drop(slot);
    backend.wait_for_composite_coverage_checks().await;

    let db = raw_db(&backend).await;
    let (_, operations) = profiled(&db, search_and_settle(&backend, &empty)).await;
    assert!(
        !coverage_check_reads(&operations, "composite-tuple-auto-empty").is_empty(),
        "the first search of the empty tenant started no check"
    );
    // The check could not settle an empty tenant: it waits for its retry.
    let (_, operations) = profiled(&db, search_and_settle(&backend, &empty)).await;
    let again = coverage_check_reads(&operations, "composite-tuple-auto-empty");
    assert!(again.is_empty(), "checked within the retry wait: {again:?}");
    search_and_settle(&backend, &kept).await;

    // A purge after the check wrote its negative result deletes it.
    search_and_settle(&backend, &late).await;
    assert_eq!(
        negatives(&backend).await,
        vec!["composite-tuple-auto-late-purge|composite_tuple_unstamped_v2".to_string()]
    );
    backend
        .purge_tenant_data("composite-tuple-auto-late-purge")
        .await
        .unwrap();

    for tenant in [
        "composite-tuple-auto-purged",
        "composite-tuple-auto-empty",
        "composite-tuple-auto-late-purge",
    ] {
        assert_eq!(
            layout_ids(&backend, doc! { "tenant_id": tenant }).await,
            Vec::<String>::new(),
            "{tenant}"
        );
    }
    assert_eq!(
        markers(&backend).await,
        vec!["composite-tuple-auto-kept|composite_tuple_code_v2".to_string()]
    );
}

/// A6: the background check writes nothing while the recorded generation is
/// below the tuple generation (an older binary booted), and nothing on a
/// database upgraded from such a generation while the block document is fresh
/// (its `blocked_at` within the grace); once the operator deletes it, a new
/// instance marks the tenant. Expiry: [`mongodb_the_upgrade_block_expires_after_its_grace`].
#[tokio::test]
async fn mongodb_an_old_generation_or_the_upgrade_block_keeps_the_check_off() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_generation").await
    else {
        eprintln!("{SKIP}");
        return;
    };
    let tenant = create_tenant("composite-tuple-auto-generation");
    let (tall, _) = seed(&backend, &tenant).await;

    // An instance of the rollback binary (generation 5) booted.
    set_recorded_generation(&backend, 5).await;
    assert_eq!(
        search_and_settle(&backend, &tenant).await,
        sorted(tall.clone())
    );
    assert_eq!(
        layout_ids(&backend, doc! {}).await,
        Vec::<String>::new(),
        "a check under generation 5 wrote to search_layout"
    );

    // This binary boots again over generation 5: the builder blocks the
    // background check before it records the current generation.
    let upgraded = reboot(&backend).await;
    assert_eq!(
        layout_ids(&upgraded, doc! { "_id": AUTO_BLOCK_ID }).await,
        vec![AUTO_BLOCK_ID.to_string()]
    );
    let block = raw_db(&upgraded)
        .await
        .collection::<Document>(LAYOUT)
        .find_one(doc! { "_id": AUTO_BLOCK_ID })
        .await
        .unwrap()
        .unwrap();
    let blocked_at = block.get_datetime("blocked_at").expect("a dated block");
    assert!(
        mongodb::bson::DateTime::now().timestamp_millis() - blocked_at.timestamp_millis()
            < 3_600_000,
        "the builder's block is fresh: {block}"
    );
    assert_eq!(upgraded.config().composite_tuple_auto_block_hours, 24);
    assert_eq!(
        search_and_settle(&upgraded, &tenant).await,
        sorted(tall.clone())
    );
    assert_eq!(markers(&upgraded).await, Vec::<String>::new());
    assert_eq!(negatives(&upgraded).await, Vec::<String>::new());
    assert!(!tuple_path_used(&upgraded, &tenant).await);

    // The operator deletes the block once no older instance runs.
    raw_db(&upgraded)
        .await
        .collection::<Document>(LAYOUT)
        .delete_one(doc! { "_id": AUTO_BLOCK_ID })
        .await
        .unwrap();
    let unblocked = reboot(&upgraded).await;
    assert_eq!(
        layout_ids(&unblocked, doc! { "_id": AUTO_BLOCK_ID }).await,
        Vec::<String>::new(),
        "a boot over the current generation blocked the check again"
    );
    assert_eq!(
        search_and_settle(&unblocked, &tenant).await,
        sorted(tall.clone())
    );
    assert_eq!(
        markers(&unblocked).await,
        vec!["composite-tuple-auto-generation|composite_tuple_code_v2".to_string()]
    );
    assert!(tuple_path_used(&unblocked, &tenant).await);
}

/// B1: an upgrade from a generation without `tuple_code` that boots while
/// the background check runs (the builder writes the block before it deletes
/// markers) leaves no marker: the check reads the block again after its
/// writes and removes them. Once the operator deletes the block, a new
/// instance marks the tenant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mongodb_a_block_written_during_the_coverage_check_removes_its_marker() {
    let app_name = format!("composite-tuple-block-{}", uuid::Uuid::new_v4().simple());
    let Some(backend) =
        create_backend_with_auto_check_as("composite_tuple_auto_block_race", Some(app_name)).await
    else {
        eprintln!("{SKIP}");
        return;
    };
    let tenant = create_tenant("composite-tuple-auto-block-race");
    let (tall, _) = seed(&backend, &tenant).await;
    let db = raw_db(&backend).await;

    // The check queues behind the held slot; once released, its first scan
    // of `search_index` (after its read of `search_layout`) is held while the
    // block is written.
    let slot = backend.hold_composite_coverage_check_slot().await;
    assert_eq!(
        found(&backend, &tenant, "8302-2$gt160").await,
        sorted(tall.clone())
    );
    let Some(failpoint) = bulk_submit::FailPoint::enable(
        backend.config().app_name_or_default(),
        doc! {
            "failCommands": ["aggregate"],
            "namespace": format!("{}.search_index", db.name()),
            "blockConnection": true,
            // Long enough for the block to land on a loaded runner; the
            // held command sleeps it out even after the failpoint is off.
            "blockTimeMS": 10_000,
        },
        doc! { "times": 1 },
    )
    .await
    else {
        drop(slot);
        backend.wait_for_composite_coverage_checks().await;
        skip_or_fail_unavailable("held-command tests require enableTestCommands=1");
        return;
    };
    drop(slot);
    failpoint.wait_until_entered(1).await;
    // No `blocked_at`, as an operator writes it by hand: it never expires.
    db.collection::<Document>(LAYOUT)
        .insert_one(doc! {
            "_id": AUTO_BLOCK_ID,
            "layout": "composite_tuple_auto_blocked",
        })
        .await
        .unwrap();
    failpoint.off().await;
    backend.wait_for_composite_coverage_checks().await;

    assert_eq!(markers(&backend).await, Vec::<String>::new());
    assert_eq!(negatives(&backend).await, Vec::<String>::new());
    assert_eq!(
        layout_ids(&backend, doc! {}).await,
        vec![AUTO_BLOCK_ID.to_string()]
    );
    assert!(!tuple_path_used(&backend, &tenant).await);

    // The operator deletes the block; a new instance marks the tenant.
    db.collection::<Document>(LAYOUT)
        .delete_one(doc! { "_id": AUTO_BLOCK_ID })
        .await
        .unwrap();
    let unblocked = reboot(&backend).await;
    assert_eq!(
        search_and_settle(&unblocked, &tenant).await,
        sorted(tall.clone())
    );
    assert_eq!(
        markers(&unblocked).await,
        vec!["composite-tuple-auto-block-race|composite_tuple_code_v2".to_string()]
    );
    assert!(tuple_path_used(&unblocked, &tenant).await);
}

/// The block document written `hours_ago` hours ago, or with no `blocked_at`
/// (an operator's hand-written block) for `None`.
async fn write_block(backend: &MongoBackend, hours_ago: Option<i64>) {
    let mut set = doc! { "layout": "composite_tuple_auto_blocked" };
    let mut update = doc! {};
    match hours_ago {
        Some(hours) => {
            set.insert(
                "blocked_at",
                mongodb::bson::DateTime::from_millis(
                    mongodb::bson::DateTime::now().timestamp_millis() - hours * 3_600_000,
                ),
            );
        }
        None => {
            update.insert("$unset", doc! { "blocked_at": "" });
        }
    }
    update.insert("$set", set);
    raw_db(backend)
        .await
        .collection::<Document>(LAYOUT)
        .update_one(doc! { "_id": AUTO_BLOCK_ID }, update)
        .upsert(true)
        .await
        .unwrap();
}

/// A new instance of `backend`'s database whose block grace is `hours`.
async fn reboot_with_block_hours(backend: &MongoBackend, hours: u64) -> MongoBackend {
    let rebooted = build_backend_with_config_auto_check(MongoBackendConfig {
        composite_tuple_auto_block_hours: hours,
        ..backend.config().clone()
    })
    .await
    .expect("second boot");
    rebooted.wait_for_search_index_build().await;
    rebooted
}

/// A7: the upgrade block expires by itself `composite_tuple_auto_block_hours`
/// after its `blocked_at`. A block with no `blocked_at` (an operator's) never
/// expires, nor does any block under a grace of `0`; a block older than the
/// grace stops neither the check's first read nor its re-read after the
/// writes, so the tenant is marked, and the expired document is left in place.
#[tokio::test]
async fn mongodb_the_upgrade_block_expires_after_its_grace() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_expiry").await else {
        eprintln!("{SKIP}");
        return;
    };
    let tenant = create_tenant("composite-tuple-auto-expiry");
    let (tall, _) = seed(&backend, &tenant).await;

    // No `blocked_at`, a 24-hour grace: stays blocked.
    write_block(&backend, None).await;
    assert_eq!(backend.config().composite_tuple_auto_block_hours, 24);
    assert_eq!(
        search_and_settle(&backend, &tenant).await,
        sorted(tall.clone())
    );
    assert_eq!(markers(&backend).await, Vec::<String>::new());
    assert_eq!(negatives(&backend).await, Vec::<String>::new());

    // Written 25 hours ago, under a grace of 0 (never expires): stays blocked.
    write_block(&backend, Some(25)).await;
    let manual = reboot_with_block_hours(&backend, 0).await;
    assert_eq!(
        search_and_settle(&manual, &tenant).await,
        sorted(tall.clone())
    );
    assert_eq!(markers(&manual).await, Vec::<String>::new());
    assert!(!tuple_path_used(&manual, &tenant).await);

    // Written 25 hours ago, under the default 24-hour grace: expired, the
    // tenant is marked.
    let expired = reboot_with_block_hours(&backend, 24).await;
    assert_eq!(
        search_and_settle(&expired, &tenant).await,
        sorted(tall.clone())
    );
    assert_eq!(
        markers(&expired).await,
        vec!["composite-tuple-auto-expiry|composite_tuple_code_v2".to_string()]
    );
    assert!(tuple_path_used(&expired, &tenant).await);
    assert_eq!(
        layout_ids(&expired, doc! { "_id": AUTO_BLOCK_ID }).await,
        vec![AUTO_BLOCK_ID.to_string()],
        "the expired block is left in place"
    );
}

/// B2: checks run one at a time on an instance, and a queued check reads
/// `search_layout` again once it gets the slot: a tenant settled meanwhile
/// (here a negative result written by hand, as another instance would) is
/// not scanned; the other queued tenant is checked and marked.
#[tokio::test]
async fn mongodb_a_queued_coverage_check_reads_the_layout_again_and_waits_for_the_slot() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_queue").await else {
        eprintln!("{SKIP}");
        return;
    };
    let (x, y) = (
        "composite-tuple-auto-queue-x",
        "composite-tuple-auto-queue-y",
    );
    seed(&backend, &create_tenant(x)).await;
    seed(&backend, &create_tenant(y)).await;
    let db = raw_db(&backend).await;

    let slot = backend.hold_composite_coverage_check_slot().await;
    found(&backend, &create_tenant(x), "8302-2$gt160").await;
    found(&backend, &create_tenant(y), "8302-2$gt160").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        markers(&backend).await,
        Vec::<String>::new(),
        "a check ran without the slot"
    );
    db.collection::<Document>(LAYOUT)
        .insert_one(doc! {
            "_id": format!("{x}|{NEGATIVE_LAYOUT}"),
            "tenant_id": x,
            "layout": NEGATIVE_LAYOUT,
        })
        .await
        .unwrap();

    let ((), operations) = profiled(&db, async {
        drop(slot);
        backend.wait_for_composite_coverage_checks().await;
    })
    .await;
    let scanned = coverage_check_reads(&operations, x);
    assert!(scanned.is_empty(), "scanned a settled tenant: {scanned:?}");
    assert!(!coverage_check_reads(&operations, y).is_empty());
    assert_eq!(
        markers(&backend).await,
        vec![format!("{y}|{MARKER_LAYOUT}")]
    );
}

/// `key` of a profile entry as a number (`-1` when absent).
fn profiled_number(operation: &Document, key: &str) -> i64 {
    operation
        .get_i64(key)
        .or_else(|_| operation.get_i32(key).map(i64::from))
        .unwrap_or(-1)
}

/// The negative result of `tenant`.
async fn negative_of(backend: &MongoBackend, tenant: &str) -> Document {
    raw_db(backend)
        .await
        .collection::<Document>(LAYOUT)
        .find_one(doc! { "_id": format!("{tenant}|{NEGATIVE_LAYOUT}") })
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no negative result for {tenant}"))
}

/// #3438: on a clean tenant the background check is an index seek. Each
/// aggregation hints `idx_search_composite_tuple_qty_v2` and carries the time
/// budget, reads one key per composite parameter (the end of each empty
/// null-`tuple_code` range) and no document.
#[tokio::test]
async fn mongodb_the_check_of_a_clean_tenant_reads_no_document() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_seek").await else {
        eprintln!("{SKIP}");
        return;
    };
    let tenant = create_tenant("composite-tuple-auto-seek");
    let (tall, _) = seed(&backend, &tenant).await;
    let db = raw_db(&backend).await;
    let (ids, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    assert_eq!(ids, sorted(tall));
    assert_eq!(
        markers(&backend).await,
        vec![format!("composite-tuple-auto-seek|{MARKER_LAYOUT}")]
    );
    let reads = coverage_check_reads(&operations, "composite-tuple-auto-seek");
    assert!(!reads.is_empty(), "no check read");
    for read in reads {
        let command = command_of(read);
        assert_eq!(command.get_str("hint"), Ok(COMPOSITE_TUPLE_INDEX), "{read}");
        // What is left of the check's one 60-second budget.
        let max_time = profiled_number(command, "maxTimeMS");
        assert!(
            (59_000..=60_000).contains(&max_time),
            "the background budget: {read}"
        );
        assert_eq!(
            command.get_str("comment"),
            Ok("hfs:composite_tuple_coverage_check")
        );
        let params = command
            .get_array("pipeline")
            .ok()
            .and_then(|pipeline| pipeline.first())
            .and_then(Bson::as_document)
            .and_then(|stage| stage.get_document("$match").ok())
            .and_then(|filter| filter.get_document("param_name").ok())
            .and_then(|params| params.get_array("$in").ok())
            .map_or(0, Vec::len) as i64;
        assert!(params > 0, "{read}");
        assert_eq!(profiled_number(read, "docsExamined"), 0, "{read}");
        assert!(
            profiled_number(read, "keysExamined") <= params,
            "more keys than parameters ({params}): {read}"
        );
        assert!(
            read.get_str("planSummary")
                .unwrap_or_default()
                .contains("tuple_code"),
            "{read}"
        );
    }
}

/// #3438: until `idx_search_composite_tuple_qty_v2` is built the background
/// check does not run (nothing read, nothing written; the tenant waits for
/// its retry), and the `$reindex` marker check runs unhinted and with no time
/// limit, and still marks the tenant. "Not built" is a hidden index here: the
/// check reads `listIndexes` itself when the flag says no, and a hidden index
/// is not one it may hint.
#[tokio::test]
async fn mongodb_the_check_waits_for_the_generation_9_index() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_unbuilt").await else {
        eprintln!("{SKIP}");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-auto-unbuilt");
    let (tall, _) = seed(&backend, &tenant).await;
    backend.set_composite_tuple_index_ready_for_tests(false);
    let db = raw_db(&backend).await;
    hide_index(&db, COMPOSITE_TUPLE_INDEX, true).await;

    let (ids, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    assert_eq!(ids, sorted(tall.clone()));
    let reads = coverage_check_reads(&operations, "composite-tuple-auto-unbuilt");
    assert!(
        reads.is_empty(),
        "checked before the index was built: {reads:?}"
    );
    assert_eq!(markers(&backend).await, Vec::<String>::new());
    assert_eq!(negatives(&backend).await, Vec::<String>::new());
    assert!(!tuple_path_used(&backend, &tenant).await);

    assert!(
        !backend.composite_tuple_index_flags_for_tests().0,
        "the check's own listIndexes saw the hidden index"
    );

    // The index is built now, but the tenant waits for its retry.
    hide_index(&db, COMPOSITE_TUPLE_INDEX, false).await;
    backend.set_composite_tuple_index_ready_for_tests(true);
    backend.set_composite_tuple_search_index_usable_for_tests(true);
    let (_, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    let reads = coverage_check_reads(&operations, "composite-tuple-auto-unbuilt");
    assert!(reads.is_empty(), "checked within the retry wait: {reads:?}");

    // The `$reindex` hook does not wait: unhinted while the index builds.
    backend.set_composite_tuple_index_ready_for_tests(false);
    let (_, operations) =
        profiled(&db, reindex(&backend, &tenant, ReindexRequest::default())).await;
    let reads = coverage_check_reads(&operations, "composite-tuple-auto-unbuilt");
    assert!(!reads.is_empty(), "the reindex hook did not check");
    for read in reads {
        let command = command_of(read);
        assert!(!command.contains_key("hint"), "{read}");
        assert!(!command.contains_key("maxTimeMS"), "{read}");
    }
    assert_eq!(
        markers(&backend).await,
        vec![format!("composite-tuple-auto-unbuilt|{MARKER_LAYOUT}")]
    );
    backend.set_composite_tuple_index_ready_for_tests(true);
    assert!(tuple_path_used(&backend, &tenant).await);
}

/// #3438: an index built after this instance last looked (an operator in
/// `HFS_MONGODB_INDEX_BUILD=off`) is picked up by the next check: with the
/// flag saying "not built", the check reads `listIndexes` itself, finds the
/// index built, sets the flags and checks hinted in the same run.
#[tokio::test]
async fn mongodb_the_check_picks_up_an_index_built_after_boot() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_late").await else {
        eprintln!("{SKIP}");
        return;
    };
    let name = "composite-tuple-auto-late";
    let tenant = create_tenant(name);
    let (tall, _) = seed(&backend, &tenant).await;
    backend.set_composite_tuple_index_ready_for_tests(false);
    backend.set_composite_tuple_search_index_usable_for_tests(false);
    let db = raw_db(&backend).await;

    let (ids, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    assert_eq!(ids, sorted(tall));
    assert_eq!(
        backend.composite_tuple_index_flags_for_tests(),
        (true, true)
    );
    let reads = coverage_check_reads(&operations, name);
    assert!(!reads.is_empty(), "no check read");
    for read in reads {
        assert_eq!(
            command_of(read).get_str("hint"),
            Ok(COMPOSITE_TUPLE_INDEX),
            "{read}"
        );
    }
    assert_eq!(
        markers(&backend).await,
        vec![format!("{name}|{MARKER_LAYOUT}")]
    );
    assert!(tuple_path_used(&backend, &tenant).await);
}

/// #3438: an index dropped or hidden after the flag was set makes the server
/// reject the check's hint. The background check clears the flag and settles
/// nothing (no marker, no negative result; the tenant waits for its retry);
/// the `$reindex` check clears it and reads again unhinted, and marks the
/// tenant.
#[tokio::test]
async fn mongodb_a_rejected_hint_clears_the_flag() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_hidden").await else {
        eprintln!("{SKIP}");
        return;
    };
    let backend = Arc::new(backend);
    let name = "composite-tuple-auto-hidden";
    let tenant = create_tenant(name);
    let (tall, _) = seed(&backend, &tenant).await;
    let db = raw_db(&backend).await;
    assert!(backend.composite_tuple_index_flags_for_tests().0);
    hide_index(&db, COMPOSITE_TUPLE_INDEX, true).await;

    let ids = search_and_settle(&backend, &tenant).await;
    assert_eq!(ids, sorted(tall.clone()));
    assert!(!backend.composite_tuple_index_flags_for_tests().0);
    assert_eq!(markers(&backend).await, Vec::<String>::new());
    assert_eq!(negatives(&backend).await, Vec::<String>::new());

    // The `$reindex` hook: the hint is rejected, the read runs again
    // unhinted, the tenant is marked.
    backend.set_composite_tuple_index_ready_for_tests(true);
    let (_, operations) =
        profiled(&db, reindex(&backend, &tenant, ReindexRequest::default())).await;
    assert!(!backend.composite_tuple_index_flags_for_tests().0);
    let reads = coverage_check_reads(&operations, name);
    assert!(
        reads
            .iter()
            .any(|read| !command_of(read).contains_key("hint")),
        "no unhinted read: {reads:?}"
    );
    assert_eq!(
        markers(&backend).await,
        vec![format!("{name}|{MARKER_LAYOUT}")]
    );
    hide_index(&db, COMPOSITE_TUPLE_INDEX, false).await;
}

/// #3438: with no tuple index usable (neither generation 9's nor generation
/// 6's present and built) a marked tenant's tuple-shaped search keeps pair
/// validation, and answers the same.
#[tokio::test]
async fn mongodb_no_usable_tuple_index_keeps_pair_validation() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_no_index").await else {
        eprintln!("{SKIP}");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-no-index");
    let (tall, _) = seed(&backend, &tenant).await;
    reindex(&backend, &tenant, ReindexRequest::default()).await;
    assert!(tuple_path_used(&backend, &tenant).await);
    let with_tuple = found(&backend, &tenant, "8302-2$gt160").await;
    assert_eq!(with_tuple, sorted(tall.clone()));

    backend.set_composite_tuple_search_index_usable_for_tests(false);
    assert!(!tuple_path_used(&backend, &tenant).await);
    let db = raw_db(&backend).await;
    let (ids, operations) = profiled(&db, found(&backend, &tenant, "8302-2$gt160")).await;
    assert_eq!(ids, with_tuple);
    let tuple_reads: Vec<_> = operations
        .iter()
        .filter(|operation| mentions_tuple_code(&Bson::Document(command_of(operation).clone())))
        .collect();
    assert!(tuple_reads.is_empty(), "read tuple_code: {tuple_reads:?}");
    assert!(
        !super::composite_plan::pair_checks(&operations).is_empty(),
        "no pair check"
    );

    backend.set_composite_tuple_search_index_usable_for_tests(true);
    assert!(tuple_path_used(&backend, &tenant).await);
}

/// #3438: `idx_search_composite_tuple_qty_v2` hidden after boot, with its
/// flag still set: the server rejects the tuple read's hint, the read runs
/// again unhinted and the search still answers like pair validation; the
/// flag is cleared, so the next search does not hint at all, and the tuple
/// path itself stays on.
#[tokio::test]
async fn mongodb_a_rejected_tuple_search_hint_runs_unhinted_and_clears_the_flag() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_hint_rejected").await
    else {
        eprintln!("{SKIP}");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-hint-rejected");
    let (tall, _) = seed(&backend, &tenant).await;
    reindex(&backend, &tenant, ReindexRequest::default()).await;
    assert!(tuple_path_used(&backend, &tenant).await);
    assert_eq!(
        backend.composite_tuple_index_flags_for_tests(),
        (true, true)
    );
    let db = raw_db(&backend).await;
    hide_index(&db, COMPOSITE_TUPLE_INDEX, true).await;

    let (ids, operations) = profiled(&db, found(&backend, &tenant, "8302-2$gt160")).await;
    assert_eq!(ids, sorted(tall.clone()));
    assert_eq!(
        backend.composite_tuple_index_flags_for_tests(),
        (false, true),
        "the rejected hint did not clear the flag"
    );
    let tuple_reads: Vec<&Document> = operations
        .iter()
        .filter(|operation| mentions_tuple_code(&Bson::Document(command_of(operation).clone())))
        .collect();
    assert!(
        tuple_reads
            .iter()
            .any(|read| !command_of(read).contains_key("hint")),
        "no unhinted retry: {tuple_reads:?}"
    );

    // Later searches no longer hint, and still take the tuple path.
    let (ids, operations) = profiled(&db, found(&backend, &tenant, "8302-2$gt160")).await;
    assert_eq!(ids, sorted(tall));
    let tuple_reads: Vec<&Document> = operations
        .iter()
        .filter(|operation| mentions_tuple_code(&Bson::Document(command_of(operation).clone())))
        .collect();
    assert!(!tuple_reads.is_empty(), "the tuple path was left");
    for read in tuple_reads {
        assert!(!command_of(read).contains_key("hint"), "{read}");
    }
    assert!(tuple_path_used(&backend, &tenant).await);
    hide_index(&db, COMPOSITE_TUPLE_INDEX, false).await;
}

/// #3438 E1: a check that runs out of its time budget records a negative
/// result with `reason: "time_budget"` and the types it could not finish,
/// is not retried (on this instance or another), and a `$reindex` deletes it.
/// The budget is lowered to 1 ms over text-only rows, which cost a fetch and
/// a `$lookup` each.
#[tokio::test]
async fn mongodb_a_check_out_of_time_records_a_time_budget_negative() {
    use std::time::Duration;

    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_budget").await else {
        eprintln!("{SKIP}");
        return;
    };
    let backend = Arc::new(backend);
    let name = "composite-tuple-auto-budget";
    let tenant = create_tenant(name);
    let (tall, _) = seed(&backend, &tenant).await;
    seed_bench_observations(&backend, &tenant, 0..3_000, true).await;
    backend.set_composite_coverage_time_budget_for_tests(Duration::from_millis(1));
    let db = raw_db(&backend).await;

    let (ids, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    assert_eq!(ids, sorted(tall.clone()));
    // Every check read the profiler kept carries the 1 ms. That one was kept
    // is not asserted (#4010): a read that runs out of its `maxTimeMS` has an
    // expired deadline when mongod 9.0 writes its profile entry, which is then
    // dropped unless the profiler's lock is free at once; on a loaded host
    // that drops some of them, and on a slow one every read runs out. The
    // budget reaching the wire is pinned by
    // `mongodb_the_check_of_a_clean_tenant_reads_no_document`, whose reads
    // finish and so are always profiled.
    let reads = coverage_check_reads(&operations, name);
    assert!(
        reads
            .iter()
            .all(|read| profiled_number(command_of(read), "maxTimeMS") == 1),
        "{reads:?}"
    );
    assert_eq!(markers(&backend).await, Vec::<String>::new());
    assert_eq!(
        negatives(&backend).await,
        vec![format!("{name}|{NEGATIVE_LAYOUT}")]
    );
    let negative = negative_of(&backend, name).await;
    assert_eq!(negative.get_str("reason"), Ok("time_budget"), "{negative}");
    // Observation holds the 6,000 text-only rows, which 1 ms cannot read
    // (whether it is reached with time left or after the shared budget ran
    // out); other types may finish or not, so only Observation is asserted.
    assert!(
        negative
            .get_array("unfinished_types")
            .unwrap()
            .contains(&Bson::from("Observation")),
        "{negative}"
    );
    assert_eq!(
        negative.get_array("resource_types").unwrap(),
        &Vec::<Bson>::new()
    );

    // Not retried: neither here nor on another instance.
    backend.set_composite_coverage_time_budget_for_tests(Duration::from_secs(60));
    let (_, operations) = profiled(&db, search_and_settle(&backend, &tenant)).await;
    let again = coverage_check_reads(&operations, name);
    assert!(again.is_empty(), "scanned again: {again:?}");
    let other = reboot(&backend).await;
    let (_, operations) = profiled(&db, search_and_settle(&other, &tenant)).await;
    let again = coverage_check_reads(&operations, name);
    assert!(again.is_empty(), "a new instance scanned again: {again:?}");
    assert!(!tuple_path_used(&backend, &tenant).await);

    // A `$reindex` deletes it and marks the tenant (no budget there).
    backend.set_composite_coverage_time_budget_for_tests(Duration::from_millis(1));
    reindex(&backend, &tenant, ReindexRequest::default()).await;
    assert_eq!(negatives(&backend).await, Vec::<String>::new());
    assert_eq!(
        markers(&backend).await,
        vec![format!("{name}|{MARKER_LAYOUT}")]
    );
    assert!(tuple_path_used(&backend, &tenant).await);
}

/// #3438: the negative result of a check that found an unstamped row says so.
#[tokio::test]
async fn mongodb_an_unstamped_negative_carries_its_reason() {
    let Some(backend) = create_backend_with_auto_check("composite_tuple_auto_reason").await else {
        eprintln!("{SKIP}");
        return;
    };
    let name = "composite-tuple-auto-reason";
    let tenant = create_tenant(name);
    seed(&backend, &tenant).await;
    unstamp(&backend, name, Some("h-30")).await;
    search_and_settle(&backend, &tenant).await;
    let negative = negative_of(&backend, name).await;
    assert_eq!(
        negative.get_str("reason"),
        Ok("unstamped_rows"),
        "{negative}"
    );
    assert_eq!(
        negative.get_array("resource_types").unwrap(),
        &vec![Bson::from("Observation")]
    );
    assert_eq!(
        negative.get_array("unfinished_types").unwrap(),
        &Vec::<Bson>::new()
    );
}

/// #3438: a database a generation-8 build left (generation 6's tuple index,
/// generation 8 recorded, marked tenants) boots into generation 9: the
/// builder builds `idx_search_composite_tuple_qty_v2`, drops generation 6's
/// index, records 9, and keeps the markers, which stay trusted (generation 8
/// wrote `tuple_code` too); the tuple path serves from the new index.
#[tokio::test]
async fn mongodb_generation_9_over_generation_8_swaps_the_tuple_index_and_keeps_the_markers() {
    let Some(backend) = create_backend_with_full_registry("composite_tuple_gen9").await else {
        eprintln!("{SKIP}");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("composite-tuple-gen9");
    let (tall, _) = seed(&backend, &tenant).await;
    reindex(&backend, &tenant, ReindexRequest::default()).await;
    let before = markers(&backend).await;
    assert_eq!(
        before,
        vec![format!("composite-tuple-gen9|{MARKER_LAYOUT}")]
    );
    let config = backend.config().clone();
    let db = raw_db(&backend).await;
    drop(backend);

    // The generation-8 state.
    let rows = db.collection::<Document>("search_index");
    rows.drop_index(COMPOSITE_TUPLE_INDEX).await.unwrap();
    db.run_command(doc! {
        "createIndexes": "search_index",
        "indexes": [{
            "name": OLD_TUPLE_INDEX,
            "key": {
                "tenant_id": 1, "resource_type": 1, "param_name": 1,
                "tuple_code": 1, "value_quantity_value": 1, "resource_id": 1,
            },
            "partialFilterExpression": { "tuple_code": { "$exists": true } },
        }],
    })
    .await
    .unwrap();
    db.collection::<Document>("schema_version")
        .update_one(
            doc! { "_id": "schema_version" },
            doc! { "$set": { "search_indexes.generation": 8 } },
        )
        .await
        .unwrap();

    let booted = Arc::new(build_backend(config).await.expect("upgrade boot"));
    let outcome = booted.wait_for_search_index_build().await;
    match outcome {
        Some(BuildOutcome::Built { created, dropped }) => {
            assert_eq!(created, vec![COMPOSITE_TUPLE_INDEX.to_string()]);
            assert_eq!(dropped, vec![OLD_TUPLE_INDEX.to_string()]);
        }
        other => panic!("expected a build of the generation-9 index: {other:?}"),
    }
    let names = search_index_names(&db).await;
    assert!(
        names.contains(&COMPOSITE_TUPLE_INDEX.to_string()),
        "{names:?}"
    );
    assert!(!names.contains(&OLD_TUPLE_INDEX.to_string()), "{names:?}");
    assert_eq!(
        recorded_search_indexes(&db).await.get_i32("generation"),
        Ok(9)
    );
    assert_eq!(markers(&booted).await, before);
    assert!(tuple_path_used(&booted, &tenant).await);
    let (ids, operations) = profiled(&db, found(&booted, &tenant, "8302-2$gt160")).await;
    assert_eq!(ids, sorted(tall));
    let tuple_read = operations
        .iter()
        .find(|operation| mentions_tuple_code(&Bson::Document(command_of(operation).clone())))
        .expect("a tuple read");
    assert_eq!(
        winning_indexes(&db, command_of(tuple_read)).await,
        vec![COMPOSITE_TUPLE_INDEX.to_string()]
    );
}

/// #3438 measurement harness: the cost of the background coverage check on a
/// large clean tenant, its worst case (no unstamped row stops the scan
/// early). Seeds `HFS_TEST_COVERAGE_BENCH_ROWS` Observations (default
/// 100,000), each with `code`, `valueQuantity` and one coded quantity
/// component (four composite quantity rows per resource: `code-value-quantity`,
/// `combo-code-value-quantity` twice and `component-code-value-quantity`),
/// then times one
/// check from the search that starts it to the marker, and prints what the
/// profiler recorded for its reads.
///
/// ```text
/// HFS_TEST_COVERAGE_BENCH_ROWS=100000 \
///   cargo test -p helios-persistence --features R4,mongodb --test mongodb_tests \
///   composite_coverage_check_bench -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "#3438 measurement harness; run with --ignored"]
async fn composite_coverage_check_bench() {
    use std::time::Instant;

    let rows: usize = std::env::var("HFS_TEST_COVERAGE_BENCH_ROWS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000);
    let Some(backend) = create_backend_with_auto_check("composite_coverage_bench").await else {
        eprintln!("{SKIP}");
        return;
    };
    let tenant = create_tenant("composite-coverage-bench");
    let started = Instant::now();
    seed_bench_observations(&backend, &tenant, 0..rows, false).await;
    eprintln!("seeded {rows} Observations in {:?}", started.elapsed());

    let db = raw_db(&backend).await;
    let quantity_rows = db
        .collection::<Document>("search_index")
        .count_documents(doc! {
            "tenant_id": "composite-coverage-bench",
            "value_quantity_value": { "$exists": true },
            "composite_group": { "$exists": true },
        })
        .await
        .unwrap();
    let ((elapsed, ids), operations) = profiled(&db, async {
        let started = Instant::now();
        let ids = found(&backend, &tenant, "c-7$gt100").await;
        backend.wait_for_composite_coverage_checks().await;
        (started.elapsed(), ids)
    })
    .await;
    assert_eq!(
        markers(&backend).await,
        vec!["composite-coverage-bench|composite_tuple_code_v2".to_string()],
        "the check did not mark the clean tenant"
    );
    println!(
        "rows={rows} composite_quantity_rows={quantity_rows} matches={} \
         search_plus_check_ms={}",
        ids.len(),
        elapsed.as_millis()
    );
    println!("| read | millis | keysExamined | docsExamined | planSummary |");
    println!("|---|---:|---:|---:|---|");
    for read in coverage_check_reads(&operations, "composite-coverage-bench") {
        let number = |key: &str| {
            read.get_i64(key)
                .or_else(|_| read.get_i32(key).map(i64::from))
                .unwrap_or(-1)
        };
        println!(
            "| {} | {} | {} | {} | {} |",
            command_of(read)
                .get_array("pipeline")
                .ok()
                .and_then(|pipeline| pipeline.first())
                .and_then(Bson::as_document)
                .and_then(|stage| stage.get_document("$match").ok())
                .and_then(|filter| filter.get_str("resource_type").ok())
                .unwrap_or("?"),
            number("millis"),
            number("keysExamined"),
            number("docsExamined"),
            read.get_str("planSummary").unwrap_or("?"),
        );
    }
    // The same search once the tenant is marked, for comparison.
    let started = Instant::now();
    let marked = found(&backend, &tenant, "c-7$gt100").await;
    println!(
        "marked search_ms={} matches={}",
        started.elapsed().as_millis(),
        marked.len()
    );
    // One page of 100: without `_sort` the two paths may pick other matches.
    assert_eq!(marked.len(), ids.len());
}

/// Seeds the bench Observations `ids` of `tenant`, 64 at a time. A coded one
/// (`b-…`) has a LOINC `code`, a `valueQuantity` and one coded quantity
/// component: four composite quantity rows, all stamped. A `text_only` one
/// (`t-…`) has a `code` with only `text` and a `valueQuantity`: two composite
/// quantity rows (`code-value-quantity`, `combo-code-value-quantity`) whose
/// group has no coded token row, so they carry no `tuple_code` legitimately.
async fn seed_bench_observations(
    backend: &MongoBackend,
    tenant: &TenantContext,
    ids: std::ops::Range<usize>,
    text_only: bool,
) {
    use futures::StreamExt;

    futures::stream::iter(ids)
        .map(|n| async move {
            let resource = if text_only {
                json!({
                    "resourceType": "Observation", "id": format!("t-{n:08}"),
                    "status": "final",
                    "code": {"text": format!("free text {}", n % 50)},
                    "valueQuantity": {"value": (n % 200) as f64, "unit": "cm", "system": UCUM},
                })
            } else {
                json!({
                    "resourceType": "Observation", "id": format!("b-{n:08}"),
                    "status": "final",
                    "code": {"coding": [{"system": LOINC, "code": format!("c-{}", n % 50)}]},
                    "valueQuantity": {"value": (n % 200) as f64, "unit": "cm", "system": UCUM},
                    "component": [{
                        "code": {"coding": [{"system": LOINC, "code": "8480-6"}]},
                        "valueQuantity": {"value": (n % 90) as f64 + 90.0, "unit": "mm[Hg]", "system": UCUM},
                    }],
                })
            };
            backend
                .seed_create(tenant, "Observation", resource, FhirVersion::default())
                .await
                .unwrap();
        })
        .buffer_unordered(64)
        .collect::<Vec<_>>()
        .await;
}

const CANDIDATE_TUPLE_INDEX: &str = "idx_search_composite_tuple_qty_v2";
const QUANTITY_INDEX: &str = "idx_search_quantity_v2";
const TUPLE_INDEX: &str = "idx_search_composite_tuple_qty";

/// `value` with every string equal to `from` replaced by `to`.
fn retenant(value: &Bson, from: &str, to: &str) -> Bson {
    match value {
        Bson::String(s) if s == from => Bson::String(to.to_string()),
        Bson::Document(document) => Bson::Document(
            document
                .iter()
                .map(|(key, value)| (key.clone(), retenant(value, from, to)))
                .collect(),
        ),
        Bson::Array(values) => Bson::Array(values.iter().map(|v| retenant(v, from, to)).collect()),
        other => other.clone(),
    }
}

fn number(document: &Document, key: &str) -> i64 {
    match document.get(key) {
        Some(Bson::Int32(v)) => i64::from(*v),
        Some(Bson::Int64(v)) => *v,
        Some(Bson::Double(v)) => *v as i64,
        _ => -1,
    }
}

/// The first document under `key`, depth first.
fn first_document<'a>(value: &'a Bson, key: &str) -> Option<&'a Document> {
    match value {
        Bson::Document(document) => document
            .get_document(key)
            .ok()
            .or_else(|| document.values().find_map(|v| first_document(v, key))),
        Bson::Array(values) => values.iter().find_map(|v| first_document(v, key)),
        _ => None,
    }
}

/// The stage names of a plan, outermost first, and its index scans
/// (`name bounds`).
fn plan_shape(value: &Bson, stages: &mut Vec<String>, scans: &mut Vec<String>) {
    match value {
        Bson::Document(document) => {
            if let Ok(stage) = document.get_str("stage") {
                stages.push(stage.to_string());
                if stage == "FETCH"
                    && let Ok(filter) = document.get_document("filter")
                {
                    scans.push(format!("FETCH filter {filter}"));
                }
                if stage == "IXSCAN" {
                    let bounds = document
                        .get_document("indexBounds")
                        .map(|bounds| {
                            bounds
                                .iter()
                                .filter(|(key, _)| {
                                    !matches!(key.as_str(), "tenant_id" | "resource_type")
                                })
                                .map(|(key, value)| format!("{key}: {value}"))
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_default();
                    scans.push(format!(
                        "{} {{{bounds}}}",
                        document.get_str("indexName").unwrap_or("?")
                    ));
                }
            }
            for value in document.values() {
                plan_shape(value, stages, scans);
            }
        }
        Bson::Array(values) => values.iter().for_each(|v| plan_shape(v, stages, scans)),
        _ => {}
    }
}

/// One markdown row for `command` (an `aggregate` or a `find`): its
/// `executionStats` explain and the wall time of one real run.
async fn explain_row(
    db: &mongodb::Database,
    case: &str,
    variant: &str,
    command: Document,
) -> String {
    use std::time::Instant;

    let started = Instant::now();
    let explained = db
        .run_command(doc! { "explain": command.clone(), "verbosity": "executionStats" })
        .await;
    let explain_ms = started.elapsed().as_millis();
    let explained = match explained {
        Ok(explained) => explained,
        Err(error) => {
            let error = error.to_string().replace('|', "/");
            return format!("| {case} | {variant} | error: {error} |||||||||");
        }
    };
    let mut run = command;
    if run.contains_key("aggregate") && !run.contains_key("cursor") {
        run.insert("cursor", doc! {});
    }
    let started = Instant::now();
    db.run_command(run).await.unwrap();
    let run_ms = started.elapsed().as_millis();

    let root = Bson::Document(explained.clone());
    let mut stages = Vec::new();
    let mut scans = Vec::new();
    if let Some(plan) = first_document(&root, "winningPlan") {
        plan_shape(&Bson::Document(plan.clone()), &mut stages, &mut scans);
    }
    let stats = first_document(&root, "executionStats")
        .cloned()
        .unwrap_or_default();
    let lookup = explained
        .get_array("stages")
        .ok()
        .and_then(|stages| {
            stages
                .iter()
                .filter_map(Bson::as_document)
                .find(|stage| stage.contains_key("$lookup"))
        })
        .cloned();
    let (lookup_keys, lookup_docs, lookup_indexes) = lookup.as_ref().map_or_else(
        || ("-".to_string(), "-".to_string(), "-".to_string()),
        |lookup| {
            (
                number(lookup, "totalKeysExamined").to_string(),
                number(lookup, "totalDocsExamined").to_string(),
                lookup
                    .get_array("indexesUsed")
                    .map(|used| {
                        used.iter()
                            .filter_map(Bson::as_str)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default(),
            )
        },
    );
    format!(
        "| {case} | {variant} | {} | {} | {} | {} | {} | {lookup_keys} | {lookup_docs} | {lookup_indexes} | {} | {explain_ms} | {run_ms} |",
        stages.join(">"),
        scans.join(" + "),
        number(&stats, "totalKeysExamined"),
        number(&stats, "totalDocsExamined"),
        number(&stats, "nReturned"),
        number(&stats, "executionTimeMillis"),
    )
}

const EXPLAIN_HEADER: &str = "| case | variant | winning plan | index scans (bounds, tenant/type omitted) | keys | docs | rows out of the match (into $lookup) | $lookup keys | $lookup docs | $lookup indexes | executionTimeMillis | explain wall ms | run wall ms |\n|---|---|---|---|---:|---:|---:|---:|---:|---|---:|---:|---:|";

/// `hidden` on the index `name` of `search_index`.
async fn hide_index(db: &mongodb::Database, name: &str, hidden: bool) {
    db.run_command(doc! {
        "collMod": "search_index",
        "index": { "name": name, "hidden": hidden },
    })
    .await
    .unwrap();
}

/// #3438 measurement harness: would a re-keyed tuple index make the coverage
/// check cheap? Seeds the tenant of [`composite_coverage_check_bench`]
/// (`HFS_TEST_COVERAGE_BENCH_ROWS`, default 100,000 coded Observations) and a
/// second tenant with 10,000 text-only and 10,000 coded Observations, captures
/// the check's real pipeline and the tuple path's real read from the profiler,
/// then creates `idx_search_composite_tuple_qty_v2`: the key pattern of
/// `idx_search_composite_tuple_qty`, partial on `composite_group` and
/// `value_quantity_value` instead of `tuple_code`, so an unstamped quantity
/// row is a null-`tuple_code` key. Since generation 9 that candidate is the
/// catalog's index, so the harness creates generation 6's index beside it
/// instead, and replays the tuple read without the `composite_group` guard
/// (as generation 8 planned it). Prints `executionStats` explains of the
/// check (unhinted, hinted to the old quantity index, hinted to the candidate)
/// on the clean tenant, after unstamping 1 and 10,000 resources, and on the
/// text-only tenant; explains of the tuple read with each index; and the
/// index sizes.
///
/// ```text
/// HFS_TEST_COVERAGE_BENCH_ROWS=100000 \
///   cargo test -p helios-persistence --features R4,mongodb --test mongodb_tests \
///   composite_coverage_index_explain_bench -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "#3438 measurement harness; run with --ignored"]
async fn composite_coverage_index_explain_bench() {
    use std::time::Instant;

    let rows: usize = std::env::var("HFS_TEST_COVERAGE_BENCH_ROWS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000);
    let text_rows = 10_000;
    let Some(backend) = create_backend_with_auto_check("composite_coverage_index_explain").await
    else {
        eprintln!("{SKIP}");
        return;
    };
    let clean = "coverage-explain-clean";
    let text = "coverage-explain-text";
    let tenant = create_tenant(clean);
    let started = Instant::now();
    seed_bench_observations(&backend, &tenant, 0..rows, false).await;
    let text_tenant = create_tenant(text);
    seed_bench_observations(&backend, &text_tenant, 0..text_rows, true).await;
    seed_bench_observations(&backend, &text_tenant, 0..text_rows, false).await;
    eprintln!("seeded in {:?}", started.elapsed());

    let db = raw_db(&backend).await;
    let search_index = db.collection::<Document>("search_index");
    for t in [clean, text] {
        let filter = doc! {
            "tenant_id": t,
            "value_quantity_value": { "$exists": true },
            "composite_group": { "$exists": true },
        };
        let params = search_index
            .distinct("param_name", filter.clone())
            .await
            .unwrap();
        let total = search_index.count_documents(filter.clone()).await.unwrap();
        let mut unstamped_filter = filter;
        unstamped_filter.insert("tuple_code", doc! { "$exists": false });
        let unstamped = search_index
            .count_documents(unstamped_filter)
            .await
            .unwrap();
        println!(
            "tenant {t}: composite quantity rows {total}, without tuple_code {unstamped}, param_name {params:?}"
        );
    }

    // The check's real pipeline, from the search that starts it.
    let (_, operations) = profiled(&db, async {
        let ids = found(&backend, &tenant, "c-7$gt100").await;
        backend.wait_for_composite_coverage_checks().await;
        ids
    })
    .await;
    assert_eq!(
        markers(&backend).await,
        vec![format!("{clean}|{MARKER_LAYOUT}")]
    );
    let check_pipeline = coverage_check_reads(&operations, clean)
        .into_iter()
        .map(command_of)
        .find(|command| {
            command
                .get_array("pipeline")
                .ok()
                .and_then(|pipeline| pipeline.first())
                .and_then(Bson::as_document)
                .and_then(|stage| stage.get_document("$match").ok())
                .is_some_and(|filter| filter.get_str("resource_type") == Ok("Observation"))
        })
        .expect("the check read Observation")
        .get_array("pipeline")
        .unwrap()
        .clone();
    println!("check pipeline: {}", Bson::Array(check_pipeline.clone()));

    // The tuple path's real read, from a search of the marked tenant.
    let (_, operations) = profiled(&db, found(&backend, &tenant, "c-7$gt100")).await;
    let tuple_read = operations
        .iter()
        .map(command_of)
        .find(|command| mentions_tuple_code(&Bson::Document((*command).clone())))
        .expect("a read filtered on tuple_code")
        .clone();
    let mut tuple_command = Document::new();
    for (key, value) in &tuple_read {
        if matches!(
            key.as_str(),
            "find"
                | "filter"
                | "sort"
                | "projection"
                | "limit"
                | "skip"
                | "aggregate"
                | "pipeline"
                | "cursor"
                | "collation"
                | "let"
                | "hint"
        ) {
            tuple_command.insert(key.clone(), value.clone());
        }
    }
    // Generation 9 adds the `composite_group` guard; replay generation 8's read.
    if let Ok(filter) = tuple_command.get_document_mut("filter") {
        filter.remove("composite_group");
    } else if let Some(Bson::Document(stage)) = tuple_command
        .get_array_mut("pipeline")
        .ok()
        .and_then(|pipeline| pipeline.first_mut())
        && let Ok(filter) = stage.get_document_mut("$match")
    {
        filter.remove("composite_group");
    }
    tuple_command.remove("hint");
    println!("tuple read: {tuple_command}");

    // The candidate is the generation-9 catalog index; build generation 6's
    // beside it for the comparison.
    let started = Instant::now();
    let reply = db
        .run_command(doc! {
            "createIndexes": "search_index",
            "indexes": [{
                "name": TUPLE_INDEX,
                "key": {
                    "tenant_id": 1, "resource_type": 1, "param_name": 1,
                    "tuple_code": 1, "value_quantity_value": 1, "resource_id": 1,
                },
                "partialFilterExpression": { "tuple_code": { "$exists": true } },
            }],
        })
        .await
        .unwrap();
    println!("created {TUPLE_INDEX} in {:?}: {reply}", started.elapsed());

    // Tuple read: the old index, then only the candidate (old one hidden),
    // as the planner writes it and with the candidate's two guards added.
    let with_guards = |mut command: Document| {
        let guards = doc! {
            "composite_group": { "$exists": true },
            "value_quantity_value": { "$exists": true },
        };
        if let Ok(filter) = command.get_document_mut("filter") {
            for (key, value) in guards {
                filter.entry(key).or_insert(value);
            }
        } else if let Some(Bson::Document(stage)) = command
            .get_array_mut("pipeline")
            .ok()
            .and_then(|pipeline| pipeline.first_mut())
            && let Ok(filter) = stage.get_document_mut("$match")
        {
            for (key, value) in guards {
                filter.entry(key).or_insert(value);
            }
        }
        command
    };
    let hinted = |mut command: Document, index: &str| {
        command.insert("hint", index);
        command
    };
    let mut table = vec![EXPLAIN_HEADER.to_string()];
    table.push(
        explain_row(
            &db,
            "tuple read",
            "old index, as planned",
            tuple_command.clone(),
        )
        .await,
    );
    table.push(
        explain_row(
            &db,
            "tuple read",
            "old index, hinted",
            hinted(tuple_command.clone(), TUPLE_INDEX),
        )
        .await,
    );
    hide_index(&db, TUPLE_INDEX, true).await;
    table.push(
        explain_row(
            &db,
            "tuple read",
            "old hidden, as planned (no guards)",
            tuple_command.clone(),
        )
        .await,
    );
    table.push(
        explain_row(
            &db,
            "tuple read",
            "old hidden, no guards, hinted candidate",
            hinted(tuple_command.clone(), CANDIDATE_TUPLE_INDEX),
        )
        .await,
    );
    let mut group_guard_only = tuple_command.clone();
    if let Ok(pipeline) = group_guard_only.get_array_mut("pipeline")
        && let Some(Bson::Document(stage)) = pipeline.first_mut()
        && let Ok(filter) = stage.get_document_mut("$match")
    {
        filter.insert("composite_group", doc! { "$exists": true });
    }
    table.push(
        explain_row(
            &db,
            "tuple read",
            "old hidden, + composite_group guard only",
            group_guard_only,
        )
        .await,
    );
    table.push(
        explain_row(
            &db,
            "tuple read",
            "old hidden, + guards",
            with_guards(tuple_command.clone()),
        )
        .await,
    );
    table.push(
        explain_row(
            &db,
            "tuple read",
            "old hidden, + guards, hinted candidate",
            hinted(with_guards(tuple_command.clone()), CANDIDATE_TUPLE_INDEX),
        )
        .await,
    );
    hide_index(&db, TUPLE_INDEX, false).await;

    // The check, per tenant state.
    let check = |t: &str| {
        let pipeline: Vec<Bson> = check_pipeline
            .iter()
            .map(|stage| retenant(stage, clean, t))
            .collect();
        doc! { "aggregate": "search_index", "pipeline": pipeline, "cursor": {} }
    };
    let check_rows = |case: String, command: Document| {
        let db = db.clone();
        async move {
            vec![
                explain_row(&db, &case, "unhinted", command.clone()).await,
                explain_row(
                    &db,
                    &case,
                    "hint old quantity index",
                    hinted(command.clone(), QUANTITY_INDEX),
                )
                .await,
                explain_row(
                    &db,
                    &case,
                    "hint candidate",
                    hinted(command, CANDIDATE_TUPLE_INDEX),
                )
                .await,
            ]
        }
    };
    table.extend(check_rows(format!("check, clean ({rows} coded)"), check(clean)).await);
    unstamp(&backend, clean, Some("b-00000000")).await;
    table.extend(
        check_rows(
            "check, clean + K=1 resource unstamped".to_string(),
            check(clean),
        )
        .await,
    );
    search_index
        .update_many(
            doc! { "tenant_id": clean, "resource_id": { "$lt": "b-00010000" } },
            doc! { "$unset": { "tuple_code": "" } },
        )
        .await
        .unwrap();
    table.extend(
        check_rows(
            "check, clean + K=10,000 resources unstamped".to_string(),
            check(clean),
        )
        .await,
    );
    table.extend(
        check_rows(
            format!("check, {text_rows} text-only + {text_rows} coded"),
            check(text),
        )
        .await,
    );
    println!("{}", table.join("\n"));

    // Index sizes and key counts. Both rebuilt in one pass on the final data
    // (after the unstamping above), then a checkpoint, so neither carries the
    // other's update history.
    let specs: Vec<mongodb::IndexModel> = search_index
        .list_indexes()
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .filter(|index| {
            index
                .options
                .as_ref()
                .and_then(|o| o.name.as_deref())
                .is_some_and(|name| name == TUPLE_INDEX || name == CANDIDATE_TUPLE_INDEX)
        })
        .collect();
    assert_eq!(specs.len(), 2);
    for spec in specs {
        let name = spec.options.as_ref().unwrap().name.clone().unwrap();
        search_index.drop_index(name).await.unwrap();
        search_index.create_index(spec).await.unwrap();
    }
    raw_test_client(&backend.config().connection_string)
        .await
        .unwrap()
        .database("admin")
        .run_command(doc! { "fsync": 1 })
        .await
        .unwrap();
    let stats: Vec<Document> = search_index
        .aggregate(vec![doc! { "$collStats": { "storageStats": {} } }])
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let sizes = stats[0]
        .get_document("storageStats")
        .unwrap()
        .get_document("indexSizes")
        .unwrap();
    let validated = db
        .run_command(doc! { "validate": "search_index" })
        .await
        .unwrap();
    let keys = validated.get_document("keysPerIndex").unwrap();
    println!("| index | bytes | keys |\n|---|---:|---:|");
    for name in [TUPLE_INDEX, CANDIDATE_TUPLE_INDEX, QUANTITY_INDEX] {
        println!(
            "| {name} | {} | {} |",
            number(sizes, name),
            number(keys, name)
        );
    }
    search_index.drop_index(TUPLE_INDEX).await.unwrap();
}
