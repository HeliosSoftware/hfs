//! Phase 3a integration tests: SQLite in-DB runner.
//!
//! Verifies:
//! 1. `SqliteBackend::sof_runner()` returns the in-DB runner (not `None`).
//! 2. The in-DB runner produces the same rows as the in-process runner for
//!    spec ViewDefinition fixtures (byte-identical column sets).
//! 3. `SofError::Uncompilable` is returned for unsupported ViewDefinitions.

#[cfg(all(feature = "sqlite", feature = "R4"))]
#[path = "common/sof_prefix_matrix.rs"]
mod sof_prefix_matrix;

#[cfg(all(feature = "sqlite", feature = "R4"))]
#[path = "common/sof_pr410_views.rs"]
mod sof_pr410_views;

#[cfg(all(feature = "sqlite", feature = "R4"))]
#[path = "common/sof_columnar.rs"]
mod sof_columnar;

#[cfg(all(feature = "sqlite", feature = "R4", feature = "R5"))]
#[path = "common/sof_fhir_version_filter.rs"]
mod sof_fhir_version_filter;

#[cfg(all(feature = "sqlite", feature = "R4"))]
#[path = "common/sof_scalar_foreach.rs"]
mod sof_scalar_foreach;

#[cfg(all(feature = "sqlite", feature = "R4"))]
#[path = "common/sof_native_sql.rs"]
mod sof_native_sql;

#[cfg(all(feature = "sqlite", feature = "R4"))]
#[path = "common/sof_peek.rs"]
mod sof_peek;

#[cfg(all(feature = "sqlite", feature = "R4"))]
#[path = "common/sof_id_invariant.rs"]
mod sof_id_invariant;

/// Peek-by-slice contract suite on the SQLite in-DB runner.
#[cfg(all(feature = "sqlite", feature = "R4"))]
mod peek_slice_contract {
    use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
    use helios_persistence::core::ResourceStorage;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_peek_slice_contract() {
        let backend = SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                data_dir: Some(
                    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data"),
                ),
                ..Default::default()
            },
        )
        .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        let runner = backend.sof_runner().expect("runner");
        super::sof_peek::run_suite(
            &backend,
            runner.clone(),
            "sqlite-peek",
            super::sof_peek::PeekSuiteOptions::default(),
        )
        .await;
        super::sof_peek::run_cohort_suite(&backend, runner, "sqlite-peek", true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_search_offloaded_disables_cohort() {
        let backend = SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                search_offloaded: true,
                ..Default::default()
            },
        )
        .expect("failed to create search-offloaded SQLite backend");
        backend.init_schema().expect("failed to init schema");
        let runner = backend.sof_runner().expect("runner");
        assert!(runner.supports_slices());
        super::sof_peek::run_cohort_suite(&backend, runner, "sqlite-offloaded", false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_peek_g1_flatness_standin() {
        let backend = SqliteBackend::with_config(":memory:", Default::default())
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        let runner = backend.sof_runner().expect("runner");
        super::sof_peek::run_g1_flatness_standin(&backend, runner, "sqlite-peek", 2_048).await;
    }

    #[cfg(feature = "R5")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_peek_slice_fhir_version_contract() {
        let backend = SqliteBackend::with_config(":memory:", Default::default())
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        let runner = backend.sof_runner().expect("runner");
        super::sof_peek::run_fhir_version_slice_suite(&backend, runner, "sqlite-peek").await;
    }
}

/// #2902: a SQL Query Library runs inside the primary SQLite database.
#[cfg(all(feature = "sqlite", feature = "R4"))]
mod native_sql_query {
    use helios_persistence::backends::sqlite::SqliteBackend;
    use helios_persistence::core::ResourceStorage;
    use helios_sof::sqlquery::NativeDialect;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sql_queries_run_in_the_primary_database() {
        let backend = SqliteBackend::with_config(":memory:", Default::default())
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        let runner = backend.sof_runner().expect("runner");
        assert_eq!(runner.native_sql_dialect(), Some(NativeDialect::Sqlite));
        super::sof_native_sql::run_suite(&backend, runner, "native").await;
    }
}

#[cfg(feature = "sqlite")]
mod sqlite_runner_tests {
    use futures::StreamExt;
    use helios_fhir::FhirVersion;
    use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::core::sof_runner::{SofRunner, ViewFilters};
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn test_tenant() -> TenantContext {
        TenantContext::new(TenantId::new("test"), TenantPermissions::full_access())
    }

