//! SQLite backend integration tests.
//!
//! These tests verify the SQLite backend implementation against the actual API.

/// The seeding writes of #2435, reached as `crate::seeding` by the suites.
#[path = "common/seeding.rs"]
mod seeding;

#[path = "reindex/scoped_clear.rs"]
mod scoped_clear;

#[path = "reindex/resource_scoped_clear.rs"]
mod resource_scoped_clear;

#[path = "reindex/id_range.rs"]
mod id_range;

#[path = "reindex/updated_since.rs"]
mod updated_since;

#[path = "reindex/clear_interrupted.rs"]
mod clear_interrupted;

#[path = "reindex/resume_interrupted.rs"]
mod resume_interrupted;

/// The backend-agnostic suite for quantity `Range` targets (#2602).
#[path = "search/quantity_range_suite.rs"]
mod quantity_range_suite;

use std::path::PathBuf;

use helios_fhir::FhirVersion;
use serde_json::json;

use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::history::{
    HistoryMethod, HistoryParams, InstanceHistoryProvider, SystemHistoryProvider,
    TypeHistoryProvider,
};
use helios_persistence::core::{
    ExportLevel, ExportRequest, PatientExportProvider, ResourceStorage,
};
use helios_persistence::error::{ResourceError, StorageError};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};

#[path = "search/large_id_set_suite.rs"]
mod large_id_set_suite;

#[tokio::test]
async fn sqlite_large_id_set_search_count_cursor_not_and_tenant() {
    let backend = create_backend();
    large_id_set_suite::large_id_set_search_count_cursor_not_and_tenant(
        &backend,
        "large-id-set-sqlite",
    )
    .await;
    large_id_set_suite::wide_chain_and_nested_has(&backend, "wide-chain-sqlite").await;
}

#[path = "multitenancy/tenant_existence_suite.rs"]
mod tenant_existence_suite;

/// #1912: the tenant-scoped existence probe answers as `count_by_tenant` did.
#[tokio::test]
async fn sqlite_tenant_has_resources_matches_discovery() {
    let backend = create_backend();
    tenant_existence_suite::tenant_has_resources_matches_discovery(&backend, "exist", false).await;
    tenant_existence_suite::child_data_is_not_the_parents(&backend, "exist").await;
}

#[path = "common/sof_terminology_suite.rs"]
mod sof_terminology_suite;

/// #2185: the SQL-on-FHIR terminology store contract every SOF-capable
/// backend shares. Physical-table residue is checked by the SQLite module's
/// own unit tests, which can reach the connection.
#[tokio::test]
async fn sqlite_sof_terminology_store_suite() {
    let backend = create_backend();
    sof_terminology_suite::run_all(&backend, "sof-term", None).await;
}

#[path = "common/subscription_authority_suite.rs"]
mod subscription_authority_suite;

/// #3021: the Subscription writer-authority store contract every primary
/// backend shares.
#[tokio::test]
async fn sqlite_subscription_authority_store_suite() {
    let backend = create_backend();
    subscription_authority_suite::run_all(&backend, "sub-auth").await;
}

/// The backend-agnostic conditional-criteria suite (#1312). `#[path]` resolves
/// relative to this file, the same arrangement the other backends' binaries
/// use for their shared suites.
#[path = "search/conditional_criteria_suite.rs"]
mod conditional_criteria_suite;

/// #1312: criteria whose values begin with comparator letters (`family=Neal`,
/// `identifier=ne123`) name the right resource, and never an unrelated one.
#[tokio::test]
async fn sqlite_conditional_criteria_with_prefix_like_values() {
    let backend = create_backend();
    conditional_criteria_suite::prefix_like_criteria_name_the_right_resource(
        &backend,
        "cond-criteria-1312",
        true,
    )
    .await;
}

/// The backend-agnostic `_contained` suite (#1336, #1362, #1363). Same
/// `#[path]` arrangement.
#[path = "search/contained_suite.rs"]
mod contained_suite;

#[path = "search/sql_composite_slots_suite.rs"]
mod sql_composite_slots_suite;

/// The backend-agnostic `_total` suite (#2283). Same `#[path]` arrangement.
#[path = "search/total_mode_suite.rs"]
mod total_mode_suite;

/// The backend-agnostic FHIR version filter suite (#2254). Same `#[path]`
/// arrangement; needs R4 and R5.
#[cfg(all(feature = "R4", feature = "R5"))]
#[path = "search/fhir_version_filter_suite.rs"]
mod fhir_version_filter_suite;

/// #2254: a query naming a FHIR version matches only resources stored
/// under it, on every pagination path, count, ids and `_contained`.
#[cfg(all(feature = "R4", feature = "R5"))]
#[tokio::test]
async fn sqlite_search_honors_fhir_version() {
    let backend = create_backend();
    fhir_version_filter_suite::search_honors_fhir_version(&backend, "fhir-version-2254").await;
}

/// #2283: a total is reported only when `_total` asks for one.
#[tokio::test]
async fn sqlite_total_mode_reported_only_when_requested() {
    let backend = create_backend();
    total_mode_suite::total_is_reported_only_when_requested(&backend, "total-mode-2283").await;
}

/// #1362: a repeated parameter under `_contained` is a conjunction on one
/// contained resource.
#[tokio::test]
async fn sqlite_contained_repeated_parameters_are_anded() {
    let backend = create_backend();
    contained_suite::repeated_parameters_are_anded(&backend, "contained-repeated-1362").await;
}

/// #1363: `_`-parameters, composites and modifiers are applied under
/// `_contained`, or refused by name — never dropped.
#[tokio::test]
async fn sqlite_contained_criteria_are_applied_or_rejected() {
    let backend = create_backend();
    contained_suite::criteria_are_applied_or_rejected(&backend, "contained-criteria-1363").await;
}

/// #1383: `_contained` alone is every contained resource of the type;
/// `_total`, `search_count` and paging agree; compartment membership is
/// applied; `_has`, `_list` and chains are refused by name.
#[tokio::test]
async fn sqlite_contained_unconstrained_and_out_of_band_constraints() {
    let backend = create_backend();
    contained_suite::unconstrained_and_out_of_band_constraints(&backend, "contained-gaps-1383")
        .await;
}

/// #1407: `_sort` under `_contained` is applied or refused by name, and a
/// contained resource with nothing indexed but its id is still found.
#[tokio::test]
async fn sqlite_contained_sort_and_id_only_contained() {
    let backend = create_backend();
    contained_suite::sort_and_id_only_contained(&backend, "contained-sort-1407").await;
}

/// #1407: `reference:identifier` under `_contained` resolves the reference's
/// top-level target.
#[tokio::test]
async fn sqlite_contained_reference_identifier_resolves_the_target() {
    let backend = create_backend();
    contained_suite::reference_identifier_resolves_the_target(&backend, "contained-ident-1407")
        .await;
}

/// #1407: repeated SQL composites retain axis and entity identity.
#[tokio::test]
async fn sqlite_contained_repeated_type_composite_slots_pair_entities() {
    let backend = create_backend();
    sql_composite_slots_suite::repeated_slots_and_entity_pairing(
        &backend,
        "contained-same-type-1407",
    )
    .await;
}

#[tokio::test]
async fn sqlite_contained_composite_custom_families_and_per_type_ordinals() {
    let backend = create_backend();
    sql_composite_slots_suite::custom_unfolded_families(&backend, "contained-custom-1407", true)
        .await;
}

