//! Shared persistence contract suite for peek-by-slice (`SofRunner::supports_slices`,
//! `SofRunner::peek_page_bound`, and `ViewFilters::slice`).
//!
//! Designed to be included from every slice-capable backend's integration test
//! binary (`sof_sqlite_runner.rs`, `sof_pg_runner.rs`, MongoDB, S3, and
//! composites). Each invocation isolates its data under a caller-supplied
//! tenant prefix.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use helios_fhir::FhirVersion;
use helios_persistence::core::ResourceStorage;
use helios_persistence::core::sof_runner::{
    CohortSource, PageBound, SofError, SofRunner, ViewFilters, ViewSlice,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use serde_json::{Value, json};

/// Backend-specific expectations for the shared peek contract suite.
#[derive(Debug, Clone)]
pub struct PeekSuiteOptions {
    /// True on backends (such as S3 object storage) where `peek_page_bound`
    /// counts tombstone markers in `PageBound::count` while `run_view` skips
    /// deleted resources. SQL/Mongo index walks exclude tombstones (`false`).
    pub tombstones_counted_in_bounds: bool,
    /// True when the backend maintains a local reference index for non-Patient
    /// `patient` / `group` filters (`false` on search-offloaded composites).
    pub supports_compartment_filter: bool,
    /// True when the 1 ms heavy-expansion timeout fixture reliably forces a
    /// `SofError::Timeout` on this backend, so the suite MUST fail if the
    /// runner ignores the statement timeout budget (F7).
    pub can_force_timeout: bool,
}

impl Default for PeekSuiteOptions {
    fn default() -> Self {
        Self {
            tombstones_counted_in_bounds: false,
            supports_compartment_filter: true,
            can_force_timeout: true,
        }
    }
}

fn tenant(name: &str) -> TenantContext {
    TenantContext::new(TenantId::new(name), TenantPermissions::full_access())
}

async fn collect_rows(
    runner: &dyn SofRunner,
    tenant: &TenantContext,
    view: Value,
    filters: ViewFilters,
) -> Vec<Value> {
    let mut stream = runner
        .run_view(tenant, view, filters)
        .await
        .expect("run_view must succeed");
    let mut rows = Vec::new();
    while let Some(item) = stream.next().await {
        rows.push(item.expect("row must not error"));
    }
    rows
}

fn canonical_multiset(mut rows: Vec<Value>) -> Vec<String> {
    let mut encoded: Vec<String> = rows
        .drain(..)
        .map(|v| serde_json::to_string(&v).expect("serialize row"))
        .collect();
    encoded.sort();
    encoded
}

/// Walks every page of `resource_type` with page size `page_size` and returns
/// all `(after, bound)` pairs.
async fn walk_all_bounds(
    runner: &dyn SofRunner,
    tenant: &TenantContext,
    resource_type: &str,
    page_size: usize,
) -> Vec<(String, PageBound)> {
    let mut out = Vec::new();
    let mut cursor = String::new();
    let mut guard = 0usize;
    loop {
        guard += 1;
        assert!(guard <= 10_000, "bound walk did not terminate");
        let bound = runner
            .peek_page_bound(tenant, resource_type, &cursor, page_size)
            .await
            .expect("peek_page_bound must succeed");
        let Some(through) = bound.through.clone() else {
            assert_eq!(bound.count, 0);
            assert!(!bound.has_more);
            break;
        };
        if !cursor.is_empty() {
            assert!(
                through > cursor,
                "cursor must strictly increase: prev={cursor:?}, next={through:?}"
            );
        }
        let has_more = bound.has_more;
        out.push((cursor, bound));
        if !has_more {
            break;
        }
        cursor = through;
    }
    out
}

/// Runs a view page-by-page using `peek_page_bound` + `ViewSlice::Range` and
/// concatenates all emitted rows in slice order.
async fn run_sliced_all_pages(
    runner: &dyn SofRunner,
    tenant: &TenantContext,
    view: &Value,
    resource_type: &str,
    base_filters: &ViewFilters,
    page_size: usize,
) -> Vec<Value> {
    let pages = walk_all_bounds(runner, tenant, resource_type, page_size).await;
    let mut all_rows = Vec::new();
    for (after, bound) in pages {
        let through = bound.through.expect("non-empty bound has cursor");
        let mut filters = base_filters.clone();
        filters.slice = Some(ViewSlice::Range { after, through });
        let page_rows = collect_rows(runner, tenant, view.clone(), filters).await;
        all_rows.extend(page_rows);
    }
    all_rows
}

fn flat_patient_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": [{
            "column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "gender", "path": "gender", "type": "code"},
                {"name": "active", "path": "active", "type": "boolean"}
            ]
        }]
    })
}

fn foreach_patient_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": [
            {"column": [{"name": "id", "path": "id", "type": "id"}]},
            {"forEachOrNull": "name", "column": [
                {"name": "family", "path": "family", "type": "string"}
            ]}
        ]
    })
}

fn union_patient_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": [{
            "unionAll": [
                {"column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "label", "path": "gender", "type": "string"}
                ]},
                {"forEach": "name", "column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "label", "path": "family", "type": "string"}
                ]}
            ]
        }]
    })
}

fn wide_union_patient_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": [{
            "unionAll": [
                {"column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "branch", "path": "'b0'", "type": "string"},
                    {"name": "val", "path": "gender", "type": "string"}
                ]},
                {"forEach": "name", "column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "branch", "path": "'b1'", "type": "string"},
                    {"name": "val", "path": "family", "type": "string"}
                ]},
                {"column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "branch", "path": "'b2'", "type": "string"},
                    {"name": "val", "path": "id", "type": "string"}
                ]},
                {"forEachOrNull": "name", "column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "branch", "path": "'b3'", "type": "string"},
                    {"name": "val", "path": "family", "type": "string"}
                ]}
            ]
        }]
    })
}