    async fn make_backend() -> Arc<SqliteBackend> {
        let backend = SqliteBackend::with_config(":memory:", Default::default())
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        Arc::new(backend)
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn sqlite_prefilter_preserves_stringified_codings_in_exists() {
        let backend = SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                data_dir: Some(
                    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data"),
                ),
                ..Default::default()
            },
        )
        .unwrap();
        backend.init_schema().unwrap();
        let runner = backend.sof_runner().unwrap();
        for (id, code) in [
            ("coding", json!({"coding": [r#"{"code":"A"}"#]})),
            ("concept", json!(r#"{"coding":[{"code":"A"}]}"#)),
        ] {
            let tenant = TenantContext::new(TenantId::new(id), TenantPermissions::full_access());
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation", "id": id, "status": "final", "code": code
                    }),
                    FhirVersion::R4,
                )
                .await
                .unwrap();

            // SQLite json_each returns a string as unquoted text. A subsequent
            // json_extract can read its fields even though token extraction cannot.
            for predicate in ["code = 'A' or code = 'A'", "code = 'A'"] {
                let view = json!({
                    "resourceType": "ViewDefinition", "resource": "Observation", "status": "active",
                    "where": [{"path": format!("code.coding.where({predicate}).exists()")}],
                    "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
                });
                let mut rows = runner
                    .run_view(&tenant, view, ViewFilters::default())
                    .await
                    .unwrap();
                let first = rows.next().await.transpose().unwrap();
                assert_eq!(first, Some(json!({"id": id})), "{predicate}");
                assert!(rows.next().await.is_none());
            }
        }
    }

    async fn seed_patients(backend: &SqliteBackend, patients: &[(&str, &str, &str)]) {
        let tenant = test_tenant();
        for (id, gender, dob) in patients {
            let resource = json!({
                "resourceType": "Patient",
                "id": id,
                "gender": gender,
                "birthDate": dob,
                "active": true,
                "name": [{"family": format!("Family-{id}"), "use": "official"}]
            });
            backend
                .create(&tenant, "Patient", resource, FhirVersion::R4)
                .await
                .expect("failed to seed patient");
        }
    }

    // =========================================================================
    // 1. Backend advertises the in-DB runner
    // =========================================================================

    #[cfg(all(feature = "R4", feature = "R5"))]
    #[tokio::test]
    async fn configured_fhir_version_controls_cardinality_and_compartment() {
        use helios_persistence::core::sof_runner::SofError;

        for version in [FhirVersion::R4, FhirVersion::R5] {
            let backend = SqliteBackend::with_config(
                ":memory:",
                SqliteBackendConfig {
                    fhir_version: version,
                    data_dir: Some(
                        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data"),
                    ),
                    ..Default::default()
                },
            )
            .expect("create configured backend");
            backend.init_schema().expect("initialize schema");
            let tenant = test_tenant();
            let runner = backend.sof_runner().expect("runner");

            // Composition.subject is a singleton Reference in R4 and a
            // collection of References in R5. The same path is valid in both.
            let cardinality = runner
                .run_view(
                    &tenant,
                    json!({"resourceType":"ViewDefinition", "resource":"Composition",
                        "select":[{"column":[{"name":"subject", "path":"subject.reference",
                            "collection":false}]}]}),
                    ViewFilters::default(),
                )
                .await;
            if version == FhirVersion::R5 {
                assert!(matches!(
                    cardinality,
                    Err(SofError::InvalidViewDefinition(_))
                ));
            } else {
                let rows = cardinality
                    .expect("R4 singleton path must compile")
                    .collect::<Vec<_>>()
                    .await;
                assert!(rows.is_empty());
            }

            for patient in ["p1", "p2"] {
                backend
                    .create(
                        &tenant,
                        "Patient",
                        json!({"resourceType":"Patient", "id":patient}),
                        version,
                    )
                    .await
                    .expect("seed patient");
                backend
                    .create(&tenant, "Task", json!({"resourceType":"Task", "id":format!("task-{patient}"),
                        "status":"requested", "intent":"order", "for":{"reference":format!("Patient/{patient}")}}), version)
                    .await
                    .expect("seed task");
            }
            let view = json!({"resourceType":"ViewDefinition", "resource":"Task",
                "select":[{"column":[{"path":"id", "name":"task_id"}]}]});
            let unfiltered = collect_rows_in_order(
                runner.as_ref(),
                &tenant,
                view.clone(),
                ViewFilters::default(),
            )
            .await;
            assert_eq!(
                unfiltered.len(),
                2,
                "seeded tasks must be visible for {version}"
            );
            let rows = collect_rows_in_order(
                runner.as_ref(),
                &tenant,
                view,
                ViewFilters {
                    patient: vec!["Patient/p1".into()],
                    ..Default::default()
                },
            )
            .await;
            // Task is a Patient-compartment member in R5, but not in R4.
            let ids: Vec<&str> = rows
                .iter()
                .map(|row| row["task_id"].as_str().unwrap())
                .collect();
            if version == FhirVersion::R5 {
                assert_eq!(ids, ["task-p1"]);
            } else {
                assert!(ids.is_empty());
            }
        }
    }

    /// #2254: a run naming a FHIR version reads only resources stored under it.
    #[cfg(all(feature = "R4", feature = "R5"))]
    #[tokio::test]
    async fn fhir_version_filter_reaches_every_scan() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("runner");
        super::sof_fhir_version_filter::runner_honors_fhir_version(
            backend.as_ref(),
            runner.as_ref(),
            &test_tenant(),
        )
        .await;
    }

    #[tokio::test]
    async fn test_sqlite_backend_returns_sof_runner() {
        let backend = make_backend().await;
        let runner = backend.sof_runner();
        assert!(
            runner.is_some(),
            "SqliteBackend.sof_runner() must return Some"
        );
        assert_eq!(
            runner.unwrap().runner_name(),
            "sqlite-indb",
            "runner name must be 'sqlite-indb'"
        );
    }

    /// #1569: the first row by `last_updated, id` is a Patient without
    /// `gender`, `birthDate` or `address`. Every row still carries every
    /// column — a missing value is `null`, never an absent key — because the
    /// output formatters take the column list from the first row.
    #[tokio::test]
    async fn a_bare_first_row_keeps_every_column_as_null() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "bare", "name": [{"family": "Bare"}]}),
                FhirVersion::R4,
            )
            .await
            .expect("seed bare patient");
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient", "id": "full", "active": true, "gender": "female",
                    "birthDate": "2015-12-29", "name": [{"family": "Parker433"}],
                    "address": [{"city": "Everett"}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed full patient");

        let view = json!({
            "resourceType": "ViewDefinition", "resource": "Patient", "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "getResourceKey()", "type": "id"},
                {"name": "gender", "path": "gender"},
                {"name": "birth_date", "path": "birthDate", "type": "date"},
                {"name": "family", "path": "name.first().family"},
                {"name": "city", "path": "address.first().city"}
            ]}],
            "where": [{"path": "active.exists().not() or active = true"}]
        });
        let runner = backend.sof_runner().expect("runner");
        let mut stream = runner
            .run_view(&tenant, view, ViewFilters::default())
            .await
            .expect("run_view");
        let mut rows: Vec<Value> = Vec::new();
        while let Some(row) = stream.next().await {
            rows.push(row.expect("row"));
        }
        assert_eq!(rows.len(), 2, "{rows:?}");
        let columns = ["id", "gender", "birth_date", "family", "city"];
        for row in &rows {
            let object = row.as_object().expect("object row");
            for column in columns {
                assert!(object.contains_key(column), "{column} missing from {row}");
            }
        }
        let bare = rows
            .iter()
            .find(|r| r["family"] == "Bare")
            .expect("bare row");
        assert_eq!(bare["gender"], Value::Null, "{bare}");
        assert_eq!(bare["birth_date"], Value::Null, "{bare}");
        assert_eq!(bare["city"], Value::Null, "{bare}");
        let full = rows
            .iter()
            .find(|r| r["family"] == "Parker433")
            .expect("full row");
        assert_eq!(full["gender"], "female", "{full}");
        assert_eq!(full["birth_date"], "2015-12-29", "{full}");
        assert_eq!(full["city"], "Everett", "{full}");
    }

    // =========================================================================
    // 2. In-DB runner produces same results as in-process runner
    // =========================================================================

    /// Collect all rows from a SofRunner into sorted BTreeMaps for stable comparison.
    async fn collect_rows(
        runner: &dyn SofRunner,
        tenant: &TenantContext,
        view: Value,
    ) -> Vec<BTreeMap<String, Value>> {
        let mut stream = runner
            .run_view(tenant, view, ViewFilters::default())
            .await
            .expect("run_view must succeed");

        let mut rows: Vec<BTreeMap<String, Value>> = Vec::new();
        while let Some(result) = stream.next().await {
            let row = result.expect("row must not be an error");
            let sorted: BTreeMap<String, Value> = row
                .as_object()
                .expect("row must be an object")
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            rows.push(sorted);
        }
        // Sort rows by their JSON string representation for deterministic comparison
        rows.sort_by_key(|r| serde_json::to_string(r).unwrap_or_default());
        rows
    }

    #[tokio::test]
    async fn test_flat_columns_match_inprocess() {
        let backend = make_backend().await;
        seed_patients(
            &backend,
            &[("p1", "male", "1990-01-01"), ("p2", "female", "1985-06-15")],
        )
        .await;

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "column": [
                    {"path": "id", "name": "id", "type": "string"},
                    {"path": "gender", "name": "gender", "type": "string"},
                    {"path": "birthDate", "name": "dob", "type": "string"}
                ]
            }]
        });

        let tenant = test_tenant();
        let indb_runner = backend.sof_runner().expect("must have runner");
        let indb_rows = collect_rows(indb_runner.as_ref(), &tenant, view.clone()).await;

        assert_eq!(indb_rows.len(), 2, "expected 2 rows from in-DB runner");

        // Check that each row has all three columns
        for row in &indb_rows {
            assert!(row.contains_key("id"), "row missing 'id': {row:?}");
            assert!(row.contains_key("gender"), "row missing 'gender': {row:?}");
            assert!(row.contains_key("dob"), "row missing 'dob': {row:?}");
        }

        // Check values
        let ids: Vec<&str> = indb_rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&"p1"), "missing p1: {ids:?}");
        assert!(ids.contains(&"p2"), "missing p2: {ids:?}");
    }

    #[tokio::test]
    async fn test_foreach_columns_match_inprocess() {
        let backend = make_backend().await;
        seed_patients(&backend, &[("p1", "male", "1990-01-01")]).await;

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "forEach": "name",
                "column": [
                    {"path": "family", "name": "family", "type": "string"},
                    {"path": "use", "name": "use_code", "type": "string"}
                ]
            }]
        });

        let tenant = test_tenant();
        let indb_runner = backend.sof_runner().expect("must have runner");
        let indb_rows = collect_rows(indb_runner.as_ref(), &tenant, view.clone()).await;

        // Patient p1 has one name entry → 1 row
        assert_eq!(indb_rows.len(), 1, "expected 1 row from forEach");
        assert_eq!(indb_rows[0]["family"], "Family-p1");
        assert_eq!(indb_rows[0]["use_code"], "official");
    }

    /// A `forEach` / `forEachOrNull` path that crosses a `0..1` element returns
    /// the rows one unnest per step returns, on conformant resources and on
    /// stored shapes that put an array or JSON `null` where one object belongs.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_scalar_foreach_and_for_each_or_null_rows() {
        use super::sof_scalar_foreach as suite;
        let backend = make_backend().await;
        let tenant = test_tenant();
        for (resource_type, resource) in suite::resources() {
            backend
                .create(&tenant, &resource_type, resource, FhirVersion::R4)
                .await
                .expect("seed resource");
        }
        let runner = backend.sof_runner().expect("sqlite runner");
        for case in suite::cases() {
            let got = collect_rows(runner.as_ref(), &tenant, case.view).await;
            assert_eq!(got, suite::sorted_rows(&case.expected), "{}", case.name);
        }

        // Non-conformant object-valued `coding` under `forEachOrNull: code.coding`
        // must succeed without hitting SQLite's unguarded two-arg `json_each`.
        let obj_tenant = TenantContext::new(
            TenantId::new("scalar-foreach-obj-coding"),
            TenantPermissions::full_access(),
        );
        for (resource_type, resource) in suite::object_coding_resources() {
            backend
                .create(&obj_tenant, &resource_type, resource, FhirVersion::R4)
                .await
                .expect("seed object-coding resource");
        }
        let obj_case = suite::object_coding_for_each_or_null_case();
        let got = collect_rows(runner.as_ref(), &obj_tenant, obj_case.view).await;
        assert_eq!(
            got,
            suite::sorted_rows(&obj_case.expected),
            "{}",
            obj_case.name
        );
    }

    #[tokio::test]
    async fn test_mixed_root_and_foreach_columns() {
        let backend = make_backend().await;
        seed_patients(
            &backend,
            &[("p1", "male", "1990-01-01"), ("p2", "female", "1985-06-15")],
        )
        .await;

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {
                    "column": [{"path": "id", "name": "id", "type": "string"}]
                },
                {
                    "forEach": "name",
                    "column": [{"path": "family", "name": "family", "type": "string"}]
                }
            ]
        });

        let tenant = test_tenant();
        let indb_runner = backend.sof_runner().expect("must have runner");
        let indb_rows = collect_rows(indb_runner.as_ref(), &tenant, view.clone()).await;

        // 2 patients, each with 1 name → 2 rows
        assert_eq!(indb_rows.len(), 2);
        let ids: Vec<&str> = indb_rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&"p1"));
        assert!(ids.contains(&"p2"));
    }

    #[tokio::test]
    async fn test_limit_respected() {
        let backend = make_backend().await;
        seed_patients(
            &backend,
            &[
                ("p1", "male", "1990-01-01"),
                ("p2", "female", "1985-06-15"),
                ("p3", "male", "2000-03-20"),
            ],
        )
        .await;

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });

        let tenant = test_tenant();
        let runner = backend.sof_runner().expect("must have runner");
        let mut stream = runner
            .run_view(
                &tenant,
                view,
                ViewFilters {
                    limit: Some(2),
                    ..Default::default()
                },
            )
            .await
            .expect("run_view must succeed");

        let mut count = 0;
        while stream.next().await.is_some() {
            count += 1;
        }
        assert_eq!(count, 2, "limit=2 must return exactly 2 rows");
    }

    #[tokio::test]
    async fn test_empty_table_returns_no_rows() {
        let backend = make_backend().await;
        // No seeding — empty table

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });

        let tenant = test_tenant();
        let runner = backend.sof_runner().expect("must have runner");
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert!(rows.is_empty(), "expected 0 rows from empty table");
    }

    // =========================================================================
    // 3. FHIRPath expressions previously rejected by the in-DB runner that
    //    the new IR-based pipeline now compiles to SQL.
    // =========================================================================

    #[tokio::test]
    async fn test_compiles_exists_function_in_path() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        // Seed one patient with `name`, one without.
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "X"}]}),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p1");
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p2"}),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p2");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "name.exists()", "name": "has_name"}]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 2);
    }

    #[tokio::test]
    async fn test_union_all_produces_sql_union_all() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        // Seed one patient so we can verify both branches of the UNION ALL run
        let patient = json!({"resourceType": "Patient", "id": "p-union", "active": true});
        backend
            .create(&tenant, "Patient", patient, helios_fhir::FhirVersion::R4)
            .await
            .expect("failed to seed patient");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"unionAll": [
                {"column": [{"path": "id", "name": "id"}]},
                {"column": [{"path": "id", "name": "id"}]}
            ]}]
        });

        // unionAll now compiles to SQL UNION ALL — should succeed
        let stream = runner
            .run_view(&tenant, view, ViewFilters::default())
            .await
            .expect("unionAll view must compile and run");

        let rows: Vec<_> = stream
            .map(|r| r.expect("unionAll row must not be an error"))
            .collect()
            .await;

        // UNION ALL over the same column produces 2 rows (one per branch)
        assert_eq!(rows.len(), 2, "UNION ALL should yield one row per branch");
    }

    #[tokio::test]
    async fn test_compiles_bare_boolean_where() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p-active", "active": true}),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed active");
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p-inactive", "active": false}),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed inactive");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "where": [{"path": "active"}],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1, "only active=true patient should match");
    }

    #[tokio::test]
    async fn test_union_all_with_sibling_root_column() {
        // A sibling top-level column (`id`) is merged into every unionAll
        // branch's projection. Each branch iterates a single-level array.
        // (Path-through-array flattening — e.g. `contact.telecom` over an
        // array-of-objects-of-arrays — needs additional lateral unnests
        // and isn't covered until stage 4.)
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "p1",
                    "telecom": [
                        {"value": "t1", "system": "phone"},
                        {"value": "t2", "system": "email"}
                    ],
                    "name": [
                        {"family": "Doe", "given": ["John"]}
                    ]
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p1");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"unionAll": [
                    {"forEach": "telecom", "column": [
                        {"path": "value", "name": "v"},
                        {"path": "system", "name": "s"}
                    ]},
                    {"forEach": "name", "column": [
                        {"path": "family", "name": "v"},
                        {"path": "use", "name": "s"}
                    ]}
                ]}
            ]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        // 2 telecoms + 1 name = 3 rows; each carries the parent id.
        assert_eq!(rows.len(), 3, "rows: {:?}", rows);
        for row in &rows {
            assert_eq!(row.get("id").and_then(|v| v.as_str()), Some("p1"));
            assert!(row.get("v").is_some());
        }
    }

    #[tokio::test]
    async fn test_nested_select_contributes_columns() {
        // A clause with both `column[]` and a nested `select[]` produces a
        // single row containing the union of both column lists.
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "gender": "female"}),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p1");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [{
                "column": [{"path": "id", "name": "outer_id"}],
                "select": [{
                    "column": [{"path": "gender", "name": "g"}]
                }]
            }]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("outer_id").and_then(|v| v.as_str()), Some("p1"));
        assert_eq!(rows[0].get("g").and_then(|v| v.as_str()), Some("female"));
    }

    #[tokio::test]
    async fn test_foreach_flattens_array_through_array() {
        // FHIRPath flattens through array boundaries automatically:
        // `forEach: "contact.telecom"` over `contact[]` → each contact's
        // `telecom[]` should produce one row per inner element.
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "p1",
                    "contact": [
                        {"telecom": [{"value": "c1.t1"}, {"value": "c1.t2"}]},
                        {"telecom": [{"value": "c2.t1"}]}
                    ]
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p1");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"forEach": "contact.telecom", "column": [
                    {"path": "value", "name": "tel"}
                ]}
            ]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        // 2 + 1 = 3 telecoms.
        assert_eq!(rows.len(), 3, "rows: {:?}", rows);
        let tels: Vec<_> = rows
            .iter()
            .map(|r| r.get("tel").and_then(|v| v.as_str()).unwrap_or(""))
            .collect();
        assert!(tels.contains(&"c1.t1"));
        assert!(tels.contains(&"c1.t2"));
        assert!(tels.contains(&"c2.t1"));
    }

    #[tokio::test]
    async fn test_sibling_foreach_cross_join() {
        // Two top-level clauses each with a `forEach` produce a Cartesian
        // product (one row per (name, address) pair).
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "p1",
                    "name": [{"family": "Doe"}, {"family": "Smith"}],
                    "address": [{"city": "Boston"}, {"city": "Seattle"}]
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p1");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [
                {"forEach": "name", "column": [{"path": "family", "name": "family"}]},
                {"forEach": "address", "column": [{"path": "city", "name": "city"}]}
            ]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 4, "2 names × 2 addresses = 4 rows: {:?}", rows);
    }

    #[tokio::test]
    async fn test_get_resource_key_returns_id() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1"}),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p1");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [{"column": [{"path": "getResourceKey()", "name": "k"}]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("k").and_then(|v| v.as_str()), Some("p1"));
    }

    #[tokio::test]
    async fn test_get_reference_key_extracts_id() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o1",
                    "subject": {"reference": "Patient/p1"}
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed o1");
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o2",
                    "subject": {"reference": "Group/g1"}
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed o2");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": "subject.getReferenceKey()", "name": "any_key"},
                {"path": "subject.getReferenceKey(Patient)", "name": "patient_key"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 2);
        let by_id: std::collections::HashMap<&str, &std::collections::BTreeMap<String, Value>> =
            rows.iter()
                .map(|r| (r.get("id").unwrap().as_str().unwrap(), r))
                .collect();
        // any_key returns the id portion regardless of reference type
        assert_eq!(
            by_id["o1"].get("any_key").and_then(|v| v.as_str()),
            Some("p1")
        );
        assert_eq!(
            by_id["o2"].get("any_key").and_then(|v| v.as_str()),
            Some("g1")
        );
        // patient_key returns only when the reference type matches
        assert_eq!(
            by_id["o1"].get("patient_key").and_then(|v| v.as_str()),
            Some("p1")
        );
        // Mismatched type yields NULL, kept in the row as JSON null (#1569).
        assert_eq!(by_id["o2"].get("patient_key"), Some(&Value::Null));
    }

    #[tokio::test]
    async fn test_constant_binding() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        for (id, gender) in [("p1", "male"), ("p2", "female"), ("p3", "male")] {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": id, "gender": gender}),
                    helios_fhir::FhirVersion::R4,
                )
                .await
                .expect("seed");
        }
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "constant": [{"name": "g", "valueString": "male"}],
            "where": [{"path": "gender = %g"}],
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 2, "rows: {:?}", rows);
    }

    /// A quote, a backslash, or both in a `where` string literal or in a
    /// string constant must match exactly the stored value: the literal is
    /// inlined through the dialect's string literal, the constant is bound.
    #[tokio::test]
    async fn test_string_literals_and_constants_with_quotes_and_backslashes() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        let families = [
            ("p-plain", "Smith"),
            ("p-quote", "O'Brien"),
            ("p-backslash", "Back\\slash"),
            ("p-both", "it's a\\b"),
            ("p-escape", "a\\'b"),
        ];
        for (id, family) in families {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": id, "name": [{"family": family}]}),
                    helios_fhir::FhirVersion::R4,
                )
                .await
                .expect("seed");
        }
        // FHIRPath source for a string: `\` and `'` are backslash-escaped.
        let fhirpath_string =
            |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
        for (id, family) in families {
            let literal_view = json!({
                "resourceType": "ViewDefinition",
                "resource": "Patient",
                "where": [{"path": format!("name.first().family = {}", fhirpath_string(family))}],
                "select": [{"column": [{"path": "id", "name": "id"}]}]
            });
            let constant_view = json!({
                "resourceType": "ViewDefinition",
                "resource": "Patient",
                "constant": [{"name": "f", "valueString": family}],
                "where": [{"path": "name.first().family = %f"}],
                "select": [{"column": [{"path": "id", "name": "id"}]}]
            });
            for (kind, view) in [("literal", literal_view), ("constant", constant_view)] {
                let rows = collect_rows(runner.as_ref(), &tenant, view).await;
                assert_eq!(rows.len(), 1, "{kind} {family:?}: {rows:?}");
                assert_eq!(rows[0]["id"], id, "{kind} {family:?}");
            }
        }
    }

    #[tokio::test]
    async fn test_of_type_complex_polymorphic() {
        // `Observation.value.ofType(Quantity).value` rewrites to
        // `valueQuantity.value`.
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o1",
                    "valueQuantity": {"value": 42.5, "unit": "kg"}
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed o1");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": "value.ofType(Quantity).value", "name": "v"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        // `valueQuantity.value` is a JSON number; SQLite returns it as
        // numeric, runner preserves the type.
        let v = rows[0].get("v").expect("v column missing");
        assert_eq!(v.as_f64(), Some(42.5));
    }

    #[tokio::test]
    async fn test_arithmetic_operators() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o1",
                    "valueRange": {"low": {"value": 2.0}, "high": {"value": 5.0}}
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed o1");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": "value.ofType(Range).low.value + value.ofType(Range).high.value", "name": "add", "type": "decimal"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("add").and_then(|v| v.as_f64()), Some(7.0));
    }

    #[tokio::test]
    async fn test_declared_integer64_instant_decimal_types() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o1",
                    "issued": "2024-01-02T03:04:05.123+01:00",
                    "valueInteger": 5_000_000_000_i64,
                    "valueQuantity": {"value": 42.5}
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed o1");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{"column": [
                {"path": "value.ofType(integer)", "name": "big", "type": "integer64"},
                {"path": "issued", "name": "at", "type": "instant"},
                {"path": "value.ofType(Quantity).value", "name": "dec", "type": "decimal"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        // integer64 is a JSON number beyond the i32 range, not a string.
        assert_eq!(rows[0]["big"].as_i64(), Some(5_000_000_000));
        // instant keeps its lexical form.
        assert_eq!(rows[0]["at"], json!("2024-01-02T03:04:05.123+01:00"));
        assert_eq!(rows[0]["dec"].as_f64(), Some(42.5));
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_sqlite_typed_columnar_values_and_parity() {
        use super::sof_columnar as sc;
        let backend = make_backend().await;
        let tenant = test_tenant();
        for r in sc::typed_fixture() {
            let rt = r["resourceType"].as_str().unwrap().to_string();
            backend
                .create(&tenant, &rt, r, FhirVersion::R4)
                .await
                .expect("seed");
        }
        let runner = backend.sof_runner().expect("runner");
        let b = sc::assert_typed_parity(
            runner.as_ref(),
            &tenant,
            &sc::patient_typed_view(),
            "patient",
        )
        .await;
        sc::assert_patient_typed(&b);
        let b = sc::assert_typed_parity(
            runner.as_ref(),
            &tenant,
            &sc::observation_typed_view(),
            "observation",
        )
        .await;
        sc::assert_observation_typed(&b);
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_sqlite_typed_columnar_strict_and_invalid_tags() {
        use super::sof_columnar as sc;
        let backend = make_backend().await;
        let tenant = test_tenant();
        for r in sc::typed_fixture() {
            let rt = r["resourceType"].as_str().unwrap().to_string();
            backend
                .create(&tenant, &rt, r, FhirVersion::R4)
                .await
                .expect("seed");
        }
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "tp2", "birthDate": "1980"}),
                FhirVersion::R4,
            )
            .await
            .expect("seed tp2");
        let runner = backend.sof_runner().expect("runner");
        sc::assert_strict_and_rejected(runner.as_ref(), &tenant).await;
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_sqlite_declared_numeric_over_text_documented_limitation() {
        use super::sof_columnar as sc;
        let backend = make_backend().await;
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Garcia"}]}),
                FhirVersion::R4,
            )
            .await
            .expect("seed");
        let runner = backend.sof_runner().expect("runner");
        // Documented limitation: the declared type is applied by a SQL CAST,
        // and SQLite's CAST turns non-numeric text into 0 instead of failing
        // (changing it would also change the constant/row-index casts the
        // golden SQL pins). The columnar builder cannot tell this 0 from data.
        // If this starts failing the limitation was lifted: update the docs.
        let out = sc::row_outcome(runner.as_ref(), &tenant, &sc::text_declared_as("integer"))
            .await
            .expect("sqlite casts text to 0");
        assert_eq!(out[0]["family"], json!(0));
        let out = sc::row_outcome(runner.as_ref(), &tenant, &sc::text_declared_as("decimal"))
            .await
            .expect("sqlite casts text to 0.0");
        assert_eq!(out[0]["family"].as_f64(), Some(0.0));
    }

    #[tokio::test]
    async fn test_invalid_ansi_type_tag_is_rejected() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        for (ty, tag) in [("string", "NOT_A_TYPE"), ("decimal", "INT")] {
            let view = json!({
                "resourceType": "ViewDefinition",
                "resource": "Patient",
                "select": [{"column": [
                    {"path": "id", "name": "id", "type": ty,
                     "tag": [{"name": "ansi/type", "value": tag}]}
                ]}]
            });
            let result = runner.run_view(&tenant, view, ViewFilters::default()).await;
            assert!(result.is_err(), "tag {tag} on {ty} must be rejected");
        }
    }

    #[tokio::test]
    async fn test_decimal_low_high_boundary() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o1",
                    "valueQuantity": {"value": 1.0}
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed o1");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": "value.ofType(Quantity).value.lowBoundary()", "name": "lo", "type": "decimal"},
                {"path": "value.ofType(Quantity).value.highBoundary()", "name": "hi", "type": "decimal"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("lo").and_then(|v| v.as_f64()), Some(0.95));
        assert_eq!(rows[0].get("hi").and_then(|v| v.as_f64()), Some(1.05));
    }

    #[tokio::test]
    async fn test_date_low_high_boundary() {
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "birthDate": "1970-06"}),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p1");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": "birthDate.lowBoundary()", "name": "lo", "type": "date"},
                {"path": "birthDate.highBoundary()", "name": "hi", "type": "date"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("lo").and_then(|v| v.as_str()),
            Some("1970-06-01")
        );
        // Calendar-aware: June has 30 days, not 31.
        assert_eq!(
            rows[0].get("hi").and_then(|v| v.as_str()),
            Some("1970-06-30")
        );
    }

    #[tokio::test]
    async fn test_repeat_walks_tree() {
        // SoF `repeat: ["item"]` recursively descends a QuestionnaireResponse,
        // yielding every nested item as its own row.
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "QuestionnaireResponse",
                json!({
                    "resourceType": "QuestionnaireResponse",
                    "id": "qr1",
                    "item": [
                        {"linkId": "1", "text": "Group 1", "item": [
                            {"linkId": "1.1", "text": "Q 1.1"},
                            {"linkId": "1.2", "text": "Q 1.2", "item": [
                                {"linkId": "1.2.1", "text": "Q 1.2.1"}
                            ]}
                        ]},
                        {"linkId": "2", "text": "Group 2"}
                    ]
                }),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed qr1");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "QuestionnaireResponse",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"repeat": ["item"], "column": [
                    {"path": "linkId", "name": "linkId", "type": "string"},
                    {"path": "text", "name": "text"}
                ]}
            ]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 5, "rows: {:?}", rows);
        // `linkId` is declared `string`, so numeric-looking values stay strings.
        let link_ids: std::collections::HashSet<String> = rows
            .iter()
            .map(|r| {
                r.get("linkId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| panic!("linkId must be a string: {r:?}"))
                    .to_string()
            })
            .collect();
        for expected in ["1", "1.1", "1.2", "1.2.1", "2"] {
            assert!(
                link_ids.contains(expected),
                "missing {} in {:?}",
                expected,
                link_ids
            );
        }
        // All rows carry the parent id from the joined `resources` table.
        for r in &rows {
            assert_eq!(r.get("id").and_then(|v| v.as_str()), Some("qr1"));
        }
    }

    /// #1769: a string/code column keeps JSON-looking values as strings.
    #[tokio::test]
    async fn test_scalar_string_columns_stay_strings() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        let codes = ["44054006", "0123", "4548-4", "true", "null", "1e3"];
        for (i, code) in codes.iter().enumerate() {
            backend
                .create(
                    &tenant,
                    "Condition",
                    json!({
                        "resourceType": "Condition",
                        "id": format!("c{i}"),
                        "subject": {"reference": "Patient/p1"},
                        "code": {"coding": [{"system": "http://example.org/cs", "code": code}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed condition");
        }
        let runner = backend.sof_runner().expect("in-DB runner");
        for ty in [Some("code"), Some("string"), None] {
            let mut col = json!({"name": "code", "path": "code.coding.first().code"});
            if let Some(t) = ty {
                col["type"] = json!(t);
            }
            let view = json!({
                "resourceType": "ViewDefinition",
                "status": "active",
                "resource": "Condition",
                "select": [{"column": [
                    {"name": "id", "path": "getResourceKey()"},
                    col
                ]}]
            });
            let rows = collect_rows(runner.as_ref(), &tenant, view).await;
            assert_eq!(rows.len(), codes.len(), "type {ty:?}");
            let mut got: Vec<String> = rows
                .iter()
                .map(|r| {
                    r.get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or_else(|| panic!("type {ty:?}: code must be a string: {r:?}"))
                        .to_string()
                })
                .collect();
            got.sort();
            let mut want: Vec<String> = codes.iter().map(|c| c.to_string()).collect();
            want.sort();
            assert_eq!(got, want, "type {ty:?}");
        }
    }

    /// The `unionAll` view of #1947: one column that is a `string` in one
    /// branch, an `integer` in another and an untyped boolean in a third.
    fn mixed_union_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "QuestionnaireResponse",
            "select": [{"forEach": "item", "unionAll": [
                {"column": [{"name": "code", "path": "linkId", "type": "string"}]},
                {"column": [{"name": "code", "path": "answer.first().valueInteger",
                             "type": "integer"}]},
                {"column": [{"name": "code", "path": "answer.first().valueBoolean"}]}
            ]}]
        })
    }

    async fn seed_mixed_union(backend: &SqliteBackend, tenant: &TenantContext) {
        backend
            .create(
                tenant,
                "QuestionnaireResponse",
                json!({
                    "resourceType": "QuestionnaireResponse",
                    "id": "qr1",
                    "status": "completed",
                    "item": [
                        {"linkId": "2.1", "answer": [{"valueInteger": 7}]},
                        {"linkId": "true", "answer": [{"valueBoolean": true}]},
                        {"linkId": "007"}
                    ]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed questionnaire response");
    }

    /// #1947: when `unionAll` branches type a column differently, each value
    /// keeps the type its own branch declares instead of being guessed from
    /// its text.
    #[tokio::test]
    async fn test_union_branches_with_different_types_keep_each_type() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        seed_mixed_union(&backend, &tenant).await;
        let runner = backend.sof_runner().expect("in-DB runner");
        let rows = collect_rows(runner.as_ref(), &tenant, mixed_union_view()).await;
        let mut got: Vec<Value> = rows.iter().map(|r| r["code"].clone()).collect();
        got.sort_by_key(|v| v.to_string());
        let mut want = vec![
            json!("2.1"),
            json!("true"),
            json!("007"),
            json!(7),
            json!(true),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ];
        want.sort_by_key(|v| v.to_string());
        assert_eq!(got, want);
    }

    #[tokio::test]
    async fn test_untyped_columns_keep_json_shape() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "p1",
                    "active": true,
                    "name": [{"family": "123", "given": ["Peter"]}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed patient");
        let runner = backend.sof_runner().expect("in-DB runner");
        let view = json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Patient",
            "select": [
                {"column": [
                    {"name": "given", "path": "name.given"},
                    {"name": "active", "path": "active"}
                ]},
                {"forEach": "name", "column": [{"name": "family", "path": "family"}]}
            ]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        // A repeating last field comes back as the JSON array, not as text.
        assert_eq!(rows[0]["given"], json!(["Peter"]), "{:?}", rows[0]);
        // A boolean is a boolean, not SQLite's INTEGER 1.
        assert_eq!(rows[0]["active"], json!(true), "{:?}", rows[0]);
        // A string under forEach keeps its type even when it reads as a number.
        assert_eq!(rows[0]["family"], json!("123"), "{:?}", rows[0]);
    }

    // =========================================================================
    // HL7/sql-on-fhir PR #410 example views match the in-process engine
    // =========================================================================

    /// Seeds the PR #410 resources and asserts each named case returns
    /// exactly its expected rows (order-insensitive).
    #[cfg(feature = "R4")]
    async fn assert_pr410_cases(names: &[&str]) {
        use super::sof_pr410_views as pr410;
        let backend = make_backend().await;
        let tenant = test_tenant();
        for (resource_type, resource) in pr410::resources() {
            backend
                .create(&tenant, &resource_type, resource, FhirVersion::R4)
                .await
                .expect("seed PR #410 resource");
        }
        let runner = backend.sof_runner().expect("in-DB runner");
        for name in names {
            let case = pr410::case_named(name);
            let got = collect_rows(runner.as_ref(), &tenant, case.view).await;
            let mut want: Vec<BTreeMap<String, Value>> = case
                .expected
                .iter()
                .map(|r| r.as_object().expect("row").clone().into_iter().collect())
                .collect();
            want.sort_by_key(|r| serde_json::to_string(r).unwrap_or_default());
            assert_eq!(got, want, "{name}");
        }
    }

    /// `exists(criteria)` in a top-level `where` and inside a
    /// `component.where(...).first()` forEach.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_exists_with_criteria() {
        assert_pr410_cases(&["UsCoreBloodPressures"]).await;
    }

    /// `exists(criteria)` over a path with more than one repeating step
    /// (`component` and `coding`) sees every element (#1946).
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_exists_over_repeating_steps() {
        assert_pr410_cases(&[
            "ExistsAcrossRepeatingStepsWhere",
            "ExistsAcrossRepeatingStepsColumns",
        ])
        .await;
    }

    /// `forEach: "name.where(use = 'official').first()"` — the criterion's own
    /// parentheses and quotes must not confuse the forEach split.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_for_each_where_first() {
        assert_pr410_cases(&[
            "PatientDemographics",
            "ShareablePatientDemographics",
            "ForEachOrNullWhereFirst",
        ])
        .await;
    }

    /// `line.join('\n')` / `given.join(' ')` relative to a forEach focus
    /// return one joined string, not the JSON array.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_join_relative_to_for_each_focus() {
        assert_pr410_cases(&["PatientAddresses", "PatientNamesWithIndex"]).await;
    }

    /// `path: "true"` / `"false"` columns are JSON booleans, not 1/0.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_boolean_literal_columns() {
        assert_pr410_cases(&["PatientAndContactAddressUnion"]).await;
    }

    /// Under `repeat`, `linkId` stays a string (`"2.1"`, not 2.1) and
    /// `value.ofType(boolean)` is a boolean.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_repeat_columns_keep_fhir_types() {
        assert_pr410_cases(&["QuestionnaireResponseItems"]).await;
    }

    /// Sibling multi-step `forEachOrNull`s keep the resource and emit a null
    /// row only when the whole flattened collection is empty.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_for_each_or_null_multi_step() {
        assert_pr410_cases(&[
            "ConditionFlat",
            "EncounterFlat",
            "ForEachOrNullFlattens",
            "ForEachThroughSingleton",
        ])
        .await;
    }

    /// Nested and sibling `repeat`s and `unionAll` nested in a `select` match
    /// the in-process engine's rows.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_nested_repeat_and_union_all() {
        assert_pr410_cases(&[
            "RepeatInsideForEach",
            "RepeatInsideRepeat",
            "SiblingRepeatsInsideForEach",
            "UnionAllInsideForEach",
            "UnionAllInsideRepeat",
            "SelectPlusUnionInForEach",
            "IndexedForEachSiblingRepeat",
            "RepeatNestedIndexedForEach",
            "EmptyForEachOrNullNestedRepeat",
            "EmptyForEachOrNullRepeatForEach",
            "NonEmptyForEachOrNullLeafRepeat",
            "EmptyForEachOrNullNestedUnionAll",
            "EmptyForEachOrNullNestedForEach",
            "EmptyForEachOrNullNestedIndexedForEach",
            "EmptyForEachOrNullRepeatIndexedForEach",
            "IndexedForEachNestedForEach",
            "EmptyIndexedForEachOrNullNestedForEach",
            "FilteredFirstForEachNestedSelect",
            "IndexedForEachNestedColumns",
            "MissingIndexedForEachOrNullNestedForEach",
            "IndexedForEachNestedRepeat",
        ])
        .await;
    }

    /// Columns whose FHIR type can't be resolved keep strings as strings.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_untyped_unknown_fields_keep_json_types() {
        assert_pr410_cases(&["UntypedUnknownFields"]).await;
    }

    /// Every PR #410 example view returns the in-process engine's rows.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pr410_all_views_match_in_process_reference() {
        let names: Vec<&str> = super::sof_pr410_views::pr410_cases()
            .iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names.len(), 10);
        assert_pr410_cases(&names).await;
    }

    #[tokio::test]
    async fn test_compiles_literal_string_path() {
        // A bare string literal in column.path is a valid (if unusual)
        // FHIRPath expression that lowers to a constant projection.
        let backend = make_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1"}),
                helios_fhir::FhirVersion::R4,
            )
            .await
            .expect("seed p1");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "'constant'", "name": "x"}]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
    }
    /// Preserve the database's order and fail on every row error.
    async fn collect_rows_in_order(
        runner: &dyn SofRunner,
        tenant: &TenantContext,
        view: Value,
        filters: ViewFilters,
    ) -> Vec<Value> {
        let mut stream = runner
            .run_view(tenant, view, filters)
            .await
            .expect("run view");
        let mut rows = Vec::new();
        while let Some(row) = stream.next().await {
            rows.push(row.expect("row must succeed"));
        }
        rows
    }

    fn preview_flat_view(resource: &str, alias: &str) -> Value {
        json!({"resourceType":"ViewDefinition", "resource":resource,
            "select":[{"column":[{"path":"id","name":alias}]}]})
    }

    static PREVIEW_SQL_TRACE: std::sync::LazyLock<std::sync::Mutex<Vec<String>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

    fn capture_preview_sql(event: rusqlite::trace::TraceEvent<'_>) {
        if let rusqlite::trace::TraceEvent::Stmt(statement, _) = event {
            PREVIEW_SQL_TRACE
                .lock()
                .unwrap()
                .push(statement.sql().into_owned());
        }
    }

    #[tokio::test]
    async fn test_sqlite_preview_limit_is_in_executed_sql_and_none_is_unlimited() {
        // A private single-connection pool makes :memory: and the trace
        // callback belong to this test, without exposing backend internals.
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(r2d2_sqlite::SqliteConnectionManager::memory())
            .unwrap();
        let tenant = test_tenant();
        {
            let mut conn = pool.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE resources (
                tenant_id TEXT NOT NULL, resource_type TEXT NOT NULL, id TEXT NOT NULL,
                data TEXT NOT NULL, last_updated TEXT NOT NULL, is_deleted INTEGER NOT NULL
            ); CREATE INDEX test_sof_order ON resources(tenant_id,resource_type,last_updated,id);",
            )
            .unwrap();
            for index in 0..80 {
                let id = format!("p-{index:03}");
                let data = json!({"resourceType":"Patient", "id":id}).to_string();
                conn.execute(
                    "INSERT INTO resources VALUES (?1,'Patient',?2,?3,?4,0)",
                    rusqlite::params![
                        tenant.tenant_id().to_string(),
                        id,
                        data,
                        format!("2024-01-01T00:{:02}:{:02}Z", index / 60, index % 60)
                    ],
                )
                .unwrap();
            }
            conn.trace_v2(
                rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
                Some(capture_preview_sql),
            )
            .unwrap();
        }
        let runner = helios_persistence::sof::sqlite::SqliteInDbRunner::new(pool);
        let alias = format!("sof_sqlite_sql_limit_{}", uuid::Uuid::new_v4().simple());
        let view = preview_flat_view("Patient", &alias);
        let unlimited =
            collect_rows_in_order(&runner, &tenant, view.clone(), ViewFilters::default()).await;
        let limited = collect_rows_in_order(
            &runner,
            &tenant,
            view,
            ViewFilters {
                limit: Some(50),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(unlimited.len(), 80);
        assert_eq!(limited, unlimited[..50]);
        let statements = PREVIEW_SQL_TRACE
            .lock()
            .unwrap()
            .iter()
            .filter(|sql| sql.contains(&format!("\"{alias}\"")))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(statements.len(), 2, "{statements:?}");
        assert!(!statements[0].contains("LIMIT"), "{statements:?}");
        assert!(
            statements[1].ends_with("\nLIMIT 50"),
            "executed preview SQL: {statements:?}"
        );
        assert!(
            statements
                .iter()
                .all(|sql| sql.contains("?1") && sql.contains("?2")),
            "tenant and resource type must remain bound: {statements:?}"
        );
    }

    async fn seed_preview_patient(
        backend: &SqliteBackend,
        tenant: &TenantContext,
        index: usize,
        gender: &str,
    ) {
        backend
            .create(
                tenant,
                "Patient",
                json!({
                    "resourceType":"Patient", "id":format!("p-{index:03}"), "gender":gender,
                    "name":[{"family":format!("Family-{index:03}-a")},
                        {"family":format!("Family-{index:03}-b")},
                        {"family":format!("Family-{index:03}-c")}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed preview patient");
    }

    async fn assert_preview_prefix(
        runner: &dyn SofRunner,
        tenant: &TenantContext,
        view: Value,
        expected_total: usize,
    ) {
        let unlimited =
            collect_rows_in_order(runner, tenant, view.clone(), ViewFilters::default()).await;
        assert_eq!(unlimited.len(), expected_total);
        let limited = collect_rows_in_order(
            runner,
            tenant,
            view,
            ViewFilters {
                limit: Some(50),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(limited.len(), 50);
        assert_eq!(
            limited,
            unlimited[..50],
            "preview must preserve the ordered output prefix"
        );
    }

    #[tokio::test]
    async fn test_sqlite_preview_limit_preserves_flat_observation_and_patient_prefix() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        for index in 0..80 {
            seed_preview_patient(&backend, &tenant, index, "male").await;
            backend.create(&tenant, "Observation", json!({
                "resourceType":"Observation", "id":format!("o-{index:03}"), "status":"final",
                "code":{"text":"preview fixture"}
            }), FhirVersion::R4).await.expect("seed observation");
        }
        let runner = backend.sof_runner().unwrap();
        for resource in ["Patient", "Observation"] {
            let view = preview_flat_view(resource, "id");
            assert_preview_prefix(runner.as_ref(), &tenant, view.clone(), 80).await;
            for (limit, expected) in [(0, 0), (1, 1), (500, 80)] {
                let rows = collect_rows_in_order(
                    runner.as_ref(),
                    &tenant,
                    view.clone(),
                    ViewFilters {
                        limit: Some(limit),
                        ..Default::default()
                    },
                )
                .await;
                assert_eq!(rows.len(), expected);
            }
        }
    }

    #[tokio::test]
    async fn test_sqlite_preview_limit_applies_after_where() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        for index in 0..120 {
            seed_preview_patient(
                &backend,
                &tenant,
                index,
                if index < 60 { "female" } else { "male" },
            )
            .await;
        }
        let runner = backend.sof_runner().unwrap();
        let mut view = preview_flat_view("Patient", "id");
        view["where"] = json!([{"path":"gender = 'male'"}]);
        assert_preview_prefix(runner.as_ref(), &tenant, view, 60).await;
    }

    #[tokio::test]
    async fn test_sqlite_preview_limit_preserves_foreach_prefix_with_interior_cut() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        for index in 0..20 {
            seed_preview_patient(&backend, &tenant, index, "male").await;
        }
        let runner = backend.sof_runner().unwrap();
        let view = json!({"resourceType":"ViewDefinition", "resource":"Patient",
            "select":[{"column":[{"path":"id","name":"id"}]},
                {"forEach":"name","column":[{"path":"family","name":"family"}]}]});
        assert_preview_prefix(runner.as_ref(), &tenant, view.clone(), 60).await;
        let limited = collect_rows_in_order(
            runner.as_ref(),
            &tenant,
            view,
            ViewFilters {
                limit: Some(50),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            limited[48]["id"], limited[49]["id"],
            "cap must cut inside a three-name resource"
        );
        assert_ne!(limited[47]["id"], limited[49]["id"]);
    }

    #[tokio::test]
    async fn test_sqlite_preview_limit_is_global_across_union_all() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        for index in 0..40 {
            seed_preview_patient(&backend, &tenant, index, &format!("branch-b-{index:03}")).await;
        }
        let runner = backend.sof_runner().unwrap();
        let view = json!({"resourceType":"ViewDefinition", "resource":"Patient",
        "select":[{"unionAll":[
            {"column":[{"path":"id","name":"value"}]},
            {"column":[{"path":"gender","name":"value"}]}
        ]}]});
        assert_preview_prefix(runner.as_ref(), &tenant, view, 80).await;
    }

    #[tokio::test]
    async fn test_sqlite_preview_limit_preserves_constants_runtime_filters_and_tenant() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        let other = TenantContext::new(
            TenantId::new(format!("other_{}", uuid::Uuid::new_v4().simple())),
            TenantPermissions::full_access(),
        );
        let since = chrono::Utc::now();
        for index in 0..81 {
            seed_preview_patient(
                &backend,
                &tenant,
                index,
                if index < 20 { "female" } else { "male" },
            )
            .await;
        }
        seed_preview_patient(&backend, &other, 20, "male").await;
        backend
            .delete(&tenant, "Patient", "p-021")
            .await
            .expect("delete patient");
        let runner = backend.sof_runner().unwrap();
        let mut view = preview_flat_view("Patient", "id");
        view["constant"] = json!([{"name":"g","valueString":"male"}]);
        view["where"] = json!([{"path":"gender = %g"}]);
        let mut filters = ViewFilters {
            since: Some(since),
            patient: (10..80)
                .map(|index| format!("Patient/p-{index:03}"))
                .collect(),
            ..Default::default()
        };
        let unlimited =
            collect_rows_in_order(runner.as_ref(), &tenant, view.clone(), filters.clone()).await;
        assert_eq!(unlimited.len(), 59);
        assert!(
            unlimited
                .iter()
                .all(|row| row["id"] != "p-021" && row["id"] != "p-080")
        );
        filters.limit = Some(50);
        let limited =
            collect_rows_in_order(runner.as_ref(), &tenant, view.clone(), filters.clone()).await;
        assert_eq!(limited, unlimited[..50]);
        // A future since filter must still exclude every otherwise eligible row.
        filters.since = Some(chrono::Utc::now() + chrono::Duration::days(1));
        assert!(
            collect_rows_in_order(runner.as_ref(), &tenant, view, filters)
                .await
                .is_empty()
        );
    }

    fn large_patient_fixture() -> Value {
        json!({
            "resourceType":"Patient", "id":"p-large", "gender":"male", "active":true,
            "name": (1..=150).map(|index| json!({
                "family":format!("Family-{index}"),
                "use":if index <= 75 { "official" } else { "temp" },
                "given":[format!("Given-{index}-a"),format!("Given-{index}-b")]
            })).collect::<Vec<_>>(),
            "address":(1..=10).map(|index| json!({"city":format!("City-{index}")})).collect::<Vec<_>>()
        })
    }

    async fn assert_large_preview_prefix(
        runner: &dyn SofRunner,
        tenant: &TenantContext,
        view: Value,
        total: usize,
        case: &str,
    ) {
        let unlimited =
            collect_rows_in_order(runner, tenant, view.clone(), ViewFilters::default()).await;
        assert_eq!(unlimited.len(), total, "{case}: unlimited count");
        let limited = collect_rows_in_order(
            runner,
            tenant,
            view,
            ViewFilters {
                limit: Some(50),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(limited.len(), 50, "{case}: output cap");
        assert_eq!(limited, unlimited[..50], "{case}: ordered prefix");
    }

    #[tokio::test]
    async fn test_sqlite_large_nested_chained_cartesian_and_nullable_preview_prefixes() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        for resource in [
            large_patient_fixture(),
            json!({"resourceType":"Patient","id":"p-empty"}),
            json!({"resourceType":"Patient","id":"p-filtered","name":[{"family":"Rejected","use":"temp"}]}),
        ] {
            backend
                .create(&tenant, "Patient", resource, FhirVersion::R4)
                .await
                .expect("seed expanded fixture");
        }
        let runner = backend.sof_runner().unwrap();
        let cases = [
            (
                "single-large",
                json!([{"forEach":"name","column":[{"path":"family","name":"family"}]}]),
                150,
            ),
            (
                "nested",
                json!([{"forEach":"name","select":[
                    {"column":[{"path":"family","name":"family"}]},
                    {"forEach":"given","column":[{"path":"$this","name":"given"}]}
                ]}]),
                300,
            ),
            (
                "chained",
                json!([{"forEach":"name.given","column":[{"path":"$this","name":"given"}]}]),
                300,
            ),
            (
                "cartesian",
                json!([
                    {"forEach":"name","column":[{"path":"family","name":"family"}]},
                    {"forEach":"address","column":[{"path":"city","name":"city"}]}
                ]),
                1500,
            ),
            (
                "nullable",
                json!([{"forEachOrNull":"name","column":[{"path":"family","name":"family"}]}]),
                152,
            ),
            (
                "nullable-where-on",
                json!([{"forEachOrNull":"name.where(use = 'official')",
                "column":[{"path":"family","name":"family"}]}]),
                77,
            ),
            (
                "row-index",
                json!([{"forEach":"name","column":[
                    {"path":"family","name":"family"},{"path":"%rowIndex","name":"index","type":"integer"}
                ]}]),
                150,
            ),
            (
                "expanded-union-ties",
                json!([{"unionAll":[
                    {"forEach":"name","column":[{"path":"'tie'","name":"tie"},{"path":"family","name":"value"}]},
                    {"forEach":"name","column":[{"path":"'tie'","name":"tie"},{"path":"given[0]","name":"value"}]}
                ]}]),
                300,
            ),
            (
                "outer-foreach-union",
                json!([{"forEach":"name","unionAll":[
                    {"column":[{"path":"'tie'","name":"tie"},{"path":"family","name":"value"}]},
                    {"forEach":"given","column":[{"path":"'tie'","name":"tie"},{"path":"$this","name":"value"}]}
                ]}]),
                450,
            ),
        ];
        for (case, select, total) in cases {
            let mut view =
                json!({"resourceType":"ViewDefinition","resource":"Patient","select":select});
            // Nullable cases include absent/rejected collections; the others
            // isolate the large resource so every output sort key can tie.
            if !case.starts_with("nullable") {
                view["where"] = json!([{"path":"id = 'p-large'"}]);
            }
            assert_large_preview_prefix(runner.as_ref(), &tenant, view, total, case).await;
        }
    }

    #[tokio::test]
    async fn test_sqlite_flat_union_ties_keep_second_column_prefix() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        for index in 0..80 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType":"Patient","id":format!("u-{index:03}"),"gender":format!("Second-{index}")}),
                    FhirVersion::R4,
                )
                .await
                .expect("seed union");
        }
        let runner = backend.sof_runner().unwrap();
        let view = json!({"resourceType":"ViewDefinition","resource":"Patient",
        "select":[{"unionAll":[
            {"column":[{"path":"'tie'","name":"tie"},{"path":"id","name":"value"}]},
            {"column":[{"path":"'tie'","name":"tie"},{"path":"gender","name":"value"}]}
        ]}]});
        assert_large_preview_prefix(runner.as_ref(), &tenant, view, 160, "flat-union-ties").await;
    }

    #[tokio::test]
    async fn test_sqlite_large_repeat_nested_multipath_and_union_preview_prefixes() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        backend.create(&tenant, "QuestionnaireResponse", json!({
            "resourceType":"QuestionnaireResponse", "id":"qr-large", "status":"completed",
            "item":(1..=150).map(|index| json!({
                "linkId":format!("Item-{index}"),
                "answer":[{"valueString":format!("Answer-{index}"),"item":[{"linkId":format!("Child-{index}")}]}]
            })).collect::<Vec<_>>()
        }), FhirVersion::R4).await.expect("seed repeat");
        let runner = backend.sof_runner().unwrap();
        let cases = [
            (
                "repeat",
                json!([{"repeat":["item"],"column":[
                {"path":"'tie'","name":"tie"},{"path":"linkId","name":"value"}]}]),
                150,
            ),
            (
                "repeat-nested",
                json!([{"repeat":["item"],"select":[
                    {"column":[{"path":"'tie'","name":"tie"},{"path":"linkId","name":"item"}]},
                    {"forEachOrNull":"answer","column":[{"path":"valueString","name":"answer"}]}
                ]}]),
                150,
            ),
            (
                "repeat-multipath",
                json!([{"repeat":["item","answer.item"],"column":[
                {"path":"'tie'","name":"tie"},{"path":"linkId","name":"value"}]}]),
                300,
            ),
            (
                "repeat-union",
                json!([{"unionAll":[
                    {"repeat":["item"],"column":[{"path":"'tie'","name":"tie"},{"path":"linkId","name":"value"}]},
                    {"repeat":["item","answer.item"],"column":[{"path":"'tie'","name":"tie"},{"path":"linkId","name":"value"}]}
                ]}]),
                450,
            ),
            (
                "repeat-row-index",
                json!([{"repeat":["item"],"column":[
                {"path":"'tie'","name":"tie"},{"path":"linkId","name":"value"},
                {"path":"%rowIndex","name":"index","type":"integer"}]}]),
                150,
            ),
        ];
        for (case, select, total) in cases {
            assert_large_preview_prefix(runner.as_ref(), &tenant, json!({
                "resourceType":"ViewDefinition","resource":"QuestionnaireResponse","select":select
            }), total, case).await;
        }
    }

    #[tokio::test]
    async fn test_sqlite_large_expansion_preserves_runtime_filters_constants_and_isolation() {
        let backend = make_backend().await;
        let tenant = test_tenant();
        let other = TenantContext::new(
            TenantId::new(format!("other-{}", uuid::Uuid::new_v4().simple())),
            TenantPermissions::full_access(),
        );
        let since = chrono::Utc::now() - chrono::Duration::seconds(1);
        for context in [&tenant, &other] {
            backend
                .create(context, "Patient", large_patient_fixture(), FhirVersion::R4)
                .await
                .expect("seed eligible expansion");
        }
        let mut deleted = large_patient_fixture();
        deleted["id"] = json!("p-deleted");
        backend
            .create(&tenant, "Patient", deleted, FhirVersion::R4)
            .await
            .expect("seed deleted expansion");
        backend
            .delete(&tenant, "Patient", "p-deleted")
            .await
            .expect("delete expansion");
        let runner = backend.sof_runner().unwrap();
        let view = json!({"resourceType":"ViewDefinition","resource":"Patient",
            "constant":[{"name":"g","valueString":"male"}],"where":[{"path":"gender = %g"}],
            "select":[{"column":[{"path":"id","name":"id"}]},
                {"forEach":"name","column":[{"path":"family","name":"family"}]}]});
        let mut filters = ViewFilters {
            since: Some(since),
            patient: vec!["Patient/p-large".into(), "Patient/p-deleted".into()],
            ..Default::default()
        };
        let unlimited =
            collect_rows_in_order(runner.as_ref(), &tenant, view.clone(), filters.clone()).await;
        assert_eq!(unlimited.len(), 150);
        assert!(unlimited.iter().all(|row| row["id"] == "p-large"));
        filters.limit = Some(50);
        let limited =
            collect_rows_in_order(runner.as_ref(), &tenant, view.clone(), filters.clone()).await;
        assert_eq!(limited, unlimited[..50]);
        filters.since = Some(chrono::Utc::now() + chrono::Duration::days(1));
        assert!(
            collect_rows_in_order(runner.as_ref(), &tenant, view.clone(), filters.clone())
                .await
                .is_empty()
        );
        filters.since = Some(since);
        filters.patient = vec!["Patient/missing".into()];
        assert!(
            collect_rows_in_order(runner.as_ref(), &tenant, view, filters)
                .await
                .is_empty()
        );
    }

    /// Backend that loads the full SearchParameter set, so
    /// `QuestionnaireResponse.subject` is indexed for compartment filters.
    async fn make_backend_with_search_params() -> Arc<SqliteBackend> {
        let config = SqliteBackendConfig {
            data_dir: Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        };
        let backend = SqliteBackend::with_config(":memory:", config)
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        Arc::new(backend)
    }

    /// #1701: runtime filters must reach every `unionAll` branch, not just the last.
    #[tokio::test]
    async fn runtime_filters_restrict_every_union_all_branch() {
        let backend = make_backend().await;
        seed_patients(
            &backend,
            &[("p1", "male", "1990-01-01"), ("p2", "female", "1991-02-02")],
        )
        .await;
        let tenant = test_tenant();
        let runner = backend.sof_runner().unwrap();
        let view = json!({"resourceType":"ViewDefinition", "resource":"Patient",
            "select":[{"unionAll":[
                {"column":[{"path":"id","name":"value"}]},
                {"column":[{"path":"gender","name":"value"}]}]}]});
        let values = |rows: Vec<Value>| {
            let mut v: Vec<String> = rows
                .iter()
                .map(|row| row["value"].as_str().unwrap().to_string())
                .collect();
            v.sort();
            v
        };
        let rows = collect_rows_in_order(
            runner.as_ref(),
            &tenant,
            view.clone(),
            ViewFilters {
                patient: vec!["Patient/p1".into()],
                ..Default::default()
            },
        )
        .await;
        assert_eq!(values(rows), ["male", "p1"]);
        let rows = collect_rows_in_order(
            runner.as_ref(),
            &tenant,
            view,
            ViewFilters {
                since: Some(chrono::Utc::now() + chrono::Duration::days(1)),
                ..Default::default()
            },
        )
        .await;
        assert!(rows.is_empty(), "{rows:?}");
    }

    /// #1701: runtime filters must reach `repeat` seeds and the join back to
    /// `resources`; a node-only `repeat` used to fail to prepare.
    #[tokio::test]
    async fn runtime_filters_restrict_repeat_views() {
        let backend = make_backend_with_search_params().await;
        let tenant = test_tenant();
        for qr in [
            json!({"resourceType":"QuestionnaireResponse", "id":"qr-1", "status":"completed",
                "subject":{"reference":"Patient/p1"},
                "item":[{"linkId":"a"}, {"linkId":"b","item":[{"linkId":"b.1"}]}]}),
            json!({"resourceType":"QuestionnaireResponse", "id":"qr-2", "status":"completed",
                "subject":{"reference":"Patient/p2"},
                "item":[{"linkId":"z"}]}),
        ] {
            backend
                .create(&tenant, "QuestionnaireResponse", qr, FhirVersion::R4)
                .await
                .expect("failed to seed questionnaire response");
        }
        let runner = backend.sof_runner().unwrap();
        let node_only = json!({"resourceType":"ViewDefinition", "resource":"QuestionnaireResponse",
            "select":[{"repeat":["item"], "column":[{"path":"linkId","name":"link_id"}]}]});
        let with_join_back = json!({"resourceType":"ViewDefinition",
            "resource":"QuestionnaireResponse",
            "select":[{"column":[{"path":"id","name":"qr"}]},
                {"repeat":["item"], "column":[{"path":"linkId","name":"link_id"}]}]});
        for view in [node_only, with_join_back] {
            let rows = collect_rows_in_order(
                runner.as_ref(),
                &tenant,
                view.clone(),
                ViewFilters {
                    patient: vec!["Patient/p1".into()],
                    ..Default::default()
                },
            )
            .await;
            let mut ids: Vec<&str> = rows
                .iter()
                .map(|row| row["link_id"].as_str().unwrap())
                .collect();
            ids.sort();
            assert_eq!(ids, ["a", "b", "b.1"], "{view}");
            let rows = collect_rows_in_order(
                runner.as_ref(),
                &tenant,
                view.clone(),
                ViewFilters {
                    since: Some(chrono::Utc::now() + chrono::Duration::days(1)),
                    ..Default::default()
                },
            )
            .await;
            assert!(rows.is_empty(), "{view}: {rows:?}");
        }
    }

    /// #1707: `_since` and `patient` together must reach a `repeat` that has no
    /// join back to `resources`, bare or as a single-branch `unionAll`, and
    /// keep matching rows as well as drop the rest.
    #[tokio::test]
    async fn runtime_filters_combine_on_repeat_without_join_back() {
        let backend = make_backend_with_search_params().await;
        let tenant = test_tenant();
        for qr in [
            json!({"resourceType":"QuestionnaireResponse", "id":"qr-1", "status":"completed",
                "subject":{"reference":"Patient/p1"},
                "item":[{"linkId":"a"}, {"linkId":"b","item":[{"linkId":"b.1"}]}]}),
            json!({"resourceType":"QuestionnaireResponse", "id":"qr-2", "status":"completed",
                "subject":{"reference":"Patient/p2"},
                "item":[{"linkId":"z"}]}),
        ] {
            backend
                .create(&tenant, "QuestionnaireResponse", qr, FhirVersion::R4)
                .await
                .expect("failed to seed questionnaire response");
        }
        let runner = backend.sof_runner().unwrap();
        let node_only = json!({"resourceType":"ViewDefinition", "resource":"QuestionnaireResponse",
            "select":[{"repeat":["item"], "column":[{"path":"linkId","name":"link_id"}]}]});
        let single_branch_union = json!({"resourceType":"ViewDefinition",
            "resource":"QuestionnaireResponse",
            "select":[{"unionAll":[
                {"repeat":["item"], "column":[{"path":"linkId","name":"link_id"}]}]}]});
        let past = chrono::Utc::now() - chrono::Duration::days(1);
        let future = chrono::Utc::now() + chrono::Duration::days(1);
        for view in [node_only, single_branch_union] {
            for (patient, since, expected) in [
                ("Patient/p1", past, vec!["a", "b", "b.1"]),
                ("Patient/p2", past, vec!["z"]),
                ("Patient/p1", future, vec![]),
            ] {
                let rows = collect_rows_in_order(
                    runner.as_ref(),
                    &tenant,
                    view.clone(),
                    ViewFilters {
                        patient: vec![patient.into()],
                        since: Some(since),
                        ..Default::default()
                    },
                )
                .await;
                let mut ids: Vec<&str> = rows
                    .iter()
                    .map(|row| row["link_id"].as_str().unwrap())
                    .collect();
                ids.sort();
                assert_eq!(ids, expected, "{view}: {patient} since {since}");
            }
        }
    }

    /// #1707: a `patient` list must not hit SQLite's expression-depth limit (1000)
    /// or its bind-variable limit (32766), whichever resource the view reads.
    #[tokio::test]
    async fn patient_filter_takes_thousands_of_values() {
        let backend = make_backend_with_search_params().await;
        seed_patients(
            &backend,
            &[
                ("p1", "female", "1990-01-01"),
                ("p2", "male", "1985-06-15"),
                ("p3", "male", "1970-03-03"),
            ],
        )
        .await;
        let tenant = test_tenant();
        for n in 1..=3 {
            let obs = json!({"resourceType":"Observation","id":format!("obs-{n}"),
                "status":"final","code":{"text":"x"},
                "subject":{"reference":format!("Patient/p{n}")}});
            backend
                .create(&tenant, "Observation", obs, FhirVersion::R4)
                .await
                .expect("seed observation");
        }
        let runner = backend.sof_runner().unwrap();
        for n in [2_000usize, 40_000] {
            let mut patient = vec!["Patient/p1".to_string()];
            patient.extend((0..n - 2).map(|i| format!("Patient/absent-{i}")));
            patient.push("Patient/p2".to_string());
            for (resource, expected) in [
                ("Patient", ["p1", "p2"]),
                ("Observation", ["obs-1", "obs-2"]),
            ] {
                let rows = collect_rows_in_order(
                    runner.as_ref(),
                    &tenant,
                    preview_flat_view(resource, "id"),
                    ViewFilters {
                        patient: patient.clone(),
                        ..Default::default()
                    },
                )
                .await;
                let mut ids: Vec<&str> =
                    rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
                ids.sort();
                assert_eq!(ids, expected, "{resource} with {n} patient values");
            }
        }
    }

    /// #1701: a `group` that resolves to no Patient members (absent, empty,
    /// or device-only) selects nothing instead of running unfiltered.
    #[tokio::test]
    async fn group_resolving_to_no_patients_selects_nothing() {
        let backend = make_backend().await;
        seed_patients(
            &backend,
            &[("p1", "female", "1990-01-01"), ("p2", "male", "1985-06-15")],
        )
        .await;
        let tenant = test_tenant();
        for (rt, res) in [
            (
                "Group",
                json!({"resourceType":"Group","id":"g-empty","type":"person","actual":true}),
            ),
            (
                "Group",
                json!({"resourceType":"Group","id":"g-devices","type":"device","actual":true,
                    "member":[{"entity":{"reference":"Device/d1"}}]}),
            ),
            (
                "Observation",
                json!({"resourceType":"Observation","id":"obs-1","status":"final",
                    "code":{"text":"x"},"subject":{"reference":"Patient/p1"}}),
            ),
        ] {
            backend
                .create(&tenant, rt, res, FhirVersion::R4)
                .await
                .expect("seed");
        }
        let runner = backend.sof_runner().unwrap();

        for group in ["Group/missing", "Group/g-empty", "Group/g-devices"] {
            for resource in ["Patient", "Observation"] {
                let rows = collect_rows_in_order(
                    runner.as_ref(),
                    &tenant,
                    preview_flat_view(resource, "id"),
                    ViewFilters {
                        group: vec![group.into()],
                        ..Default::default()
                    },
                )
                .await;
                assert!(rows.is_empty(), "{group} on {resource}: {rows:?}");
            }
        }

        // An explicit patient still applies alongside an empty group.
        let rows = collect_rows_in_order(
            runner.as_ref(),
            &tenant,
            preview_flat_view("Patient", "id"),
            ViewFilters {
                patient: vec!["Patient/p1".into()],
                group: vec!["Group/g-empty".into()],
                ..Default::default()
            },
        )
        .await;
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["p1"]);
    }
}