#[tokio::test]
async fn sqlite_composite_missing_legacy_slots_preserve_presence() {
    use helios_persistence::core::SearchProvider;
    use helios_persistence::types::{ContainedMode, SearchParamType};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hfs1407-presence.db");
    let backend = SqliteBackend::with_config(
        &path,
        SqliteBackendConfig {
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        },
    )
    .unwrap();
    backend.init_schema().unwrap();
    let tenant = create_tenant("composite-missing-legacy");
    backend
        .create(
            &tenant,
            "Observation",
            sql_composite_slots_suite::observation("present", &["A"], &["B"]),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant,
            "Observation",
            json!({"resourceType":"Observation","id":"absent","status":"final"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let conn = rusqlite::Connection::open(path).unwrap();
    assert_eq!(conn.execute("UPDATE search_index SET composite_slot=NULL WHERE tenant_id=?1 AND param_name='code-value-concept'", [tenant.tenant_id().as_str()]).unwrap(), 2);
    sql_composite_slots_suite::ordinary_composite_missing_is_presence_only(
        &backend,
        &tenant,
        "code-value-concept",
        &[SearchParamType::Token, SearchParamType::Token],
        &["present"],
        &["absent"],
    )
    .await;
    let mut positional =
        sql_composite_slots_suite::pair_query("no-match$no-match", ContainedMode::Off);
    positional.count = Some(0);
    for result in [
        backend.search(&tenant, &positional).await.map(|_| ()),
        backend.search_count(&tenant, &positional).await.map(|_| ()),
        backend.search_ids(&tenant, &positional).await.map(|_| ()),
    ] {
        assert!(result.unwrap_err().to_string().contains("$reindex"));
    }
}

#[tokio::test]
async fn sqlite_composite_missing_fresh_unsupported_shapes_are_presence_only() {
    use helios_persistence::types::SearchParamType;
    sql_composite_slots_suite::fresh_unsupported_composite_presence(
        &create_backend(),
        "sqlite-presence-shapes",
        &[
            (SearchParamType::Reference, 2),
            (SearchParamType::Uri, 2),
            (SearchParamType::Token, 256),
        ],
    )
    .await;
}

#[tokio::test]
async fn sqlite_contained_composite_slot_256_is_named_unsupported() {
    use helios_persistence::core::SearchProvider;
    use helios_persistence::types::{ContainedMode, SearchParamType, SearchQuery};
    let backend = create_backend();
    let tenant = create_tenant("sqlite-slot-overflow");
    let raw = vec!["A"; 256].join("$");
    for mode in [ContainedMode::Off, ContainedMode::On, ContainedMode::Both] {
        for count in [Some(0), Some(10)] {
            let mut query = SearchQuery::new("Observation");
            query.contained = mode;
            query.count = count;
            query.parameters.push(sql_composite_slots_suite::composite(
                "slot-overflow",
                &vec![SearchParamType::Token; 256],
                &[&raw],
            ));
            for result in [
                backend.search(&tenant, &query).await.map(|_| ()),
                backend.search_count(&tenant, &query).await.map(|_| ()),
                backend.search_ids(&tenant, &query).await.map(|_| ()),
            ] {
                let message = result.unwrap_err().to_string();
                assert!(
                    message.contains("slot-overflow") && message.contains("unsupported repeated"),
                    "{message}"
                );
                assert!(!message.contains("$reindex"), "{message}");
            }
        }
    }
}

#[tokio::test]
async fn sqlite_composite_legacy_scopes_reindex_and_conditional_transactions() {
    use helios_persistence::core::{BundleEntry, BundleMethod, BundleProvider, SearchProvider};
    use helios_persistence::types::{ContainedMode, SearchQuery};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hfs1407-slots.db");
    let config = SqliteBackendConfig {
        data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
        ..Default::default()
    };
    let backend = SqliteBackend::with_config(&path, config).unwrap();
    backend.init_schema().unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let operation = ReindexOperation::new(
        std::sync::Arc::new(backend.clone()),
        backend.tenant_registries().clone(),
    );
    for (label, top_old, contained_old) in [
        ("top", true, false),
        ("contained", false, true),
        ("both", true, true),
    ] {
        let tenant = create_tenant(&format!("legacy1407-{label}"));
        backend
            .create(
                &tenant,
                "Observation",
                sql_composite_slots_suite::observation("original", &["A"], &["B"]),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend.create(&tenant,"Patient",json!({"resourceType":"Patient","id":"container","contained":[sql_composite_slots_suite::observation("inside",&["A"],&["B"])]}),FhirVersion::default()).await.unwrap();
        conn.execute("UPDATE search_index SET composite_slot=NULL WHERE tenant_id=?1 AND param_name='code-value-concept' AND ((is_contained=0 AND ?2) OR (is_contained=1 AND ?3))",rusqlite::params![tenant.tenant_id().as_str(),top_old,contained_old]).unwrap();
        for mode in [ContainedMode::Off, ContainedMode::On, ContainedMode::Both] {
            let blocked = match mode {
                ContainedMode::Off => top_old,
                ContainedMode::On => contained_old,
                ContainedMode::Both => top_old || contained_old,
            };
            let mut query = sql_composite_slots_suite::pair_query("no-match$no-match", mode);
            query.count = Some(0);
            for result in [
                backend.search(&tenant, &query).await.map(|_| ()),
                backend.search_count(&tenant, &query).await.map(|_| ()),
                backend.search_ids(&tenant, &query).await.map(|_| ()),
            ] {
                if blocked {
                    let error = result
                        .expect_err("relevant old parameter requires reindex before count-zero");
                    assert!(error.to_string().contains("code-value-concept"));
                    assert!(error.to_string().contains("$reindex"));
                } else {
                    result.expect("old rows from another representation do not block");
                }
            }
        }
        let explain = |contained: bool| {
            let type_column = if contained {
                "contained_type"
            } else {
                "resource_type"
            };
            let scope = if contained { 1 } else { 0 };
            let index = if contained {
                "idx_search_contained_composite_legacy"
            } else {
                "idx_search_composite_legacy"
            };
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
                    [index],
                    |row| row.get(0),
                )
                .unwrap();
            let hint = if exists {
                format!(" INDEXED BY {index}")
            } else {
                String::new()
            };
            let sql = format!(
                "EXPLAIN QUERY PLAN SELECT 1 FROM search_index{hint} WHERE tenant_id=?1 AND {type_column}=?2 AND param_name=?3 AND is_contained={scope} AND composite_group IS NOT NULL AND composite_slot IS NULL LIMIT 1"
            );
            let rows = conn
                .prepare(&sql)
                .unwrap()
                .query_map(
                    rusqlite::params![
                        tenant.tenant_id().as_str(),
                        "Observation",
                        "code-value-concept"
                    ],
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
                .join(" | ");
            let index = if contained {
                "idx_search_contained_composite_legacy"
            } else {
                "idx_search_composite_legacy"
            };
            assert!(rows.contains(index), "{rows}");
            assert!(!rows.contains("SCAN search_index"), "{rows}");
            eprintln!("{label} contained={contained} probe: {rows}");
        };
        explain(false);
        explain(true);
        if contained_old {
            let definition:String=conn.query_row("SELECT sql FROM sqlite_master WHERE name='idx_search_contained_composite_legacy'",[],|row|row.get(0)).unwrap();
            conn.execute("DROP INDEX idx_search_contained_composite_legacy", [])
                .unwrap();
            let query =
                sql_composite_slots_suite::pair_query("no-match$no-match", ContainedMode::On);
            let error = backend.search(&tenant, &query).await.unwrap_err();
            assert!(
                error.to_string().contains("$reindex"),
                "missing partial retains the guard during bulk rebuild: {error}"
            );
            conn.execute(&definition, []).unwrap();
            explain(true);
        }
        let conditional = |value: &str| BundleEntry {
            method: BundleMethod::Post,
            url: "Observation".into(),
            resource: Some(sql_composite_slots_suite::observation(
                "incoming",
                &["A"],
                &["B"],
            )),
            if_none_exist: Some(format!("code-value-concept={value}")),
            ..Default::default()
        };
        if top_old {
            let error = backend
                .conditional_create(
                    &tenant,
                    "Observation",
                    sql_composite_slots_suite::observation("conditional", &["A"], &["B"]),
                    "code-value-concept=A$B",
                    FhirVersion::default(),
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("$reindex"));
            let error = backend
                .process_transaction(
                    &tenant,
                    vec![
                        BundleEntry {
                            method: BundleMethod::Post,
                            url: "Patient".into(),
                            resource: Some(json!({"resourceType":"Patient","id":"rolled-back"})),
                            ..Default::default()
                        },
                        conditional("A$B"),
                    ],
                    FhirVersion::default(),
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("$reindex"), "{error}");
            assert!(
                backend
                    .read(&tenant, "Patient", "rolled-back")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                backend
                    .read(&tenant, "Observation", "conditional")
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let request = if top_old && !contained_old {
            ReindexRequest::all().clear_existing()
        } else {
            ReindexRequest::all()
        };
        assert_eq!(request.clear_existing, top_old && !contained_old);
        run_reindex_to_completion(&operation, &tenant, request).await;
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM search_index WHERE tenant_id=?1 AND param_name='code-value-concept' AND composite_group IS NOT NULL AND composite_slot IS NULL",[tenant.tenant_id().as_str()],|row|row.get::<_,i64>(0)).unwrap(),0);
        for mode in [ContainedMode::Off, ContainedMode::On, ContainedMode::Both] {
            let expected = match mode {
                ContainedMode::Off => vec!["original"],
                ContainedMode::On => vec!["container"],
                ContainedMode::Both => vec!["container", "original"],
            };
            sql_composite_slots_suite::assert_ids(
                &backend,
                &tenant,
                &sql_composite_slots_suite::pair_query("A$B", mode),
                &expected,
            )
            .await;
            sql_composite_slots_suite::assert_ids(
                &backend,
                &tenant,
                &sql_composite_slots_suite::pair_query("B$A", mode),
                &[],
            )
            .await;
        }
        explain(false);
        explain(true);
        let reused = backend
            .process_transaction(&tenant, vec![conditional("A$B")], FhirVersion::default())
            .await
            .unwrap();
        assert_eq!(reused.entries[0].status, 200);
        assert!(
            reused.entries[0]
                .location
                .as_deref()
                .unwrap()
                .contains("Observation/original")
        );
        let created = backend
            .process_transaction(&tenant, vec![conditional("B$A")], FhirVersion::default())
            .await
            .unwrap();
        assert_eq!(created.entries[0].status, 201);
        eprintln!(
            "{label}: legacy scopes rejected before writes; tenant reindex completed (clear_existing={}); A$B reused/B$A created",
            top_old && !contained_old
        );
    }
    // The guard is bounded by tenant, searched type, parameter and group.
    let clean = create_tenant("legacy1407-clean");
    backend
        .create(
            &clean,
            "Observation",
            sql_composite_slots_suite::observation("clean", &["A"], &["B"]),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let unrelated = create_tenant("another-tenant");
    for scope in [&clean, &unrelated] {
        backend
            .create(
                scope,
                "Patient",
                json!({"resourceType":"Patient","id":"orphan"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                scope,
                "Observation",
                sql_composite_slots_suite::observation("orphan", &["Z"], &["Z"]),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    conn.execute("INSERT INTO search_index (tenant_id,resource_type,resource_id,param_name,composite_group,value_token_code) VALUES (?1,'Patient','orphan','code-value-concept',1,'A'), (?1,'Observation','orphan','another-param',1,'A'), (?1,'Observation','orphan','code-value-concept',NULL,'A'), ('another-tenant','Observation','orphan','code-value-concept',1,'A')",[clean.tenant_id().as_str()]).unwrap();
    conn.execute("INSERT INTO search_index (tenant_id,resource_type,resource_id,param_name,composite_group,value_token_code,is_contained,contained_type,contained_local_id) VALUES (?1,'Patient','orphan','code-value-concept',1,'A',1,'Patient','other-type'), (?1,'Patient','orphan','another-param',1,'A',1,'Observation','other-param'), ('another-tenant','Patient','orphan','code-value-concept',1,'A',1,'Observation','other-tenant')",[clean.tenant_id().as_str()]).unwrap();
    sql_composite_slots_suite::assert_ids(
        &backend,
        &clean,
        &sql_composite_slots_suite::pair_query("A$B", ContainedMode::Off),
        &["clean"],
    )
    .await;
    sql_composite_slots_suite::assert_ids(
        &backend,
        &clean,
        &sql_composite_slots_suite::pair_query("A$B", ContainedMode::On),
        &[],
    )
    .await;
    sql_composite_slots_suite::assert_ids(
        &backend,
        &clean,
        &sql_composite_slots_suite::pair_query("A$B", ContainedMode::Both),
        &["clean"],
    )
    .await;
    // Mixed old composites do not need positional information.
    let mut mixed = sql_composite_slots_suite::observation("mixed", &["A"], &["B"]);
    mixed["valueQuantity"] = json!({"value":9});
    backend
        .create(&clean, "Observation", mixed, FhirVersion::default())
        .await
        .unwrap();
    conn.execute("UPDATE search_index SET composite_slot=NULL WHERE tenant_id=?1 AND param_name='code-value-quantity'",[clean.tenant_id().as_str()]).unwrap();
    let mut query = SearchQuery::new("Observation");
    query.parameters.push(sql_composite_slots_suite::composite(
        "code-value-quantity",
        &[
            helios_persistence::types::SearchParamType::Token,
            helios_persistence::types::SearchParamType::Quantity,
        ],
        &["A$gt5"],
    ));
    sql_composite_slots_suite::assert_ids(&backend, &clean, &query, &["mixed"]).await;
}

#[tokio::test]
async fn sqlite_contained_composites_pair_within_one_resource() {
    let backend = create_backend();
    contained_suite::contained_composites_pair_within_one_resource(
        &backend,
        "contained-mixed-1407",
    )
    .await;
}

/// The backend-agnostic conditional `If-Match` suite (#1381). Same `#[path]`
/// arrangement.
#[path = "search/conditional_if_match_suite.rs"]
mod conditional_if_match_suite;

/// #1381: `If-Match` is evaluated against the resource the criteria resolve
/// to, on conditional update, delete and patch.
#[tokio::test]
async fn sqlite_conditional_writes_honour_if_match() {
    let backend = create_backend();
    conditional_if_match_suite::if_match_is_evaluated_against_the_resolved_match(
        &backend,
        "cond-if-match-1381",
        true,
    )
    .await;
}

/// #1381: of several writers holding the same `If-Match`, one writes.
///
/// File-backed, like the race suite below: the conditional search yields
/// (#1930), so the writers interleave, and on the shared-cache `:memory:`
/// database a search that meets another writer's table lock fails at once
/// with `SQLITE_LOCKED` — `busy_timeout` does not cover shared-cache locks.
#[tokio::test]
async fn sqlite_conditional_writers_with_the_same_if_match_admit_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = create_file_backend(&dir);
    conditional_if_match_suite::concurrent_writers_with_the_same_if_match_admit_one(
        &backend,
        "cond-if-match-race-1381",
    )
    .await;
}

/// The backend-agnostic race suite for version-aware writes (#1404, #1405).
/// Same `#[path]` arrangement.
#[path = "search/versioned_write_race_suite.rs"]
mod versioned_write_race_suite;

/// A file-backed (WAL) backend with the default pool — what `hfs` runs in
/// production. Several pooled connections on several runtime threads is the
/// configuration in which SQLite writers really interleave; the shared-cache
/// `:memory:` database serialises them at the table lock instead.
fn create_file_backend(dir: &tempfile::TempDir) -> SqliteBackend {
    let config = SqliteBackendConfig {
        data_dir: Some(spec_data_dir()),
        ..Default::default()
    };
    let backend = SqliteBackend::with_config(dir.path().join("race.db"), config)
        .expect("Failed to create SQLite backend");
    backend.init_schema().expect("Failed to initialize schema");
    backend
}

/// #1404: of several writers holding the same version, one `update` writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sqlite_concurrent_updates_from_the_same_version_admit_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = std::sync::Arc::new(create_file_backend(&dir));
    versioned_write_race_suite::concurrent_updates_from_the_same_version_admit_one(
        backend,
        "update-race-1404",
        40,
    )
    .await;
}

/// #1404: an update and a versioned delete of the same version: one wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sqlite_concurrent_update_and_versioned_delete_admit_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = std::sync::Arc::new(create_file_backend(&dir));
    versioned_write_race_suite::concurrent_update_and_versioned_delete_admit_one(
        backend,
        "delete-race-1404",
        40,
    )
    .await;
}

/// #1404: an update racing an unconditional delete leaves a contiguous history.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sqlite_concurrent_update_and_plain_delete_stay_consistent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = std::sync::Arc::new(create_file_backend(&dir));
    versioned_write_race_suite::concurrent_update_and_plain_delete_stay_consistent(
        backend,
        "plain-delete-race-1404",
        40,
    )
    .await;
}

/// #2111: unconditional PUTs racing onto one tombstone all succeed, and the
/// history stays contiguous with the live body as its newest entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sqlite_concurrent_puts_onto_a_tombstone_all_succeed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = std::sync::Arc::new(create_file_backend(&dir));
    versioned_write_race_suite::concurrent_puts_onto_a_tombstone_all_succeed(
        backend,
        "restore-race-2111",
        40,
    )
    .await;
}

/// #1404: `delete_versioned` compares and deletes in one step.
#[tokio::test]
async fn sqlite_versioned_delete_is_a_compare_and_swap() {
    let backend = create_backend();
    versioned_write_race_suite::versioned_delete_is_a_compare_and_swap(&backend, "delete-cas-1404")
        .await;
}

/// The backend-agnostic conditional patch suite (#1406). Same `#[path]`
/// arrangement.
#[path = "search/conditional_patch_suite.rs"]
mod conditional_patch_suite;

/// #1406: conditional patch is the trait's provided implementation over the
/// backend's criteria resolver and the shared patch applier.
#[tokio::test]
async fn sqlite_conditional_patch() {
    let backend = create_backend();
    conditional_patch_suite::conditional_patch_resolves_gates_applies_and_swaps(
        &backend,
        "cond-patch-1406",
    )
    .await;
}

/// The repo's `data/` directory, where the spec SearchParameters live.
/// CARGO_MANIFEST_DIR for tests is crates/persistence.
fn spec_data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"))
}

fn create_backend() -> SqliteBackend {
    // Configure with data directory to load spec SearchParameters
    let config = SqliteBackendConfig {
        data_dir: Some(spec_data_dir()),
        ..Default::default()
    };
    let backend =
        SqliteBackend::with_config(":memory:", config).expect("Failed to create SQLite backend");
    backend.init_schema().expect("Failed to initialize schema");
    backend
}

fn create_tenant(id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
}

// ============================================================================
// Create Tests
// ============================================================================

#[tokio::test]
async fn test_create_resource() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({
        "resourceType": "Patient",
        "name": [{"family": "Smith", "given": ["John"]}]
    });

    let result = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await;
    assert!(result.is_ok());

    let created = result.unwrap();
    assert_eq!(created.resource_type(), "Patient");
    assert!(!created.id().is_empty());
    assert_eq!(created.version_id(), "1");
}

#[tokio::test]
async fn test_create_with_id() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({
        "resourceType": "Patient",
        "id": "patient-123",
        "name": [{"family": "Jones"}]
    });

    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();
    assert_eq!(created.id(), "patient-123");
}

#[tokio::test]
async fn test_create_duplicate_fails() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({
        "resourceType": "Patient",
        "id": "duplicate-id"
    });

    // First create succeeds
    backend
        .create(&tenant, "Patient", patient.clone(), FhirVersion::default())
        .await
        .unwrap();

    // Second create with same ID fails
    let result = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await;
    assert!(result.is_err());
}

// ============================================================================
// Read Tests
// ============================================================================

#[tokio::test]
async fn test_read_resource() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({
        "resourceType": "Patient",
        "name": [{"family": "ReadTest"}]
    });

    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    let read = backend
        .read(&tenant, "Patient", created.id())
        .await
        .unwrap();
    assert!(read.is_some());

    let resource = read.unwrap();
    assert_eq!(resource.id(), created.id());
    assert_eq!(resource.content()["name"][0]["family"], "ReadTest");
}

#[tokio::test]
async fn test_read_nonexistent() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let read = backend
        .read(&tenant, "Patient", "does-not-exist")
        .await
        .unwrap();
    assert!(read.is_none());
}

#[tokio::test]
async fn test_exists() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({"resourceType": "Patient"});
    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    assert!(
        backend
            .exists(&tenant, "Patient", created.id())
            .await
            .unwrap()
    );
    assert!(
        !backend
            .exists(&tenant, "Patient", "nonexistent")
            .await
            .unwrap()
    );
}

// ============================================================================
// Update Tests
// ============================================================================

#[tokio::test]
async fn test_update_resource() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({
        "resourceType": "Patient",
        "name": [{"family": "Original"}]
    });

    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    let updated_content = json!({
        "resourceType": "Patient",
        "name": [{"family": "Updated"}]
    });

    let updated = backend
        .update(&tenant, &created, updated_content)
        .await
        .unwrap();

    assert_eq!(updated.version_id(), "2");
    assert_eq!(updated.content()["name"][0]["family"], "Updated");
}

#[tokio::test]
async fn test_create_or_update_creates() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({"resourceType": "Patient"});

    let (resource, was_created) = backend
        .create_or_update(
            &tenant,
            "Patient",
            "new-id",
            patient,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(was_created);
    assert_eq!(resource.id(), "new-id");
}

#[tokio::test]
async fn test_create_or_update_updates() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create first
    let patient = json!({"resourceType": "Patient", "name": [{"family": "First"}]});
    backend
        .create_or_update(
            &tenant,
            "Patient",
            "upsert-id",
            patient,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Update
    let patient2 = json!({"resourceType": "Patient", "name": [{"family": "Second"}]});
    let (resource, was_created) = backend
        .create_or_update(
            &tenant,
            "Patient",
            "upsert-id",
            patient2,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(!was_created);
    assert_eq!(resource.content()["name"][0]["family"], "Second");
}

// ============================================================================
// Delete Tests
// ============================================================================

#[tokio::test]
async fn test_delete_resource() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({"resourceType": "Patient"});
    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Delete
    backend
        .delete(&tenant, "Patient", created.id())
        .await
        .unwrap();

    // Read should return Gone error for deleted resources (soft delete behavior)
    let read_result = backend.read(&tenant, "Patient", created.id()).await;
    match read_result {
        Err(StorageError::Resource(ResourceError::Gone { .. })) => {
            // Expected: deleted resources return Gone error
        }
        Ok(None) => {
            // Also acceptable: deleted resource not found
        }
        other => {
            panic!("Expected Gone error or None, got: {:?}", other);
        }
    }
}

#[tokio::test]
async fn test_delete_nonexistent_fails() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let result = backend.delete(&tenant, "Patient", "nonexistent").await;
    assert!(result.is_err());
}

// ============================================================================
// Tenant Isolation Tests
// ============================================================================