fn repeat_qr_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "QuestionnaireResponse",
        "status": "active",
        "select": [
            {"column": [{"name": "id", "path": "id", "type": "id"}]},
            {"repeat": ["item", "answer.item"], "column": [
                {"name": "link", "path": "linkId", "type": "string"}
            ]}
        ]
    })
}

fn observation_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [{
            "column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code", "path": "code.coding.first().code", "type": "code"}
            ]
        }]
    })
}

/// Runs the full persistence peek-by-slice contract suite against `storage`
/// and `runner`.
pub async fn run_suite<S: ResourceStorage + Sync>(
    storage: &S,
    runner: Arc<dyn SofRunner>,
    tenant_prefix: &str,
    opts: PeekSuiteOptions,
) {
    assert!(
        runner.supports_slices(),
        "runner {} must report supports_slices() == true",
        runner.runner_name()
    );

    let main_tenant = tenant(&format!("{tenant_prefix}-main"));
    let other_tenant = tenant(&format!("{tenant_prefix}-other"));

    // 1. Empty type bound + invalid view on empty type (§7.1.2).
    let empty_bound = runner
        .peek_page_bound(&main_tenant, "Patient", "", 256)
        .await
        .expect("empty type bound must succeed");
    assert_eq!(
        empty_bound,
        PageBound {
            count: 0,
            through: None,
            has_more: false,
        }
    );

    let invalid_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Condition",
        "status": "active",
        "select": [{
            "column": [{"name": "bad", "path": "invalid(((", "type": "string"}]
        }]
    });
    let invalid_filters = ViewFilters {
        limit: Some(1),
        slice: Some(ViewSlice::Range {
            after: String::new(),
            through: String::new(),
        }),
        ..Default::default()
    };
    let err = match runner
        .run_view(&main_tenant, invalid_view, invalid_filters)
        .await
    {
        Err(e) => e,
        Ok(_) => panic!("invalid view on an empty type must still fail validation/compilation"),
    };
    assert!(
        matches!(
            err,
            SofError::InvalidViewDefinition(_) | SofError::Uncompilable { .. }
        ),
        "expected compile/validation error on empty type, got {err:?}"
    );

    // 2. Seed deterministic IDs including `-`, `.`, uppercase/lowercase, digits,
    //    plus a tombstone-heavy prefix and a distractor tenant.
    let tombstone_ids = ["0-del-1", "0-del-2", "0-del-3", "0-del-4", "a-del-mid"];
    for id in tombstone_ids {
        storage
            .create(
                &main_tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": id, "active": false}),
                FhirVersion::R4,
            )
            .await
            .expect("seed tombstone patient");
        storage
            .delete(&main_tenant, "Patient", id)
            .await
            .expect("delete tombstone patient");
    }

    // Distractor tenant resources must never leak into main_tenant bounds or rows.
    for id in ["other-1", "other-2", "a"] {
        storage
            .create(
                &other_tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": id,
                    "gender": "other",
                    "active": true,
                    "name": [{"family": "Foreign"}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed other tenant patient");
    }

    let live_ids = [
        "A", "a", "a-b", "a.b", "a0", "p-001", "p-002", "p-003", "p-004", "p-005", "p-006", "p-007",
    ];
    for (idx, id) in live_ids.iter().enumerate() {
        let gender = if idx % 2 == 0 { "female" } else { "male" };
        let names = match idx % 3 {
            0 => json!([]),
            1 => json!([{"family": format!("Fam-{id}-1")}]),
            _ => json!([
                {"family": format!("Fam-{id}-1")},
                {"family": format!("Fam-{id}-2")}
            ]),
        };
        let mut resource = json!({
            "resourceType": "Patient",
            "id": id,
            "gender": gender,
            "active": idx % 2 == 0,
        });
        if !names.as_array().unwrap().is_empty() {
            resource["name"] = names;
        }
        storage
            .create(&main_tenant, "Patient", resource, FhirVersion::R4)
            .await
            .expect("seed live patient");
    }

    // Create deep `_history` on Patient/a (5 updates -> 6 versions total) so
    // backends with per-version objects (S3) or history tables prove history
    // versions never inflate `peek_page_bound` counts or emit stale rows.
    let mut current_a = storage
        .read(&main_tenant, "Patient", "a")
        .await
        .expect("read Patient/a")
        .expect("Patient/a exists");
    for rev in 1..=5 {
        let updated = json!({
            "resourceType": "Patient",
            "id": "a",
            "gender": if rev == 5 { "male" } else { "other" },
            "active": rev == 5,
            "name": [{"family": format!("Fam-a-rev{rev}")}]
        });
        current_a = storage
            .update(&main_tenant, &current_a, updated)
            .await
            .expect("update Patient/a for deep history");
    }

    // Seed Observations referencing specific patients + a Group.
    for (obs_id, pat_id, code) in [
        ("obs-1", "a", "1001"),
        ("obs-2", "a-b", "1002"),
        ("obs-3", "a.b", "1003"),
        ("obs-4", "p-001", "1004"),
        ("obs-5", "p-002", "1005"),
    ] {
        storage
            .create(
                &main_tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": obs_id,
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": code}]},
                    "subject": {"reference": format!("Patient/{pat_id}")}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed observation");
    }

    storage
        .create(
            &main_tenant,
            "Group",
            json!({
                "resourceType": "Group",
                "id": "grp-peek",
                "type": "person",
                "actual": true,
                "member": [
                    {"entity": {"reference": "Patient/a"}},
                    {"entity": {"reference": "Patient/a.b"}},
                    {"entity": {"reference": "Patient/p-002"}}
                ]
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed group");

    // Seed QuestionnaireResponses for `repeat` views.
    for qr_id in ["qr-1", "qr-2", "qr-3", "qr-4", "qr-5"] {
        storage
            .create(
                &main_tenant,
                "QuestionnaireResponse",
                json!({
                    "resourceType": "QuestionnaireResponse",
                    "id": qr_id,
                    "status": "completed",
                    "item": [
                        {
                            "linkId": format!("{qr_id}-L1"),
                            "item": [
                                {"linkId": format!("{qr_id}-L1.1")},
                                {"linkId": format!("{qr_id}-L1.2")}
                            ]
                        },
                        {
                            "linkId": format!("{qr_id}-L2"),
                            "answer": [{
                                "valueString": "ok",
                                "item": [{"linkId": format!("{qr_id}-L2.a")}]
                            }]
                        }
                    ]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed qr");
    }

    // 3. Page bounds checks: tiny page sizes, exact boundary, max=0, tombstones.
    let zero_bound = runner
        .peek_page_bound(&main_tenant, "Patient", "", 0)
        .await
        .expect("max=0 bound");
    assert_eq!(zero_bound.count, 0);
    assert_eq!(zero_bound.through, None);
    assert!(
        zero_bound.has_more,
        "max=0 with live resources has_more=true"
    );

    let expected_bound_total = if opts.tombstones_counted_in_bounds {
        live_ids.len() + tombstone_ids.len()
    } else {
        live_ids.len()
    };

    for page_size in [1, 2, 3, 5, expected_bound_total, expected_bound_total + 10] {
        let pages = walk_all_bounds(runner.as_ref(), &main_tenant, "Patient", page_size).await;
        let total: usize = pages.iter().map(|(_, b)| b.count).sum();
        assert_eq!(
            total,
            expected_bound_total,
            "page_size={page_size}: sum of page counts must equal expected bound count (live={}, tombstones={}, counted={})",
            live_ids.len(),
            tombstone_ids.len(),
            opts.tombstones_counted_in_bounds,
        );
        assert!(
            !pages.last().unwrap().1.has_more,
            "last page must have has_more=false"
        );
        for (_, b) in &pages[..pages.len() - 1] {
            assert!(b.has_more, "non-final page must have has_more=true");
            assert_eq!(b.count, page_size);
        }
    }

    // Exact boundary: max == expected_bound_total => single page, has_more == false.
    let exact = runner
        .peek_page_bound(&main_tenant, "Patient", "", expected_bound_total)
        .await
        .expect("exact bound");
    assert_eq!(exact.count, expected_bound_total);
    assert!(!exact.has_more, "exactly S resources => has_more=false");

    let one_short = runner
        .peek_page_bound(&main_tenant, "Patient", "", expected_bound_total - 1)
        .await
        .expect("one-short bound");
    assert_eq!(one_short.count, expected_bound_total - 1);
    assert!(one_short.has_more, "S-1 resources => has_more=true");

    // 4. Slice multiset equivalence (G3) & determinism (G4) across all view shapes.
    let shapes: Vec<(&str, &str, Value)> = vec![
        ("flat", "Patient", flat_patient_view()),
        ("forEachOrNull", "Patient", foreach_patient_view()),
        ("unionAll", "Patient", union_patient_view()),
        ("wideUnionAll", "Patient", wide_union_patient_view()),
        ("repeat", "QuestionnaireResponse", repeat_qr_view()),
    ];

    for (label, rtype, view) in &shapes {
        let full = collect_rows(
            runner.as_ref(),
            &main_tenant,
            view.clone(),
            ViewFilters::default(),
        )
        .await;
        assert!(!full.is_empty(), "{label}: fixture must produce rows");
        let full_multiset = canonical_multiset(full);

        for page_size in [1, 2, 3] {
            let sliced = run_sliced_all_pages(
                runner.as_ref(),
                &main_tenant,
                view,
                rtype,
                &ViewFilters::default(),
                page_size,
            )
            .await;
            assert_eq!(
                canonical_multiset(sliced),
                full_multiset,
                "{label} page_size={page_size}: sliced pages must equal full run multiset (G3)"
            );
        }

        // G4 determinism: two identical sliced runs (including a mid-page limit)
        // must produce identical rows in identical order.
        let first_bound = runner
            .peek_page_bound(&main_tenant, rtype, "", 4)
            .await
            .expect("bound for G4");
        let through = first_bound.through.expect("non-empty bound");
        let slice_filters = ViewFilters {
            slice: Some(ViewSlice::Range {
                after: String::new(),
                through: through.clone(),
            }),
            ..Default::default()
        };
        let run1 = collect_rows(
            runner.as_ref(),
            &main_tenant,
            view.clone(),
            slice_filters.clone(),
        )
        .await;
        let run2 = collect_rows(runner.as_ref(), &main_tenant, view.clone(), slice_filters).await;
        assert_eq!(run1, run2, "{label}: sliced run must be deterministic (G4)");

        if run1.len() > 2 {
            let lim_filters = ViewFilters {
                limit: Some(2),
                slice: Some(ViewSlice::Range {
                    after: String::new(),
                    through,
                }),
                ..Default::default()
            };
            let lim1 = collect_rows(
                runner.as_ref(),
                &main_tenant,
                view.clone(),
                lim_filters.clone(),
            )
            .await;
            let lim2 = collect_rows(runner.as_ref(), &main_tenant, view.clone(), lim_filters).await;
            assert_eq!(lim1.len(), 2, "{label}: slice limit=2 must cap rows");
            assert_eq!(
                lim1, lim2,
                "{label}: limited slice must be deterministic (G4)"
            );
            assert_eq!(
                lim1,
                run1[..2],
                "{label}: limited slice must be a prefix of the unlimited slice"
            );
        }
    }

    // 5. Filter composition: `patient`, `group`, `_since` compose with slices.
    let patient_filter = ViewFilters {
        patient: vec!["Patient/a".into(), "Patient/p-003".into()],
        ..Default::default()
    };
    let full_patient_filtered = collect_rows(
        runner.as_ref(),
        &main_tenant,
        flat_patient_view(),
        patient_filter.clone(),
    )
    .await;
    let sliced_patient_filtered = run_sliced_all_pages(
        runner.as_ref(),
        &main_tenant,
        &flat_patient_view(),
        "Patient",
        &patient_filter,
        2,
    )
    .await;
    assert_eq!(
        canonical_multiset(sliced_patient_filtered),
        canonical_multiset(full_patient_filtered),
        "patient filter must compose with slice"
    );

    let group_filter = ViewFilters {
        group: vec!["Group/grp-peek".into()],
        ..Default::default()
    };
    let full_group_filtered = collect_rows(
        runner.as_ref(),
        &main_tenant,
        flat_patient_view(),
        group_filter.clone(),
    )
    .await;
    let sliced_group_filtered = run_sliced_all_pages(
        runner.as_ref(),
        &main_tenant,
        &flat_patient_view(),
        "Patient",
        &group_filter,
        2,
    )
    .await;
    assert_eq!(full_group_filtered.len(), 3);
    assert_eq!(
        canonical_multiset(sliced_group_filtered),
        canonical_multiset(full_group_filtered),
        "group filter must compose with slice"
    );

    if opts.supports_compartment_filter {
        let obs_group_full = collect_rows(
            runner.as_ref(),
            &main_tenant,
            observation_view(),
            group_filter.clone(),
        )
        .await;
        let obs_group_sliced = run_sliced_all_pages(
            runner.as_ref(),
            &main_tenant,
            &observation_view(),
            "Observation",
            &group_filter,
            2,
        )
        .await;
        assert_eq!(obs_group_full.len(), 3);
        assert_eq!(
            canonical_multiset(obs_group_sliced),
            canonical_multiset(obs_group_full),
            "Observation group filter must compose with slice"
        );
    }

    // `_since` filter: record a timestamp after existing patients, then create one newer patient.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let since_cutoff = chrono::Utc::now();
    tokio::time::sleep(Duration::from_millis(20)).await;
    storage
        .create(
            &main_tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "p-999-new",
                "gender": "female",
                "active": true
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed newer patient");
    let since_filter = ViewFilters {
        since: Some(since_cutoff),
        ..Default::default()
    };
    let full_since = collect_rows(
        runner.as_ref(),
        &main_tenant,
        flat_patient_view(),
        since_filter.clone(),
    )
    .await;
    let sliced_since = run_sliced_all_pages(
        runner.as_ref(),
        &main_tenant,
        &flat_patient_view(),
        "Patient",
        &since_filter,
        3,
    )
    .await;
    assert_eq!(full_since.len(), 1);
    assert_eq!(full_since[0]["id"], "p-999-new");
    assert_eq!(
        canonical_multiset(sliced_since),
        canonical_multiset(full_since),
        "_since filter must compose with slice"
    );

    // 6. Statement timeout clone keeps slice support and succeeds under ample budget.
    if let Some(budgeted) = runner.with_statement_timeout(Duration::from_secs(10)) {
        assert!(budgeted.supports_slices());
        let bound = budgeted
            .peek_page_bound(&main_tenant, "Patient", "", 5)
            .await
            .expect("budgeted peek_page_bound");
        assert_eq!(bound.count, 5);
        assert!(bound.has_more);
        let through = bound.through.unwrap();
        let rows = collect_rows(
            budgeted.as_ref(),
            &main_tenant,
            flat_patient_view(),
            ViewFilters {
                slice: Some(ViewSlice::Range {
                    after: String::new(),
                    through: through.clone(),
                }),
                ..Default::default()
            },
        )
        .await;
        if opts.tombstones_counted_in_bounds {
            let unbudgeted = collect_rows(
                runner.as_ref(),
                &main_tenant,
                flat_patient_view(),
                ViewFilters {
                    slice: Some(ViewSlice::Range {
                        after: String::new(),
                        through,
                    }),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(rows, unbudgeted);
            assert!(rows.len() <= 5);
        } else {
            assert_eq!(rows.len(), 5);
        }
    }

    // 7. Statement timeout contract check (F7):
    //    (a) `peek_page_bound` with an already-expired zero budget must return
    //        `SofError::Timeout`, and with a 1 ms budget must never fail as a
    //        generic `Backend` error;
    //    (b) a 1 ms budget over a heavy cartesian expansion must yield
    //        `SofError::Timeout` (never `Backend`), failing the test when
    //        `opts.can_force_timeout` is true if the runner ignores the budget.
    if let Some(zero_budget) = runner.with_statement_timeout(Duration::ZERO) {
        let err = zero_budget
            .peek_page_bound(&main_tenant, "Patient", "", 5)
            .await
            .expect_err("peek_page_bound with zero budget must time out");
        assert!(
            matches!(err, SofError::Timeout(_)),
            "expected SofError::Timeout from zero-budget peek_page_bound, got {err:?}"
        );
    }
    if let Some(tight) = runner.with_statement_timeout(Duration::from_millis(1)) {
        if let Err(err) = tight.peek_page_bound(&main_tenant, "Patient", "", 5).await {
            assert!(
                matches!(err, SofError::Timeout(_)),
                "expected SofError::Timeout from 1 ms peek_page_bound, got {err:?}"
            );
        }

        let heavy_tenant = tenant(&format!("{tenant_prefix}-timeout"));
        let items: Vec<Value> = (0..150)
            .map(|i| json!({"family": format!("F{i}")}))
            .collect();
        let addrs: Vec<Value> = (0..150).map(|i| json!({"city": format!("C{i}")})).collect();
        for i in 0..12 {
            storage
                .create(
                    &heavy_tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("heavy-{i:03}"),
                        "name": items,
                        "address": addrs
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed heavy patient");
        }
        let heavy_bound = runner
            .peek_page_bound(&heavy_tenant, "Patient", "", 100)
            .await
            .expect("bound for heavy fixture");
        let heavy_through = heavy_bound.through.expect("heavy fixture is non-empty");
        let heavy_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {"forEach": "name", "column": [{"name": "f", "path": "family", "type": "string"}]},
                {"forEach": "address", "column": [{"name": "c", "path": "city", "type": "string"}]}
            ]
        });
        let filters = ViewFilters {
            slice: Some(ViewSlice::Range {
                after: String::new(),
                through: heavy_through,
            }),
            ..Default::default()
        };
        let mut saw_timeout = false;
        match tight.run_view(&heavy_tenant, heavy_view, filters).await {
            Ok(mut stream) => {
                while let Some(item) = stream.next().await {
                    if let Err(err) = item {
                        assert!(
                            matches!(err, SofError::Timeout(_)),
                            "expected SofError::Timeout under tight budget, got {err:?}"
                        );
                        saw_timeout = true;
                        break;
                    }
                }
            }
            Err(err) => {
                assert!(
                    matches!(err, SofError::Timeout(_)),
                    "expected SofError::Timeout under tight budget, got {err:?}"
                );
                saw_timeout = true;
            }
        }
        if opts.can_force_timeout {
            assert!(
                saw_timeout,
                "runner {} completed the heavy cartesian slice without honouring the 1 ms statement timeout",
                runner.runner_name()
            );
        }
    } else if opts.can_force_timeout {
        panic!(
            "runner {} reported with_statement_timeout(..) == None while can_force_timeout == true",
            runner.runner_name()
        );
    }
}

/// CI stand-in for G1 (flatness / bounded first-page work): seeds
/// `total_resources` (at least 2,000) flat Patients and verifies that a peek
/// requesting `_limit = 100` (probing `101` rows) satisfies the row cap on the
/// very first page of 256 resources (`resources <= 256`, `has_more == true`),
/// never needing to read the rest of the corpus.
pub async fn run_g1_flatness_standin<S: ResourceStorage + Sync>(
    storage: &S,
    runner: Arc<dyn SofRunner>,
    tenant_prefix: &str,
    total_resources: usize,
) {
    assert!(
        total_resources >= 2_000,
        "G1 stand-in requires at least 2,000 resources"
    );
    let t = tenant(&format!("{tenant_prefix}-g1"));
    futures::stream::iter(0..total_resources)
        .map(|i| {
            let t = t.clone();
            async move {
                storage
                    .create(
                        &t,
                        "Patient",
                        json!({
                            "resourceType": "Patient",
                            "id": format!("g1-{i:05}"),
                            "gender": if i % 2 == 0 { "female" } else { "male" },
                            "active": true
                        }),
                        FhirVersion::R4,
                    )
                    .await
                    .expect("seed g1 patient");
            }
        })
        .buffer_unordered(8)
        .collect::<Vec<()>>()
        .await;

    let first_page_size = 256usize;
    let limit = 100usize;
    let bound = runner
        .peek_page_bound(&t, "Patient", "", first_page_size)
        .await
        .expect("first page bound");
    assert_eq!(bound.count, first_page_size);
    assert!(bound.has_more);
    let through = bound.through.expect("first page cursor");

    let rows = collect_rows(
        runner.as_ref(),
        &t,
        flat_patient_view(),
        ViewFilters {
            limit: Some(limit + 1),
            slice: Some(ViewSlice::Range {
                after: String::new(),
                through,
            }),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        rows.len(),
        limit + 1,
        "flat view with limit=100 must hit row cap (stop=rows) within the first 256-resource page"
    );
}

/// Verifies `fhirVersion` filtering composes with slices when both R4 and R5
/// features are compiled in.
#[cfg(all(feature = "R4", feature = "R5"))]
pub async fn run_fhir_version_slice_suite<S: ResourceStorage + Sync>(
    storage: &S,
    runner: Arc<dyn SofRunner>,
    tenant_prefix: &str,
) {
    let t = tenant(&format!("{tenant_prefix}-ver"));
    for (id, version) in [
        ("v-1", FhirVersion::R4),
        ("v-2", FhirVersion::R5),
        ("v-3", FhirVersion::R4),
        ("v-4", FhirVersion::R5),
    ] {
        storage
            .create(
                &t,
                "Patient",
                json!({"resourceType": "Patient", "id": id, "active": true}),
                version,
            )
            .await
            .expect("seed versioned patient");
    }
    let view = flat_patient_view();
    let r5_filters = ViewFilters {
        fhir_version: Some(FhirVersion::R5),
        ..Default::default()
    };
    let sliced = run_sliced_all_pages(runner.as_ref(), &t, &view, "Patient", &r5_filters, 2).await;
    let mut ids: Vec<&str> = sliced.iter().map(|r| r["id"].as_str().unwrap()).collect();
    ids.sort();
    assert_eq!(ids, vec!["v-2", "v-4"]);
}

fn repeat_questionnaire_view() -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Questionnaire",
        "status": "active",
        "select": [
            {"column": [{"name": "id", "path": "id", "type": "id"}]},
            {
                "repeat": ["item"],
                "column": [{"name": "link_id", "path": "linkId", "type": "string"}]
            }
        ]
    })
}

/// Shared cohort-peek persistence contract (`SofRunner::supports_cohort`,
/// `SofRunner::cohort_resource_ids`, and `ViewSlice::Ids`).
///
/// - When `expect_cohort == false` (search-offloaded composites, S3 / in-process):
///   asserts `supports_cohort() == false`, `cohort_resource_ids(...) == Ok(None)`,
///   and (on in-process/S3 runners) that `ViewSlice::Ids` is rejected with
///   `SofError::Uncompilable`.
/// - When `expect_cohort == true` (SQLite, PostgreSQL, standalone MongoDB):
///   exercises `FirstK`, `Patients` (Patient + Observation), cap truncation,
///   non-compartment `Organization -> None`, empty patient list, and
///   `ViewSlice::Ids` (including `Ids([])`, bytewise id ordering, flat,
///   `forEach`, `unionAll`, and `repeat` views).
pub async fn run_cohort_suite<S: ResourceStorage + Sync>(
    storage: &S,
    runner: Arc<dyn SofRunner>,
    tenant_prefix: &str,
    expect_cohort: bool,
) {
    assert_eq!(
        runner.supports_cohort(),
        expect_cohort,
        "runner {} supports_cohort() mismatch",
        runner.runner_name()
    );
    let t = tenant(&format!("{tenant_prefix}-cohort"));
    let t_other = tenant(&format!("{tenant_prefix}-cohort-other"));

    if !expect_cohort {
        assert_eq!(
            runner
                .cohort_resource_ids(
                    &t,
                    FhirVersion::R4,
                    "Patient",
                    CohortSource::FirstK {
                        k: 5,
                        stored_version: None,
                        since: None,
                    },
                    5,
                )
                .await
                .expect("cohort_resource_ids must not error when unsupported"),
            None
        );
        assert_eq!(
            runner
                .cohort_resource_ids(
                    &t,
                    FhirVersion::R4,
                    "Observation",
                    CohortSource::Patients(&["cp-00".to_string()]),
                    5,
                )
                .await
                .expect("cohort_resource_ids must not error when unsupported"),
            None
        );
        if runner.runner_name().contains("in-process") || runner.runner_name().contains("s3") {
            let filters = ViewFilters {
                slice: Some(ViewSlice::Ids(Arc::from(["cp-00".to_string()]))),
                ..Default::default()
            };
            match runner.run_view(&t, flat_patient_view(), filters).await {
                Err(SofError::Uncompilable { .. }) => {}
                Err(other) => panic!("expected SofError::Uncompilable for Ids, got {other:?}"),
                Ok(_) => panic!("in-process/S3 runner must reject ViewSlice::Ids"),
            }
        }
        return;
    }

    // Seed 8 live Patients (`cp-00`..`cp-07`) + 1 deleted Patient (`cp-del`).
    // Pause briefly before `cp-06` so `last_updated` cleanly separates the
    // late patients for B6 (`FirstK` with `_since`), even at ms precision.
    let mut since_cutoff: Option<chrono::DateTime<chrono::Utc>> = None;
    for i in 0..8 {
        if i == 6 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let created = storage
            .create(
                &t,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("cp-{i:02}"),
                    "gender": if i % 2 == 0 { "female" } else { "male" },
                    "active": true,
                    "name": [
                        {"family": format!("Fam{i}A")},
                        {"family": format!("Fam{i}B")}
                    ]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed cohort patient");
        if i == 6 {
            since_cutoff = Some(created.last_modified());
        }
    }
    let since_cutoff = since_cutoff.expect("cp-06 seeded");

    // B11: Cross-tenant isolation — seed a second tenant with matching IDs
    // (different payloads) plus extra IDs that sort earlier than `cp-01`/`co-01`.
    for (pid, gender) in [
        ("cp-00", "other"),
        ("cp-00-foreign", "other"),
        ("cp-01", "other"),
        ("cp-03", "other"),
        ("cp-05", "other"),
    ] {
        storage
            .create(
                &t_other,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": pid,
                    "gender": gender,
                    "active": false,
                    "name": [{"family": "ForeignTenant"}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed foreign tenant patient");
    }
    for (oid, pid) in [
        ("co-00", "cp-00"),
        ("co-00-foreign", "cp-00"),
        ("co-01", "cp-00"),
    ] {
        storage
            .create(
                &t_other,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": oid,
                    "status": "final",
                    "subject": {"reference": format!("Patient/{pid}")},
                    "code": {"coding": [{"system": "http://loinc.org", "code": "9999-9"}]}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed foreign tenant observation");
    }
    for qid in ["q-00", "q-02"] {
        storage
            .create(
                &t_other,
                "Questionnaire",
                json!({
                    "resourceType": "Questionnaire",
                    "id": qid,
                    "status": "active",
                    "item": [{"linkId": format!("foreign-{qid}-root"), "type": "string"}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed foreign tenant questionnaire");
    }
    storage
        .create(
            &t,
            "Patient",
            json!({"resourceType": "Patient", "id": "cp-del", "active": false}),
            FhirVersion::R4,
        )
        .await
        .expect("seed deleted patient");
    storage
        .delete(&t, "Patient", "cp-del")
        .await
        .expect("delete patient");

    // Seed Observations: 3 for cp-00, 2 for cp-01, 1 each for cp-02..cp-07,
    // plus 1 deleted Observation referencing cp-00.
    let obs_specs = [
        ("co-00", "cp-00"),
        ("co-01", "cp-00"),
        ("co-02", "cp-00"),
        ("co-03", "cp-01"),
        ("co-04", "cp-01"),
        ("co-05", "cp-02"),
        ("co-06", "cp-03"),
        ("co-07", "cp-04"),
        ("co-08", "cp-05"),
        ("co-09", "cp-06"),
        ("co-10", "cp-07"),
    ];
    for (oid, pid) in obs_specs {
        storage
            .create(
                &t,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": oid,
                    "status": "final",
                    "subject": {"reference": format!("Patient/{pid}")},
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed cohort observation");
    }
    storage
        .create(
            &t,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "co-del",
                "status": "final",
                "subject": {"reference": "Patient/cp-00"},
                "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed deleted observation");
    storage
        .delete(&t, "Observation", "co-del")
        .await
        .expect("delete observation");

    // Non-compartment Organization.
    storage
        .create(
            &t,
            "Organization",
            json!({"resourceType": "Organization", "id": "org-00", "name": "Acme"}),
            FhirVersion::R4,
        )
        .await
        .expect("seed org");

    // Questionnaires with nested items for `repeat` view testing.
    for qid in ["q-00", "q-01", "q-02"] {
        storage
            .create(
                &t,
                "Questionnaire",
                json!({
                    "resourceType": "Questionnaire",
                    "id": qid,
                    "status": "active",
                    "item": [{
                        "linkId": format!("{qid}-root"),
                        "type": "group",
                        "item": [{
                            "linkId": format!("{qid}-child"),
                            "type": "string"
                        }]
                    }]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed questionnaire");
    }

    // 1. `FirstK` bytewise order, deleted excluded, `capped` flag accurate,
    //    and foreign tenant IDs (`cp-00-foreign`) never leak.
    let (first_3, capped_3) = runner
        .cohort_resource_ids(
            &t,
            FhirVersion::R4,
            "Patient",
            CohortSource::FirstK {
                k: 3,
                stored_version: None,
                since: None,
            },
            3,
        )
        .await
        .expect("FirstK(3)")
        .expect("FirstK(3) Some");
    assert_eq!(first_3, vec!["cp-00", "cp-01", "cp-02"]);
    assert!(capped_3, "8 live patients > k=3 must report capped=true");

    let (first_all, capped_all) = runner
        .cohort_resource_ids(
            &t,
            FhirVersion::R4,
            "Patient",
            CohortSource::FirstK {
                k: 20,
                stored_version: Some(FhirVersion::R4),
                since: None,
            },
            20,
        )
        .await
        .expect("FirstK(20)")
        .expect("FirstK(20) Some");
    assert_eq!(
        first_all,
        vec![
            "cp-00", "cp-01", "cp-02", "cp-03", "cp-04", "cp-05", "cp-06", "cp-07"
        ]
    );
    assert!(!capped_all);

    // B6: `FirstK` honours `_since` and `stored_version` BEFORE `LIMIT`.
    let (since_ids, since_capped) = runner
        .cohort_resource_ids(
            &t,
            FhirVersion::R4,
            "Patient",
            CohortSource::FirstK {
                k: 5,
                stored_version: Some(FhirVersion::R4),
                since: Some(since_cutoff),
            },
            5,
        )
        .await
        .expect("FirstK with since")
        .expect("FirstK with since Some");
    assert_eq!(since_ids, vec!["cp-06", "cp-07"]);
    assert!(!since_capped);

    #[cfg(feature = "R5")]
    {
        // Seed an R5 patient sorting before `cp-00` (`cp-0-r5`) so `Some(R4)`
        // proves it excludes R5 before LIMIT and `Some(R5)` returns only it.
        storage
            .create(
                &t,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "cp-0-r5",
                    "gender": "female",
                    "active": true
                }),
                FhirVersion::R5,
            )
            .await
            .expect("seed R5 cohort patient");

        let (r4_pin, _) = runner
            .cohort_resource_ids(
                &t,
                FhirVersion::R4,
                "Patient",
                CohortSource::FirstK {
                    k: 3,
                    stored_version: Some(FhirVersion::R4),
                    since: None,
                },
                3,
            )
            .await
            .expect("FirstK R4 pin")
            .expect("FirstK R4 pin Some");
        assert_eq!(r4_pin, vec!["cp-00", "cp-01", "cp-02"]);

        let (r5_ids, r5_capped) = runner
            .cohort_resource_ids(
                &t,
                FhirVersion::R5,
                "Patient",
                CohortSource::FirstK {
                    k: 5,
                    stored_version: Some(FhirVersion::R5),
                    since: None,
                },
                5,
            )
            .await
            .expect("FirstK R5 pin")
            .expect("FirstK R5 pin Some");
        assert_eq!(r5_ids, vec!["cp-0-r5"]);
        assert!(!r5_capped);

        storage
            .delete(&t, "Patient", "cp-0-r5")
            .await
            .expect("clean up R5 cohort patient");
    }

    // 2. `Patients` on Patient type (filters to live IDs in bytewise order,
    //    tenant-isolated against `cp-00-foreign`).
    let (pat_ids, pat_capped) = runner
        .cohort_resource_ids(
            &t,
            FhirVersion::R4,
            "Patient",
            CohortSource::Patients(&[
                "cp-05".to_string(),
                "cp-00".to_string(),
                "cp-00-foreign".to_string(),
                "cp-del".to_string(),
                "cp-missing".to_string(),
            ]),
            10,
        )
        .await
        .expect("Patients on Patient")
        .expect("Some");
    assert_eq!(pat_ids, vec!["cp-00", "cp-05"]);
    assert!(!pat_capped);

    // 3. `Patients` on Observation (compartment) uncapped and capped.
    let two_pats = vec!["cp-01".to_string(), "cp-00".to_string()];
    let (obs_all, obs_capped_false) = runner
        .cohort_resource_ids(
            &t,
            FhirVersion::R4,
            "Observation",
            CohortSource::Patients(&two_pats),
            10,
        )
        .await
        .expect("Patients on Observation uncapped")
        .expect("Some");
    assert_eq!(obs_all, vec!["co-00", "co-01", "co-02", "co-03", "co-04"]);
    assert!(!obs_capped_false);

    let (obs_cap, obs_capped_true) = runner
        .cohort_resource_ids(
            &t,
            FhirVersion::R4,
            "Observation",
            CohortSource::Patients(&two_pats),
            3,
        )
        .await
        .expect("Patients on Observation capped")
        .expect("Some");
    assert_eq!(obs_cap, vec!["co-00", "co-01", "co-02"]);
    assert!(obs_capped_true);

    // 4. Empty patient list -> empty vec, uncapped.
    let (empty_obs, empty_capped) = runner
        .cohort_resource_ids(
            &t,
            FhirVersion::R4,
            "Observation",
            CohortSource::Patients(&[]),
            10,
        )
        .await
        .expect("empty patients")
        .expect("Some");
    assert!(empty_obs.is_empty());
    assert!(!empty_capped);

    // 5. Non-compartment type -> None.
    assert_eq!(
        runner
            .cohort_resource_ids(
                &t,
                FhirVersion::R4,
                "Organization",
                CohortSource::Patients(&two_pats),
                10,
            )
            .await
            .expect("non-compartment must not error"),
        None
    );

    // 6. `ViewSlice::Ids` across flat, forEach, unionAll, repeat, and Ids([]).
    let target_ids: Arc<[String]> = Arc::from([
        "cp-05".to_string(),
        "cp-01".to_string(),
        "cp-03".to_string(),
    ]);
    let target_set: std::collections::HashSet<&str> =
        ["cp-01", "cp-03", "cp-05"].into_iter().collect();
    let cohort_union_view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": [
            {"column": [{"name": "id", "path": "id", "type": "id"}]},
            {"unionAll": [
                {"column": [{"name": "label", "path": "gender", "type": "string"}]},
                {"forEach": "name", "column": [{"name": "label", "path": "family", "type": "string"}]}
            ]}
        ]
    });

    for (label, view, check_id_order) in [
        ("flat", flat_patient_view(), true),
        ("foreach", foreach_patient_view(), true),
        ("union", cohort_union_view, false),
    ] {
        let full: Vec<Value> =
            collect_rows(runner.as_ref(), &t, view.clone(), ViewFilters::default())
                .await
                .into_iter()
                .filter(|row| {
                    row.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| target_set.contains(id))
                })
                .collect();

        let sliced = collect_rows(
            runner.as_ref(),
            &t,
            view.clone(),
            ViewFilters {
                slice: Some(ViewSlice::Ids(Arc::clone(&target_ids))),
                ..Default::default()
            },
        )
        .await;
        let sliced_repeat = collect_rows(
            runner.as_ref(),
            &t,
            view.clone(),
            ViewFilters {
                slice: Some(ViewSlice::Ids(Arc::clone(&target_ids))),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            sliced, sliced_repeat,
            "{label}: ViewSlice::Ids row order must be identical across two runs"
        );
        assert_eq!(
            canonical_multiset(sliced.clone()),
            canonical_multiset(full),
            "{label}: ViewSlice::Ids multiset must equal full run filtered to target IDs"
        );
        assert!(
            sliced
                .iter()
                .all(|r| !r.to_string().contains("ForeignTenant")
                    && r.get("gender") != Some(&json!("other"))),
            "{label}: foreign tenant rows must never leak into ViewSlice::Ids"
        );
        if check_id_order {
            let emitted_ids: Vec<&str> = sliced
                .iter()
                .map(|r| r["id"].as_str().expect("id col"))
                .collect();
            let mut sorted_ids = emitted_ids.clone();
            sorted_ids.sort();
            assert_eq!(
                emitted_ids, sorted_ids,
                "{label}: ViewSlice::Ids rows must be in bytewise id order"
            );
        }

        let empty_sliced = collect_rows(
            runner.as_ref(),
            &t,
            view,
            ViewFilters {
                slice: Some(ViewSlice::Ids(Arc::from([]))),
                ..Default::default()
            },
        )
        .await;
        assert!(
            empty_sliced.is_empty(),
            "{label}: ViewSlice::Ids([]) must return zero rows"
        );
    }

    // B11: `repeat` view over Questionnaire with several IDs: assert multiset
    // equality, tenant isolation, and repeatable order across two runs.
    let rep_view = repeat_questionnaire_view();
    let rep_targets: Arc<[String]> = Arc::from(["q-02".to_string(), "q-00".to_string()]);
    let rep_full: Vec<Value> = collect_rows(
        runner.as_ref(),
        &t,
        rep_view.clone(),
        ViewFilters::default(),
    )
    .await
    .into_iter()
    .filter(|r| matches!(r.get("id").and_then(Value::as_str), Some("q-00" | "q-02")))
    .collect();
    assert_eq!(
        rep_full.len(),
        4,
        "repeat view must produce root + child item for each of the 2 Questionnaires"
    );
    let rep_sliced = collect_rows(
        runner.as_ref(),
        &t,
        rep_view.clone(),
        ViewFilters {
            slice: Some(ViewSlice::Ids(Arc::clone(&rep_targets))),
            ..Default::default()
        },
    )
    .await;
    let rep_sliced_repeat = collect_rows(
        runner.as_ref(),
        &t,
        rep_view.clone(),
        ViewFilters {
            slice: Some(ViewSlice::Ids(rep_targets)),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        rep_sliced, rep_sliced_repeat,
        "repeat: ViewSlice::Ids row order must be identical across two runs"
    );
    assert_eq!(
        canonical_multiset(rep_sliced.clone()),
        canonical_multiset(rep_full),
        "repeat: ViewSlice::Ids multiset must equal full run filtered to target IDs"
    );
    assert!(
        rep_sliced
            .iter()
            .all(|r| !r.to_string().contains("foreign-")),
        "repeat: foreign tenant Questionnaire rows must never leak"
    );
    let rep_empty = collect_rows(
        runner.as_ref(),
        &t,
        rep_view,
        ViewFilters {
            slice: Some(ViewSlice::Ids(Arc::from([]))),
            ..Default::default()
        },
    )
    .await;
    assert!(
        rep_empty.is_empty(),
        "repeat: ViewSlice::Ids([]) must return zero rows"
    );
}