#[cfg(all(feature = "sqlite", feature = "R4"))]
mod total_order_acceptance {
    use super::sof_prefix_matrix as matrix;
    use futures::StreamExt;
    use helios_persistence::backends::sqlite::SqliteBackend;
    use helios_persistence::core::sof_runner::{SofError, SofRunner, ViewFilters};
    use helios_persistence::sof::sqlite::SqliteInDbRunner;
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use serde_json::{Value, json};

    fn tenant() -> TenantContext {
        TenantContext::new(
            TenantId::new("total_order"),
            TenantPermissions::full_access(),
        )
    }

    async fn rows(runner: &dyn SofRunner, view: Value, filters: ViewFilters) -> Vec<Value> {
        let mut stream = runner
            .run_view(&tenant(), view, filters)
            .await
            .expect("run view");
        let mut rows = Vec::new();
        while let Some(row) = stream.next().await {
            rows.push(row.expect("complete row"));
        }
        rows
    }

    fn fixture_db(path: &std::path::Path, fixture: &[matrix::FixtureResource]) {
        let backend = SqliteBackend::with_config(path, Default::default()).unwrap();
        backend.init_schema().unwrap();
        drop(backend);
        let mut conn = rusqlite::Connection::open(path).unwrap();
        let tx = conn.transaction().unwrap();
        for resource in fixture {
            let at = resource.last_updated.to_rfc3339();
            tx.execute("INSERT INTO resources (tenant_id,resource_type,id,version_id,data,last_updated,is_deleted,deleted_at) VALUES (?1,?2,?3,'1',?4,?5,?6,?7)",
                rusqlite::params!["total_order",resource.resource_type,resource.id,serde_json::to_vec(&resource.data).unwrap(),at,
                    resource.deleted,resource.deleted.then(|| at.clone())]).unwrap();
        }
        // Exact copies must never leak from a different tenant.
        tx.execute("INSERT INTO resources (tenant_id,resource_type,id,version_id,data,last_updated,is_deleted,deleted_at) SELECT 'other',resource_type,id,version_id,data,last_updated,is_deleted,deleted_at FROM resources WHERE tenant_id='total_order'",[]).unwrap();
        let noise = json!({"resourceType":"Group","id":"g-other","type":"person","actual":true,
            "member":[{"entity":{"reference":"Patient/p-large"}}]});
        tx.execute("INSERT INTO resources (tenant_id,resource_type,id,version_id,data,last_updated,is_deleted) VALUES ('other','Group','g-other','1',?1,?2,0)",
            rusqlite::params![serde_json::to_vec(&noise).unwrap(),matrix::base_timestamp().to_rfc3339()]).unwrap();
        tx.commit().unwrap();
    }