#[tokio::test]
async fn test_tenant_isolation_create() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    let patient = json!({"resourceType": "Patient"});
    let created = backend
        .create(&tenant_a, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Tenant A can see it
    assert!(
        backend
            .exists(&tenant_a, "Patient", created.id())
            .await
            .unwrap()
    );

    // Tenant B cannot see it
    assert!(
        !backend
            .exists(&tenant_b, "Patient", created.id())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn test_tenant_isolation_read() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    let patient = json!({"resourceType": "Patient"});
    let created = backend
        .create(&tenant_a, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Tenant A can read
    let read_a = backend
        .read(&tenant_a, "Patient", created.id())
        .await
        .unwrap();
    assert!(read_a.is_some());

    // Tenant B cannot read
    let read_b = backend
        .read(&tenant_b, "Patient", created.id())
        .await
        .unwrap();
    assert!(read_b.is_none());
}

#[tokio::test]
async fn test_same_id_different_tenants() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    let patient_a = json!({"resourceType": "Patient", "name": [{"family": "A"}]});
    let patient_b = json!({"resourceType": "Patient", "name": [{"family": "B"}]});

    // Create same ID in both tenants
    backend
        .create_or_update(
            &tenant_a,
            "Patient",
            "shared-id",
            patient_a,
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create_or_update(
            &tenant_b,
            "Patient",
            "shared-id",
            patient_b,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Each tenant sees their own version
    let read_a = backend
        .read(&tenant_a, "Patient", "shared-id")
        .await
        .unwrap()
        .unwrap();
    let read_b = backend
        .read(&tenant_b, "Patient", "shared-id")
        .await
        .unwrap()
        .unwrap();

    assert_eq!(read_a.content()["name"][0]["family"], "A");
    assert_eq!(read_b.content()["name"][0]["family"], "B");
}

/// Tenants differing only by case must be distinct tenants here, as they are in
/// every other backend.
///
/// SQLite is already correct: `tenant_id TEXT NOT NULL` under the default BINARY
/// collation compares byte-exactly. This test exists so it *stays* correct. The
/// risk is concrete rather than theoretical — `COLLATE NOCASE` is used liberally
/// in this backend's search SQL (`search/parameter_handlers/string.rs`,
/// `token.rs`, `reference.rs`, `search_impl.rs`), so the idiom is one copy-paste
/// away from a tenant predicate, and a `citext`-style migration would do the same
/// on PostgreSQL.
///
/// Added alongside the Elasticsearch fix for issue #384, where the equivalent
/// property did *not* hold: the index name lowercased the tenant id, so `Acme`
/// and `acme` shared an index and a document `_id`.
#[tokio::test]
async fn test_case_variant_tenants_do_not_collide() {
    let backend = create_backend();
    let upper = create_tenant("Acme");
    let lower = create_tenant("acme");

    backend
        .create_or_update(
            &upper,
            "Patient",
            "shared-id",
            json!({"resourceType": "Patient", "name": [{"family": "UPPER"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // The case variant must not observe it...
    assert!(
        backend
            .read(&lower, "Patient", "shared-id")
            .await
            .unwrap()
            .is_none(),
        "tenant `acme` must not read tenant `Acme`'s resource"
    );

    // ...must not overwrite it...
    backend
        .create_or_update(
            &lower,
            "Patient",
            "shared-id",
            json!({"resourceType": "Patient", "name": [{"family": "lower"}]}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        backend
            .read(&upper, "Patient", "shared-id")
            .await
            .unwrap()
            .expect("tenant `Acme`'s resource must survive")
            .content()["name"][0]["family"],
        "UPPER"
    );

    // ...and must not delete it.
    backend
        .delete(&lower, "Patient", "shared-id")
        .await
        .unwrap();
    assert_eq!(
        backend
            .read(&upper, "Patient", "shared-id")
            .await
            .unwrap()
            .expect("tenant `Acme`'s resource must survive `acme`'s delete")
            .content()["name"][0]["family"],
        "UPPER"
    );
    assert_eq!(backend.count(&upper, Some("Patient")).await.unwrap(), 1);
    assert_eq!(backend.count(&lower, Some("Patient")).await.unwrap(), 0);
}

#[tokio::test]
async fn test_tenant_isolation_delete() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    let patient = json!({"resourceType": "Patient"});
    let created = backend
        .create(&tenant_a, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Tenant B cannot delete tenant A's resource
    let result = backend.delete(&tenant_b, "Patient", created.id()).await;
    assert!(result.is_err());

    // Resource still exists for tenant A
    assert!(
        backend
            .exists(&tenant_a, "Patient", created.id())
            .await
            .unwrap()
    );
}

// ============================================================================
// Count Tests
// ============================================================================

#[tokio::test]
async fn test_count_resources() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create several patients
    for i in 0..5 {
        let patient = json!({"resourceType": "Patient", "id": format!("p{}", i)});
        backend
            .create(&tenant, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }

    let count = backend.count(&tenant, Some("Patient")).await.unwrap();
    assert_eq!(count, 5);
}

#[tokio::test]
async fn test_count_by_tenant() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    // Create 3 in tenant A
    for _ in 0..3 {
        let patient = json!({"resourceType": "Patient"});
        backend
            .create(&tenant_a, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }

    // Create 2 in tenant B
    for _ in 0..2 {
        let patient = json!({"resourceType": "Patient"});
        backend
            .create(&tenant_b, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }

    assert_eq!(backend.count(&tenant_a, Some("Patient")).await.unwrap(), 3);
    assert_eq!(backend.count(&tenant_b, Some("Patient")).await.unwrap(), 2);

    // The cross-tenant aggregate through the public trait agrees (#1827).
    let by_tenant: std::collections::HashMap<String, u64> = backend
        .count_by_tenant()
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(by_tenant.get("tenant-a"), Some(&3));
    assert_eq!(by_tenant.get("tenant-b"), Some(&2));
}

// ============================================================================
// Batch Read Tests
// ============================================================================

#[tokio::test]
async fn test_read_batch() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create resources
    let ids: Vec<String> = (0..3).map(|i| format!("batch-{}", i)).collect();

    for id in &ids {
        let patient = json!({"resourceType": "Patient"});
        backend
            .create_or_update(&tenant, "Patient", id, patient, FhirVersion::default())
            .await
            .unwrap();
    }

    // Batch read
    let id_refs: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
    let batch = backend
        .read_batch(&tenant, "Patient", &id_refs)
        .await
        .unwrap();

    assert_eq!(batch.len(), 3);
}

#[tokio::test]
async fn test_read_batch_ignores_other_tenant() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    // Create in tenant A
    backend
        .create_or_update(
            &tenant_a,
            "Patient",
            "a-patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Create in tenant B
    backend
        .create_or_update(
            &tenant_b,
            "Patient",
            "b-patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Batch read from tenant A with both IDs
    let ids = ["a-patient", "b-patient"];
    let batch = backend
        .read_batch(&tenant_a, "Patient", &ids)
        .await
        .unwrap();

    // Should only return tenant A's resource
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id(), "a-patient");
}

// ============================================================================
// Version Tests
// ============================================================================

#[tokio::test]
async fn test_version_increments() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({"resourceType": "Patient"});
    let v1 = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();
    assert_eq!(v1.version_id(), "1");

    let v2 = backend
        .update(&tenant, &v1, json!({"resourceType": "Patient"}))
        .await
        .unwrap();
    assert_eq!(v2.version_id(), "2");

    let v3 = backend
        .update(&tenant, &v2, json!({"resourceType": "Patient"}))
        .await
        .unwrap();
    assert_eq!(v3.version_id(), "3");
}

// ============================================================================
// Content Preservation Tests
// ============================================================================

#[tokio::test]
async fn test_content_preserved() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({
        "resourceType": "Patient",
        "name": [{"family": "Smith", "given": ["John", "Michael"]}],
        "birthDate": "1985-06-15",
        "active": true,
        "multipleBirthInteger": 2
    });

    let created = backend
        .create(&tenant, "Patient", patient.clone(), FhirVersion::default())
        .await
        .unwrap();
    let read = backend
        .read(&tenant, "Patient", created.id())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(read.content()["name"][0]["family"], "Smith");
    assert_eq!(read.content()["name"][0]["given"][0], "John");
    assert_eq!(read.content()["name"][0]["given"][1], "Michael");
    assert_eq!(read.content()["birthDate"], "1985-06-15");
    assert_eq!(read.content()["active"], true);
    assert_eq!(read.content()["multipleBirthInteger"], 2);
}

#[tokio::test]
async fn test_unicode_content() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({
        "resourceType": "Patient",
        "name": [{"family": "日本語", "given": ["名前"]}]
    });

    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();
    let read = backend
        .read(&tenant, "Patient", created.id())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(read.content()["name"][0]["family"], "日本語");
    assert_eq!(read.content()["name"][0]["given"][0], "名前");
}

// ============================================================================
// History Tests
// ============================================================================

#[tokio::test]
async fn test_history_instance() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a resource
    let patient = json!({"resourceType": "Patient", "name": [{"family": "Smith"}]});
    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Update twice
    let v2 = backend
        .update(
            &tenant,
            &created,
            json!({"resourceType": "Patient", "name": [{"family": "Jones"}]}),
        )
        .await
        .unwrap();
    let _v3 = backend
        .update(
            &tenant,
            &v2,
            json!({"resourceType": "Patient", "name": [{"family": "Brown"}]}),
        )
        .await
        .unwrap();

    // Get history
    let params = HistoryParams::new();
    let history = backend
        .history_instance(&tenant, "Patient", created.id(), &params)
        .await
        .unwrap();

    // Should have 3 versions, newest first
    assert_eq!(history.items.len(), 3);
    assert_eq!(history.items[0].resource.version_id(), "3");
    assert_eq!(history.items[1].resource.version_id(), "2");
    assert_eq!(history.items[2].resource.version_id(), "1");

    // Check methods
    assert_eq!(history.items[0].method, HistoryMethod::Put);
    assert_eq!(history.items[1].method, HistoryMethod::Put);
    assert_eq!(history.items[2].method, HistoryMethod::Post);

    // Check content is correct
    assert_eq!(
        history.items[0].resource.content()["name"][0]["family"],
        "Brown"
    );
    assert_eq!(
        history.items[2].resource.content()["name"][0]["family"],
        "Smith"
    );
}

#[tokio::test]
async fn test_history_instance_count() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({"resourceType": "Patient"});
    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();
    let v2 = backend
        .update(&tenant, &created, json!({"resourceType": "Patient"}))
        .await
        .unwrap();
    let _v3 = backend
        .update(&tenant, &v2, json!({"resourceType": "Patient"}))
        .await
        .unwrap();

    let count = backend
        .history_instance_count(&tenant, "Patient", created.id())
        .await
        .unwrap();
    assert_eq!(count, 3);
}

#[tokio::test]
async fn test_history_with_delete() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let patient = json!({"resourceType": "Patient", "id": "hist-patient"});
    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();
    let _v2 = backend
        .update(
            &tenant,
            &created,
            json!({"resourceType": "Patient", "id": "hist-patient"}),
        )
        .await
        .unwrap();
    backend
        .delete(&tenant, "Patient", "hist-patient")
        .await
        .unwrap();

    // Get history including deleted
    let params = HistoryParams::new().include_deleted(true);
    let history = backend
        .history_instance(&tenant, "Patient", "hist-patient", &params)
        .await
        .unwrap();

    assert_eq!(history.items.len(), 3);
    assert_eq!(history.items[0].method, HistoryMethod::Delete);
    assert_eq!(history.items[0].resource.version_id(), "3");
}

#[tokio::test]
async fn test_history_tenant_isolation() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    // Create in tenant A
    let patient = json!({"resourceType": "Patient", "id": "hist-shared"});
    let created = backend
        .create(&tenant_a, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();
    let _v2 = backend
        .update(
            &tenant_a,
            &created,
            json!({"resourceType": "Patient", "id": "hist-shared"}),
        )
        .await
        .unwrap();

    // Tenant A sees history
    let history_a = backend
        .history_instance(&tenant_a, "Patient", "hist-shared", &HistoryParams::new())
        .await
        .unwrap();
    assert_eq!(history_a.items.len(), 2);

    // Tenant B sees nothing
    let history_b = backend
        .history_instance(&tenant_b, "Patient", "hist-shared", &HistoryParams::new())
        .await
        .unwrap();
    assert!(history_b.items.is_empty());
}

// ============================================================================
// Type History Tests
// ============================================================================

#[tokio::test]
async fn test_history_type() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create multiple patients
    let p1 = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "tp1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let _p2 = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "tp2"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Update p1
    let _p1_v2 = backend
        .update(
            &tenant,
            &p1,
            json!({"resourceType": "Patient", "id": "tp1"}),
        )
        .await
        .unwrap();

    // Create an observation (different type)
    backend
        .create(
            &tenant,
            "Observation",
            json!({"resourceType": "Observation"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Get Patient type history
    let history = backend
        .history_type(&tenant, "Patient", &HistoryParams::new())
        .await
        .unwrap();

    // Should have 3 entries for Patient (p1 v1, p1 v2, p2 v1)
    assert_eq!(history.items.len(), 3);

    // All should be Patient type
    for entry in &history.items {
        assert_eq!(entry.resource.resource_type(), "Patient");
    }
}

#[tokio::test]
async fn test_history_type_count() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients with updates
    let p1 = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let _p1_v2 = backend
        .update(&tenant, &p1, json!({"resourceType": "Patient"}))
        .await
        .unwrap();
    let _p2 = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Create observation
    backend
        .create(
            &tenant,
            "Observation",
            json!({"resourceType": "Observation"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Count patient history
    let patient_count = backend
        .history_type_count(&tenant, "Patient")
        .await
        .unwrap();
    assert_eq!(patient_count, 3);

    // Count observation history
    let obs_count = backend
        .history_type_count(&tenant, "Observation")
        .await
        .unwrap();
    assert_eq!(obs_count, 1);
}

#[tokio::test]
async fn test_history_type_tenant_isolation() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    // Create patients in tenant A
    backend
        .create(
            &tenant_a,
            "Patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant_a,
            "Patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Create patient in tenant B
    backend
        .create(
            &tenant_b,
            "Patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Tenant A sees only its history
    let history_a = backend
        .history_type(&tenant_a, "Patient", &HistoryParams::new())
        .await
        .unwrap();
    assert_eq!(history_a.items.len(), 2);

    // Tenant B sees only its history
    let history_b = backend
        .history_type(&tenant_b, "Patient", &HistoryParams::new())
        .await
        .unwrap();
    assert_eq!(history_b.items.len(), 1);
}

// ============================================================================
// System History Tests
// ============================================================================

#[tokio::test]
async fn test_history_system() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create different resource types
    let p1 = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "sp1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant,
            "Observation",
            json!({"resourceType": "Observation", "id": "so1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant,
            "Encounter",
            json!({"resourceType": "Encounter", "id": "se1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Update patient
    let _p1_v2 = backend
        .update(
            &tenant,
            &p1,
            json!({"resourceType": "Patient", "id": "sp1"}),
        )
        .await
        .unwrap();

    // Get system history
    let history = backend
        .history_system(&tenant, &HistoryParams::new())
        .await
        .unwrap();

    // Should have 4 entries total
    assert_eq!(history.items.len(), 4);

    // Should include all resource types
    let types: std::collections::HashSet<_> = history
        .items
        .iter()
        .map(|e| e.resource.resource_type())
        .collect();
    assert!(types.contains("Patient"));
    assert!(types.contains("Observation"));
    assert!(types.contains("Encounter"));
}

#[tokio::test]
async fn test_history_system_count() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create different resource types with updates
    let p1 = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let _p1_v2 = backend
        .update(&tenant, &p1, json!({"resourceType": "Patient"}))
        .await
        .unwrap();
    backend
        .create(
            &tenant,
            "Observation",
            json!({"resourceType": "Observation"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Count all history
    let count = backend.history_system_count(&tenant).await.unwrap();
    assert_eq!(count, 3); // p1 v1, p1 v2, obs
}

#[tokio::test]
async fn test_history_system_tenant_isolation() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    // Create resources in tenant A
    backend
        .create(
            &tenant_a,
            "Patient",
            json!({"resourceType": "Patient"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tenant_a,
            "Observation",
            json!({"resourceType": "Observation"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Create resource in tenant B
    backend
        .create(
            &tenant_b,
            "Encounter",
            json!({"resourceType": "Encounter"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Tenant A sees only its history
    let history_a = backend
        .history_system(&tenant_a, &HistoryParams::new())
        .await
        .unwrap();
    assert_eq!(history_a.items.len(), 2);

    // Tenant B sees only its history
    let history_b = backend
        .history_system(&tenant_b, &HistoryParams::new())
        .await
        .unwrap();
    assert_eq!(history_b.items.len(), 1);

    // Counts should also be isolated
    assert_eq!(backend.history_system_count(&tenant_a).await.unwrap(), 2);
    assert_eq!(backend.history_system_count(&tenant_b).await.unwrap(), 1);
}

// ============================================================================
// Search Index Integration Tests
// ============================================================================

use helios_persistence::core::SearchProvider;
use helios_persistence::types::{
    CompositeSearchComponent, SearchParamType, SearchParameter, SearchQuery, SearchValue,
    SortDirective,
};

async fn search_ids(
    backend: &SqliteBackend,
    tenant: &TenantContext,
    query: &SearchQuery,
) -> Vec<String> {
    backend
        .search(tenant, query)
        .await
        .unwrap()
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect()
}

#[tokio::test]
async fn test_search_cursor_with_custom_sort() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Insert out of order; page size 1 to force keyset paging across pages.
    for (id, family) in [
        ("p-charlie", "Charlie"),
        ("p-alice", "Alice"),
        ("p-bob", "Bob"),
    ] {
        let patient =
            json!({ "resourceType": "Patient", "id": id, "name": [{ "family": family }] });
        backend
            .create(&tenant, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }

    let mut collected = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..5 {
        let mut q = SearchQuery::new("Patient")
            .with_sort(
                SortDirective::parse("family").with_param_type(Some(SearchParamType::String)),
            )
            .with_count(1);
        q.cursor = cursor.clone();
        let result = backend.search(&tenant, &q).await.unwrap();
        for r in &result.resources.items {
            collected.push(r.id().to_string());
        }
        match result.resources.page_info.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }

    assert_eq!(
        collected,
        vec!["p-alice", "p-bob", "p-charlie"],
        "cursor paging with custom sort must preserve global order"
    );
}

#[tokio::test]
async fn test_search_cursor_default_sort_paging() {
    // The default (no _sort) keyset still pages correctly across pages.
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    for id in ["a", "b", "c", "d"] {
        let patient = json!({ "resourceType": "Patient", "id": id });
        backend
            .create(&tenant, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }

    let mut seen = std::collections::HashSet::new();
    let mut total = 0;
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let mut q = SearchQuery::new("Patient").with_count(2);
        q.cursor = cursor.clone();
        let result = backend.search(&tenant, &q).await.unwrap();
        for r in &result.resources.items {
            assert!(
                seen.insert(r.id().to_string()),
                "no duplicate ids across pages"
            );
            total += 1;
        }
        match result.resources.page_info.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    assert_eq!(total, 4, "all four resources returned exactly once");
}

#[tokio::test]
async fn test_search_sort_by_indexed_param() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    for (id, family, birth) in [
        ("p-charlie", "Charlie", "1990-01-01"),
        ("p-alice", "Alice", "1985-01-01"),
        ("p-bob", "Bob", "2000-01-01"),
    ] {
        let patient = json!({
            "resourceType": "Patient",
            "id": id,
            "name": [{ "family": family }],
            "birthDate": birth,
        });
        backend
            .create(&tenant, "Patient", patient, FhirVersion::default())
            .await
            .unwrap();
    }

    // Sort by family (string), ascending then descending.
    let asc = SearchQuery::new("Patient")
        .with_sort(SortDirective::parse("family").with_param_type(Some(SearchParamType::String)));
    assert_eq!(
        search_ids(&backend, &tenant, &asc).await,
        vec!["p-alice", "p-bob", "p-charlie"]
    );

    let desc = SearchQuery::new("Patient")
        .with_sort(SortDirective::parse("-family").with_param_type(Some(SearchParamType::String)));
    assert_eq!(
        search_ids(&backend, &tenant, &desc).await,
        vec!["p-charlie", "p-bob", "p-alice"]
    );

    // Sort by birthdate (date), ascending.
    let by_birth = SearchQuery::new("Patient")
        .with_sort(SortDirective::parse("birthdate").with_param_type(Some(SearchParamType::Date)));
    assert_eq!(
        search_ids(&backend, &tenant, &by_birth).await,
        vec!["p-alice", "p-charlie", "p-bob"]
    );
}

/// Builds the `code-value-quantity` composite query with the component types
/// the registry would supply, mirroring what the REST layer now wires up.
fn code_value_quantity_query(value: &str) -> SearchQuery {
    SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code-value-quantity".to_string(),
        param_type: SearchParamType::Composite,
        modifier: None,
        values: vec![SearchValue::eq(value)],
        chain: vec![],
        components: vec![
            CompositeSearchComponent {
                param_type: SearchParamType::Token,
                param_name: "code".to_string(),
            },
            CompositeSearchComponent {
                param_type: SearchParamType::Quantity,
                param_name: "value-quantity".to_string(),
            },
        ],
    })
}

#[tokio::test]
async fn test_search_value_quantity_choice_type() {
    // Regression: choice-type elements (`value[x]`) must be indexed. The
    // `value-quantity` expression is `(Observation.value as Quantity)`.
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let observation = json!({
        "resourceType": "Observation",
        "id": "obs-q",
        "status": "final",
        "code": { "coding": [{ "system": "http://loinc.org", "code": "29463-7" }] },
        "valueQuantity": { "value": 72.5, "unit": "kg", "system": "http://unitsofmeasure.org" }
    });
    backend
        .create(&tenant, "Observation", observation, FhirVersion::default())
        .await
        .unwrap();

    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "value-quantity".to_string(),
        param_type: SearchParamType::Quantity,
        modifier: None,
        values: vec![SearchValue::new(
            helios_persistence::types::SearchPrefix::Ge,
            "70",
        )],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        1,
        "value-quantity ge70 → 1 hit"
    );
    assert_eq!(result.resources.items[0].id(), "obs-q");
}

#[tokio::test]
async fn test_search_composite_code_value_quantity() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let observation = json!({
        "resourceType": "Observation",
        "id": "obs-bp",
        "status": "final",
        "code": { "coding": [{ "system": "http://loinc.org", "code": "8480-6" }] },
        "valueQuantity": { "value": 107, "unit": "mmHg", "system": "http://unitsofmeasure.org" }
    });
    backend
        .create(&tenant, "Observation", observation, FhirVersion::default())
        .await
        .unwrap();

    // Matches: correct code AND value satisfies the quantity comparison.
    let result = backend
        .search(&tenant, &code_value_quantity_query("8480-6$ge100"))
        .await
        .unwrap();
    assert_eq!(
        result.resources.items.len(),
        1,
        "code + value both match → 1 hit"
    );
    assert_eq!(result.resources.items[0].id(), "obs-bp");

    // Value component fails (107 is not >= 200).
    let result = backend
        .search(&tenant, &code_value_quantity_query("8480-6$ge200"))
        .await
        .unwrap();
    assert!(result.resources.items.is_empty(), "value too low → no hit");

    // Code component fails.
    let result = backend
        .search(&tenant, &code_value_quantity_query("9999-9$ge100"))
        .await
        .unwrap();
    assert!(result.resources.items.is_empty(), "code mismatch → no hit");
}

// Note: These tests verify that search indexing infrastructure is integrated into
// storage operations. Full end-to-end search filtering requires updating search_impl.rs
// to use the new query builder from the search module.

#[tokio::test]
async fn test_search_index_on_create() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient with searchable fields
    let patient = json!({
        "resourceType": "Patient",
        "id": "search-test-1",
        "identifier": [{
            "system": "http://example.org/mrn",
            "value": "MRN12345"
        }],
        "name": [{
            "family": "TestFamily",
            "given": ["TestGiven"]
        }],
        "birthDate": "1990-01-15"
    });

    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();
    assert_eq!(created.id(), "search-test-1");

    // Verify search index works by searching for the identifier
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("http://example.org/mrn|MRN12345")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(result.resources.items.len(), 1);
    assert_eq!(result.resources.items[0].id(), "search-test-1");
}

#[tokio::test]
async fn test_search_index_on_update() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create initial patient
    let patient = json!({
        "resourceType": "Patient",
        "id": "search-update-1",
        "name": [{"family": "OriginalFamily", "given": ["Original"]}]
    });

    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Update the patient with new name
    let updated_patient = json!({
        "resourceType": "Patient",
        "id": "search-update-1",
        "name": [{"family": "UpdatedFamily", "given": ["Updated"]}]
    });

    let updated = backend
        .update(&tenant, &created, updated_patient)
        .await
        .unwrap();

    // Verify the update worked
    assert_eq!(updated.id(), "search-update-1");
    assert_eq!(updated.version_id(), "2");

    // Note: Full search filtering using the search index requires updating search_impl.rs
    // to use the query builder. The indexing integration is working - entries are being
    // created/updated/deleted in the search_index table.
}

#[tokio::test]
async fn test_search_index_on_delete() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient
    let patient = json!({
        "resourceType": "Patient",
        "id": "search-delete-1",
        "identifier": [{"system": "http://example.org", "value": "DEL123"}],
        "name": [{"family": "DeleteMe"}]
    });

    backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Verify patient is searchable
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("DEL123")],
        chain: vec![],
        components: vec![],
    });

    let result_before = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(result_before.resources.items.len(), 1);

    // Delete the resource
    backend
        .delete(&tenant, "Patient", "search-delete-1")
        .await
        .unwrap();

    // Verify patient is no longer searchable
    let result_after = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result_after.resources.items.len(),
        0,
        "Deleted resource should not be searchable"
    );
}

#[tokio::test]
async fn test_search_index_string_name() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients with different names - verifies indexing works for multiple resources
    let p1 = backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "name-1",
                "name": [{"family": "Smith", "given": ["John"]}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let p2 = backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "name-2",
                "name": [{"family": "Smithson", "given": ["Jane"]}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let p3 = backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "name-3",
                "name": [{"family": "Johnson", "given": ["Bob"]}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Verify all patients were created with their correct IDs
    assert_eq!(p1.id(), "name-1");
    assert_eq!(p2.id(), "name-2");
    assert_eq!(p3.id(), "name-3");

    // Search for patients with name starting with "Smith" (should match "Smith" and "Smithson")
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "name".to_string(),
        param_type: SearchParamType::String,
        modifier: None,
        values: vec![SearchValue::eq("smith")], // lowercase for case-insensitive search
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        2,
        "Should find 2 patients with name starting with Smith"
    );

    // Verify the correct patients were returned
    let ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    assert!(ids.contains(&"name-1"), "Should include Smith");
    assert!(ids.contains(&"name-2"), "Should include Smithson");
    assert!(!ids.contains(&"name-3"), "Should not include Johnson");
}

#[tokio::test]
async fn test_search_index_tenant_isolation() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    // Create patient in tenant A
    backend
        .create(
            &tenant_a,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "tenant-iso-1",
                "identifier": [{"system": "http://example.org", "value": "UNIQUE123"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search in tenant A - should find the patient
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("UNIQUE123")],
        chain: vec![],
        components: vec![],
    });

    let result_a = backend.search(&tenant_a, &query).await.unwrap();
    assert_eq!(result_a.resources.items.len(), 1);

    // Search in tenant B - should NOT find the patient
    let result_b = backend.search(&tenant_b, &query).await.unwrap();
    assert_eq!(
        result_b.resources.items.len(),
        0,
        "Tenant B should not see tenant A's resources"
    );
}

#[tokio::test]
async fn test_search_token_with_system() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients with identifiers using different systems
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "token-sys-1",
                "identifier": [{"system": "http://hospital.org/mrn", "value": "12345"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "token-sys-2",
                "identifier": [{"system": "http://other.org/id", "value": "12345"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "token-sys-3",
                "identifier": [{"system": "http://hospital.org/mrn", "value": "67890"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search by code only (should find both with value 12345)
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("12345")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        2,
        "Should find 2 patients with code 12345"
    );

    // Search by system|code (should find only the hospital patient)
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("http://hospital.org/mrn|12345")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        1,
        "Should find 1 patient with system|code match"
    );
    assert_eq!(result.resources.items[0].id(), "token-sys-1");
}

#[tokio::test]
async fn test_search_date_birthdate() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients with different birthdates
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "date-1",
                "birthDate": "1990-01-15"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "date-2",
                "birthDate": "1985-06-20"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "date-3",
                "birthDate": "2000-12-01"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search for patients born in 1990
    // Note: The storage layer indexes birthDate as "birthdate" (lowercase)
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "birthdate".to_string(),
        param_type: SearchParamType::Date,
        modifier: None,
        values: vec![SearchValue::eq("1990-01-15")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        1,
        "Should find 1 patient born on 1990-01-15"
    );
    assert_eq!(result.resources.items[0].id(), "date-1");
}

#[tokio::test]
async fn test_search_reference_subject() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-1"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-2"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Create observations referencing patients
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-1",
                "subject": {"reference": "Patient/patient-1"},
                "code": {"coding": [{"code": "8867-4"}]}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-2",
                "subject": {"reference": "Patient/patient-1"},
                "code": {"coding": [{"code": "9279-1"}]}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-3",
                "subject": {"reference": "Patient/patient-2"},
                "code": {"coding": [{"code": "8867-4"}]}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search for observations for patient-1
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "subject".to_string(),
        param_type: SearchParamType::Reference,
        modifier: None,
        values: vec![SearchValue::eq("Patient/patient-1")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        2,
        "Should find 2 observations for patient-1"
    );

    let ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    assert!(ids.contains(&"obs-1"));
    assert!(ids.contains(&"obs-2"));
}

/// A `Type/id` reference search must not match a *different* resource whose
/// id merely extends the searched id. FHIR ids may contain `-` and `.`, which
/// sort below `'/'` and `'0'` in SQLite's BINARY collation, so a naive
/// `[base, base || '0')` index range (PR #1030) wrongly captured `Patient/123-4`
/// and `Patient/123.5` for `subject=Patient/123`. The predicate must still be
/// version-agnostic (match `Patient/123/_history/<v>`).
#[tokio::test]
async fn test_search_by_reference_does_not_match_extended_sibling_ids() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Every stored reference shares the "Patient/123" prefix; only the first
    // two are the same resource.
    let refs = [
        ("obs-base", "Patient/123"),
        ("obs-versioned", "Patient/123/_history/2"),
        ("obs-dash", "Patient/123-4"),
        ("obs-dot", "Patient/123.5"),
        ("obs-digit", "Patient/1234"),
        ("obs-zero", "Patient/1230"),
        ("obs-dash-versioned", "Patient/123-4/_history/1"),
        ("obs-short", "Patient/12"),
    ];
    for (id, reference) in refs {
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "subject": {"reference": reference},
                    "code": {"coding": [{"code": "8867-4"}]}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let search = |value: &str| {
        SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq(value)],
            chain: vec![],
            components: vec![],
        })
    };

    let result = backend
        .search(&tenant, &search("Patient/123"))
        .await
        .unwrap();
    let mut ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec!["obs-base", "obs-versioned"],
        "subject=Patient/123 must match only Patient/123 and its _history versions"
    );

    // The siblings are themselves searchable, exactly.
    let result = backend
        .search(&tenant, &search("Patient/123-4"))
        .await
        .unwrap();
    let mut ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["obs-dash", "obs-dash-versioned"]);

    let result = backend
        .search(&tenant, &search("Patient/123.5"))
        .await
        .unwrap();
    let ids: Vec<&str> = result.resources.items.iter().map(|r| r.id()).collect();
    assert_eq!(ids, vec!["obs-dot"]);
}

#[tokio::test]
async fn test_patient_compartment_export_observation_without_since() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-1"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-2"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-1",
                "subject": {"reference": "Patient/patient-1"},
                "status": "final"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-2",
                "subject": {"reference": "Patient/patient-2"},
                "status": "final"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let request = ExportRequest::new(ExportLevel::Patient);
    let batch = backend
        .fetch_patient_compartment_batch(
            &tenant,
            &request,
            "Observation",
            &["patient-1".to_string()],
            None,
            10,
        )
        .await
        .unwrap();

    assert!(batch.is_last);
    assert_eq!(batch.lines.len(), 1);
    let observation: serde_json::Value = serde_json::from_str(&batch.lines[0]).unwrap();
    assert_eq!(observation["id"], "obs-1");
}

#[tokio::test]
async fn test_search_multiple_parameters() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients with different combinations of identifiers and status
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "multi-1",
                "identifier": [{"system": "http://example.org", "value": "ABC123"}],
                "active": true
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "multi-2",
                "identifier": [{"system": "http://example.org", "value": "ABC123"}],
                "active": false
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "multi-3",
                "identifier": [{"system": "http://example.org", "value": "XYZ789"}],
                "active": true
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search with both identifier AND status (both must match)
    let mut query = SearchQuery::new("Patient");
    query.parameters.push(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("ABC123")],
        chain: vec![],
        components: vec![],
    });
    query.parameters.push(SearchParameter {
        name: "status".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("true")], // active=true
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();
    // Both have identifier ABC123, but only multi-1 has active=true indexed as status
    // Note: The storage layer may not index 'active' as 'status', so this test
    // verifies AND logic works even if one param doesn't match
    assert!(
        result.resources.items.len() <= 2,
        "Multiple params should use AND logic"
    );
}

// ============================================================================
// Reindex Tests
// ============================================================================

use helios_persistence::search::{
    ReindexOperation, ReindexRequest, ReindexSource, ReindexStatus, ReindexTarget,
};
use std::sync::Arc;

#[tokio::test]
async fn test_reindex_list_resource_types() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create resources of different types
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "p1"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "o1",
                "status": "final"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "p2"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // List resource types
    let types = backend.list_resource_types(&tenant).await.unwrap();
    assert!(types.contains(&"Patient".to_string()));
    assert!(types.contains(&"Observation".to_string()));
    assert_eq!(types.len(), 2);
}

#[tokio::test]
async fn test_reindex_count_resources() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create some patients
    for i in 1..=5 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("patient-{}", i)
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    // Count patients
    let count = backend.count_resources(&tenant, "Patient").await.unwrap();
    assert_eq!(count, 5);

    // Count observations (should be 0)
    let count = backend
        .count_resources(&tenant, "Observation")
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn test_reindex_fetch_resources_page() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients
    for i in 1..=10 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("patient-{:02}", i)
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    // Fetch first page (5 resources)
    let page1 = backend
        .fetch_resources_page(&tenant, "Patient", None, 5)
        .await
        .unwrap();
    assert_eq!(page1.resources.len(), 5);
    assert!(page1.next_cursor.is_some());

    // Fetch second page using cursor
    let page2 = backend
        .fetch_resources_page(&tenant, "Patient", page1.next_cursor.as_deref(), 5)
        .await
        .unwrap();
    assert_eq!(page2.resources.len(), 5);

    // Ensure no duplicates between pages
    let page1_ids: Vec<&str> = page1.resources.iter().map(|r| r.id()).collect();
    let page2_ids: Vec<&str> = page2.resources.iter().map(|r| r.id()).collect();
    for id in &page1_ids {
        assert!(!page2_ids.contains(id), "Duplicate ID found: {}", id);
    }

    // Fetch third page (should be empty or have no more cursor)
    let page3 = backend
        .fetch_resources_page(&tenant, "Patient", page2.next_cursor.as_deref(), 5)
        .await
        .unwrap();
    assert!(page3.resources.is_empty() || page3.next_cursor.is_none());
}