    fn runner_pool(
        path: &std::path::Path,
        pragmas: &'static str,
    ) -> (
        r2d2::Pool<r2d2_sqlite::SqliteConnectionManager>,
        SqliteInDbRunner,
    ) {
        let manager = r2d2_sqlite::SqliteConnectionManager::file(path).with_init(move |conn| {
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            helios_persistence::sof::sqlite_udfs::register(conn)?;
            conn.execute_batch("PRAGMA reverse_unordered_selects=OFF; PRAGMA automatic_index=ON; PRAGMA cache_size=-2000; PRAGMA temp_store=DEFAULT;")?;
            conn.execute_batch(pragmas)?;
            Ok(())
        });
        let pool = r2d2::Pool::builder().max_size(3).build(manager).unwrap();
        let runner = SqliteInDbRunner::new(pool.clone());
        (pool, runner)
    }

    async fn check_case(
        runner: &dyn SofRunner,
        case: &matrix::OrderingCase,
        expected: &[Value],
        context: &str,
    ) {
        let unlimited = rows(runner, case.view.clone(), case.filters.clone()).await;
        matrix::assert_ordered(
            &unlimited,
            expected,
            &format!("{context}/{} unlimited", case.name),
        );
        for limit in [0, 1, 50, 10000, usize::MAX] {
            let mut filters = case.filters.clone();
            filters.limit = Some(limit);
            let limited = rows(runner, case.view.clone(), filters).await;
            matrix::assert_prefix(
                &limited,
                expected,
                limit,
                &format!("{context}/{} limit={limit}", case.name),
            );
            matrix::assert_prefix(
                &limited,
                &unlimited,
                limit,
                &format!("{context}/{} SQL prefix limit={limit}", case.name),
            );
        }
    }