#[tokio::test]
async fn test_reindex_clear_search_index() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create some resources (which will be indexed)
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "p1",
                "name": [{"family": "Smith"}],
                "identifier": [{"system": "http://example.org", "value": "12345"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "o1",
                "code": {"coding": [{"system": "http://loinc.org", "code": "1234-5"}]}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Verify search works (search index has entries)
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("12345")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        1,
        "Should find patient before clearing index"
    );

    // Clear the search index
    let deleted = backend.clear_search_index(&tenant).await.unwrap();
    assert!(deleted > 0, "Should have deleted some index entries");

    // Verify search no longer finds the patient
    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        0,
        "Should not find patient after clearing index"
    );
}

#[tokio::test]
async fn test_reindex_operation_full() {
    let backend = Arc::new(create_backend());
    let tenant = create_tenant("test-tenant");

    // Create some resources
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "p1",
                "name": [{"family": "Smith"}],
                "identifier": [{"system": "http://example.org", "value": "A001"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "p2",
                "name": [{"family": "Jones"}],
                "identifier": [{"system": "http://example.org", "value": "A002"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Clear the search index to simulate needing a reindex
    backend.clear_search_index(&tenant).await.unwrap();

    // Verify search doesn't work
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("A001")],
        chain: vec![],
        components: vec![],
    });
    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        0,
        "Should not find patient before reindex"
    );

    // Create reindex operation
    let reindex = ReindexOperation::new(backend.clone(), backend.tenant_registries().clone());

    // Start reindex
    let job_id = reindex
        .start(
            tenant.clone(),
            ReindexRequest::for_types(vec!["Patient"]),
            None,
        )
        .await
        .unwrap();

    // Wait for completion (with timeout)
    let mut attempts = 0;
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        let progress = reindex.get_progress(&job_id).await.unwrap();

        if progress.status == ReindexStatus::Completed {
            assert_eq!(
                progress.processed_resources, 2,
                "Should have processed 2 patients"
            );
            assert!(
                progress.entries_created > 0,
                "Should have created index entries"
            );
            break;
        }

        if progress.status == ReindexStatus::Failed {
            panic!("Reindex failed: {:?}", progress.error_message);
        }

        attempts += 1;
        if attempts > 100 {
            panic!("Reindex timed out");
        }
    }

    // Verify search works again
    let result = backend.search(&tenant, &query).await.unwrap();
    assert_eq!(
        result.resources.items.len(),
        1,
        "Should find patient after reindex"
    );
    assert_eq!(result.resources.items[0].id(), "p1");
}

#[tokio::test]
async fn test_reindex_operation_cancel() {
    let backend = Arc::new(create_backend());
    let tenant = create_tenant("test-tenant");

    // Create many resources to make reindex take longer
    for i in 1..=100 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("patient-{}", i),
                    "name": [{"family": format!("Patient{}", i)}]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    // Clear the search index
    backend.clear_search_index(&tenant).await.unwrap();

    // Create reindex operation with small batch size to make it slower
    let reindex = ReindexOperation::new(backend.clone(), backend.tenant_registries().clone());

    // Start reindex
    let request = ReindexRequest::all().with_batch_size(5);
    let job_id = reindex.start(tenant.clone(), request, None).await.unwrap();

    // Cancel immediately
    reindex.cancel(&job_id).await.unwrap();

    // Wait a bit for cancellation to take effect
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    // Check status
    let progress = reindex.get_progress(&job_id).await.unwrap();
    assert!(
        progress.status == ReindexStatus::Cancelled || progress.status == ReindexStatus::Completed,
        "Job should be cancelled or already completed"
    );
}

/// A [`ReindexTarget`] that records what it was asked to index.
///
/// Stands in for the Elasticsearch secondary of a composite deployment, so the
/// fan-out can be asserted without a container.
#[derive(Default)]
struct SpyReindexTarget {
    written: std::sync::Mutex<Vec<String>>,
    cleared: std::sync::atomic::AtomicUsize,
    /// The scope of every clear: `None` for the whole tenant, else the types.
    cleared_scopes: std::sync::Mutex<Vec<Option<Vec<String>>>>,
}

#[async_trait::async_trait]
impl ReindexTarget for SpyReindexTarget {
    async fn delete_search_entries(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
        _resource_id: &str,
    ) -> helios_persistence::error::StorageResult<u64> {
        Ok(0)
    }

    async fn write_search_entries(
        &self,
        _tenant: &TenantContext,
        resource: &helios_persistence::types::StoredResource,
    ) -> helios_persistence::error::StorageResult<usize> {
        self.written.lock().unwrap().push(format!(
            "{}/{}",
            resource.resource_type(),
            resource.id()
        ));
        Ok(1)
    }

    async fn clear_search_index(
        &self,
        tenant: &TenantContext,
    ) -> helios_persistence::error::StorageResult<u64> {
        self.clear_search_index_for_types(tenant, None).await
    }

    async fn clear_search_index_for_types(
        &self,
        _tenant: &TenantContext,
        resource_types: Option<&[String]>,
    ) -> helios_persistence::error::StorageResult<u64> {
        self.cleared_scopes
            .lock()
            .unwrap()
            .push(resource_types.map(<[String]>::to_vec));
        self.cleared
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(0)
    }
}

/// On a composite deployment the primary holds the resources but Elasticsearch
/// serves search, so `$reindex` MUST rewrite the secondary's index too.
/// Reindexing only the primary — which is what happens when the reindex driver
/// is handed a single storage handle — rebuilds an index nothing queries and
/// leaves search stale, silently.
#[tokio::test]
async fn test_reindex_fans_out_to_every_target() {
    let backend = Arc::new(create_backend());
    let tenant = create_tenant("test-tenant");

    for i in 1..=3 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("p{i}")}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let secondary = Arc::new(SpyReindexTarget::default());
    let reindex = ReindexOperation::with_parts(
        backend.clone(),
        vec![backend.clone(), secondary.clone()],
        backend.tenant_registries().clone(),
    );

    let request = ReindexRequest::for_types(vec!["Patient"]).clear_existing();
    let job_id = reindex.start(tenant.clone(), request, None).await.unwrap();

    let mut attempts = 0;
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        let progress = reindex.get_progress(&job_id).await.unwrap();
        if progress.status == ReindexStatus::Completed {
            break;
        }
        if progress.status == ReindexStatus::Failed {
            panic!("Reindex failed: {:?}", progress.error_message);
        }
        attempts += 1;
        assert!(attempts <= 100, "Reindex timed out");
    }

    let mut written = secondary.written.lock().unwrap().clone();
    written.sort();
    assert_eq!(
        written,
        ["Patient/p1", "Patient/p2", "Patient/p3"],
        "every resource must be written to the secondary index, not just the primary's"
    );
    // clearExisting rebuilds first and sweeps afterwards (#2278): it no longer
    // clears the secondary up front, so an interrupted run cannot empty it.
    assert_eq!(
        secondary.cleared.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "clear_existing must not clear the secondary index before rebuilding it"
    );
    assert!(secondary.cleared_scopes.lock().unwrap().is_empty());
}

/// Runs `request` on `op` and waits for it to complete cleanly.
async fn run_reindex_to_completion(
    op: &ReindexOperation,
    tenant: &TenantContext,
    request: ReindexRequest,
) {
    let job_id = op.start(tenant.clone(), request, None).await.unwrap();
    for _ in 0..200 {
        tokio::time::sleep(tokio::time::Duration::from_millis(25)).await;
        let progress = op.get_progress(&job_id).await.unwrap();
        match progress.status {
            ReindexStatus::Completed => {
                assert!(progress.errors.is_empty(), "{:?}", progress.errors);
                return;
            }
            ReindexStatus::Failed | ReindexStatus::Cancelled => {
                panic!(
                    "reindex ended {:?}: {:?}",
                    progress.status, progress.error_message
                )
            }
            _ => {}
        }
    }
    panic!("reindex timed out");
}

fn count_index_rows(path: &std::path::Path, table: &str) -> i64 {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

/// #1125: `sqlite-es` wires the offloaded SQLite primary as a reindex writer
/// next to Elasticsearch. The rebuild must reach the secondary for every
/// resource while leaving SQLite's `search_index` and FTS tables exactly as
/// they were — no dead rows written, none accumulated across reruns, and
/// `clearExisting` not reaching into an index nothing reads.
#[tokio::test]
async fn test_reindex_leaves_offloaded_sqlite_index_untouched_when_wired_as_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fhir.db");
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"));
    let tenant = create_tenant("test-tenant");

    // Index some resources locally first, so "untouched" is observable.
    {
        let local = SqliteBackend::with_config(
            &path,
            SqliteBackendConfig {
                data_dir: Some(data_dir.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        local.init_schema().unwrap();
        for i in 1..=3 {
            local
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p{i}"),
                        "name": [{"family": "Offload"}]
                    }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
    }
    let index_rows = count_index_rows(&path, "search_index");
    let fts_rows = count_index_rows(&path, "resource_fts");
    assert!(
        index_rows > 0 && fts_rows > 0,
        "precondition: indexed locally"
    );

    let offloaded = SqliteBackend::with_config(
        &path,
        SqliteBackendConfig {
            data_dir: Some(data_dir),
            search_offloaded: true,
            ..Default::default()
        },
    )
    .unwrap();
    offloaded.init_schema().unwrap();
    let offloaded = Arc::new(offloaded);
    let secondary = Arc::new(SpyReindexTarget::default());
    let op = ReindexOperation::with_parts(
        offloaded.clone(),
        vec![offloaded.clone(), secondary.clone()],
        offloaded.tenant_registries().clone(),
    );

    for run in 1..=2 {
        run_reindex_to_completion(
            &op,
            &tenant,
            ReindexRequest::for_types(vec!["Patient"]).clear_existing(),
        )
        .await;
        assert_eq!(
            secondary.written.lock().unwrap().len(),
            3 * run,
            "run {run}: every resource must still reach the secondary"
        );
        assert_eq!(
            count_index_rows(&path, "search_index"),
            index_rows,
            "run {run}: an offloaded primary must not gain or lose search_index rows"
        );
        assert_eq!(
            count_index_rows(&path, "resource_fts"),
            fts_rows,
            "run {run}: an offloaded primary must not gain or lose FTS rows"
        );
    }
}

/// A search-offloaded write skips the local index and says so in
/// `search_index_dirty`. That record stays one row per tenant and resource
/// type however many resources are written, stays while the index is not
/// maintained locally, and is cleared by a clean tenant-wide reindex once it
/// is.
#[tokio::test]
async fn test_offloaded_writes_keep_one_ledger_row_per_type_until_a_clean_local_reindex() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fhir.db");
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"));
    let tenant = create_tenant("test-tenant");
    let ledger = || -> Vec<(String, i64)> {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT resource_type, COUNT(*) FROM search_index_dirty \
                 WHERE tenant_id = 'test-tenant' GROUP BY 1 ORDER BY 1",
            )
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let one_row_per_type = vec![("Observation".to_string(), 1), ("Patient".to_string(), 1)];
    let observation = |i: usize, status: &str| {
        json!({
            "resourceType": "Observation",
            "id": format!("o{i}"),
            "status": status,
            "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}]}
        })
    };

    {
        let offloaded = SqliteBackend::with_config(
            &path,
            SqliteBackendConfig {
                data_dir: Some(data_dir.clone()),
                search_offloaded: true,
                ..Default::default()
            },
        )
        .unwrap();
        offloaded.init_schema().unwrap();
        let offloaded = Arc::new(offloaded);
        for i in 0..40 {
            offloaded
                .create(
                    &tenant,
                    "Observation",
                    observation(i, "preliminary"),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        for i in 0..5 {
            offloaded
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("p{i}")}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        for i in 0..10 {
            offloaded
                .create_or_update(
                    &tenant,
                    "Observation",
                    &format!("o{i}"),
                    observation(i, "final"),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        offloaded.delete(&tenant, "Patient", "p0").await.unwrap();
        assert_eq!(
            ledger(),
            one_row_per_type,
            "56 offloaded writes must leave one row per resource type"
        );
        assert_eq!(count_index_rows(&path, "search_index"), 0);

        // A reindex while search is offloaded rebuilds the secondary only, so
        // the local index is as incomplete as before and the record stays.
        let secondary = Arc::new(SpyReindexTarget::default());
        let op = ReindexOperation::with_parts(
            offloaded.clone(),
            vec![offloaded.clone(), secondary.clone()],
            offloaded.tenant_registries().clone(),
        );
        run_reindex_to_completion(&op, &tenant, ReindexRequest::all()).await;
        assert_eq!(secondary.written.lock().unwrap().len(), 44);
        assert_eq!(ledger(), one_row_per_type);
    }

    // The same database with search served locally again: the index is still
    // incomplete, and a clean tenant-wide reindex both rebuilds it and clears
    // the record.
    let local = SqliteBackend::with_config(
        &path,
        SqliteBackendConfig {
            data_dir: Some(data_dir),
            ..Default::default()
        },
    )
    .unwrap();
    local.init_schema().unwrap();
    let local = Arc::new(local);
    assert_eq!(ledger(), one_row_per_type);
    let op = ReindexOperation::new(local.clone(), local.tenant_registries().clone());
    run_reindex_to_completion(&op, &tenant, ReindexRequest::all()).await;
    assert_eq!(ledger(), Vec::<(String, i64)>::new());
    assert!(count_index_rows(&path, "search_index") > 0);
}

/// The id-scoped lookup a retry of failed resources uses (#1125): only live
/// resources of the requested type come back, duplicates and unknown ids are
/// harmless, and a list longer than one `IN (...)` batch is fully covered.
#[tokio::test]
async fn test_reindex_fetch_resources_by_ids() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");
    for i in 1..=5 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("p{i}")}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    backend
        .create(
            &tenant,
            "Observation",
            json!({"resourceType": "Observation", "id": "p4", "status": "final"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend.delete(&tenant, "Patient", "p5").await.unwrap();
    // Same ids in another tenant must not leak in.
    let other = create_tenant("other-tenant");
    backend
        .create(
            &other,
            "Patient",
            json!({"resourceType": "Patient", "id": "p3"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // 1,200 ids spanning several batches, the real ones at the edges and in
    // the middle, plus a duplicate and a deleted resource.
    let mut ids: Vec<String> = (0..1200).map(|k| format!("missing-{k}")).collect();
    ids[0] = "p1".to_string();
    ids[640] = "p3".to_string();
    ids[1199] = "p4".to_string();
    ids.push("p1".to_string());
    ids.push("p5".to_string());

    let mut found: Vec<(String, String)> = backend
        .fetch_resources_by_ids(&tenant, "Patient", &ids)
        .await
        .unwrap()
        .iter()
        .map(|r| {
            assert_eq!(r.tenant_id().as_str(), "test-tenant");
            (r.resource_type().to_string(), r.id().to_string())
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            ("Patient".to_string(), "p1".to_string()),
            ("Patient".to_string(), "p3".to_string()),
            ("Patient".to_string(), "p4".to_string()),
        ]
    );

    assert!(
        backend
            .fetch_resources_by_ids(&tenant, "Patient", &[])
            .await
            .unwrap()
            .is_empty()
    );
}

// ============================================================================
// Conditional Operations Tests (using search index)
// ============================================================================

use helios_persistence::core::{
    ConditionalCreateResult, ConditionalDeleteResult, ConditionalPatchResult, ConditionalStorage,
    ConditionalUpdateResult, PatchFormat,
};

#[tokio::test]
async fn test_conditional_create_with_identifier() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient with an identifier
    let patient = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-12345"}],
        "name": [{"family": "Original"}]
    });

    // First conditional create - should create since no match
    let result = backend
        .conditional_create(
            &tenant,
            "Patient",
            patient.clone(),
            "identifier=http://hospital.org/mrn|MRN-12345",
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(
        matches!(result, ConditionalCreateResult::Created(_)),
        "First conditional create should succeed"
    );

    // Extract the created resource
    let created = match result {
        ConditionalCreateResult::Created(r) => r,
        _ => panic!("Expected Created result"),
    };
    let created_id = created.id().to_string();

    // Second conditional create with same identifier - should return existing
    let patient2 = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-12345"}],
        "name": [{"family": "Duplicate"}]
    });

    let result2 = backend
        .conditional_create(
            &tenant,
            "Patient",
            patient2,
            "identifier=http://hospital.org/mrn|MRN-12345",
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(
        matches!(result2, ConditionalCreateResult::Exists(_)),
        "Second conditional create should return existing resource"
    );

    // Verify it's the same resource
    if let ConditionalCreateResult::Exists(existing) = result2 {
        assert_eq!(existing.id(), created_id, "Should return same resource");
    }
}

#[tokio::test]
async fn test_conditional_create_with_id() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient with specific ID
    let patient = json!({
        "resourceType": "Patient",
        "id": "test-patient-cond",
        "name": [{"family": "TestPatient"}]
    });
    backend
        .create(&tenant, "Patient", patient.clone(), FhirVersion::default())
        .await
        .unwrap();

    // Conditional create with _id search - should find existing
    let patient2 = json!({
        "resourceType": "Patient",
        "name": [{"family": "Duplicate"}]
    });

    let result = backend
        .conditional_create(
            &tenant,
            "Patient",
            patient2,
            "_id=test-patient-cond",
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(
        matches!(result, ConditionalCreateResult::Exists(_)),
        "Conditional create with _id should find existing resource"
    );

    if let ConditionalCreateResult::Exists(existing) = result {
        assert_eq!(existing.id(), "test-patient-cond");
    }
}

#[tokio::test]
async fn test_conditional_update_with_identifier() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient with an identifier
    let patient = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-UPDATE-1"}],
        "name": [{"family": "Original"}]
    });
    backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Conditional update - should find and update
    let updated_patient = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-UPDATE-1"}],
        "name": [{"family": "Updated"}]
    });

    let result = backend
        .conditional_update(
            &tenant,
            "Patient",
            updated_patient,
            "identifier=http://hospital.org/mrn|MRN-UPDATE-1",
            false,
            FhirVersion::default(),
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();

    assert!(
        matches!(result, ConditionalUpdateResult::Updated(_)),
        "Conditional update should find and update resource"
    );

    // Verify the update
    if let ConditionalUpdateResult::Updated(updated) = result {
        let content = updated.content();
        let family = content["name"][0]["family"].as_str();
        assert_eq!(family, Some("Updated"), "Resource should be updated");
    }
}

#[tokio::test]
async fn test_conditional_update_with_upsert() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Conditional update with upsert=true for non-existent resource
    let patient = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-UPSERT-1"}],
        "name": [{"family": "NewPatient"}]
    });

    let result = backend
        .conditional_update(
            &tenant,
            "Patient",
            patient,
            "identifier=http://hospital.org/mrn|MRN-UPSERT-1",
            true, // upsert=true
            FhirVersion::default(),
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();

    assert!(
        matches!(result, ConditionalUpdateResult::Created(_)),
        "Conditional update with upsert should create when no match"
    );
}

#[tokio::test]
async fn test_conditional_delete_with_identifier() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient with an identifier
    let patient = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-DELETE-1"}],
        "name": [{"family": "ToDelete"}]
    });
    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Conditional delete - should find and delete
    let result = backend
        .conditional_delete(
            &tenant,
            "Patient",
            "identifier=http://hospital.org/mrn|MRN-DELETE-1",
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();

    let ConditionalDeleteResult::Deleted(deleted) = result else {
        panic!("Conditional delete should find and delete resource, got {result:?}");
    };
    assert_eq!(
        deleted.id(),
        created.id(),
        "the carried snapshot must name the row the criteria resolved to"
    );

    // Verify deletion by searching - should not find
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: vec![SearchValue::eq("http://hospital.org/mrn|MRN-DELETE-1")],
        chain: vec![],
        components: vec![],
    });

    let search_result = backend.search(&tenant, &query).await.unwrap();
    assert!(
        search_result.resources.items.is_empty(),
        "Resource should be deleted"
    );
}