    #[tokio::test]
    async fn total_order_sqlite_nine_statistics_conditions_use_fixed_evaluator_oracle() {
        let fixture = matrix::fixture();
        let cases = matrix::ordering_cases();
        // All expectations exist before opening a database or issuing SQL.
        let oracle: Vec<_> = cases
            .iter()
            .map(|case| matrix::evaluator_oracle(&case.view, &fixture, &case.filters))
            .collect();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("matrix.db");
        fixture_db(&path, &fixture);
        let admin = rusqlite::Connection::open(&path).unwrap();
        let conditions = matrix::statistics_conditions();
        assert_eq!(conditions.len(), 9);
        for (index, condition) in conditions.iter().enumerate() {
            if condition.drop_indexes {
                assert_eq!(
                    index, 7,
                    "index deletion belongs only to the final two conditions"
                );
                let names: Vec<String>=admin.prepare("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='resources' AND sql IS NOT NULL").unwrap()
                    .query_map([],|row| row.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
                assert!(!names.is_empty());
                for name in names {
                    admin
                        .execute_batch(&format!("DROP INDEX \"{}\"", name.replace('"', "\"\"")))
                        .unwrap();
                }
            }
            if condition.analyze_first {
                admin.execute_batch("ANALYZE resources").unwrap();
            }
            let has_statistics: i64 = admin
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name='sqlite_stat1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                has_statistics > 0,
                index >= 2,
                "{} statistics",
                condition.name
            );
            let (pool, runner) = runner_pool(&path, condition.pragmas);
            // Hold all pool slots at once, so each connection is checked.
            let connections: Vec<_> = (0..3).map(|_| pool.get().unwrap()).collect();
            for connection in &connections {
                for (pragma, expected) in condition.expected {
                    let actual: i64 = connection
                        .query_row(&format!("PRAGMA {pragma}"), [], |r| r.get(0))
                        .unwrap();
                    assert_eq!(actual, *expected, "{} effective {pragma}", condition.name);
                }
                for (pragma, default) in [
                    ("reverse_unordered_selects", 0),
                    ("automatic_index", 1),
                    ("cache_size", -2000),
                    ("temp_store", 0),
                ] {
                    let expected = condition
                        .expected
                        .iter()
                        .find(|(name, _)| *name == pragma)
                        .map_or(default, |(_, v)| *v);
                    let actual: i64 = connection
                        .query_row(&format!("PRAGMA {pragma}"), [], |r| r.get(0))
                        .unwrap();
                    assert_eq!(actual, expected, "{} reset {pragma}", condition.name);
                }
            }
            drop(connections);
            for (case, expected) in cases.iter().zip(&oracle) {
                check_case(&runner, case, expected, condition.name).await;
            }
            println!(
                "SQLite condition {}: {} fixed oracles, six executions each",
                condition.name,
                cases.len()
            );
        }
    }