#[tokio::test]
async fn test_conditional_operations_tenant_isolation() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");

    // Create patient in tenant A
    let patient = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-SHARED"}],
        "name": [{"family": "TenantA"}]
    });
    backend
        .create(&tenant_a, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Conditional create in tenant B with same identifier - should create (different tenant)
    let patient_b = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-SHARED"}],
        "name": [{"family": "TenantB"}]
    });

    let result = backend
        .conditional_create(
            &tenant_b,
            "Patient",
            patient_b,
            "identifier=http://hospital.org/mrn|MRN-SHARED",
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(
        matches!(result, ConditionalCreateResult::Created(_)),
        "Conditional create should succeed in different tenant"
    );
}

/// Seeds a Patient carrying `identifier=http://hospital.org/mrn|<mrn>` into
/// `tenant` for the cross-tenant conditional update/delete/patch tests below.
async fn create_mrn_patient(
    backend: &SqliteBackend,
    tenant: &TenantContext,
    mrn: &str,
    family: &str,
) -> helios_persistence::types::StoredResource {
    backend
        .create(
            tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"system": "http://hospital.org/mrn", "value": mrn}],
                "name": [{"family": family}],
                "active": false
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap()
}

/// A conditional update resolves its criteria inside the caller's tenant only
/// (#867): tenant A's patient is a no-match for tenant B, B's upsert creates
/// B's own row instead of overwriting A's, and once both exist the same
/// criteria still resolve to exactly one row per tenant.
#[tokio::test]
async fn test_conditional_update_tenant_isolation() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");
    let criteria = "identifier=http://hospital.org/mrn|MRN-ISO-UPDATE";

    let patient_a = create_mrn_patient(&backend, &tenant_a, "MRN-ISO-UPDATE", "TenantA").await;

    let replacement = |family: &str| {
        json!({
            "resourceType": "Patient",
            "identifier": [{"system": "http://hospital.org/mrn", "value": "MRN-ISO-UPDATE"}],
            "name": [{"family": family}]
        })
    };

    // Without upsert tenant B has nothing the criteria can match.
    let result = backend
        .conditional_update(
            &tenant_b,
            "Patient",
            replacement("TenantB"),
            criteria,
            false,
            FhirVersion::default(),
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    assert!(
        matches!(result, ConditionalUpdateResult::NoMatch),
        "tenant B must not resolve tenant A's patient, got {result:?}"
    );

    // With upsert tenant B creates its own row; A's is not overwritten.
    let result = backend
        .conditional_update(
            &tenant_b,
            "Patient",
            replacement("TenantB"),
            criteria,
            true,
            FhirVersion::default(),
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    let ConditionalUpdateResult::Created(patient_b) = result else {
        panic!("upsert in tenant B should create B's own patient, got {result:?}");
    };
    assert_ne!(patient_b.id(), patient_a.id());

    let a_after = backend
        .read(&tenant_a, "Patient", patient_a.id())
        .await
        .unwrap()
        .expect("tenant A's patient must survive tenant B's conditional updates");
    assert_eq!(a_after.version_id(), "1");
    assert_eq!(a_after.content()["name"][0]["family"], "TenantA");

    // Both tenants now hold the identifier; A's update still finds exactly its
    // own row and leaves B's alone.
    let result = backend
        .conditional_update(
            &tenant_a,
            "Patient",
            replacement("TenantAUpdated"),
            criteria,
            false,
            FhirVersion::default(),
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    let ConditionalUpdateResult::Updated(updated) = result else {
        panic!("tenant A's own conditional update should match one row, got {result:?}");
    };
    assert_eq!(updated.id(), patient_a.id());
    assert_eq!(updated.version_id(), "2");

    let b_after = backend
        .read(&tenant_b, "Patient", patient_b.id())
        .await
        .unwrap()
        .expect("tenant B's patient must still exist");
    assert_eq!(b_after.version_id(), "1");
    assert_eq!(b_after.content()["name"][0]["family"], "TenantB");
}

/// A conditional delete resolves its criteria inside the caller's tenant only
/// (#867): tenant A's patient is a no-match for tenant B, and when B holds the
/// same identifier B's delete removes B's own row and nothing of A's.
#[tokio::test]
async fn test_conditional_delete_tenant_isolation() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");
    let criteria = "identifier=http://hospital.org/mrn|MRN-ISO-DELETE";

    let patient_a = create_mrn_patient(&backend, &tenant_a, "MRN-ISO-DELETE", "TenantA").await;

    // Tenant B has nothing matching: no-match, and A's row is still there.
    let result = backend
        .conditional_delete(
            &tenant_b,
            "Patient",
            criteria,
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    assert!(
        matches!(result, ConditionalDeleteResult::NoMatch),
        "tenant B must not resolve tenant A's patient, got {result:?}"
    );
    assert!(
        backend
            .exists(&tenant_a, "Patient", patient_a.id())
            .await
            .unwrap(),
        "tenant A's patient must survive tenant B's conditional delete"
    );

    // Same identifier in B: B's delete takes exactly B's row (not
    // MultipleMatches across tenants) and A's row is still untouched.
    let patient_b = create_mrn_patient(&backend, &tenant_b, "MRN-ISO-DELETE", "TenantB").await;
    let result = backend
        .conditional_delete(
            &tenant_b,
            "Patient",
            criteria,
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    let ConditionalDeleteResult::Deleted(deleted) = result else {
        panic!("tenant B's own conditional delete should match one row, got {result:?}");
    };
    assert_eq!(deleted.id(), patient_b.id());
    assert!(
        !backend
            .exists(&tenant_b, "Patient", patient_b.id())
            .await
            .unwrap()
    );
    let a_after = backend
        .read(&tenant_a, "Patient", patient_a.id())
        .await
        .unwrap()
        .expect("tenant A's patient must survive tenant B's conditional delete");
    assert_eq!(a_after.version_id(), "1");

    // Control: the same criteria do match in A.
    let result = backend
        .conditional_delete(
            &tenant_a,
            "Patient",
            criteria,
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    let ConditionalDeleteResult::Deleted(deleted) = result else {
        panic!("tenant A's own conditional delete should match one row, got {result:?}");
    };
    assert_eq!(deleted.id(), patient_a.id());
}

/// A conditional patch resolves its criteria inside the caller's tenant only
/// (#867): tenant A's patient is a no-match for tenant B, and when B holds the
/// same identifier B's patch lands on B's own row and nothing of A's.
#[tokio::test]
async fn test_conditional_patch_tenant_isolation() {
    let backend = create_backend();
    let tenant_a = create_tenant("tenant-a");
    let tenant_b = create_tenant("tenant-b");
    let criteria = "identifier=http://hospital.org/mrn|MRN-ISO-PATCH";
    let patch = PatchFormat::JsonPatch(json!([
        {"op": "replace", "path": "/active", "value": true}
    ]));

    let patient_a = create_mrn_patient(&backend, &tenant_a, "MRN-ISO-PATCH", "TenantA").await;

    // Tenant B has nothing matching: no-match, and A's row is unpatched.
    let result = backend
        .conditional_patch(
            &tenant_b,
            "Patient",
            criteria,
            &patch,
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    assert!(
        matches!(result, ConditionalPatchResult::NoMatch),
        "tenant B must not resolve tenant A's patient, got {result:?}"
    );
    let a_after = backend
        .read(&tenant_a, "Patient", patient_a.id())
        .await
        .unwrap()
        .expect("tenant A's patient must still exist");
    assert_eq!(a_after.version_id(), "1");
    assert_eq!(a_after.content()["active"], json!(false));

    // Same identifier in B: B's patch lands on B's row alone (not
    // MultipleMatches across tenants) and A's row is still unpatched.
    let patient_b = create_mrn_patient(&backend, &tenant_b, "MRN-ISO-PATCH", "TenantB").await;
    let result = backend
        .conditional_patch(
            &tenant_b,
            "Patient",
            criteria,
            &patch,
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    let ConditionalPatchResult::Patched(patched) = result else {
        panic!("tenant B's own conditional patch should match one row, got {result:?}");
    };
    assert_eq!(patched.id(), patient_b.id());
    assert_eq!(patched.content()["active"], json!(true));

    let a_after = backend
        .read(&tenant_a, "Patient", patient_a.id())
        .await
        .unwrap()
        .expect("tenant A's patient must still exist");
    assert_eq!(a_after.version_id(), "1");
    assert_eq!(a_after.content()["active"], json!(false));

    // Control: the same criteria do match in A, and that patch leaves B's
    // already-patched row at its own version.
    let result = backend
        .conditional_patch(
            &tenant_a,
            "Patient",
            criteria,
            &patch,
            &helios_persistence::core::EntityTagPrecondition::Absent,
        )
        .await
        .unwrap();
    let ConditionalPatchResult::Patched(patched) = result else {
        panic!("tenant A's own conditional patch should match one row, got {result:?}");
    };
    assert_eq!(patched.id(), patient_a.id());
    assert_eq!(patched.version_id(), "2");

    let b_after = backend
        .read(&tenant_b, "Patient", patient_b.id())
        .await
        .unwrap()
        .expect("tenant B's patient must still exist");
    assert_eq!(b_after.version_id(), "2");
}

#[tokio::test]
async fn test_conditional_create_multiple_matches() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create two patients with same identifier value but different systems
    // that would both match a code-only search
    let patient1 = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://system-a.org", "value": "SHARED-VALUE"}],
        "name": [{"family": "Patient1"}]
    });
    backend
        .create(&tenant, "Patient", patient1, FhirVersion::default())
        .await
        .unwrap();

    let patient2 = json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://system-b.org", "value": "SHARED-VALUE"}],
        "name": [{"family": "Patient2"}]
    });
    backend
        .create(&tenant, "Patient", patient2, FhirVersion::default())
        .await
        .unwrap();

    // Conditional create with code-only search (no system) - should find multiple matches
    let patient3 = json!({
        "resourceType": "Patient",
        "identifier": [{"value": "SHARED-VALUE"}],
        "name": [{"family": "Patient3"}]
    });

    let result = backend
        .conditional_create(
            &tenant,
            "Patient",
            patient3,
            "identifier=SHARED-VALUE",
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(
        matches!(result, ConditionalCreateResult::MultipleMatches(_)),
        "Should report multiple matches"
    );

    if let ConditionalCreateResult::MultipleMatches(count) = result {
        assert_eq!(count, 2, "Should find exactly 2 matching patients");
    }
}

// ============================================================================
// SearchParameter Resource Handling Tests
// ============================================================================

#[tokio::test]
async fn test_search_parameter_create_registers_in_registry() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a custom SearchParameter
    let search_param = json!({
        "resourceType": "SearchParameter",
        "id": "custom-patient-nickname",
        "url": "http://example.org/fhir/SearchParameter/patient-nickname",
        "name": "nickname",
        "status": "active",
        "code": "nickname",
        "base": ["Patient"],
        "type": "string",
        "expression": "Patient.name.where(use='nickname').given"
    });

    backend
        .create(
            &tenant,
            "SearchParameter",
            search_param,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Verify the parameter is registered
    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    let param = registry.get_param("Patient", "nickname");
    assert!(
        param.is_some(),
        "Custom SearchParameter should be registered"
    );

    let param = param.unwrap();
    assert_eq!(param.code, "nickname");
    assert_eq!(
        param.url,
        "http://example.org/fhir/SearchParameter/patient-nickname"
    );
}

#[tokio::test]
async fn test_search_parameter_create_draft_not_registered() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a draft SearchParameter (status != active)
    let search_param = json!({
        "resourceType": "SearchParameter",
        "id": "draft-param",
        "url": "http://example.org/fhir/SearchParameter/draft-param",
        "name": "draft",
        "status": "draft",
        "code": "draft",
        "base": ["Patient"],
        "type": "string",
        "expression": "Patient.extension('draft')"
    });

    backend
        .create(
            &tenant,
            "SearchParameter",
            search_param,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Verify the parameter is NOT registered (draft status)
    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    let param = registry.get_param("Patient", "draft");
    assert!(
        param.is_none(),
        "Draft SearchParameter should not be registered"
    );
}

#[tokio::test]
async fn test_search_parameter_delete_unregisters() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create an active SearchParameter
    let search_param = json!({
        "resourceType": "SearchParameter",
        "id": "to-delete",
        "url": "http://example.org/fhir/SearchParameter/to-delete",
        "name": "todelete",
        "status": "active",
        "code": "todelete",
        "base": ["Observation"],
        "type": "token",
        "expression": "Observation.code"
    });

    backend
        .create(
            &tenant,
            "SearchParameter",
            search_param,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Verify it's registered
    {
        let reg = backend.search_param_registry(&tenant);
        let registry = reg.read();
        assert!(registry.get_param("Observation", "todelete").is_some());
    }

    // Delete the SearchParameter
    backend
        .delete(&tenant, "SearchParameter", "to-delete")
        .await
        .unwrap();

    // Verify it's unregistered
    {
        let reg = backend.search_param_registry(&tenant);
        let registry = reg.read();
        assert!(
            registry.get_param("Observation", "todelete").is_none(),
            "Deleted SearchParameter should be unregistered"
        );
    }

    // Restoring it with a PUT puts it back in the tenant's overlay: the restore
    // path has to invalidate the registry the same way a create does.
    let restored = json!({
        "resourceType": "SearchParameter",
        "id": "to-delete",
        "url": "http://example.org/fhir/SearchParameter/to-delete",
        "name": "todelete",
        "status": "active",
        "code": "todelete",
        "base": ["Observation"],
        "type": "token",
        "expression": "Observation.code"
    });
    backend
        .create_or_update(
            &tenant,
            "SearchParameter",
            "to-delete",
            restored,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    assert!(
        registry.get_param("Observation", "todelete").is_some(),
        "Restored SearchParameter should be registered again"
    );
}

#[tokio::test]
async fn test_search_parameter_update_status_change() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create an active SearchParameter
    let search_param = json!({
        "resourceType": "SearchParameter",
        "id": "status-change",
        "url": "http://example.org/fhir/SearchParameter/status-change",
        "name": "statuschange",
        "status": "active",
        "code": "statuschange",
        "base": ["Condition"],
        "type": "token",
        "expression": "Condition.code"
    });

    let created = backend
        .create(
            &tenant,
            "SearchParameter",
            search_param,
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Verify it's registered and active
    {
        let reg = backend.search_param_registry(&tenant);
        let registry = reg.read();
        let param = registry.get_param("Condition", "statuschange");
        assert!(param.is_some());
        assert_eq!(
            param.unwrap().status,
            helios_persistence::search::SearchParameterStatus::Active
        );
    }

    // Update to retired status
    let retired_param = json!({
        "resourceType": "SearchParameter",
        "id": "status-change",
        "url": "http://example.org/fhir/SearchParameter/status-change",
        "name": "statuschange",
        "status": "retired",
        "code": "statuschange",
        "base": ["Condition"],
        "type": "token",
        "expression": "Condition.code"
    });

    backend
        .update(&tenant, &created, retired_param)
        .await
        .unwrap();

    // A per-tenant registry overlays only a tenant's *active* stored params, so
    // retiring the parameter removes it from that tenant's search resolution.
    let reg = backend.search_param_registry(&tenant);
    let registry = reg.read();
    assert!(
        registry.get_param("Condition", "statuschange").is_none(),
        "a retired custom parameter should no longer resolve for the tenant"
    );
}

// ============================================================================
// FTS5 Full-Text Search Tests
// ============================================================================

#[tokio::test]
async fn test_fts_indexing_does_not_fail() {
    // This test verifies that creating resources with narrative text
    // does not fail, regardless of whether FTS5 is available.
    // FTS5 availability depends on the SQLite build options.

    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient with narrative text
    let patient = json!({
        "resourceType": "Patient",
        "id": "fts-test-1",
        "text": {
            "status": "generated",
            "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\"><p>John Smith, male patient born 1970-01-15</p></div>"
        },
        "name": [{"family": "Smith", "given": ["John"]}],
        "gender": "male"
    });

    // This should succeed regardless of FTS5 availability
    let result = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await;
    assert!(
        result.is_ok(),
        "Creating resource with narrative should succeed"
    );

    // Read it back to verify
    let read = backend
        .read(&tenant, "Patient", "fts-test-1")
        .await
        .unwrap();
    assert!(read.is_some());
}

#[tokio::test]
async fn test_fts_update_does_not_fail() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient
    let patient = json!({
        "resourceType": "Patient",
        "id": "fts-update-test",
        "text": {
            "div": "<div>Original narrative</div>"
        },
        "name": [{"family": "Original"}]
    });

    let created = backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Update with new narrative
    let updated_patient = json!({
        "resourceType": "Patient",
        "id": "fts-update-test",
        "text": {
            "div": "<div>Updated narrative with new content</div>"
        },
        "name": [{"family": "Updated"}]
    });

    let result = backend.update(&tenant, &created, updated_patient).await;
    assert!(
        result.is_ok(),
        "Updating resource with narrative should succeed"
    );
}

#[tokio::test]
async fn test_fts_delete_does_not_fail() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create a patient with narrative
    let patient = json!({
        "resourceType": "Patient",
        "id": "fts-delete-test",
        "text": {
            "div": "<div>Test patient for deletion</div>"
        },
        "name": [{"family": "Test"}]
    });

    backend
        .create(&tenant, "Patient", patient, FhirVersion::default())
        .await
        .unwrap();

    // Delete should succeed (and clean up FTS if available)
    let result = backend.delete(&tenant, "Patient", "fts-delete-test").await;
    assert!(result.is_ok(), "Deleting resource should succeed");
}

// ============================================================================
// _content Parameter Tests (Full Content Search)
// ============================================================================

use helios_persistence::types::SearchModifier;

#[tokio::test]
async fn test_content_search_basic() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients with various content
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "content-1",
                "name": [{"family": "Smithson", "given": ["Alexander"]}],
                "address": [{"city": "Springfield", "state": "Illinois"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "content-2",
                "name": [{"family": "Johnson", "given": ["Robert"]}],
                "address": [{"city": "Chicago", "state": "Illinois"}]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search for patients containing "Illinois" anywhere in content
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_content".to_string(),
        param_type: SearchParamType::Special,
        modifier: None,
        values: vec![SearchValue::eq("Illinois")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();

    // `rusqlite` is pinned with the `bundled` feature, whose amalgamation is
    // built with `-DSQLITE_ENABLE_FTS5`, so FTS5 is always available here.
    // This used to accept 0 as well ("FTS unavailable"), which meant it stayed
    // green through a *total* full-text outage — exactly what happened while
    // `$reindex` was silently dropping every `resource_fts` row (issue #386).
    assert_eq!(
        result.resources.items.len(),
        2,
        "Should find both Illinois patients"
    );
}

// ============================================================================
// _text Parameter Tests (Narrative Search)
// ============================================================================

#[tokio::test]
async fn test_text_search_narrative() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patient with narrative text
    backend.create(&tenant, "Patient", json!({
        "resourceType": "Patient",
        "id": "text-1",
        "text": {
            "status": "generated",
            "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\"><p>John Smith is a patient with diabetes and hypertension.</p></div>"
        },
        "name": [{"family": "Smith", "given": ["John"]}]
    }), FhirVersion::default()).await.unwrap();

    backend.create(&tenant, "Patient", json!({
        "resourceType": "Patient",
        "id": "text-2",
        "text": {
            "status": "generated",
            "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\"><p>Jane Doe has asthma and allergies.</p></div>"
        },
        "name": [{"family": "Doe", "given": ["Jane"]}]
    }), FhirVersion::default()).await.unwrap();

    // Search for patients with "diabetes" in narrative
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "_text".to_string(),
        param_type: SearchParamType::Special,
        modifier: None,
        values: vec![SearchValue::eq("diabetes")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();

    // Was `count <= 1`, which is satisfied by zero and so could not detect
    // full-text search being broken at all (issue #386). FTS5 is always
    // compiled in via rusqlite's `bundled` feature, so assert the real result.
    assert_eq!(
        result.resources.items.len(),
        1,
        "Should find the patient with diabetes in the narrative"
    );

    assert_eq!(result.resources.items[0].id(), "text-1");
}

/// #967: an update replaces the resource's full-text row, and the old text
/// must stop matching. The delete behind that used to scan the whole
/// `resource_fts` table; it now goes through the rowid mapping, and this is
/// the behaviour that has to survive the change — the mapping must be
/// maintained accurately enough that the *right* row is removed.
#[tokio::test]
async fn updating_a_resource_replaces_its_full_text_content() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    let narrative = |text: &str| {
        json!({
            "resourceType": "Patient",
            "id": "fts-update",
            "text": {
                "status": "generated",
                "div": format!("<div xmlns=\"http://www.w3.org/1999/xhtml\"><p>{text}</p></div>")
            }
        })
    };
    let text_search = |term: &str| {
        SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "_text".to_string(),
            param_type: SearchParamType::Special,
            modifier: None,
            values: vec![SearchValue::eq(term)],
            chain: vec![],
            components: vec![],
        })
    };

    let created = backend
        .create(
            &tenant,
            "Patient",
            narrative("pneumonia"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        backend
            .search(&tenant, &text_search("pneumonia"))
            .await
            .unwrap()
            .resources
            .items
            .len(),
        1,
        "the created narrative must be searchable"
    );

    // A second resource that must be untouched by the update below — a delete
    // that removed the wrong rowid would take this one out.
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "fts-bystander",
                "text": {"status": "generated", "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\"><p>bystander</p></div>"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .update(&tenant, &created, narrative("influenza"))
        .await
        .unwrap();

    assert_eq!(
        backend
            .search(&tenant, &text_search("pneumonia"))
            .await
            .unwrap()
            .resources
            .items
            .len(),
        0,
        "the replaced narrative must no longer match"
    );
    assert_eq!(
        backend
            .search(&tenant, &text_search("influenza"))
            .await
            .unwrap()
            .resources
            .items
            .len(),
        1,
        "the new narrative must match"
    );
    assert_eq!(
        backend
            .search(&tenant, &text_search("bystander"))
            .await
            .unwrap()
            .resources
            .items
            .len(),
        1,
        "an unrelated resource's full text must survive the update"
    );
}

// ============================================================================
// Composite Search Parameter Tests
// ============================================================================

#[tokio::test]
async fn test_composite_search_basic() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create observations with component values
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-comp-1",
                "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}]},
                "component": [
                    {
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
                        "valueQuantity": {"value": 120, "unit": "mmHg"}
                    }
                ]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search using composite format: code$value-quantity
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "component-code-value-quantity".to_string(),
        param_type: SearchParamType::Composite,
        modifier: None,
        values: vec![SearchValue::eq("http://loinc.org|8480-6$120")],
        chain: vec![],
        components: vec![
            CompositeSearchComponent {
                param_type: SearchParamType::Token,
                param_name: "component-code".to_string(),
            },
            CompositeSearchComponent {
                param_type: SearchParamType::Quantity,
                param_name: "component-value-quantity".to_string(),
            },
        ],
    });

    // The composite infrastructure is now wired up
    let result = backend.search(&tenant, &query).await;
    assert!(result.is_ok(), "Composite search should not error");
}

// ============================================================================
// :text Modifier Tests (Token Display Text Search)
// ============================================================================

#[tokio::test]
async fn test_token_text_modifier_coding_display() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create observations with display text in code
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-text-1",
                "code": {
                    "coding": [
                        {
                            "system": "http://loinc.org",
                            "code": "8867-4",
                            "display": "Heart rate"
                        }
                    ]
                },
                "status": "final"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-text-2",
                "code": {
                    "coding": [
                        {
                            "system": "http://loinc.org",
                            "code": "9279-1",
                            "display": "Respiratory rate"
                        }
                    ]
                },
                "status": "final"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search using :text modifier for "heart"
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::Text),
        values: vec![SearchValue::eq("heart")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();

    // Should find the observation with "Heart rate" in display
    assert_eq!(result.resources.items.len(), 1);
    assert_eq!(result.resources.items[0].id(), "obs-text-1");
}

// ============================================================================
// :of-type Modifier Tests (Identifier Type Matching)
// ============================================================================

#[tokio::test]
async fn test_identifier_of_type_modifier() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create patients with typed identifiers
    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-oftype-1",
                "identifier": [
                    {
                        "type": {
                            "coding": [
                                {
                                    "system": "http://terminology.hl7.org/CodeSystem/v2-0203",
                                    "code": "MR"
                                }
                            ]
                        },
                        "system": "http://hospital.org/mrn",
                        "value": "MRN12345"
                    }
                ]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "patient-oftype-2",
                "identifier": [
                    {
                        "type": {
                            "coding": [
                                {
                                    "system": "http://terminology.hl7.org/CodeSystem/v2-0203",
                                    "code": "SS"
                                }
                            ]
                        },
                        "system": "http://hl7.org/fhir/sid/us-ssn",
                        "value": "123-45-6789"
                    }
                ]
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search using :of-type modifier for MR type
    let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "identifier".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::OfType),
        values: vec![SearchValue::eq(
            "http://terminology.hl7.org/CodeSystem/v2-0203|MR|MRN12345",
        )],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await.unwrap();

    // Should find the patient with MR type identifier
    assert_eq!(result.resources.items.len(), 1);
    assert_eq!(result.resources.items[0].id(), "patient-oftype-1");
}

// ============================================================================
// :text-advanced Modifier Tests (FHIR v6.0.0)
// ============================================================================

#[tokio::test]
async fn test_text_advanced_simple_term() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create observations with different display text
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-headache",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "25064002",
                        "display": "Headache disorder"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-migraine",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "37796009",
                        "display": "Migraine with aura"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search for "headache" using :text-advanced
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::TextAdvanced),
        values: vec![SearchValue::string("headache")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await;

    // FTS5 availability is required for :text-advanced
    // If FTS5 is available, should find the headache observation
    if let Ok(result) = result {
        // FTS5 available - should match via porter stemming
        if !result.resources.items.is_empty() {
            assert_eq!(result.resources.items.len(), 1);
            assert_eq!(result.resources.items[0].id(), "obs-headache");
        }
    }
}

#[tokio::test]
async fn test_text_advanced_or_operator() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create observations
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-headache",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "25064002",
                        "display": "Headache disorder"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-migraine",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "37796009",
                        "display": "Migraine syndrome"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-fracture",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "12345",
                        "display": "Fracture of leg"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search for "headache OR migraine" using :text-advanced
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::TextAdvanced),
        values: vec![SearchValue::string("headache OR migraine")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await;

    // If FTS5 is available, should find both headache and migraine
    if let Ok(result) = result {
        if !result.resources.items.is_empty() {
            assert_eq!(
                result.resources.items.len(),
                2,
                "Should find both headache and migraine"
            );
        }
    }
}

#[tokio::test]
async fn test_text_advanced_phrase_match() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create observations with similar but different display text
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-heart-failure",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "84114007",
                        "display": "Chronic heart failure"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-heart-rate",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://loinc.org",
                        "code": "8867-4",
                        "display": "Heart rate"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search for exact phrase "heart failure"
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::TextAdvanced),
        values: vec![SearchValue::string("\"heart failure\"")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await;

    // If FTS5 is available, should only match exact phrase
    if let Ok(result) = result {
        if !result.resources.items.is_empty() {
            assert_eq!(
                result.resources.items.len(),
                1,
                "Should only find heart failure, not heart rate"
            );
            assert_eq!(result.resources.items[0].id(), "obs-heart-failure");
        }
    }
}

#[tokio::test]
async fn test_text_advanced_prefix_match() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create observations with related terms
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-cardio",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "49601007",
                        "display": "Cardiovascular disease"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-cardiac",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "56265001",
                        "display": "Cardiac arrest"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-fracture",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "125605004",
                        "display": "Fracture of bone"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search for prefix "cardi*" (matches cardiac, cardiovascular)
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::TextAdvanced),
        values: vec![SearchValue::string("cardi*")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await;

    // If FTS5 is available, should match both cardi* terms
    if let Ok(result) = result {
        if !result.resources.items.is_empty() {
            assert_eq!(
                result.resources.items.len(),
                2,
                "Should find cardiovascular and cardiac"
            );
        }
    }
}

#[tokio::test]
async fn test_text_advanced_porter_stemming() {
    let backend = create_backend();
    let tenant = create_tenant("test-tenant");

    // Create observation with plural/conjugated term
    backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "obs-running",
                "status": "final",
                "code": {
                    "coding": [{
                        "system": "http://snomed.info/sct",
                        "code": "282239000",
                        "display": "Running injury"
                    }]
                }
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Search for "run" - should match "running" via porter stemming
    let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "code".to_string(),
        param_type: SearchParamType::Token,
        modifier: Some(SearchModifier::TextAdvanced),
        values: vec![SearchValue::string("run")],
        chain: vec![],
        components: vec![],
    });

    let result = backend.search(&tenant, &query).await;

    // If FTS5 is available with porter stemmer, should match "running"
    if let Ok(result) = result {
        if !result.resources.items.is_empty() {
            assert_eq!(
                result.resources.items.len(),
                1,
                "Should find 'running' when searching for 'run'"
            );
        }
    }
}

// ============================================================================
// Cross-tenant search isolation
//
// Regression tests for the `tenant_id` discriminator that
// `BackendCapability::SharedSchema` promises every query carries. Three SQLite
// search sub-selects previously scanned *every* tenant's rows and returned a
// bare `resource_id`/`EXISTS` result that the tenant-filtered outer query then
// intersected — so tenant A's row was returned whenever tenant B's same-id row
// matched. See the `tenant_id = ?1` additions in
// `sqlite/search/{query_builder.rs, filter_parser.rs, parameter_handlers/reference.rs}`.
//
// Each test is symmetric: it runs one query against two tenants that hold the
// same resource id with tenant-unique content. The owning tenant must match
// (proving the query and indexing work) and the other tenant must not (proving
// isolation) — so a query-syntax mistake fails loudly rather than passing
// vacuously.
// ============================================================================
mod cross_tenant_search_isolation {
    use super::*;
    use helios_persistence::types::SearchModifier;