    #[tokio::test]
    async fn total_order_sqlite_exact_152_fixture_before_and_after_analyze() {
        let fixture = matrix::exact_fixture();
        let mut cases = matrix::ordering_cases();
        cases.truncate(8);
        for case in &mut cases {
            if !case.name.starts_with("nullable") {
                case.view["where"] = json!([{"path":"gender = 'male'"}]);
            }
        }
        let oracle: Vec<_> = cases
            .iter()
            .map(|c| matrix::evaluator_oracle(&c.view, &fixture, &c.filters))
            .collect();
        assert_eq!(oracle[5].len(), 152);
        assert_eq!(oracle[6].len(), 77);
        assert_eq!(oracle[1][0]["family"], "Family-1");
        assert_eq!(oracle[1][1]["family"], "Family-2");
        assert_eq!(oracle[1][2]["family"], "Family-3");
        assert_eq!(
            oracle[4][0],
            json!({"id":"p-large","family":"Family-1","city":"City-1"})
        );
        assert_eq!(
            oracle[4][1],
            json!({"id":"p-large","family":"Family-1","city":"City-2"})
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("exact.db");
        fixture_db(&path, &fixture);
        for analyze in [false, true] {
            if analyze {
                rusqlite::Connection::open(&path)
                    .unwrap()
                    .execute_batch("ANALYZE")
                    .unwrap();
            }
            let (_pool, runner) = runner_pool(&path, "");
            for (case, expected) in cases.iter().zip(&oracle) {
                check_case(
                    &runner,
                    case,
                    expected,
                    if analyze {
                        "after ANALYZE"
                    } else {
                        "before ANALYZE"
                    },
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn total_order_sqlite_cells_preserve_objects_strings_and_legacy_row_multisets() {
        let fixture = matrix::cell_fixture();
        let cases = matrix::cell_cases();
        let oracle: Vec<_> = cases
            .iter()
            .map(|(_, _, view, _)| {
                matrix::evaluator_oracle(view, &fixture, &ViewFilters::default())
            })
            .collect();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cells.db");
        fixture_db(&path, &fixture);
        let mut failures = Vec::new();
        for pragmas in [
            "",
            "PRAGMA reverse_unordered_selects=ON; PRAGMA automatic_index=OFF;",
        ] {
            let (_pool, runner) = runner_pool(&path, pragmas);
            for ((name, view, _, ordered), expected) in cases.iter().zip(&oracle) {
                let actual = rows(&runner, view.clone(), ViewFilters::default()).await;
                if std::panic::catch_unwind(|| {
                    if *ordered {
                        matrix::assert_ordered(&actual, expected, name);
                    } else {
                        matrix::assert_multiset_strict(&actual, expected, name);
                    }
                })
                .is_err()
                {
                    failures.push(format!("{name} / {pragmas}"));
                }
            }
        }
        assert_eq!(oracle[0][0]["families"].as_array().unwrap().len(), 150);
        assert_eq!(oracle[0][0]["pick"], "Zulu");
        assert_eq!(oracle[0][0]["givens"][1], "null");
        assert_eq!(oracle[0][0]["givens"][2], "true");
        assert_eq!(oracle[0][0]["givens"][3], "0123");
        assert_eq!(oracle[1][0]["objects"].as_array().unwrap().len(), 150);
        assert_eq!(oracle[1][0]["values"].as_array().unwrap().len(), 150);
        assert_eq!(oracle[1][0]["pick"], "Zulu");
        assert_eq!(oracle[1][0]["values"][2], "null");
        assert_eq!(oracle[1][0]["values"][3], "true");
        assert_eq!(oracle[1][0]["values"][4], "0123");
        assert!(failures.is_empty(), "strict cell failures: {failures:?}");
    }

    #[tokio::test]
    async fn total_order_sqlite_literals_group_isolation_and_nul_validation() {
        let fixture = matrix::fixture();
        let anchor = "r.tenant_id = ?1\n  AND r.resource_type = ?2\n  AND r.is_deleted = 0";
        let view = matrix::patient_view(json!([{"column":[{"path":"id","name":"id"},
            {"path":"'resources r'","name":"literal"},{"path":format!("'{anchor}'"),"name":"anchor"}]}]));
        let filters = ViewFilters {
            patient: vec!["Patient/p-large".into()],
            since: Some(matrix::base_timestamp()),
            ..Default::default()
        };
        let expected = matrix::evaluator_oracle(&view, &fixture, &filters);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("literal.db");
        fixture_db(&path, &fixture);
        let (_pool, runner) = runner_pool(&path, "");
        matrix::assert_ordered(
            &rows(&runner, view.clone(), filters).await,
            &expected,
            "literal anchors survive filters",
        );
        for group in ["Group/g-other", "Group/g-deleted", "Group/unknown"] {
            assert!(
                rows(
                    &runner,
                    view.clone(),
                    ViewFilters {
                        group: vec![group.into()],
                        ..Default::default()
                    }
                )
                .await
                .is_empty(),
                "{group}"
            );
        }
        let invalid = matrix::patient_view(
            json!([{"forEach":"name.where(family = 'a\0b')","column":[{"path":"family","name":"family"}]}]),
        );
        let result = runner
            .run_view(
                &tenant(),
                invalid,
                ViewFilters {
                    group: vec!["Group/g-empty".into()],
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(result, Err(SofError::Uncompilable { .. })),
            "NUL emission must fail before empty Group short circuit"
        );
    }

    /// Bundled json_each rowid is a per-invocation ordinal, including objects
    /// and singletons; a nullable miss remains distinct through COALESCE(-1).
    #[test]
    fn total_order_sqlite_json_each_rowid_is_per_invocation() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE t(id TEXT,data TEXT); INSERT INTO t VALUES
            ('a','{"arr":[10,20,30],"obj":{"x":1,"y":2},"prim":"p"}'),
            ('b','{"arr":[40,50],"obj":{"q":9},"prim":7}'),('c','{}');"#,
        )
        .unwrap();
        let rows = |sql: &str| -> Vec<String> {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |r| {
                    Ok(format!(
                        "{}:{}:{}",
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?
                    ))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            rows(
                "SELECT t.id,fe.rowid,CAST(fe.value AS TEXT) FROM t,json_each(t.data,'$.arr') fe ORDER BY t.id,fe.rowid DESC"
            ),
            ["a:2:30", "a:1:20", "a:0:10", "b:1:50", "b:0:40"]
        );
        assert_eq!(
            rows(
                "SELECT t.id,fe.rowid,fe.key FROM t,json_each(t.data,'$.obj') fe ORDER BY t.id,fe.rowid"
            ),
            ["a:0:x", "a:1:y", "b:0:q"]
        );
        assert_eq!(
            rows(
                "SELECT t.id,fe.rowid,CAST(fe.value AS TEXT) FROM t,json_each(t.data,'$.prim') fe ORDER BY t.id,fe.rowid"
            ),
            ["a:0:p", "b:0:7"]
        );
        assert_eq!(
            rows(
                "SELECT t.id,fe.rowid,typeof(fe.value) FROM t,json_each(CASE WHEN json_type(t.data,'$.obj') IN ('object','array') THEN json_array(json(json_extract(t.data,'$.obj'))) ELSE '[]' END) fe ORDER BY t.id"
            ),
            ["a:0:text", "b:0:text"]
        );
        assert_eq!(
            rows(
                "SELECT t.id,COALESCE(fe.rowid,-1),typeof(fe.rowid) FROM t LEFT JOIN json_each(t.data,'$.arr') fe ON fe.value>25 ORDER BY t.id,COALESCE(fe.rowid,-1)"
            ),
            ["a:2:integer", "b:0:integer", "b:1:integer", "c:-1:null"]
        );
        assert_eq!(
            rows(
                "SELECT 'x',fe.rowid,CAST(fe.value AS TEXT) FROM json_each('[7,8]') fe ORDER BY fe.rowid"
            ),
            ["x:0:7", "x:1:8"]
        );
    }
}

/// The columnar path (`run_view_columnar`) must return the same columns, rows
/// and values as `run_view`, for the same views, filters and limits.
#[cfg(all(feature = "sqlite", feature = "R4"))]
mod columnar_parity {
    use super::sof_columnar::{assert_columnar_parity, column_types, row_path_cells};
    use super::sof_pr410_views as pr410;
    use super::sof_prefix_matrix as matrix;
    use helios_fhir::FhirVersion;
    use helios_persistence::backends::sqlite::SqliteBackend;
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::core::sof_runner::{SofRunner, ViewFilters};
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use helios_sof::arrow::array::Array;
    use helios_sof::arrow::datatypes::DataType;
    use helios_sof::arrow::record_batch::RecordBatch;
    use helios_sof::arrow::util::display::array_value_to_string;
    use serde_json::json;
    use std::sync::Arc;

    fn cells_of_batches(batches: &[RecordBatch]) -> Vec<Vec<Option<String>>> {
        let mut out = Vec::new();
        for batch in batches {
            for r in 0..batch.num_rows() {
                out.push(
                    batch
                        .columns()
                        .iter()
                        .map(|c| (!c.is_null(r)).then(|| array_value_to_string(c, r).unwrap()))
                        .collect(),
                );
            }
        }
        out
    }

    fn tenant() -> TenantContext {
        TenantContext::new(TenantId::new("columnar"), TenantPermissions::full_access())
    }

    async fn backend() -> Arc<SqliteBackend> {
        let backend = SqliteBackend::with_config(":memory:", Default::default())
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        Arc::new(backend)
    }

    #[tokio::test]
    async fn columnar_matches_rows_for_pr410_views() {
        let backend = backend().await;
        let tenant = tenant();
        for (resource_type, resource) in pr410::resources() {
            backend
                .create(&tenant, &resource_type, resource, FhirVersion::R4)
                .await
                .expect("seed PR #410 resource");
        }
        let runner = backend.sof_runner().expect("in-DB runner");
        for case in pr410::pr410_cases().into_iter().chain(pr410::extra_cases()) {
            if case.name == "UsCoreBloodPressures" {
                // Declared `decimal` columns are `Float64` on the columnar
                // path (`120.0`) but vote to `Int32` on the row path (`120`):
                // compare those cells numerically instead of as text.
                numeric_parity(runner.as_ref(), &tenant, &case.view, case.name).await;
                continue;
            }
            assert_columnar_parity(
                runner.as_ref(),
                &tenant,
                &case.view,
                &ViewFilters::default(),
                case.name,
            )
            .await;
        }
    }

    async fn numeric_parity(
        runner: &dyn SofRunner,
        tenant: &TenantContext,
        view: &serde_json::Value,
        ctx: &str,
    ) {
        let (columns, expected) =
            row_path_cells(runner, tenant, view, &ViewFilters::default()).await;
        let batches =
            super::sof_columnar::columnar_batches(runner, tenant, view, &ViewFilters::default())
                .await;
        let actual = cells_of_batches(&batches);
        assert_eq!(actual.len(), expected.len(), "{ctx}: row count differs");
        assert!(!columns.is_empty());
        for (a_row, e_row) in actual.iter().zip(&expected) {
            for (a, e) in a_row.iter().zip(e_row) {
                match (a, e) {
                    (Some(a), Some(e)) => match (a.parse::<f64>(), e.parse::<f64>()) {
                        (Ok(a), Ok(e)) => assert_eq!(a, e, "{ctx}"),
                        _ => assert_eq!(a, e, "{ctx}"),
                    },
                    _ => assert_eq!(a, e, "{ctx}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn columnar_matches_rows_for_prefix_matrix_with_limits() {
        let backend = backend().await;
        let tenant = tenant();
        for record in matrix::fixture().into_iter().filter(|r| !r.deleted) {
            backend
                .create(&tenant, record.resource_type, record.data, FhirVersion::R4)
                .await
                .expect("seed matrix resource");
        }
        let runner = backend.sof_runner().expect("in-DB runner");
        for case in matrix::ordering_cases() {
            for limit in [None, Some(0), Some(1), Some(50), Some(usize::MAX)] {
                let mut filters = case.filters.clone();
                filters.limit = limit;
                assert_columnar_parity(
                    runner.as_ref(),
                    &tenant,
                    &case.view,
                    &filters,
                    &format!("{} limit={limit:?}", case.name),
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn columnar_empty_group_yields_no_batches() {
        let backend = backend().await;
        let tenant = tenant();
        let runner = backend.sof_runner().expect("in-DB runner");
        let case = pr410::case_named("PatientDemographics");
        let filters = ViewFilters {
            group: vec!["Group/does-not-exist".to_string()],
            ..Default::default()
        };
        let batches = assert_columnar_parity(
            runner.as_ref(),
            &tenant,
            &case.view,
            &filters,
            "empty group",
        )
        .await;
        assert!(batches.is_empty());
    }

    /// #1947: a column the `unionAll` branches type differently is deferred
    /// on the columnar path and still matches the row path cell for cell.
    #[tokio::test]
    async fn columnar_matches_rows_for_union_branches_with_different_types() {
        let backend = backend().await;
        let tenant = tenant();
        backend
            .create(
                &tenant,
                "QuestionnaireResponse",
                json!({
                    "resourceType": "QuestionnaireResponse",
                    "id": "qr1",
                    "status": "completed",
                    "item": [
                        {"linkId": "2.1", "answer": [{"valueInteger": 7}]},
                        {"linkId": "true", "answer": [{"valueBoolean": true}]}
                    ]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed questionnaire response");
        let runner = backend.sof_runner().expect("in-DB runner");
        let view = json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "QuestionnaireResponse",
            "select": [{"forEach": "item", "unionAll": [
                {"column": [{"name": "code", "path": "linkId", "type": "string"}]},
                {"column": [{"name": "code", "path": "answer.first().valueInteger",
                             "type": "integer"}]}
            ]}]
        });
        assert_columnar_parity(
            runner.as_ref(),
            &tenant,
            &view,
            &ViewFilters::default(),
            "mixed union",
        )
        .await;
    }

    #[tokio::test]
    async fn columnar_types_columns_from_the_view_and_keeps_nulls() {
        let backend = backend().await;
        let tenant = tenant();
        for (id, active) in [("a", Some(true)), ("b", Some(false)), ("c", None)] {
            let mut patient = json!({"resourceType": "Patient", "id": id});
            if let Some(active) = active {
                patient["active"] = json!(active);
            }
            backend
                .create(&tenant, "Patient", patient, FhirVersion::R4)
                .await
                .expect("seed patient");
        }
        let runner = backend.sof_runner().expect("in-DB runner");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "active", "path": "active", "type": "boolean"},
                {"name": "birth", "path": "birthDate", "type": "date"}
            ]}]
        });
        let batches = assert_columnar_parity(
            runner.as_ref(),
            &tenant,
            &view,
            &ViewFilters::default(),
            "typed columns",
        )
        .await;
        let types = column_types(&batches);
        assert_eq!(
            types,
            vec![
                ("id".to_string(), DataType::Utf8),
                ("active".to_string(), DataType::Boolean),
                ("birth".to_string(), DataType::Utf8),
            ]
        );
    }

    #[tokio::test]
    async fn every_write_path_preserves_data_id_invariant_on_sqlite() {
        let backend = backend().await;
        let tenant = tenant();
        let runner = backend.sof_runner().expect("in-DB runner");
        super::sof_id_invariant::run_id_invariant_suite(backend.as_ref(), runner.as_ref(), &tenant)
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_search_index_prefilter_and_pending_index_fallback() {
        use futures::StreamExt;
        use helios_persistence::backends::sqlite::SqliteBackendConfig;
        use helios_persistence::core::WorkerId;
        use helios_persistence::core::bulk_submit::{BulkSubmitProvider, SubmissionId};
        use helios_persistence::core::bulk_submit_worker::{
            SubmitClaimStrategy, SubmitWorkerStorage,
        };
        use helios_persistence::core::sof_runner::{
            NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder,
        };
        use helios_persistence::core::transaction::{
            Transaction, TransactionOptions, TransactionProvider,
        };
        use serde_json::Value;
        use std::sync::Once;
        use std::time::Duration;

        static LOG_INIT: Once = Once::new();
        LOG_INIT.call_once(|| {
            let writer =
                tracing_test::internal::MockWriter::new(tracing_test::internal::global_buf());
            let dispatch = tracing_test::internal::get_subscriber(
                writer,
                "helios_persistence::sof::prefilter=debug",
            );
            let _ = tracing::dispatcher::set_global_default(dispatch);
        });
        let logged = |tenant: &str, needle: &str| -> bool {
            let buf = tracing_test::internal::global_buf().lock().unwrap();
            String::from_utf8_lossy(&buf)
                .lines()
                .any(|l| l.contains(tenant) && l.contains(needle))
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("prefilter.db");
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let backend = SqliteBackend::with_config(
            db_path.to_str().unwrap(),
            SqliteBackendConfig {
                data_dir: Some(data_dir.clone()),
                ..Default::default()
            },
        )
        .expect("create sqlite backend");
        backend.init_schema().expect("init schema");

        let tenant_name = format!("sqlite-prefilter-{}", uuid::Uuid::new_v4());
        let tenant = TenantContext::new(
            TenantId::new(&tenant_name),
            TenantPermissions::full_access(),
        );
        let runner = backend.sof_runner().expect("sqlite sof runner");

        for (id, codings) in [
            (
                "obs-rare-1",
                json!([{"system": "http://loinc.org", "code": "5905-5"}]),
            ),
            (
                "obs-rare-2",
                json!([{"system": "http://loinc.org", "code": "5905-5"}]),
            ),
            (
                "obs-second-coding",
                json!([
                    {"system": "http://loinc.org", "code": "8867-4"},
                    {"system": "http://loinc.org", "code": "5905-5"}
                ]),
            ),
        ] {
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": id,
                        "status": "final",
                        "code": {"coding": codings}
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed target obs");
        }
        for i in 0..20 {
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": format!("obs-noise-{i:02}"),
                        "status": "final",
                        "code": {"coding": [{"system": "http://loinc.org", "code": "718-7"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed noise obs");
        }

        let w3_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "code.coding.where(code = '5905-5').exists()"}],
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"}
            ]}]
        });
        let w5_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "(code.coding.first().code) = '5905-5'"}],
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"}
            ]}]
        });
        let make_w5_query = |view: Value, sql: &str| NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "obs".to_string(),
                labels: vec!["obs".to_string()],
                source: NativeRelationSource::View(view),
                slice: None,
            }],
            sql: sql.to_string(),
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: Duration::from_secs(30),
            peek: false,
            peek_order: PeekOrder::Preserve,
            export: false,
        };
        let collect_ids = |runner: Arc<dyn SofRunner>, tenant: TenantContext, view: Value| async move {
            let mut stream = runner
                .run_view(&tenant, view, ViewFilters::default())
                .await
                .expect("run_view");
            let mut ids = Vec::new();
            while let Some(row) = stream.next().await {
                ids.push(row.expect("row")["id"].as_str().unwrap().to_string());
            }
            ids.sort();
            ids
        };

        // 1. Complete index: prefilter applies on both view and native SQL paths;
        //    columnar parity holds; exact FHIRPath recheck drops obs-second-coding for W5.
        assert_eq!(
            collect_ids(runner.clone(), tenant.clone(), w3_view.clone()).await,
            vec!["obs-rare-1", "obs-rare-2", "obs-second-coding"]
        );
        assert!(
            logged(
                &tenant_name,
                "sof_prefilter_path=\"search_index_prefilter\""
            ),
            "expected search_index_prefilter diagnostic log"
        );
        assert_columnar_parity(
            runner.as_ref(),
            &tenant,
            &w3_view,
            &ViewFilters::default(),
            "sqlite prefiltered columnar",
        )
        .await;
        let w5_res = runner
            .run_sql_query(
                &tenant,
                make_w5_query(
                    w5_view.clone(),
                    "SELECT id FROM obs WHERE code_code = '5905-5' ORDER BY id",
                ),
            )
            .await
            .expect("w5 query");
        assert_eq!(
            w5_res.rows,
            vec![
                vec![Some(json!("obs-rare-1"))],
                vec![Some(json!("obs-rare-2"))],
            ]
        );
        // Plain view without `where`: native_query extracts the single-table
        // selective code filter directly in SQLite dialect without mutating
        // `view.where`.
        let w5_plain_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"}
            ]}]
        });
        let w5_plain_res = runner
            .run_sql_query(
                &tenant,
                make_w5_query(
                    w5_plain_view,
                    "SELECT id FROM obs WHERE code_code = '5905-5' ORDER BY id",
                ),
            )
            .await
            .expect("w5 plain query");
        assert_eq!(
            w5_plain_res.rows,
            vec![
                vec![Some(json!("obs-rare-1"))],
                vec![Some(json!("obs-rare-2"))],
            ]
        );

        // 2. Write an unindexed Observation with defer_search_indexing = true
        //    WITHOUT any bulk_manifests row. The atomic `search_index_dirty`
        //    ledger must immediately fall back with `reason="index_incomplete"`.
        {
            let mut tx = backend
                .begin_transaction(
                    &tenant,
                    TransactionOptions::new().defer_search_indexing(true),
                )
                .await
                .expect("begin deferred tx");
            tx.create(
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "obs-unindexed",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "5905-5"}]}
                }),
            )
            .await
            .expect("create deferred obs");
            Box::new(tx).commit().await.expect("commit deferred tx");
        }
        assert_eq!(
            collect_ids(runner.clone(), tenant.clone(), w3_view.clone()).await,
            vec![
                "obs-rare-1",
                "obs-rare-2",
                "obs-second-coding",
                "obs-unindexed"
            ]
        );
        assert!(
            logged(&tenant_name, "reason=\"index_incomplete\""),
            "deferred tx without bulk_manifests must log index_incomplete fallback"
        );
        let w5_deferred = runner
            .run_sql_query(
                &tenant,
                make_w5_query(
                    w5_view.clone(),
                    "SELECT id FROM obs WHERE code_code = '5905-5' ORDER BY id",
                ),
            )
            .await
            .expect("w5 under deferred index_incomplete");
        assert_eq!(
            w5_deferred.rows,
            vec![
                vec![Some(json!("obs-rare-1"))],
                vec![Some(json!("obs-rare-2"))],
                vec![Some(json!("obs-unindexed"))],
            ]
        );

        // 2b. Clean `$reindex` restores `search_index_prefilter` with candidate_ids=4.
        {
            use helios_persistence::search::{ReindexOperation, ReindexRequest, ReindexStatus};
            let reindex = ReindexOperation::new(
                Arc::new(backend.clone()),
                backend.tenant_registries().clone(),
            );
            let job_id = reindex
                .start(
                    tenant.clone(),
                    ReindexRequest::for_types(vec!["Observation"]),
                    None,
                )
                .await
                .expect("start sqlite reindex");
            for _ in 0..200 {
                let progress = reindex.get_progress(&job_id).await.expect("progress");
                if progress.status == ReindexStatus::Completed {
                    assert!(!progress.has_errors(), "reindex had errors: {progress:?}");
                    break;
                }
                assert_ne!(progress.status, ReindexStatus::Failed, "{progress:?}");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        assert_eq!(
            collect_ids(runner.clone(), tenant.clone(), w3_view.clone()).await,
            vec![
                "obs-rare-1",
                "obs-rare-2",
                "obs-second-coding",
                "obs-unindexed"
            ]
        );
        assert!(
            logged(&tenant_name, "candidate_ids=4"),
            "clean sqlite reindex must restore prefilter with candidate_ids=4"
        );

        // 3. Mark a completed bulk_manifest index_pending = 1 -> index_pending fallback.
        let submission = SubmissionId::generate("sqlite-prefilter-pending");
        backend
            .create_submission(&tenant, &submission, None)
            .await
            .expect("create submission");
        let manifest_id = backend
            .add_manifest(&tenant, &submission, Some("http://provider/m.json"), None)
            .await
            .expect("add manifest")
            .manifest_id;
        let worker = WorkerId::new("sqlite-prefilter-worker");
        let lease = backend
            .claim_next_manifest(&worker, Duration::from_secs(60))
            .await
            .expect("claim manifest")
            .expect("manifest claimable");
        assert_eq!(lease.manifest_id, manifest_id);
        backend
            .finish_manifest(&lease)
            .await
            .expect("finish manifest");
        backend
            .mark_manifest_index_pending(&lease, &["Observation".to_string()])
            .await
            .expect("mark index_pending");

        assert_eq!(
            collect_ids(runner.clone(), tenant.clone(), w3_view.clone()).await,
            vec![
                "obs-rare-1",
                "obs-rare-2",
                "obs-second-coding",
                "obs-unindexed"
            ]
        );
        assert!(
            logged(&tenant_name, "reason=\"index_pending\""),
            "expected index_pending fallback log"
        );

        // 4. Clear index_pending and drop idx_search_token (active SQLite bulk rebuild).
        backend
            .clear_manifest_index_pending(&tenant, &manifest_id)
            .await
            .expect("clear index_pending");
        {
            let conn = rusqlite::Connection::open(&db_path).expect("sqlite conn");
            conn.execute("DROP INDEX idx_search_token", [])
                .expect("drop idx_search_token");
        }
        assert_eq!(
            collect_ids(runner.clone(), tenant.clone(), w3_view.clone()).await,
            vec![
                "obs-rare-1",
                "obs-rare-2",
                "obs-second-coding",
                "obs-unindexed"
            ]
        );
        assert!(
            logged(&tenant_name, "reason=\"reindex_active\""),
            "expected reindex_active fallback log"
        );

        // 5. search_offloaded = true falls back to full scan and logs search_offloaded.
        let offloaded = SqliteBackend::with_config(
            db_path.to_str().unwrap(),
            SqliteBackendConfig {
                data_dir: Some(data_dir),
                search_offloaded: true,
                ..Default::default()
            },
        )
        .expect("create offloaded sqlite backend");
        let offloaded_runner = offloaded.sof_runner().expect("offloaded runner");
        assert_eq!(
            collect_ids(offloaded_runner, tenant.clone(), w3_view).await,
            vec![
                "obs-rare-1",
                "obs-rare-2",
                "obs-second-coding",
                "obs-unindexed"
            ]
        );
        assert!(
            logged(&tenant_name, "reason=\"search_offloaded\""),
            "expected search_offloaded fallback log"
        );
    }

    #[tokio::test]
    async fn test_sqlite_prefilter_clear_only_sp_churn_and_single_conn_pool_no_deadlock() {
        use futures::StreamExt;
        use helios_persistence::backends::sqlite::SqliteBackendConfig;
        use helios_persistence::search::{ReindexOperation, ReindexRequest, ReindexStatus};
        use serde_json::Value;
        use std::sync::Once;
        use std::time::Duration;

        static LOG_INIT: Once = Once::new();
        LOG_INIT.call_once(|| {
            let writer =
                tracing_test::internal::MockWriter::new(tracing_test::internal::global_buf());
            let dispatch = tracing_test::internal::get_subscriber(
                writer,
                "helios_persistence::sof::prefilter=debug",
            );
            let _ = tracing::dispatcher::set_global_default(dispatch);
        });
        let logged = |tenant: &str, needle: &str| -> bool {
            let buf = tracing_test::internal::global_buf().lock().unwrap();
            String::from_utf8_lossy(&buf)
                .lines()
                .any(|l| l.contains(tenant) && l.contains(needle))
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("prefilter-hardening.db");
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        // Single-connection pool: proves in-snapshot overlay verification never
        // checks out a second pooled connection (would previously deadlock 30s).
        let backend = SqliteBackend::with_config(
            db_path.to_str().unwrap(),
            SqliteBackendConfig {
                data_dir: Some(data_dir),
                max_connections: 1,
                ..Default::default()
            },
        )
        .expect("create single-conn sqlite backend");
        backend.init_schema().expect("init schema");

        let tenant_name = format!("sqlite-hardening-{}", uuid::Uuid::new_v4());
        let tenant = TenantContext::new(
            TenantId::new(&tenant_name),
            TenantPermissions::full_access(),
        );
        let runner = backend.sof_runner().expect("sqlite sof runner");

        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "obs-1",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "5905-5"}]}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed obs-1");

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "code.coding.where(code = '5905-5').exists()"}],
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let run_ids = |runner: Arc<dyn SofRunner>, tenant: TenantContext, view: Value| async move {
            let mut stream = runner
                .run_view(&tenant, view, ViewFilters::default())
                .await
                .expect("run_view");
            let mut ids = Vec::new();
            while let Some(row) = stream.next().await {
                ids.push(row.expect("row")["id"].as_str().unwrap().to_string());
            }
            ids.sort();
            ids
        };
        let run_reindex = |backend: &SqliteBackend, tenant: &TenantContext, req: ReindexRequest| {
            let backend = backend.clone();
            let tenant = tenant.clone();
            async move {
                let reindex = ReindexOperation::new(
                    Arc::new(backend.clone()),
                    backend.tenant_registries().clone(),
                );
                let job_id = reindex
                    .start(tenant, req, None)
                    .await
                    .expect("start sqlite reindex");
                for _ in 0..200 {
                    let progress = reindex.get_progress(&job_id).await.expect("progress");
                    if progress.status == ReindexStatus::Completed {
                        assert!(!progress.has_errors(), "reindex had errors: {progress:?}");
                        return;
                    }
                    assert_ne!(progress.status, ReindexStatus::Failed, "{progress:?}");
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                panic!("sqlite reindex did not complete in time");
            }
        };

        // A. `clearOnly = true` marks dirty and keeps returning obs-1.
        run_reindex(
            &backend,
            &tenant,
            ReindexRequest::for_types(vec!["Observation"]).clear_only(),
        )
        .await;
        assert_eq!(
            run_ids(runner.clone(), tenant.clone(), view.clone()).await,
            vec!["obs-1"],
            "clearOnly must fall back to full scan"
        );
        assert!(logged(&tenant_name, "reason=\"index_incomplete\""));
        run_reindex(
            &backend,
            &tenant,
            ReindexRequest::for_types(vec!["Observation"]),
        )
        .await;
        assert!(
            logged(&tenant_name, "candidate_ids=1") || {
                assert_eq!(
                    run_ids(runner.clone(), tenant.clone(), view.clone()).await,
                    vec!["obs-1"]
                );
                logged(&tenant_name, "candidate_ids=1")
            }
        );

        // B. Single-connection pool + cold tenant cache + active shadowing
        //    SearchParameter: even if `search_index_dirty` is cleared (e.g.
        //    after a reindex under the shadowing SP), reading the overlay on
        //    the already-held connection MUST NOT deadlock and MUST fall back
        //    with `reason="param_not_indexed"`.
        backend
            .create(
                &tenant,
                "SearchParameter",
                json!({
                    "resourceType": "SearchParameter",
                    "id": "shadow-obs-code",
                    "url": "http://example.org/SearchParameter/shadow-obs-code",
                    "name": "shadow-obs-code",
                    "status": "active",
                    "code": "code",
                    "base": ["Observation"],
                    "type": "token",
                    "expression": "Observation.code.coding.where(system='http://only-custom')"
                }),
                FhirVersion::R4,
            )
            .await
            .expect("create shadowing SP");
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "obs-shadowed",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "5905-5"}]}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("create obs while shadowed");
        // Reindex while shadowed clears search_index_dirty, leaving the live
        // shadowing SP as the sole guard against prefiltering.
        run_reindex(
            &backend,
            &tenant,
            ReindexRequest::for_types(vec!["Observation"]),
        )
        .await;
        // Evict tenant cache so overlay resolution MUST read from SQLite on
        // the already-held single pooled connection.
        backend.tenant_registries().invalidate(&tenant_name);
        let ids_under_shadow = tokio::time::timeout(
            Duration::from_secs(5),
            run_ids(runner.clone(), tenant.clone(), view.clone()),
        )
        .await
        .expect("single-connection pool must NOT deadlock while verifying tenant overlay");
        assert_eq!(ids_under_shadow, vec!["obs-1", "obs-shadowed"]);
        assert!(
            logged(&tenant_name, "reason=\"param_not_indexed\""),
            "shadowing SP on cold single-conn pool must fall back with param_not_indexed"
        );

        // C. Delete shadowing SP: live registry now covers Observation.code again,
        //    but historical obs-shadowed is STILL unindexed, so `search_index_dirty`
        //    MUST keep falling back until a full reindex runs.
        backend
            .delete(&tenant, "SearchParameter", "shadow-obs-code")
            .await
            .expect("delete shadowing SP");
        assert_eq!(
            run_ids(runner.clone(), tenant.clone(), view.clone()).await,
            vec!["obs-1", "obs-shadowed"]
        );
        run_reindex(
            &backend,
            &tenant,
            ReindexRequest::for_types(vec!["Observation"]),
        )
        .await;
        assert_eq!(
            run_ids(runner.clone(), tenant.clone(), view).await,
            vec!["obs-1", "obs-shadowed"]
        );
        assert!(
            logged(&tenant_name, "candidate_ids=2"),
            "full reindex after SP delete must restore prefilter with candidate_ids=2"
        );
    }

    /// A database written before the `search_index_dirty` ledger existed has
    /// no record of what left its search index incomplete. Opened by this
    /// build, every tenant it already holds must read as incomplete (a full
    /// scan, every row) until a clean tenant-wide `$reindex`; a new database
    /// and a tenant created afterwards use the prefilter at once.
    #[tokio::test]
    async fn sqlite_prefilter_on_a_database_older_than_the_ledger_scans_until_a_clean_reindex() {
        use futures::StreamExt;
        use helios_persistence::backends::sqlite::SqliteBackendConfig;
        use helios_persistence::search::{
            ReindexCoverage, ReindexError, ReindexOperation, ReindexRequest, ReindexStatus,
            ReindexTarget,
        };
        use serde_json::Value;
        use std::sync::Once;
        use std::time::Duration;

        static LOG_INIT: Once = Once::new();
        LOG_INIT.call_once(|| {
            let writer =
                tracing_test::internal::MockWriter::new(tracing_test::internal::global_buf());
            let dispatch = tracing_test::internal::get_subscriber(
                writer,
                "helios_persistence::sof::prefilter=debug",
            );
            let _ = tracing::dispatcher::set_global_default(dispatch);
        });
        let logged = |tenant: &str, needle: &str| -> bool {
            let buf = tracing_test::internal::global_buf().lock().unwrap();
            String::from_utf8_lossy(&buf)
                .lines()
                .any(|l| l.contains(tenant) && l.contains(needle))
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("older-than-ledger.db");
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let open = || {
            let backend = SqliteBackend::with_config(
                db_path.to_str().unwrap(),
                SqliteBackendConfig {
                    data_dir: Some(data_dir.clone()),
                    ..Default::default()
                },
            )
            .expect("create sqlite backend");
            backend.init_schema().expect("init schema");
            backend
        };
        let ledger = |tenant: &str| -> Vec<String> {
            let conn = rusqlite::Connection::open(&db_path).expect("open database");
            let mut stmt = conn
                .prepare(
                    "SELECT resource_type FROM search_index_dirty WHERE tenant_id = ?1 ORDER BY 1",
                )
                .expect("prepare ledger read");
            stmt.query_map([tenant], |row| row.get::<_, String>(0))
                .expect("read ledger")
                .collect::<Result<_, _>>()
                .expect("ledger rows")
        };
        let observation = |id: &str, code: &str| {
            json!({
                "resourceType": "Observation",
                "id": id,
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": code}]}
            })
        };
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "code.coding.where(system = 'http://loinc.org' and code = '8462-4').exists()"}],
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let run_ids = |runner: Arc<dyn SofRunner>, tenant: TenantContext, view: Value| async move {
            let mut stream = runner
                .run_view(&tenant, view, ViewFilters::default())
                .await
                .expect("run_view");
            let mut ids = Vec::new();
            while let Some(row) = stream.next().await {
                ids.push(row.expect("row")["id"].as_str().unwrap().to_string());
            }
            ids.sort();
            ids
        };
        let matching: Vec<String> = (0..10).map(|i| format!("bp-{i:02}")).collect();

        let old_name = format!("sqlite-older-{}", uuid::Uuid::new_v4());
        let old_tenant =
            TenantContext::new(TenantId::new(&old_name), TenantPermissions::full_access());

        // 1. A new database: no marker, and the prefilter is used at once.
        {
            let backend = open();
            for id in &matching {
                backend
                    .create(
                        &old_tenant,
                        "Observation",
                        observation(id, "8462-4"),
                        FhirVersion::R4,
                    )
                    .await
                    .expect("seed matching observation");
            }
            for i in 0..30 {
                backend
                    .create(
                        &old_tenant,
                        "Observation",
                        observation(&format!("other-{i:02}"), "718-7"),
                        FhirVersion::R4,
                    )
                    .await
                    .expect("seed other observation");
            }
            assert!(ledger(&old_name).is_empty(), "a new database has no marker");
            let runner = backend.sof_runner().expect("sqlite sof runner");
            assert_eq!(
                run_ids(runner, old_tenant.clone(), view.clone()).await,
                matching
            );
            assert!(
                logged(&old_name, "candidate_ids=10"),
                "a new database must use the prefilter"
            );
        }

        // 2. Put the file in the state an earlier build leaves after a
        //    `clearOnly` `$reindex`: the tenant's index rows are gone, and
        //    there is no ledger table to say so.
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open database");
            let cleared = conn
                .execute(
                    "DELETE FROM search_index WHERE tenant_id = ?1",
                    [old_name.as_str()],
                )
                .expect("clear the tenant's index");
            assert!(cleared > 0, "the tenant had index rows to clear");
            conn.execute_batch("DROP TABLE search_index_dirty")
                .expect("drop the ledger");
        }

        // 3. This build opens it: the tenant is marked, the run scans, and
        //    every row comes back.
        let backend = open();
        let runner = backend.sof_runner().expect("sqlite sof runner");
        assert_eq!(ledger(&old_name), vec!["*"]);
        assert_eq!(
            run_ids(runner.clone(), old_tenant.clone(), view.clone()).await,
            matching,
            "an index left incomplete before the ledger existed must not hide rows"
        );
        assert!(logged(&old_name, "reason=\"index_incomplete\""));

        // Opening it again adds nothing: the table is there now.
        drop(runner);
        drop(backend);
        let backend = open();
        let runner = backend.sof_runner().expect("sqlite sof runner");
        assert_eq!(ledger(&old_name), vec!["*"]);

        // A tenant first written after the upgrade is not held back.
        let new_name = format!("sqlite-newer-{}", uuid::Uuid::new_v4());
        let new_tenant =
            TenantContext::new(TenantId::new(&new_name), TenantPermissions::full_access());
        backend
            .create(
                &new_tenant,
                "Observation",
                observation("bp-new", "8462-4"),
                FhirVersion::R4,
            )
            .await
            .expect("seed the new tenant");
        assert!(ledger(&new_name).is_empty());
        assert_eq!(
            run_ids(runner.clone(), new_tenant.clone(), view.clone()).await,
            vec!["bp-new"]
        );
        assert!(logged(&new_name, "candidate_ids=1"));

        let reindex = ReindexOperation::new(
            Arc::new(backend.clone()),
            backend.tenant_registries().clone(),
        );
        let run_reindex = |request: ReindexRequest| {
            let reindex = &reindex;
            let tenant = old_tenant.clone();
            async move {
                let job_id = reindex
                    .start(tenant, request, None)
                    .await
                    .expect("start reindex");
                for _ in 0..400 {
                    let progress = reindex.get_progress(&job_id).await.expect("progress");
                    if progress.status == ReindexStatus::Completed {
                        assert!(!progress.has_errors(), "reindex had errors: {progress:?}");
                        return;
                    }
                    assert_ne!(progress.status, ReindexStatus::Failed, "{progress:?}");
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                panic!("reindex did not complete in time");
            }
        };

        // A clean reindex of less than the whole tenant leaves the marker:
        // one type, a window of time, or both.
        let window = Some(chrono::Utc::now() - chrono::Duration::days(1));
        for request in [
            ReindexRequest::for_types(["Observation"]),
            ReindexRequest::all().with_updated_since(window),
            ReindexRequest::for_types(["Observation"]).with_updated_since(window),
        ] {
            run_reindex(request.clone()).await;
            assert_eq!(ledger(&old_name), vec!["*"], "{request:?}");
        }
        // `*` is the marker's own value, not a type a reindex can name. The
        // request is refused, and a ledger read for a list of types never
        // returns the marker, whatever the list holds.
        let refused = reindex
            .start(old_tenant.clone(), ReindexRequest::for_types(["*"]), None)
            .await;
        assert!(
            matches!(refused, Err(ReindexError::InvalidRequest { .. })),
            "{refused:?}"
        );
        let star = ["*".to_string()];
        for since in [None, window] {
            assert!(
                backend
                    .capture_dirty_index_snapshot(&old_tenant, ReindexCoverage::Types(&star), since)
                    .await
                    .is_empty(),
                "a list of types must not reach the tenant-wide marker (since {since:?})"
            );
        }
        assert_eq!(
            backend
                .capture_dirty_index_snapshot(&old_tenant, ReindexCoverage::Tenant, None)
                .await
                .len(),
            1,
            "tenant coverage reaches it"
        );
        assert_eq!(ledger(&old_name), vec!["*"]);
        assert_eq!(
            run_ids(runner.clone(), old_tenant.clone(), view.clone()).await,
            matching,
            "the tenant still reads as incomplete"
        );

        // 4. A clean tenant-wide `$reindex` clears the marker and the
        //    prefilter is used again. One more matching resource makes the
        //    candidate count differ from step 1.
        backend
            .create(
                &old_tenant,
                "Observation",
                observation("bp-10", "8462-4"),
                FhirVersion::R4,
            )
            .await
            .expect("write while marked");
        run_reindex(ReindexRequest::all()).await;
        assert!(
            ledger(&old_name).is_empty(),
            "a clean tenant-wide reindex clears the marker"
        );
        let mut expected = matching.clone();
        expected.push("bp-10".to_string());
        assert_eq!(run_ids(runner, old_tenant.clone(), view).await, expected);
        assert!(
            logged(&old_name, "candidate_ids=11"),
            "the prefilter must be used again after a clean reindex"
        );
    }
}