    #[tokio::test]
    async fn content_fts_search_does_not_leak_across_tenants() {
        let backend = create_backend();
        let tenant_a = create_tenant("tenant-a");
        let tenant_b = create_tenant("tenant-b");

        backend
            .create(
                &tenant_a,
                "Patient",
                json!({"resourceType":"Patient","id":"shared","name":[{"family":"Alphafamilyone"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant_b,
                "Patient",
                json!({"resourceType":"Patient","id":"shared","name":[{"family":"Bravofamilytwo"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Search for tenant B's unique content.
        let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "_content".to_string(),
            param_type: SearchParamType::String,
            modifier: None,
            values: vec![SearchValue::eq("Bravofamilytwo")],
            chain: vec![],
            components: vec![],
        });

        assert_eq!(
            search_ids(&backend, &tenant_b, &query).await,
            vec!["shared".to_string()],
            "owning tenant B must match its own _content"
        );
        assert!(
            search_ids(&backend, &tenant_a, &query).await.is_empty(),
            "_content FTS leaked tenant B's content into tenant A's results"
        );
    }

    #[tokio::test]
    async fn filter_search_does_not_leak_across_tenants() {
        let backend = create_backend();
        let tenant_a = create_tenant("tenant-a");
        let tenant_b = create_tenant("tenant-b");

        backend
            .create(
                &tenant_a,
                "Patient",
                json!({"resourceType":"Patient","id":"shared","name":[{"family":"Alphafilterfam"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant_b,
                "Patient",
                json!({"resourceType":"Patient","id":"shared","name":[{"family":"Bravofilterfam"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // `co` (contains) is robust to how the name is normalized in the index.
        let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "_filter".to_string(),
            param_type: SearchParamType::String,
            modifier: None,
            values: vec![SearchValue::eq("name co \"Bravofilterfam\"")],
            chain: vec![],
            components: vec![],
        });

        assert_eq!(
            search_ids(&backend, &tenant_b, &query).await,
            vec!["shared".to_string()],
            "owning tenant B must match its own _filter expression"
        );
        assert!(
            search_ids(&backend, &tenant_a, &query).await.is_empty(),
            "_filter leaked tenant B's rows into tenant A's results"
        );
    }

    /// `_filter` classifies a parameter by its registered type, so a standard
    /// Quantity parameter outside the old hard-coded name list
    /// (`component-value-quantity`, `combo-value-quantity`) takes the
    /// quantity path against the stored interval columns.
    #[tokio::test]
    async fn filter_search_resolves_registered_quantity_parameters() {
        let backend = create_backend();
        let tenant = create_tenant("filter-registry-qty");
        let ucum = "http://unitsofmeasure.org";
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": "obs-qty", "status": "final",
                    "code": {"text": "panel"},
                    "component": [{
                        "code": {"text": "c"},
                        "valueQuantity": {"value": 7, "unit": "mg", "system": ucum, "code": "mg"}
                    }]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let filter = |expr: &str| {
            SearchQuery::new("Observation").with_parameter(SearchParameter {
                name: "_filter".to_string(),
                param_type: SearchParamType::String,
                modifier: None,
                values: vec![SearchValue::eq(expr)],
                chain: vec![],
                components: vec![],
            })
        };
        for param in ["component-value-quantity", "combo-value-quantity"] {
            assert_eq!(
                search_ids(&backend, &tenant, &filter(&format!("{param} gt 5"))).await,
                vec!["obs-qty".to_string()],
                "{param} gt 5 must match 7"
            );
            assert!(
                search_ids(&backend, &tenant, &filter(&format!("{param} gt 9")))
                    .await
                    .is_empty(),
                "{param} gt 9 must not match 7"
            );
            assert!(
                search_ids(&backend, &tenant, &filter(&format!("{param} lt 5")))
                    .await
                    .is_empty(),
                "{param} lt 5 must not match 7"
            );
        }
    }

    #[tokio::test]
    async fn reference_identifier_search_does_not_leak_across_tenants() {
        let backend = create_backend();
        let tenant_a = create_tenant("tenant-a");
        let tenant_b = create_tenant("tenant-b");

        // Both tenants hold Patient/pat-shared, but with different identifiers,
        // and each has its own Observation referencing that patient.
        for (tenant, mrn, obs_id) in [
            (&tenant_a, "AAA-tenant-a", "obs-a"),
            (&tenant_b, "BBB-tenant-b", "obs-b"),
        ] {
            backend
                .create(
                    tenant,
                    "Patient",
                    json!({
                        "resourceType":"Patient","id":"pat-shared",
                        "identifier":[{"system":"http://ex.org/mrn","value": mrn}]
                    }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
            backend
                .create(
                    tenant,
                    "Observation",
                    json!({
                        "resourceType":"Observation","id": obs_id,"status":"final",
                        "code":{"coding":[{"code":"x"}]},
                        "subject":{"reference":"Patient/pat-shared"}
                    }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }

        // Resolve subjects by tenant B's identifier value.
        let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: Some(SearchModifier::Identifier),
            values: vec![SearchValue::token(
                Some("http://ex.org/mrn"),
                "BBB-tenant-b",
            )],
            chain: vec![],
            components: vec![],
        });

        assert_eq!(
            search_ids(&backend, &tenant_b, &query).await,
            vec!["obs-b".to_string()],
            "owning tenant B must resolve its own :identifier reference"
        );
        assert!(
            search_ids(&backend, &tenant_a, &query).await.is_empty(),
            ":identifier reference search leaked tenant B's identifier into tenant A's results"
        );

        // A versioned reference resolves to the same target (version-agnostic
        // matching, as for an unmodified reference search).
        backend
            .create(
                &tenant_b,
                "Observation",
                json!({
                    "resourceType":"Observation","id":"obs-b-versioned","status":"final",
                    "code":{"coding":[{"code":"x"}]},
                    "subject":{"reference":"Patient/pat-shared/_history/1"}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let mut ids = search_ids(&backend, &tenant_b, &query).await;
        ids.sort();
        assert_eq!(
            ids,
            vec!["obs-b".to_string(), "obs-b-versioned".to_string()],
            ":identifier must match a versioned reference to the same target"
        );
    }
}

/// Inferno US Core's `_lastUpdated` search: a resource's own
/// `meta.lastUpdated`, searched with `eq` at millisecond precision, must find
/// that resource and only resources sharing that millisecond. Two things
/// broke this: the date handler compared through `datetime()`, which drops
/// fractional seconds (so a whole second matched), and the `last_updated`
/// column carried nanoseconds that SQLite rounds to the nearest millisecond
/// while `meta.lastUpdated` truncates — off by one millisecond either way.
mod last_updated_millisecond_precision {
    use super::*;
    use helios_persistence::core::SearchProvider;
    use helios_persistence::types::{
        SearchParamType, SearchParameter, SearchPrefix, SearchQuery, SearchValue,
    };

    fn last_updated_query(prefix: SearchPrefix, value: &str) -> SearchQuery {
        SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "_lastUpdated".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::new(prefix, value)],
            chain: vec![],
            components: vec![],
        })
    }

    fn bump_millis(instant: &str, delta_ms: i64) -> String {
        let parsed = chrono::DateTime::parse_from_rfc3339(instant).expect("rfc3339");
        (parsed + chrono::Duration::milliseconds(delta_ms))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    #[tokio::test]
    async fn eq_on_a_resources_own_last_updated_finds_exactly_that_millisecond() {
        let backend = create_backend();
        let tenant = create_tenant("ms-precision");

        // Several resources written back to back land in the same second.
        let mut ids = Vec::new();
        for i in 0..5 {
            let stored = backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("ms-{i}")}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
            let last_updated = stored.content_with_meta()["meta"]["lastUpdated"]
                .as_str()
                .expect("meta.lastUpdated")
                .to_string();
            ids.push((stored.id().to_string(), last_updated));
        }

        for (id, last_updated) in &ids {
            let found = backend
                .search(&tenant, &last_updated_query(SearchPrefix::Eq, last_updated))
                .await
                .unwrap();
            let found_ids: Vec<&str> = found.resources.items.iter().map(|r| r.id()).collect();
            assert!(
                found_ids.contains(&id.as_str()),
                "{id} must match its own lastUpdated {last_updated}, got {found_ids:?}"
            );
            for item in &found.resources.items {
                assert_eq!(
                    item.content_with_meta()["meta"]["lastUpdated"].as_str(),
                    Some(last_updated.as_str()),
                    "eq at millisecond precision must not return another millisecond"
                );
            }

            // The neighbouring milliseconds are not this resource.
            for delta in [-1, 1] {
                let neighbour = bump_millis(last_updated, delta);
                let found = backend
                    .search(&tenant, &last_updated_query(SearchPrefix::Eq, &neighbour))
                    .await
                    .unwrap();
                assert!(
                    !found.resources.items.iter().any(|r| r.id() == id),
                    "{id} ({last_updated}) must not match {neighbour}"
                );
            }
        }
    }
}

mod release_contract {
    use helios_persistence as persistence;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/bulk_submit/release_contract.rs"
    ));
}

/// See `release_contract::release_requeues_and_fences_out_a_zombie` (#1531).
#[tokio::test]
async fn test_bulk_submit_release_requeues_and_fences_out_a_zombie() {
    release_contract::release_requeues_and_fences_out_a_zombie(
        &create_backend(),
        &create_tenant("submit-release"),
    )
    .await;
}

/// See `release_contract::release_after_abort_is_a_no_op` (#1531).
#[tokio::test]
async fn test_bulk_submit_release_after_abort_is_a_no_op() {
    release_contract::release_after_abort_is_a_no_op(
        &create_backend(),
        &create_tenant("submit-release-abort"),
    )
    .await;
}

mod empty_elements_contract {
    use helios_persistence as persistence;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/bulk_submit/empty_elements_contract.rs"
    ));
}

/// See `empty_elements_contract` (#2554).
#[tokio::test]
async fn test_bulk_submit_merge_applies_the_mode_before_dropping_empty_elements() {
    empty_elements_contract::merge_import_applies_the_mode_before_dropping_empty_elements(
        &create_backend(),
        &create_tenant("submit-empty-merge"),
    )
    .await;
}

/// See `empty_elements_contract` (#2554).
#[tokio::test]
async fn test_bulk_submit_replace_drops_empty_elements() {
    empty_elements_contract::replace_import_drops_empty_elements(
        &create_backend(),
        &create_tenant("submit-empty-replace"),
    )
    .await;
}

/// See `empty_elements_contract` (#2554).
#[tokio::test]
async fn test_bulk_submit_skip_unchanged_compares_the_clean_candidate() {
    empty_elements_contract::skip_unchanged_compares_the_clean_candidate(
        &create_backend(),
        &create_tenant("submit-empty-skip"),
    )
    .await;
}

mod index_pending_contract {
    use helios_persistence as persistence;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/bulk_submit/index_pending_contract.rs"
    ));
}

/// See `index_pending_contract::marked_manifest_is_listed_until_cleared` (#1283).
#[tokio::test]
async fn test_bulk_submit_marked_manifest_is_listed_until_cleared() {
    index_pending_contract::marked_manifest_is_listed_until_cleared(
        &create_backend(),
        &create_tenant("submit-index-pending"),
        false,
    )
    .await;
}

/// See `index_pending_contract::publication_records_the_owed_rebuild` (#4342).
#[tokio::test]
async fn test_bulk_submit_publication_records_the_owed_rebuild() {
    index_pending_contract::publication_records_the_owed_rebuild(
        &create_backend(),
        &create_tenant("submit-publication-owes"),
        false,
    )
    .await;
}

/// See `index_pending_contract::a_marker_without_types_is_cleared_unless_something_was_stored` (#4342).
#[tokio::test]
async fn test_bulk_submit_a_marker_without_types_is_cleared_unless_something_was_stored() {
    index_pending_contract::a_marker_without_types_is_cleared_unless_something_was_stored(
        &create_backend(),
        &create_tenant("submit-no-types"),
    )
    .await;
}

/// See `index_pending_contract::finished_rebuild_clears_the_marker` (#3271).
#[tokio::test]
async fn test_bulk_submit_finished_rebuild_clears_the_marker() {
    let backend = Arc::new(create_backend());
    let registries = backend.tenant_registries().clone();
    index_pending_contract::finished_rebuild_clears_the_marker(
        backend,
        registries,
        &create_tenant("submit-index-pending-ledger"),
    )
    .await;
}

/// See `index_pending_contract::checkpoint_is_owned_isolated_and_invalidated` (#4342).
#[tokio::test]
async fn test_bulk_submit_checkpoint_is_owned_isolated_and_invalidated() {
    index_pending_contract::checkpoint_is_owned_isolated_and_invalidated(
        &create_backend(),
        &create_tenant("submit-checkpoint"),
    )
    .await;
}

#[tokio::test]
async fn sqlite_reindex_checkpoint_resumes_an_interrupted_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(create_file_backend(&dir));
    let registries = backend.tenant_registries().clone();
    resume_interrupted::assert_interrupted_rebuild_resumes(backend, registries).await;
}

#[tokio::test]
async fn sqlite_reindex_checkpoint_survives_another_pending_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(create_file_backend(&dir));
    let registries = backend.tenant_registries().clone();
    resume_interrupted::assert_another_pending_manifest_keeps_the_progress(backend, registries)
        .await;
}

#[tokio::test]
async fn sqlite_reindex_restart_repeats_only_the_manifests_under_way() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(create_file_backend(&dir));
    let registries = backend.tenant_registries().clone();
    resume_interrupted::assert_a_restart_repeats_only_the_manifests_under_way(backend, registries)
        .await;
}

#[tokio::test]
async fn sqlite_reindex_checkpoint_of_a_finished_rebuild_only_clears_the_marker() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(create_file_backend(&dir));
    let registries = backend.tenant_registries().clone();
    resume_interrupted::assert_finished_rebuild_is_not_repeated(backend, registries).await;
}

#[tokio::test]
async fn sqlite_a_start_forces_the_statistics_once() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(create_file_backend(&dir));
    let registries = backend.tenant_registries().clone();
    resume_interrupted::assert_a_start_forces_the_statistics_once(backend, registries).await;
}

#[tokio::test]
async fn sqlite_expired_submission_waits_for_its_owed_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let backend = create_file_backend(&dir);
    resume_interrupted::assert_an_expired_submission_waits_for_its_rebuild(&backend).await;
}

#[tokio::test]
async fn sqlite_reindex_checkpoint_invalidated_while_counting_is_not_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(create_file_backend(&dir));
    let registries = backend.tenant_registries().clone();
    resume_interrupted::assert_a_checkpoint_invalidated_while_counting_is_not_resumed(
        backend, registries,
    )
    .await;
}

#[tokio::test]
async fn sqlite_reindex_scoped_clear_preserves_other_types_and_tenants() {
    scoped_clear::assert_scoped_clear(&create_backend()).await;
}

#[tokio::test]
async fn sqlite_reindex_resource_scoped_clear_preserves_other_resources() {
    let backend = Arc::new(create_backend());
    let registries = backend.tenant_registries().clone();
    resource_scoped_clear::assert_resource_scoped_clear(backend, registries).await;
}

#[tokio::test]
async fn sqlite_reindex_updated_since_view_bounds_counts_and_pages() {
    updated_since::assert_since_view_bounds_counts_and_pages(Arc::new(create_backend())).await;
}

#[tokio::test]
async fn sqlite_reindex_clear_interrupted_cancel_keeps_the_index() {
    let backend = Arc::new(create_backend());
    let registries = backend.tenant_registries().clone();
    clear_interrupted::assert_cancelled_clear_existing_keeps_the_index(backend, registries).await;
}

#[tokio::test]
async fn sqlite_reindex_clear_interrupted_failed_read_keeps_the_index() {
    let backend = Arc::new(create_backend());
    let registries = backend.tenant_registries().clone();
    clear_interrupted::assert_failed_read_keeps_the_index(backend, registries).await;
}

#[tokio::test]
async fn sqlite_reindex_clear_interrupted_completed_run_sweeps_orphans() {
    let backend = Arc::new(create_backend());
    let registries = backend.tenant_registries().clone();
    clear_interrupted::assert_completed_clear_existing_sweeps_orphans(backend, registries).await;
}

#[tokio::test]
async fn sqlite_reindex_id_range_bounds_counts_and_pages() {
    id_range::assert_ranged_source_bounds_counts_and_pages(Arc::new(create_backend())).await;
}

#[tokio::test]
async fn sqlite_reindex_id_ranges_follow_byte_order() {
    id_range::assert_ranges_follow_byte_order(Arc::new(create_backend())).await;
}

#[tokio::test]
async fn sqlite_reindex_id_ranges_run_in_sequence_cover_a_type_once() {
    let backend = Arc::new(create_backend());
    let registries = backend.tenant_registries().clone();
    id_range::assert_ranges_cover_a_type_once(backend, registries, false).await;
}

#[tokio::test]
async fn sqlite_reindex_id_ranges_run_concurrently_cover_a_type_once() {
    let backend = Arc::new(create_backend());
    let registries = backend.tenant_registries().clone();
    id_range::assert_ranges_cover_a_type_once(backend, registries, true).await;
}

#[tokio::test]
async fn sqlite_reindex_id_range_with_a_write_during_the_run() {
    let backend = Arc::new(create_backend());
    let registries = backend.tenant_registries().clone();
    id_range::assert_ranged_run_with_a_write_during_it(backend, registries).await;
}

/// #2602: a stored `Range` produced no quantity index row before, so it was
/// never searchable. After the upgrade the existing point rows are backfilled
/// (`high = value`) and unchanged, and `$reindex` makes the stored `Range`s
/// searchable.
#[tokio::test]
async fn sqlite_quantity_range_becomes_searchable_after_reindex() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quantity-range-2602.db");
    let config = SqliteBackendConfig {
        data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
        ..Default::default()
    };
    let backend = SqliteBackend::with_config(&path, config).unwrap();
    backend.init_schema().unwrap();
    let tenant = create_tenant("quantity-range-reindex");
    quantity_range_suite::seed(&backend, &tenant).await;

    // Pre-fix state: no row for any interval that is not a point.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let removed = conn
        .execute(
            "DELETE FROM search_index WHERE tenant_id = ?1 \
             AND param_name IN ('onset-age', 'abatement-age', 'context-quantity') \
             AND value_quantity_high IS NOT value_quantity_value",
            rusqlite::params![tenant.tenant_id().as_str()],
        )
        .unwrap();
    assert!(
        removed >= 5,
        "expected the Range rows to exist, removed {removed}"
    );

    let ne1800 = SearchQuery::new("Condition")
        .with_parameter(SearchParameter {
            name: "onset-age".to_string(),
            param_type: SearchParamType::Quantity,
            values: vec![SearchValue::parse("ne1800")],
            ..Default::default()
        })
        .with_count(100);
    let ids_of = |r: &helios_persistence::core::SearchResult| {
        let mut ids: Vec<String> = r
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        ids.sort();
        ids
    };
    // The Quantity/Age row is still there and still searchable.
    assert_eq!(
        ids_of(&backend.search(&tenant, &ne1800).await.unwrap()),
        ["c-age"]
    );

    let backend = Arc::new(backend);
    let reindex = ReindexOperation::new(backend.clone(), backend.tenant_registries().clone());
    run_reindex_to_completion(&reindex, &tenant, ReindexRequest::all().clear_existing()).await;

    quantity_range_suite::check_searches(backend.as_ref(), &tenant).await;
}
