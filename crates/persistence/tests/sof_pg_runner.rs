//! Phase 3b integration tests: PostgreSQL in-DB runner.
//!
//! Verifies:
//! 1. `PostgresBackend::sof_runner()` returns the in-DB runner (not `None`).
//! 2. The in-DB runner produces correct rows for spec ViewDefinition fixtures.
//! 3. `SofError::Uncompilable` is returned for unsupported ViewDefinitions.
//!
//! Run with:
//!   cargo test -p helios-persistence --features postgres -- sof_pg
//!
//! Requires Docker for testcontainers.

#![cfg(feature = "postgres")]

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

#[path = "common/sof_columnar.rs"]
mod sof_columnar;

#[cfg(all(feature = "R4", feature = "R5"))]
#[path = "common/sof_fhir_version_filter.rs"]
mod sof_fhir_version_filter;

#[cfg(feature = "R4")]
#[path = "common/sof_prefix_matrix.rs"]
mod sof_prefix_matrix;

#[cfg(feature = "R4")]
#[path = "common/sof_pr410_views.rs"]
mod sof_pr410_views;

#[cfg(feature = "R4")]
#[path = "common/sof_scalar_foreach.rs"]
mod sof_scalar_foreach;

#[cfg(feature = "R4")]
#[path = "common/sof_native_sql.rs"]
mod sof_native_sql;

#[cfg(feature = "R4")]
#[path = "common/sof_peek.rs"]
mod sof_peek;

#[cfg(feature = "R4")]
#[path = "common/sof_id_invariant.rs"]
mod sof_id_invariant;

mod sof_pg_runner_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use futures::StreamExt;
    use helios_fhir::FhirVersion;
    use helios_persistence::backends::postgres::{PostgresBackend, PostgresConfig};
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::core::sof_runner::{SofRunner, ViewFilters};
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::postgres::Postgres;
    use tokio::sync::OnceCell;

    // =========================================================================
    // Shared container setup (identical to postgres_tests.rs pattern)
    // =========================================================================

    struct SharedPg {
        host: String,
        port: u16,
        /// Kept alive for the duration of the test binary; the
        /// `container_cleanup` exit hook removes it at process exit.
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    static SHARED_PG: OnceCell<SharedPg> = OnceCell::const_new();

    async fn shared_pg() -> &'static SharedPg {
        SHARED_PG
            .get_or_init(|| async {
                let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
                // Pin the major version. testcontainers-modules defaults to
                // postgres:11, which is EOL and predates `plan_cache_mode` — a GUC
                // the backend sends as a startup option, so PG 11 rejects every
                // connection FATAL. The rest of the repo runs 16.
                // `SHARED_PG` is a static and never dropped; the cleanup label
                // lets the exit hook remove the container.
                let container = super::container_cleanup::with_cleanup_label(
                    Postgres::default()
                        .with_tag("16-alpine")
                        .with_label("github.run_id", &run_id),
                )
                .start()
                .await
                .expect("Failed to start PostgreSQL container");

                let port = container
                    .get_host_port_ipv4(5432)
                    .await
                    .expect("Failed to get host port");

                let host = container
                    .get_host()
                    .await
                    .expect("Failed to get host")
                    .to_string();

                let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .and_then(|p| p.parent())
                    .map(|p| p.join("data"))
                    .unwrap_or_else(|| PathBuf::from("data"));

                let config = PostgresConfig {
                    host: host.clone(),
                    port,
                    dbname: "postgres".to_string(),
                    user: "postgres".to_string(),
                    password: Some("postgres".to_string()),
                    max_connections: 5,
                    data_dir: Some(data_dir),
                    ..Default::default()
                };

                let backend = PostgresBackend::new(config)
                    .await
                    .expect("Failed to create PostgresBackend");

                backend
                    .init_schema()
                    .await
                    .expect("Failed to initialize schema");

                SharedPg {
                    host,
                    port,
                    _container: container,
                }
            })
            .await
    }

    async fn create_backend_with_fusion(fusion: bool) -> Arc<PostgresBackend> {
        let pg = shared_pg().await;

        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap_or_else(|| PathBuf::from("data"));

        let config = PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".to_string(),
            user: "postgres".to_string(),
            password: Some("postgres".to_string()),
            max_connections: 5,
            data_dir: Some(data_dir),
            sof_scalar_foreach_fusion: fusion,
            ..Default::default()
        };

        Arc::new(
            PostgresBackend::new(config)
                .await
                .expect("Failed to create PostgresBackend"),
        )
    }

    async fn create_backend() -> Arc<PostgresBackend> {
        create_backend_with_fusion(false).await
    }

    /// #2902 profile: what a selective SQL Query over a large view costs when
    /// the view must first be read out in full (the least the embedded engine
    /// does per request, before it inserts and queries the rows) against the
    /// same query run inside PostgreSQL.
    ///
    /// `cargo test -p helios-persistence --features postgres,sqlite --test sof_pg_runner \
    ///  native_sql_profile -- --ignored --nocapture`, rows via
    /// `HFS_TEST_NATIVE_SQL_PROFILE_ROWS` (default 50000).
    #[cfg(feature = "R4")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "profile; needs Docker and takes minutes"]
    async fn native_sql_profile() {
        use helios_persistence::core::sof_runner::{
            NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder,
        };
        use std::time::{Duration, Instant};

        let rows: usize = std::env::var("HFS_TEST_NATIVE_SQL_PROFILE_ROWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(50_000);
        let backend = create_backend().await;
        let tenant = TenantContext::new(
            TenantId::new(format!("native-profile-{}", uuid::Uuid::new_v4())),
            TenantPermissions::full_access(),
        );
        let seeded = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for worker in 0..8usize {
            let backend = Arc::clone(&backend);
            let tenant = tenant.clone();
            tasks.spawn(async move {
                for i in (worker..rows).step_by(8) {
                    // One observation in 200 is a body height.
                    let code = if i % 200 == 0 { "8302-2" } else { "8867-4" };
                    backend
                        .create(
                            &tenant,
                            "Observation",
                            json!({"resourceType": "Observation", "id": format!("o{i}"),
                                "status": "final",
                                "subject": {"reference": format!("Patient/p{}", i % 1000)},
                                "code": {"coding": [{"system": "http://loinc.org", "code": code}]},
                                "valueQuantity": {"value": 100 + (i % 90), "unit": "cm"}}),
                            FhirVersion::R4,
                        )
                        .await
                        .expect("seed observation");
                }
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.expect("seed worker");
        }
        println!("seeded {rows} observations in {:?}", seeded.elapsed());

        let view = json!({
            "resourceType": "ViewDefinition", "name": "observation_flat",
            "resource": "Observation", "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "patient_id", "path": "subject.getReferenceKey(Patient)", "type": "string"},
                {"name": "code", "path": "code.coding.first().code", "type": "code"},
                {"name": "value", "path": "value.ofType(Quantity).value", "type": "decimal"}
            ]}]
        });
        let runner = backend.sof_runner().expect("runner");
        let sql = "SELECT patient_id, max(value) AS height FROM obs \
                   WHERE code = '8302-2' AND value > 150 GROUP BY patient_id";
        for round in 0..3 {
            let start = Instant::now();
            let mut stream = runner
                .run_view(&tenant, view.clone(), ViewFilters::default())
                .await
                .expect("run view");
            let mut read = 0usize;
            while let Some(row) = stream.next().await {
                row.expect("row");
                read += 1;
            }
            let materialize = start.elapsed();

            let start = Instant::now();
            let result = runner
                .run_sql_query(
                    &tenant,
                    NativeSqlQuery {
                        relations: vec![NativeRelation {
                            name: "__sof_node_0".to_string(),
                            display: "observation_flat".to_string(),
                            labels: vec!["obs".to_string()],
                            source: NativeRelationSource::View(view.clone()),
                            slice: None,
                        }],
                        sql: sql.to_string(),
                        bindings: Vec::new(),
                        filters: ViewFilters::default(),
                        max_rows: 100_000,
                        timeout: Duration::from_secs(300),
                        peek: false,
                        peek_order: PeekOrder::Preserve,
                        export: false,
                    },
                )
                .await
                .expect("native query");
            println!(
                "round {round}: read the whole view ({read} rows): {materialize:?}; \
                 query in PostgreSQL ({} rows): {:?}",
                result.rows.len(),
                start.elapsed()
            );
        }
    }

    /// #2902: a SQL Query Library runs inside the primary PostgreSQL database.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn sql_queries_run_in_the_primary_database() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("runner");
        assert_eq!(
            runner.native_sql_dialect(),
            Some(helios_sof::sqlquery::NativeDialect::Postgres)
        );
        let prefix = format!("native-{}", uuid::Uuid::new_v4());
        super::sof_native_sql::run_suite(backend.as_ref(), runner, &prefix).await;
    }

    /// Peek-by-slice contract suite on the PostgreSQL in-DB runner.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn postgres_peek_slice_contract() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("runner");
        let prefix = format!("pg-peek-{}", uuid::Uuid::new_v4());
        super::sof_peek::run_suite(
            backend.as_ref(),
            runner.clone(),
            &prefix,
            super::sof_peek::PeekSuiteOptions::default(),
        )
        .await;
        super::sof_peek::run_cohort_suite(backend.as_ref(), runner, &prefix, true).await;
    }

    /// CI stand-in for G1 on PostgreSQL: 2,048 flat resources, `_limit=100`
    /// hits the row cap on page 1 (<= 256 resources).
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn postgres_peek_g1_flatness_standin() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("runner");
        let prefix = format!("pg-peek-g1-{}", uuid::Uuid::new_v4());
        super::sof_peek::run_g1_flatness_standin(backend.as_ref(), runner, &prefix, 2_048).await;
    }

    #[cfg(all(feature = "R4", feature = "R5"))]
    #[tokio::test]
    async fn postgres_peek_slice_fhir_version_contract() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("runner");
        let prefix = format!("pg-peek-ver-{}", uuid::Uuid::new_v4());
        super::sof_peek::run_fhir_version_slice_suite(backend.as_ref(), runner, &prefix).await;
    }

    #[cfg(all(feature = "R4", feature = "R5"))]
    #[tokio::test]
    async fn configured_fhir_version_controls_cardinality_and_compartment() {
        use helios_persistence::core::sof_runner::SofError;

        let pg = shared_pg().await;
        for version in [FhirVersion::R4, FhirVersion::R5] {
            let backend = PostgresBackend::new(PostgresConfig {
                host: pg.host.clone(),
                port: pg.port,
                dbname: "postgres".into(),
                user: "postgres".into(),
                password: Some("postgres".into()),
                max_connections: 5,
                fhir_version: version,
                data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
                ..Default::default()
            })
            .await
            .expect("create configured backend");
            let tenant = TenantContext::new(
                TenantId::new(format!("sof-version-{}", uuid::Uuid::new_v4())),
                TenantPermissions::full_access(),
            );
            let runner = backend.sof_runner().expect("runner");
            // Composition.subject is a singleton Reference in R4 and a
            // collection of References in R5. The same path is valid in both.
            let cardinality = runner.run_view(&tenant,
                json!({"resourceType":"ViewDefinition", "resource":"Composition",
                    "select":[{"column":[{"name":"subject", "path":"subject.reference", "collection":false}]}]}),
                ViewFilters::default()).await;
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
                backend.create(&tenant, "Task", json!({"resourceType":"Task", "id":format!("task-{patient}"),
                    "status":"requested", "intent":"order", "for":{"reference":format!("Patient/{patient}")}}), version)
                    .await.expect("seed task");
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

    /// #2254: a run naming a FHIR version reads only resources stored under
    /// it, including through the paged export reader.
    #[cfg(all(feature = "R4", feature = "R5"))]
    #[tokio::test]
    async fn fhir_version_filter_reaches_every_scan() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("runner");
        super::sof_fhir_version_filter::runner_honors_fhir_version(
            backend.as_ref(),
            runner.as_ref(),
            &test_tenant(),
        )
        .await;
    }

    /// Keep plan-sensitive fixtures on fixed tables isolated from concurrent
    /// tests, with normal schema and planner settings.
    async fn create_dedicated_backend() -> (
        Arc<PostgresBackend>,
        testcontainers::ContainerAsync<Postgres>,
    ) {
        let container = super::container_cleanup::with_cleanup_label(
            Postgres::default().with_tag("16-alpine").with_label(
                "github.run_id",
                std::env::var("GITHUB_RUN_ID").unwrap_or_default(),
            ),
        )
        .start()
        .await
        .expect("start isolated fixture PostgreSQL");
        let config = PostgresConfig {
            host: container.get_host().await.unwrap().to_string(),
            port: container.get_host_port_ipv4(5432).await.unwrap(),
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        };
        let backend = Arc::new(
            PostgresBackend::new(config)
                .await
                .expect("create isolated backend"),
        );
        backend
            .init_schema()
            .await
            .expect("initialize isolated fixture schema");
        (backend, container)
    }

    fn test_tenant() -> TenantContext {
        let unique_id = format!("sof_pg_{}", uuid::Uuid::new_v4().simple());
        TenantContext::new(TenantId::new(&unique_id), TenantPermissions::full_access())
    }

    async fn seed_patients(
        backend: &PostgresBackend,
        tenant: &TenantContext,
        patients: &[(&str, &str, &str)],
    ) {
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
                .create(tenant, "Patient", resource, FhirVersion::R4)
                .await
                .expect("failed to seed patient");
        }
    }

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
        rows.sort_by_key(|r| serde_json::to_string(r).unwrap_or_default());
        rows
    }

    // =========================================================================
    // 1. Backend advertises the in-DB runner
    // =========================================================================

    #[tokio::test]
    async fn test_pg_backend_returns_sof_runner() {
        let backend = create_backend().await;
        let runner = backend.sof_runner();
        assert!(
            runner.is_some(),
            "PostgresBackend.sof_runner() must return Some"
        );
        assert_eq!(
            runner.unwrap().runner_name(),
            "postgres-indb",
            "runner name must be 'postgres-indb'"
        );
    }

    // =========================================================================
    // 2. Flat column queries
    // =========================================================================

    #[tokio::test]
    async fn test_pg_flat_columns() {
        let backend = create_backend().await;
        let tenant = test_tenant();

        seed_patients(
            &backend,
            &tenant,
            &[
                ("pg1", "male", "1990-01-01"),
                ("pg2", "female", "1985-06-15"),
            ],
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

        let runner = backend.sof_runner().expect("must have runner");
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;

        assert_eq!(rows.len(), 2, "expected 2 rows");
        for row in &rows {
            assert!(row.contains_key("id"), "row missing 'id': {row:?}");
            assert!(row.contains_key("gender"), "row missing 'gender': {row:?}");
            assert!(row.contains_key("dob"), "row missing 'dob': {row:?}");
        }
        let ids: Vec<&str> = rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&"pg1"), "missing pg1: {ids:?}");
        assert!(ids.contains(&"pg2"), "missing pg2: {ids:?}");
    }

    // =========================================================================
    // 3. forEach (LATERAL JOIN) queries
    // =========================================================================

    #[tokio::test]
    async fn test_pg_foreach_columns() {
        let backend = create_backend().await;
        let tenant = test_tenant();

        seed_patients(&backend, &tenant, &[("pg3", "male", "1990-01-01")]).await;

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

        let runner = backend.sof_runner().expect("must have runner");
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;

        assert_eq!(rows.len(), 1, "expected 1 row (one name entry)");
        assert_eq!(rows[0]["family"], "Family-pg3");
        assert_eq!(rows[0]["use_code"], "official");
    }

    #[tokio::test]
    async fn test_pg_mixed_root_and_foreach() {
        let backend = create_backend().await;
        let tenant = test_tenant();

        seed_patients(
            &backend,
            &tenant,
            &[
                ("pg4", "male", "1990-01-01"),
                ("pg5", "female", "1985-06-15"),
            ],
        )
        .await;

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [
                {"column": [{"path": "id", "name": "id"}]},
                {"forEach": "name", "column": [{"path": "family", "name": "family"}]}
            ]
        });

        let runner = backend.sof_runner().expect("must have runner");
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;

        assert_eq!(rows.len(), 2, "expected 2 rows (2 patients × 1 name each)");
        let ids: Vec<&str> = rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&"pg4"));
        assert!(ids.contains(&"pg5"));
    }

    // =========================================================================
    // 4. Limit and empty table
    // =========================================================================

    #[tokio::test]
    async fn test_pg_limit_respected() {
        let backend = create_backend().await;
        let tenant = test_tenant();

        seed_patients(
            &backend,
            &tenant,
            &[
                ("pg6", "male", "1990-01-01"),
                ("pg7", "female", "1985-06-15"),
                ("pg8", "male", "2000-03-20"),
            ],
        )
        .await;

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });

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

    /// Runner-path compartment fidelity (audit item #3 closeout for the
    /// Postgres in-DB runner): an Appointment whose patient link is
    /// `Appointment.participant.actor` (nested, not top-level
    /// subject/patient) is correctly included via the search-index
    /// EXISTS clause. The old hardcoded `subject.reference` /
    /// `patient.reference` JSONB filter could not see this case.
    #[tokio::test]
    async fn test_pg_appointment_compartment_runner() {
        let backend = create_backend().await;
        let tenant = test_tenant();

        let appt_in = json!({
            "resourceType": "Appointment",
            "id": "appt-alice",
            "status": "booked",
            "participant": [
                {"actor": {"reference": "Patient/alice"}, "status": "accepted"}
            ]
        });
        let appt_out = json!({
            "resourceType": "Appointment",
            "id": "appt-bob",
            "status": "booked",
            "participant": [
                {"actor": {"reference": "Patient/bob"}, "status": "accepted"}
            ]
        });
        for res in [appt_in, appt_out] {
            backend
                .create(&tenant, "Appointment", res, FhirVersion::R4)
                .await
                .expect("failed to seed appointment");
        }

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Appointment",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "appt_id"}]}]
        });

        let runner = backend.sof_runner().expect("must have runner");
        let mut stream = runner
            .run_view(
                &tenant,
                view,
                ViewFilters {
                    patient: vec!["Patient/alice".to_string()],
                    ..Default::default()
                },
            )
            .await
            .expect("run_view must succeed");

        let mut ids = Vec::new();
        while let Some(result) = stream.next().await {
            let row = result.expect("row must not be an error");
            if let Some(id) = row.get("appt_id").and_then(|v| v.as_str()) {
                ids.push(id.to_string());
            }
        }
        assert_eq!(
            ids,
            vec!["appt-alice".to_string()],
            "patient compartment must include alice's Appointment via participant.actor"
        );
    }

    #[tokio::test]
    async fn test_pg_empty_table_returns_no_rows() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        // No seeding

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });

        let runner = backend.sof_runner().expect("must have runner");
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert!(rows.is_empty(), "expected 0 rows from empty tenant");
    }

    // =========================================================================
    // 5. FHIRPath expressions previously rejected by the in-DB runner that
    //    the new IR-based pipeline now compiles to SQL.
    // =========================================================================

    #[tokio::test]
    async fn test_pg_compiles_bare_boolean_where() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p-active", "active": true}),
                FhirVersion::R4,
            )
            .await
            .expect("seed active");
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p-inactive", "active": false}),
                FhirVersion::R4,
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

    /// Seeds patients whose `family` holds a quote, a backslash, or both, then
    /// checks that a `where` string literal and a string constant each match
    /// exactly one of them: the literal is inlined through the dialect's string
    /// literal (an `E'...'` escape string when it holds a backslash), the
    /// constant is bound.
    async fn assert_quotes_and_backslashes_match_exactly(backend: &PostgresBackend) {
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
                    FhirVersion::R4,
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
    async fn test_pg_string_literals_and_constants_with_quotes_and_backslashes() {
        let backend = create_backend().await;
        assert_quotes_and_backslashes_match_exactly(&backend).await;
    }

    /// The same checks against a server running with
    /// `standard_conforming_strings = off`, where a backslash inside an
    /// ordinary `'...'` literal is an escape character. Doubling quotes alone
    /// would misread (or break) a literal such as `a\'b` there; the `E'...'`
    /// form means the same thing under either setting.
    #[tokio::test]
    async fn test_pg_string_literals_with_standard_conforming_strings_off() {
        let container = super::container_cleanup::with_cleanup_label(
            Postgres::default()
                .with_tag("16-alpine")
                .with_label(
                    "github.run_id",
                    std::env::var("GITHUB_RUN_ID").unwrap_or_default(),
                )
                .with_cmd(["postgres", "-c", "standard_conforming_strings=off"]),
        )
        .start()
        .await
        .expect("start PostgreSQL with standard_conforming_strings = off");
        let host = container.get_host().await.unwrap().to_string();
        let port = container.get_host_port_ipv4(5432).await.unwrap();

        // The premise of the test: the server reads backslashes as escapes.
        let mut config = tokio_postgres::Config::new();
        config
            .host(&host)
            .port(port)
            .user("postgres")
            .password("postgres")
            .dbname("postgres");
        let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
        let connection_task = tokio::spawn(async move {
            let _ = connection.await;
        });
        let setting: String = client
            .query_one("SHOW standard_conforming_strings", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(setting, "off");
        drop(client);
        let _ = connection_task.await;

        let backend = PostgresBackend::new(PostgresConfig {
            host,
            port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        })
        .await
        .expect("create backend");
        backend.init_schema().await.expect("initialize schema");
        assert_quotes_and_backslashes_match_exactly(&backend).await;
    }

    /// A boolean path as an `iif` criterion (or under `not()`) projects as
    /// text on PostgreSQL; before the `::boolean` cast PG refused to prepare
    /// the statement ("argument of CASE/WHEN must be type boolean").
    #[tokio::test]
    async fn test_pg_iif_and_not_over_boolean_paths() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        let url = "http://example.org/ext/send-out";

        for (id, ext) in [
            ("p-yes", Some(true)),
            ("p-no", Some(false)),
            ("p-none", None),
        ] {
            let mut patient = json!({"resourceType": "Patient", "id": id});
            if let Some(b) = ext {
                patient["active"] = json!(b);
                patient["extension"] = json!([{"url": url, "valueBoolean": b}]);
            }
            backend
                .create(&tenant, "Patient", patient, FhirVersion::R4)
                .await
                .expect("seed patient");
        }

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"path": "id", "name": "id"},
                {"path": format!("iif(extension.where(url = '{url}').valueBoolean, 'Yes', 'No')"), "name": "where_ext"},
                {"path": format!("iif(extension('{url}').valueBoolean, 'Yes', 'No')"), "name": "ext_fn"},
                {"path": "iif(active, 'Yes', 'No')", "name": "active_iif"},
                {"path": "active.not()", "name": "inactive", "type": "boolean"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        let got: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r["id"].clone(),
                    r["where_ext"].clone(),
                    r["ext_fn"].clone(),
                    r["active_iif"].clone(),
                    r["inactive"].clone(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    json!("p-no"),
                    json!("No"),
                    json!("No"),
                    json!("No"),
                    json!(true)
                ),
                (
                    json!("p-none"),
                    json!("No"),
                    json!("No"),
                    json!("No"),
                    Value::Null
                ),
                (
                    json!("p-yes"),
                    json!("Yes"),
                    json!("Yes"),
                    json!("Yes"),
                    json!(false)
                ),
            ]
        );
    }

    #[tokio::test]
    async fn test_pg_compiles_exists_function_in_path() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "X"}]}),
                FhirVersion::R4,
            )
            .await
            .expect("seed p1");
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p2"}),
                FhirVersion::R4,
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
    /// `getReferenceKey()` takes the text after the last `/` (PostgreSQL
    /// `split_part(x, '/', -1)`); `getReferenceKey(Patient)` additionally
    /// yields NULL unless the reference has a `Patient/` type segment.
    #[tokio::test]
    async fn test_pg_get_reference_key_tail_extraction() {
        let backend = create_backend().await;
        let runner = backend.sof_runner().expect("must have runner");
        let tenant = test_tenant();
        // (id, subject.reference or None, any_key, patient_key)
        type Case = (
            &'static str,
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
        );
        let cases: [Case; 9] = [
            ("o1", Some("Patient/p1"), Some("p1"), Some("p1")),
            ("o2", Some("Group/g1"), Some("g1"), None),
            (
                "o3",
                Some("http://x/fhir/Patient/p3"),
                Some("p3"),
                Some("p3"),
            ),
            ("o4", Some("Patient/p4/_history/2"), Some("2"), Some("2")),
            ("o5", Some("Patient/p5/"), Some(""), Some("")),
            ("o6", Some("#c1"), Some("#c1"), None),
            ("o7", Some("urn:uuid:abc"), Some("urn:uuid:abc"), None),
            ("o8", Some(""), Some(""), None),
            ("o9", None, None, None),
        ];
        for (id, reference, _, _) in cases {
            let mut resource = json!({"resourceType": "Observation", "id": id});
            if let Some(reference) = reference {
                resource["subject"] = json!({"reference": reference});
            }
            backend
                .create(&tenant, "Observation", resource, FhirVersion::R4)
                .await
                .expect("seed observation");
        }
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"path": "id", "name": "id", "type": "string"},
                {"path": "subject.getReferenceKey()", "name": "any_key", "type": "string"},
                {"path": "subject.getReferenceKey(Patient)", "name": "patient_key", "type": "string"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), cases.len(), "rows: {rows:?}");
        for (id, reference, any_key, patient_key) in cases {
            let row = rows
                .iter()
                .find(|r| r.get("id").and_then(|v| v.as_str()) == Some(id))
                .unwrap_or_else(|| panic!("missing row {id}: {rows:?}"));
            let expect = |v: Option<&str>| v.map_or(Value::Null, |s| json!(s));
            assert_eq!(
                row.get("any_key"),
                Some(&expect(any_key)),
                "{id} any_key for {reference:?}"
            );
            assert_eq!(
                row.get("patient_key"),
                Some(&expect(patient_key)),
                "{id} patient_key for {reference:?}"
            );
        }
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

    #[tokio::test]
    async fn test_pg_preview_limit_is_in_executed_sql_and_none_is_unlimited() {
        // Query aliases do not distinguish pg_stat_statements query IDs. Use a
        // dedicated container so another test cannot supply representative SQL.
        let container = super::container_cleanup::with_cleanup_label(
            Postgres::default()
                .with_tag("16-alpine")
                .with_label(
                    "github.run_id",
                    std::env::var("GITHUB_RUN_ID").unwrap_or_default(),
                )
                .with_cmd([
                    "postgres",
                    "-c",
                    "fsync=off",
                    "-c",
                    "shared_preload_libraries=pg_stat_statements",
                    "-c",
                    "compute_query_id=on",
                ]),
        )
        .start()
        .await
        .expect("start observable PostgreSQL");
        let host = container.get_host().await.unwrap().to_string();
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let backend = PostgresBackend::new(PostgresConfig {
            host: host.clone(),
            port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            data_dir: Some(data_dir),
            ..Default::default()
        })
        .await
        .expect("create observable backend");
        backend
            .init_schema()
            .await
            .expect("initialize observable schema");
        let mut config = tokio_postgres::Config::new();
        config
            .host(&host)
            .port(port)
            .user("postgres")
            .password("postgres")
            .dbname("postgres");
        let (observer, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
        let connection_task = tokio::spawn(async move {
            connection.await.expect("observer connection");
        });
        observer
            .batch_execute("CREATE EXTENSION pg_stat_statements")
            .await
            .unwrap();
        let tenant = test_tenant();
        for index in 0..80 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType":"Patient", "id":format!("p-{index:03}")
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed patient");
        }
        let runner = backend.sof_runner().unwrap();
        let alias = format!("sof_pg_sql_limit_{}", uuid::Uuid::new_v4().simple());
        let view = preview_flat_view("Patient", &alias);
        let unlimited = collect_rows_in_order(
            runner.as_ref(),
            &tenant,
            view.clone(),
            ViewFilters::default(),
        )
        .await;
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
        assert_eq!(unlimited.len(), 80);
        assert_eq!(limited, unlimited[..50]);
        let pattern = format!("%\"{alias}\"%");
        let mut statements = Vec::new();
        // The row producer has finished before the channel closes. A bounded
        // poll also accommodates statistics publication at query completion.
        for _ in 0..20 {
            statements = observer.query(
                "SELECT query, calls, rows FROM pg_stat_statements                  WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())                  AND toplevel AND query LIKE $1", &[&pattern]
            ).await.unwrap().iter().map(|row| (
                row.get::<_, String>(0), row.get::<_, i64>(1), row.get::<_, i64>(2)
            )).collect::<Vec<_>>();
            if statements
                .iter()
                .any(|(sql, _, rows)| has_normalized_final_limit(sql) && *rows == 50)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            statements
                .iter()
                .any(|(sql, calls, rows)| has_normalized_final_limit(sql)
                    && !sql.contains("MATERIALIZED")
                    && *calls == 1
                    && *rows == 50),
            "executed preview SQL must end in LIMIT and produce 50 rows: {statements:?}"
        );
        assert!(
            statements
                .iter()
                .any(|(sql, calls, rows)| !has_normalized_final_limit(sql)
                    && *calls == 1
                    && *rows == 80),
            "unlimited execution must produce all 80 rows: {statements:?}"
        );
        // The expansion has a total occurrence order and a final SQL LIMIT,
        // so PostgreSQL produces only the requested preview rows.
        backend
            .create(&tenant, "Patient", large_patient_fixture(), FhirVersion::R4)
            .await
            .expect("seed observable expansion");
        let complex_alias = format!("{alias}_expanded");
        let complex_view = json!({"resourceType":"ViewDefinition","resource":"Patient",
            "select":[{"column":[{"path":"id","name":complex_alias}]},
                {"forEach":"name","column":[{"path":"family","name":"family"}]}]});
        let unlimited = collect_rows_in_order(
            runner.as_ref(),
            &tenant,
            complex_view.clone(),
            ViewFilters::default(),
        )
        .await;
        let limited = collect_rows_in_order(
            runner.as_ref(),
            &tenant,
            complex_view,
            ViewFilters {
                limit: Some(50),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(unlimited.len(), 150);
        assert_eq!(limited, unlimited[..50]);
        let pattern = format!("%\"{complex_alias}\"%");
        let active: i64 = observer.query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid() AND state = 'active' AND query LIKE $1",
            &[&pattern],
        ).await.unwrap().get(0);
        assert_eq!(
            active, 0,
            "completed preview must leave no active producer query"
        );
        let mut complex_statements = Vec::new();
        for _ in 0..20 {
            complex_statements = observer.query(
                "SELECT query, calls, rows FROM pg_stat_statements WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database()) AND toplevel AND query LIKE $1",
                &[&pattern],
            ).await.unwrap().iter().map(|row| (
                row.get::<_, String>(0),row.get::<_, i64>(1),row.get::<_, i64>(2)
            )).collect::<Vec<_>>();
            if complex_statements.len() == 2
                && complex_statements.iter().all(|(_, calls, _)| *calls == 1)
                && complex_statements
                    .iter()
                    .any(|(sql, _, rows)| has_normalized_final_limit(sql) && *rows == 50)
                && complex_statements
                    .iter()
                    .any(|(sql, _, rows)| !has_normalized_final_limit(sql) && *rows == 150)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(
            complex_statements.len(),
            2,
            "limited and unlimited expansions must have distinct SQL identities: {complex_statements:?}"
        );
        assert!(
            complex_statements.iter().any(|(sql, calls, rows)| {
                !sql.contains("MATERIALIZED")
                    && has_normalized_final_limit(sql)
                    && sql.starts_with("SELECT")
                    && sql.contains("ORDER BY res.last_updated, res.id COLLATE \"C\", COALESCE(")
                    && sql.contains(".ordinality,")
                    && *calls == 1
                    && *rows == 50
            }),
            "expanded preview SQL must end in LIMIT and produce 50 rows: {complex_statements:?}"
        );
        assert!(
            complex_statements.iter().any(|(sql, calls, rows)| {
                !has_normalized_final_limit(sql) && *calls == 1 && *rows == 150
            }),
            "unlimited expansion must produce all 150 rows: {complex_statements:?}"
        );
        connection_task.abort();
    }

    fn has_normalized_final_limit(sql: &str) -> bool {
        let mut words = sql.split_whitespace().rev();
        let Some(value) = words.next().and_then(|word| word.strip_prefix('$')) else {
            return false;
        };
        !value.is_empty()
            && value.bytes().all(|byte| byte.is_ascii_digit())
            && words.next() == Some("LIMIT")
    }

    async fn seed_preview_patient(
        backend: &PostgresBackend,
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
    async fn test_pg_preview_limit_preserves_flat_observation_and_patient_prefix() {
        let backend = create_backend().await;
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
    async fn test_pg_preview_limit_applies_after_where() {
        let backend = create_backend().await;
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
    async fn test_pg_preview_preserves_single_large_foreach_prefix() {
        let (backend, _container) = create_dedicated_backend().await;
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient", "id": "p-large",
                    "name": (1..=150).map(|index| json!({"family": format!("Family-{index}")}))
                        .collect::<Vec<_>>()
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed large collection");
        let runner = backend.sof_runner().unwrap();
        let view = json!({"resourceType":"ViewDefinition", "resource":"Patient",
            "select":[{"column":[{"path":"id","name":"id"}]},
                {"forEach":"name","column":[{"path":"family","name":"family"}]}]});
        assert_preview_prefix(runner.as_ref(), &tenant, view.clone(), 150).await;
        let mut limits = vec![(0, 0), (1, 1), (150, 150), (10_000, 150)];
        #[cfg(target_pointer_width = "64")]
        limits.push((usize::MAX, 150));
        for (limit, expected) in limits {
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
            assert_eq!(rows.len(), expected, "runtime-only limit {limit}");
        }
    }

    #[tokio::test]
    async fn test_pg_preview_limit_preserves_foreach_prefix_with_interior_cut() {
        let (backend, _container) = create_dedicated_backend().await;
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
    async fn test_pg_preview_limit_is_global_across_union_all() {
        let (backend, _container) = create_dedicated_backend().await;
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
    async fn test_pg_preview_limit_preserves_constants_runtime_filters_and_tenant() {
        let backend = create_backend().await;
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
    async fn test_pg_large_nested_chained_cartesian_and_nullable_preview_prefixes() {
        let (backend, _container) = create_dedicated_backend().await;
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
    async fn test_pg_flat_union_ties_keep_second_column_prefix() {
        let (backend, _container) = create_dedicated_backend().await;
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
    async fn test_pg_large_repeat_nested_multipath_and_union_preview_prefixes() {
        let (backend, _container) = create_dedicated_backend().await;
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
    async fn test_pg_large_expansion_preserves_runtime_filters_constants_and_isolation() {
        let (backend, _container) = create_dedicated_backend().await;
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

    // =========================================================================
    // Scalar string columns keep their type (#1769)
    // =========================================================================

    const ISSUE_CODES: [&str; 6] = ["44054006", "0123", "4548-4", "true", "null", "1e3"];

    async fn seed_conditions(backend: &PostgresBackend, tenant: &TenantContext) {
        for (i, code) in ISSUE_CODES.iter().enumerate() {
            let resource = json!({
                "resourceType": "Condition",
                "id": format!("c{i}"),
                "subject": {"reference": "Patient/p1"},
                "code": {"coding": [{"system": "http://example.org/cs", "code": code}]}
            });
            backend
                .create(tenant, "Condition", resource, FhirVersion::R4)
                .await
                .expect("failed to seed condition");
        }
    }

    async fn assert_codes_are_strings(column: Value) {
        let backend = create_backend().await;
        let tenant = test_tenant();
        seed_conditions(&backend, &tenant).await;
        let runner = backend.sof_runner().unwrap();
        let view = json!({
            "resourceType": "ViewDefinition", "resource": "Condition", "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "getResourceKey()"},
                column
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), ISSUE_CODES.len(), "rows: {rows:?}");
        for (i, code) in ISSUE_CODES.iter().enumerate() {
            let row = rows
                .iter()
                .find(|r| r["id"] == json!(format!("c{i}")))
                .unwrap_or_else(|| panic!("missing row c{i}: {rows:?}"));
            assert_eq!(row["code"], json!(code), "row c{i}");
        }
    }

    #[tokio::test]
    async fn test_pg_code_column_stays_string() {
        assert_codes_are_strings(
            json!({"name": "code", "path": "code.coding.first().code", "type": "code"}),
        )
        .await;
    }

    #[tokio::test]
    async fn test_pg_string_typed_column_stays_string() {
        assert_codes_are_strings(
            json!({"name": "code", "path": "code.coding.first().code", "type": "string"}),
        )
        .await;
    }

    #[tokio::test]
    async fn test_pg_untyped_root_column_stays_string() {
        assert_codes_are_strings(json!({"name": "code", "path": "code.coding.first().code"})).await;
    }

    /// #1947: when `unionAll` branches type a column differently (`string`,
    /// `integer`, untyped boolean), each value keeps its own branch's type
    /// instead of being guessed from its text.
    #[tokio::test]
    async fn test_pg_union_branches_with_different_types_keep_each_type() {
        let backend = create_backend().await;
        let tenant = test_tenant();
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
                        {"linkId": "true", "answer": [{"valueBoolean": true}]},
                        {"linkId": "007"}
                    ]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed questionnaire response");
        let runner = backend.sof_runner().unwrap();
        let view = json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "QuestionnaireResponse",
            "select": [{"forEach": "item", "unionAll": [
                {"column": [{"name": "code", "path": "linkId", "type": "string"}]},
                {"column": [{"name": "code", "path": "answer.first().valueInteger",
                             "type": "integer"}]},
                {"column": [{"name": "code", "path": "answer.first().valueBoolean"}]}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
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

    // =========================================================================
    // HL7/sql-on-fhir PR #410 example views match the in-process engine
    // =========================================================================

    /// Seeds the PR #410 resources and asserts each named case returns
    /// exactly its expected rows (order-insensitive).
    #[cfg(feature = "R4")]
    async fn assert_pr410_cases(names: &[&str]) {
        use super::sof_pr410_views as pr410;
        let backend = create_backend().await;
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
    async fn test_pg_pr410_exists_with_criteria() {
        assert_pr410_cases(&["UsCoreBloodPressures"]).await;
    }

    /// `exists(criteria)` over a path with more than one repeating step
    /// (`component` and `coding`) sees every element (#1946).
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_pr410_exists_over_repeating_steps() {
        assert_pr410_cases(&[
            "ExistsAcrossRepeatingStepsWhere",
            "ExistsAcrossRepeatingStepsColumns",
        ])
        .await;
    }

    /// `forEach: "name.where(use = 'official').first()"`.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_pr410_for_each_where_first() {
        assert_pr410_cases(&[
            "PatientDemographics",
            "ShareablePatientDemographics",
            "ForEachOrNullWhereFirst",
        ])
        .await;
    }

    /// `join()` relative to a forEach focus returns one joined string.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_pr410_join_relative_to_for_each_focus() {
        assert_pr410_cases(&["PatientAddresses", "PatientNamesWithIndex"]).await;
    }

    /// `path: "true"` / `"false"` columns are JSON booleans (PostgreSQL would
    /// otherwise project a native boolean the text row reader can't read).
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_pr410_boolean_literal_columns() {
        assert_pr410_cases(&["PatientAndContactAddressUnion"]).await;
    }

    /// Under `repeat`, `linkId` stays a string and `value.ofType(boolean)` is
    /// a boolean.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_pr410_repeat_columns_keep_fhir_types() {
        assert_pr410_cases(&["QuestionnaireResponseItems"]).await;
    }

    /// Sibling multi-step `forEachOrNull`s keep the resource and emit a null
    /// row only when the whole flattened collection is empty.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_pr410_for_each_or_null_multi_step() {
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
    async fn test_pg_pr410_nested_repeat_and_union_all() {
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
    async fn test_pg_untyped_unknown_fields_keep_json_types() {
        assert_pr410_cases(&["UntypedUnknownFields"]).await;
    }

    /// Every PR #410 example view returns the in-process engine's rows.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_pr410_all_views_match_in_process_reference() {
        let names: Vec<&str> = super::sof_pr410_views::pr410_cases()
            .iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names.len(), 10);
        assert_pr410_cases(&names).await;
    }

    /// A `forEach` / `forEachOrNull` path that crosses a `0..1` element returns
    /// the rows one unnest per step returns, on conformant resources and on
    /// stored shapes that put an array or JSON `null` where one object belongs.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_scalar_foreach_and_for_each_or_null_rows() {
        use super::sof_scalar_foreach as suite;
        let backend = create_backend().await;
        let tenant = test_tenant();
        for (resource_type, resource) in suite::resources() {
            backend
                .create(&tenant, &resource_type, resource, FhirVersion::R4)
                .await
                .expect("seed resource");
        }
        let default_runner = backend.sof_runner().expect("pg default runner");
        let fused_backend = create_backend_with_fusion(true).await;
        let fused_runner = fused_backend.sof_runner().expect("pg fused runner");
        for (label, runner) in [("default", default_runner), ("fused", fused_runner)] {
            for case in suite::cases() {
                let got = collect_rows(runner.as_ref(), &tenant, case.view).await;
                assert_eq!(
                    got,
                    suite::sorted_rows(&case.expected),
                    "{label}/{}",
                    case.name
                );
            }
        }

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
        let default_runner = backend.sof_runner().expect("pg default runner");
        let fused_runner = fused_backend.sof_runner().expect("pg fused runner");
        for (label, runner) in [("default", default_runner), ("fused", fused_runner)] {
            for obj_case in [
                suite::object_coding_for_each_or_null_case(),
                suite::object_coding_for_each_case(),
            ] {
                let got = collect_rows(runner.as_ref(), &obj_tenant, obj_case.view).await;
                assert_eq!(
                    got,
                    suite::sorted_rows(&obj_case.expected),
                    "{label}/{}",
                    obj_case.name
                );
            }
        }
    }

    #[tokio::test]
    async fn test_pg_sql_null_keeps_its_key_as_null() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        for (id, family) in [("n1", None), ("n2", Some("Smith"))] {
            let mut resource = json!({"resourceType": "Patient", "id": id});
            if let Some(f) = family {
                resource["name"] = json!([{"family": f}]);
            }
            backend
                .create(&tenant, "Patient", resource, FhirVersion::R4)
                .await
                .expect("seed");
        }
        let runner = backend.sof_runner().unwrap();
        let view = json!({
            "resourceType": "ViewDefinition", "resource": "Patient", "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "family", "path": "name.first().family", "type": "string"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert!(row.contains_key("family"), "key must be present: {row:?}");
        }
        let n1 = rows.iter().find(|r| r["id"] == json!("n1")).unwrap();
        assert_eq!(n1["family"], Value::Null);
    }

    #[tokio::test]
    async fn test_pg_declared_boolean_and_decimal_stay_typed() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": "o1", "status": "final",
                    "code": {"text": "x"},
                    "valueQuantity": {"value": 42.5}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed");
        let runner = backend.sof_runner().unwrap();
        let view = json!({
            "resourceType": "ViewDefinition", "resource": "Observation", "status": "active",
            "select": [{"column": [
                {"name": "has_code", "path": "code.exists()", "type": "boolean"},
                {"name": "v", "path": "valueQuantity.value", "type": "decimal"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["has_code"], json!(true));
        assert_eq!(rows[0]["v"].as_f64(), Some(42.5));
    }

    #[tokio::test]
    async fn test_pg_declared_integer64_instant_decimal_types() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation", "id": "o1", "status": "final",
                    "code": {"text": "x"},
                    "issued": "2024-01-02T03:04:05.123+01:00",
                    "valueInteger": 5_000_000_000_i64,
                    "valueQuantity": {"value": 42.5}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed");
        let runner = backend.sof_runner().unwrap();
        let view = json!({
            "resourceType": "ViewDefinition", "resource": "Observation", "status": "active",
            "select": [{"column": [
                {"name": "big", "path": "value.ofType(integer)", "type": "integer64"},
                {"name": "at", "path": "issued", "type": "instant"},
                {"name": "dec", "path": "value.ofType(Quantity).value", "type": "decimal"}
            ]}]
        });
        let rows = collect_rows(runner.as_ref(), &tenant, view).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["big"].as_i64(), Some(5_000_000_000));
        assert_eq!(rows[0]["at"], json!("2024-01-02T03:04:05.123+01:00"));
        assert_eq!(rows[0]["dec"].as_f64(), Some(42.5));
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_typed_columnar_values_and_parity() {
        use super::sof_columnar as sc;
        let backend = create_backend().await;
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
    async fn test_pg_typed_columnar_strict_and_invalid_tags() {
        use super::sof_columnar as sc;
        let backend = create_backend().await;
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
    async fn test_pg_declared_numeric_over_text_documented_limitation() {
        use super::sof_columnar as sc;
        let backend = create_backend().await;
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
        // Documented limitation: the declared type is applied by a SQL cast,
        // so PostgreSQL fails the whole query on non-numeric text. The
        // database error quotes the value, not the column; the runner adds the
        // declared numeric columns so the user can find it.
        for (ty, pg_ty) in [("integer", "bigint"), ("decimal", "numeric")] {
            let err = sc::row_outcome(runner.as_ref(), &tenant, &sc::text_declared_as(ty))
                .await
                .expect_err("PostgreSQL rejects the cast");
            assert!(err.contains("22P02"), "{ty}: {err}");
            assert!(err.contains(pg_ty), "{ty}: {err}");
            assert!(
                err.contains("declared numeric columns: family"),
                "{ty}: {err}"
            );
        }
        // The columnar path reports it the same way.
        let mut s = runner
            .run_view_columnar(
                &tenant,
                sc::text_declared_as("integer"),
                ViewFilters::default(),
            )
            .await
            .expect("columnar start")
            .expect("columnar path");
        let mut err = None;
        while let Some(item) = s.next().await {
            if let Err(e) = item {
                err = Some(e.to_string());
                break;
            }
        }
        let err = err.expect("columnar failure");
        assert!(err.contains("declared numeric columns: family"), "{err}");
    }

    #[tokio::test]
    async fn test_pg_invalid_ansi_type_tag_is_rejected() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        let runner = backend.sof_runner().unwrap();
        let view = json!({
            "resourceType": "ViewDefinition", "resource": "Patient", "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "decimal",
                 "tag": [{"name": "ansi/type", "value": "INT"}]}
            ]}]
        });
        let result = runner.run_view(&tenant, view, ViewFilters::default()).await;
        assert!(result.is_err());
    }

    /// #1701: runtime filters must reach every `unionAll` branch, not just the last.
    #[tokio::test]
    async fn test_pg_runtime_filters_restrict_every_union_all_branch() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        seed_patients(
            &backend,
            &tenant,
            &[("p1", "male", "1990-01-01"), ("p2", "female", "1991-02-02")],
        )
        .await;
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
    async fn test_pg_runtime_filters_restrict_repeat_views() {
        let backend = create_backend().await;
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

    /// #1707: a `patient` list binds as one `text[]` parameter, so thousands of
    /// values (70k is above PostgreSQL's former per-value bind limit) still run,
    /// whichever resource the view reads.
    #[tokio::test]
    async fn test_pg_patient_filter_takes_thousands_of_values() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        seed_patients(
            &backend,
            &tenant,
            &[
                ("p1", "female", "1990-01-01"),
                ("p2", "male", "1985-06-15"),
                ("p3", "male", "1970-03-03"),
            ],
        )
        .await;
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
        for n in [2_000usize, 70_000] {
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
    async fn test_pg_group_resolving_to_no_patients_selects_nothing() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        seed_patients(
            &backend,
            &tenant,
            &[("p1", "female", "1990-01-01"), ("p2", "male", "1985-06-15")],
        )
        .await;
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

    // =========================================================================
    // Columnar path parity (run_view_columnar vs run_view)
    // =========================================================================

    /// Every PR #410 and extra case yields the same names, rows and cells on
    /// the columnar path as on the row path.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_columnar_parity_pr410_cases() {
        use super::sof_columnar::assert_columnar_parity;
        use super::sof_pr410_views as pr410;
        let backend = create_backend().await;
        let tenant = test_tenant();
        for (resource_type, resource) in pr410::resources() {
            backend
                .create(&tenant, &resource_type, resource, FhirVersion::R4)
                .await
                .expect("seed PR #410 resource");
        }
        let runner = backend.sof_runner().expect("in-DB runner");
        let cases: Vec<_> = pr410::pr410_cases()
            .into_iter()
            .chain(pr410::extra_cases())
            .collect();
        for case in cases {
            // Views with duplicate column names have no columnar path.
            let Some(_) = runner
                .run_view_columnar(&tenant, case.view.clone(), ViewFilters::default())
                .await
                .expect("run_view_columnar")
            else {
                continue;
            };
            if case.name == "UsCoreBloodPressures" {
                // Declared-type change: the row path votes `120` as Int32,
                // the columnar path types the untyped Quantity.value from the
                // view as Float64 and renders `120.0`. Pin that instead.
                let batches = super::sof_columnar::columnar_batches(
                    runner.as_ref(),
                    &tenant,
                    &case.view,
                    &ViewFilters::default(),
                )
                .await;
                let types = super::sof_columnar::column_types(&batches);
                let (_, ty) = types
                    .iter()
                    .find(|(n, _)| n == "sbp_quantity_value")
                    .expect("sbp_quantity_value column");
                assert_eq!(*ty, helios_sof::arrow::datatypes::DataType::Float64);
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

    /// Typed columns get their declared Arrow type, NULLs stay null, and
    /// `_limit` caps rows.
    #[tokio::test]
    async fn test_pg_columnar_typed_columns_nulls_and_limit() {
        use super::sof_columnar::{assert_columnar_parity, column_types};
        use helios_sof::arrow::datatypes::DataType;
        let backend = create_backend().await;
        let tenant = test_tenant();
        seed_patients(
            &backend,
            &tenant,
            &[
                ("c1", "male", "1990-01-01"),
                ("c2", "female", "1985-06-15"),
                ("c3", "male", "2000-03-20"),
            ],
        )
        .await;
        // No `birthDate`/`gender` on this one: its cells are NULL.
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "c4", "active": false}),
                FhirVersion::R4,
            )
            .await
            .expect("seed sparse patient");
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"path": "id", "name": "id", "type": "id"},
                {"path": "gender", "name": "gender", "type": "code"},
                {"path": "active", "name": "active", "type": "boolean"},
                {"path": "name.count()", "name": "names", "type": "integer"}
            ]}]
        });
        let runner = backend.sof_runner().expect("in-DB runner");
        let batches = assert_columnar_parity(
            runner.as_ref(),
            &tenant,
            &view,
            &ViewFilters::default(),
            "typed",
        )
        .await;
        let types = column_types(&batches);
        assert_eq!(types[0].1, DataType::Utf8);
        assert_eq!(types[1].1, DataType::Utf8);
        assert_eq!(types[2].1, DataType::Boolean);
        assert_eq!(types[3].1, DataType::Int32);
        let rows: usize = batches.iter().map(|b| b.num_rows()).sum();
        assert_eq!(rows, 4);

        let limited = ViewFilters {
            limit: Some(2),
            ..Default::default()
        };
        let batches =
            assert_columnar_parity(runner.as_ref(), &tenant, &view, &limited, "limit").await;
        assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 2);
    }

    /// A view that matches no rows ends the stream without a batch.
    #[tokio::test]
    async fn test_pg_columnar_no_rows_yields_no_batches() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id"}]}]
        });
        let runner = backend.sof_runner().expect("in-DB runner");
        let batches = super::sof_columnar::columnar_batches(
            runner.as_ref(),
            &tenant,
            &view,
            &ViewFilters::default(),
        )
        .await;
        assert!(batches.is_empty());
    }

    /// An uncompilable view fails synchronously, before any stream exists.
    #[tokio::test]
    async fn test_pg_columnar_uncompilable_is_synchronous() {
        let backend = create_backend().await;
        let tenant = test_tenant();
        let runner = backend.sof_runner().expect("in-DB runner");
        let result = runner
            .run_view_columnar(
                &tenant,
                json!({"resourceType": "Nope"}),
                ViewFilters::default(),
            )
            .await;
        assert!(result.is_err(), "invalid view must be rejected up front");
    }

    /// #3124: a `repeat` traversal has the limits of the in-process engine.
    /// A path listed twice doubles the rows with every level of the data;
    /// past `MAX_REPEAT_NODES` nodes for one resource the view is refused,
    /// and under it every visit is still returned.
    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_pg_repeat_traversal_is_bounded_per_resource() {
        use helios_persistence::core::sof_runner::SofError;
        use helios_sof::MAX_REPEAT_NODES;

        fn chain(levels: usize) -> Value {
            let mut item = json!({"linkId": format!("level-{levels}")});
            for level in (1..levels).rev() {
                item = json!({"linkId": format!("level-{level}"), "item": [item]});
            }
            json!([item])
        }
        fn flat(count: usize) -> Value {
            Value::Array(
                (0..count)
                    .map(|index| json!({"linkId": format!("item-{index}")}))
                    .collect(),
            )
        }
        fn repeat(paths: &[&str]) -> Value {
            json!({
                "resourceType": "ViewDefinition",
                "resource": "QuestionnaireResponse",
                "status": "active",
                "select": [{
                    "repeat": paths,
                    "column": [{"path": "linkId", "name": "link_id", "type": "string"}],
                }],
            })
        }
        async fn store(backend: &PostgresBackend, tenant: &TenantContext, id: &str, item: Value) {
            backend
                .create(
                    tenant,
                    "QuestionnaireResponse",
                    json!({
                        "resourceType": "QuestionnaireResponse",
                        "id": id,
                        "status": "completed",
                        "item": item,
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed QuestionnaireResponse");
        }
        async fn row_count(
            backend: &PostgresBackend,
            tenant: &TenantContext,
            view: Value,
        ) -> Result<usize, SofError> {
            let runner = backend.sof_runner().expect("in-DB runner");
            let mut rows = runner
                .run_view(tenant, view, ViewFilters::default())
                .await?;
            let mut count = 0;
            while let Some(row) = rows.next().await {
                row?;
                count += 1;
            }
            Ok(count)
        }
        fn assert_node_limit(result: Result<usize, SofError>) {
            match result {
                Err(SofError::InvalidViewDefinition(message)) => assert_eq!(
                    message,
                    format!("repeat traversal collected more than {MAX_REPEAT_NODES} nodes")
                ),
                other => panic!("expected the node limit refusal, got {other:?}"),
            }
        }

        let backend = create_backend().await;

        let shallow = test_tenant();
        store(&backend, &shallow, "shallow", chain(5)).await;
        assert_eq!(
            row_count(&backend, &shallow, repeat(&["item"]))
                .await
                .unwrap(),
            5
        );
        assert_eq!(
            row_count(&backend, &shallow, repeat(&["item", "item"]))
                .await
                .unwrap(),
            62
        );

        let deep = test_tenant();
        store(&backend, &deep, "deep", chain(16)).await;
        assert_node_limit(row_count(&backend, &deep, repeat(&["item", "item"])).await);

        let wide = test_tenant();
        let each = MAX_REPEAT_NODES / 2 + 1000;
        store(&backend, &wide, "first", flat(each)).await;
        store(&backend, &wide, "second", flat(each)).await;
        assert_eq!(
            row_count(&backend, &wide, repeat(&["item"])).await.unwrap(),
            2 * each
        );
        store(&backend, &wide, "over", flat(MAX_REPEAT_NODES + 1)).await;
        assert_node_limit(row_count(&backend, &wide, repeat(&["item"])).await);
    }

    // =========================================================================
    // Cancel-on-drop tests: abandoned SQL Query and ViewDefinition streams must
    // cancel the PostgreSQL backend immediately and detach the dirty session
    // instead of poisoning the pool or hitting a recycled session (#1826).
    // =========================================================================

    async fn open_observer(pg: &SharedPg) -> (tokio_postgres::Client, tokio::task::JoinHandle<()>) {
        let mut cfg = tokio_postgres::Config::new();
        cfg.host(&pg.host)
            .port(pg.port)
            .dbname("postgres")
            .user("postgres")
            .password("postgres");
        let (client, connection) = cfg
            .connect(tokio_postgres::NoTls)
            .await
            .expect("connect observer");
        let task = tokio::spawn(async move {
            let _ = connection.await;
        });
        (client, task)
    }

    fn single_conn_pool(pg: &SharedPg) -> deadpool_postgres::Pool {
        let mut pool_cfg = deadpool_postgres::Config::new();
        pool_cfg.host = Some(pg.host.clone());
        pool_cfg.port = Some(pg.port);
        pool_cfg.user = Some("postgres".into());
        pool_cfg.password = Some("postgres".into());
        pool_cfg.dbname = Some("postgres".into());
        pool_cfg.pool = Some(deadpool_postgres::PoolConfig::new(1));
        pool_cfg
            .create_pool(
                Some(deadpool_postgres::Runtime::Tokio1),
                tokio_postgres::NoTls,
            )
            .expect("build 1-connection pool")
    }

    async fn wait_for_active_pid(observer: &tokio_postgres::Client, pattern: &str) -> i32 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(row) = observer
                .query_opt(
                    "SELECT pid FROM pg_stat_activity \
                     WHERE datname = current_database() \
                       AND pid <> pg_backend_pid() \
                       AND state = 'active' \
                       AND query LIKE $1 \
                     ORDER BY query_start DESC LIMIT 1",
                    &[&pattern],
                )
                .await
                .expect("poll pg_stat_activity for active pid")
            {
                return row.get::<_, i32>(0);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for active query matching {pattern}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    async fn assert_pid_inactive_within(
        observer: &tokio_postgres::Client,
        pid: i32,
        limit: std::time::Duration,
        label: &str,
    ) {
        let start = std::time::Instant::now();
        loop {
            let active: bool = observer
                .query_one(
                    "SELECT EXISTS ( \
                       SELECT 1 FROM pg_stat_activity \
                       WHERE datname = current_database() \
                         AND pid = $1 \
                         AND state = 'active' \
                     )",
                    &[&pid],
                )
                .await
                .expect("check pg_stat_activity")
                .get(0);
            if !active {
                return;
            }
            assert!(
                start.elapsed() < limit,
                "{label}: backend pid {pid} stayed active in pg_stat_activity past {limit:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    fn simple_patient_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Patient",
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        })
    }

    fn native_sql_query(
        view: Value,
        sql: String,
    ) -> helios_persistence::core::sof_runner::NativeSqlQuery {
        use helios_persistence::core::sof_runner::{
            NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder,
        };
        NativeSqlQuery {
            relations: vec![NativeRelation {
                name: "__sof_node_0".into(),
                display: "pts".into(),
                labels: vec!["pts".into()],
                source: NativeRelationSource::View(view),
                slice: None,
            }],
            sql,
            bindings: Vec::new(),
            filters: ViewFilters::default(),
            max_rows: 100,
            timeout: std::time::Duration::from_secs(60),
            peek: false,
            peek_order: PeekOrder::Preserve,
            export: false,
        }
    }

    #[tokio::test]
    async fn cancel_on_drop_abandoned_sql_query_cancels_pg_backend_and_does_not_stall_pool() {
        use helios_persistence::sof::postgres::PgInDbRunner;

        let pg = shared_pg().await;
        let backend = create_backend().await;
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p-cancel-sql"}),
                FhirVersion::default_enabled(),
            )
            .await
            .expect("seed patient");

        let (observer, obs_task) = open_observer(pg).await;

        // 1. Direct 1-connection pool (NoTls cancel path).
        let pool = single_conn_pool(pg);
        let runner = PgInDbRunner::new(pool);
        let marker = format!("cancel_sql_{}", uuid::Uuid::new_v4().simple());
        let slow_query = native_sql_query(
            simple_patient_view(),
            format!(
                "WITH RECURSIVE c(n) AS ( \
                   SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 40000000 \
                 ) SELECT COUNT(*) AS {marker} FROM c JOIN pts ON 1 = 1"
            ),
        );

        let pattern = format!("%{marker}%");
        let mut slow_fut = Box::pin(runner.run_sql_query(&tenant, slow_query));
        let abandoned_pid = tokio::select! {
            res = &mut slow_fut => panic!("slow query finished unexpectedly before drop: {:?}", res.map(|r| r.rows.len())),
            pid = async {
                let pid = wait_for_active_pid(&observer, &pattern).await;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                pid
            } => pid,
        };
        // Drop the in-flight query future (same as hyper/axum disconnect or TimeoutLayer).
        drop(slow_fut);

        // A probe on the sole pooled connection must complete well under 1 s
        // rather than stalling behind the abandoned 40M-iteration query.
        let probe_start = std::time::Instant::now();
        let probe = runner
            .run_sql_query(
                &tenant,
                native_sql_query(
                    simple_patient_view(),
                    "SELECT COUNT(*) AS ok_n FROM pts".into(),
                ),
            )
            .await
            .expect("follow-up probe on 1-conn pool must succeed");
        assert_eq!(probe.rows.len(), 1);
        assert!(
            probe_start.elapsed() < std::time::Duration::from_secs(3),
            "1-connection pool probe stalled after disconnect: {:?}",
            probe_start.elapsed()
        );

        // And the abandoned PostgreSQL backend must disappear from pg_stat_activity quickly.
        assert_pid_inactive_within(
            &observer,
            abandoned_pid,
            std::time::Duration::from_secs(3),
            "abandoned SQL query (NoTls pool)",
        )
        .await;

        // 2. Through `PostgresBackend::sof_runner()` (carries `PostgresTlsConnector`, 2-conn pool).
        let tight_backend = PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".to_string(),
            user: "postgres".to_string(),
            password: Some("postgres".to_string()),
            max_connections: 2,
            data_dir: Some(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .and_then(|p| p.parent())
                    .map(|p| p.join("data"))
                    .unwrap_or_else(|| PathBuf::from("data")),
            ),
            ..Default::default()
        })
        .await
        .expect("create 2-conn PostgresBackend");
        let tls_runner = tight_backend.sof_runner().expect("postgres sof_runner");
        let marker2 = format!("cancel_tls_sql_{}", uuid::Uuid::new_v4().simple());
        let slow_query2 = native_sql_query(
            simple_patient_view(),
            format!(
                "WITH RECURSIVE c(n) AS ( \
                   SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 40000000 \
                 ) SELECT COUNT(*) AS {marker2} FROM c JOIN pts ON 1 = 1"
            ),
        );
        let pattern2 = format!("%{marker2}%");
        let mut slow_fut2 = Box::pin(tls_runner.run_sql_query(&tenant, slow_query2));
        let abandoned_pid2 = tokio::select! {
            res = &mut slow_fut2 => panic!("slow TLS-runner query finished before drop: {:?}", res.map(|r| r.rows.len())),
            pid = async {
                let pid = wait_for_active_pid(&observer, &pattern2).await;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                pid
            } => pid,
        };
        drop(slow_fut2);

        // Run 4 concurrent follow-up probes on the 2-conn backend to guarantee
        // neither pool slot is head-of-line blocked.
        let pstart = std::time::Instant::now();
        let (r1, r2, r3, r4) = tokio::join!(
            tls_runner.run_sql_query(
                &tenant,
                native_sql_query(
                    simple_patient_view(),
                    "SELECT COUNT(*) AS a FROM pts".into()
                )
            ),
            tls_runner.run_sql_query(
                &tenant,
                native_sql_query(
                    simple_patient_view(),
                    "SELECT COUNT(*) AS b FROM pts".into()
                )
            ),
            tls_runner.run_sql_query(
                &tenant,
                native_sql_query(
                    simple_patient_view(),
                    "SELECT COUNT(*) AS c FROM pts".into()
                )
            ),
            tls_runner.run_sql_query(
                &tenant,
                native_sql_query(
                    simple_patient_view(),
                    "SELECT COUNT(*) AS d FROM pts".into()
                )
            ),
        );
        r1.expect("probe 1");
        r2.expect("probe 2");
        r3.expect("probe 3");
        r4.expect("probe 4");
        assert!(
            pstart.elapsed() < std::time::Duration::from_secs(3),
            "2-conn PostgresBackend probes stalled after disconnect: {:?}",
            pstart.elapsed()
        );
        assert_pid_inactive_within(
            &observer,
            abandoned_pid2,
            std::time::Duration::from_secs(3),
            "abandoned SQL query (PostgresBackend TLS connector)",
        )
        .await;

        obs_task.abort();
    }

    #[tokio::test]
    async fn cancel_on_drop_abandoned_view_stream_before_first_row_cancels_pg_backend() {
        use helios_persistence::sof::postgres::PgInDbRunner;

        let pg = shared_pg().await;
        let backend = create_backend().await;
        let tenant = test_tenant();
        // Seed Patients with 4 arrays of 40 items so 4 sibling forEach clauses
        // produce 40^4 = 2.56M combinations per Patient (20.48M rows across 8
        // patients). The compiler's deterministic `ORDER BY res.last_updated,
        // res.id COLLATE "C", ...` forces PostgreSQL to materialize and sort
        // millions of tuples before ever yielding row 1.
        let names: Vec<Value> = (0..40)
            .map(|i| json!({"family": format!("fam-{i}")}))
            .collect();
        let telecoms: Vec<Value> = (0..40)
            .map(|i| json!({"value": format!("tel-{i}")}))
            .collect();
        let addrs: Vec<Value> = (0..40)
            .map(|i| json!({"city": format!("city-{i}")}))
            .collect();
        let idents: Vec<Value> = (0..40)
            .map(|i| json!({"value": format!("id-{i}")}))
            .collect();
        for idx in 0..8 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p-view-slow-{idx}"),
                        "name": names,
                        "telecom": telecoms,
                        "address": addrs,
                        "identifier": idents,
                    }),
                    FhirVersion::default_enabled(),
                )
                .await
                .expect("seed heavy patient");
        }

        let (observer, obs_task) = open_observer(pg).await;
        let pool = single_conn_pool(pg);

        let make_slow_view = |alias: &str| {
            // 4 sibling forEach clauses -> 40^4 * 8 = 20.48M rows sorted by
            // (last_updated, id, ordinalities) in PostgreSQL, taking >10 s
            // before row 1 is emitted.
            json!({
                "resourceType": "ViewDefinition",
                "status": "active",
                "resource": "Patient",
                "select": [
                    {
                        "forEach": "name",
                        "column": [{"name": alias, "path": "family", "type": "string"}]
                    },
                    {
                        "forEach": "telecom",
                        "column": [{"name": "tel", "path": "value", "type": "string"}]
                    },
                    {
                        "forEach": "address",
                        "column": [{"name": "city", "path": "city", "type": "string"}]
                    },
                    {
                        "forEach": "identifier",
                        "column": [{"name": "ident", "path": "value", "type": "string"}]
                    }
                ],
                "where": [{"path": "name.exists()"}]
            })
        };

        // Test both unbudgeted and budgeted row streams, plus columnar stream,
        // all dropped BEFORE row 1 is ever read.
        for budgeted in [false, true] {
            let runner = if budgeted {
                PgInDbRunner::new(pool.clone())
                    .with_statement_timeout(std::time::Duration::from_secs(60))
            } else {
                PgInDbRunner::new(pool.clone())
            };

            let alias = format!("slow_vd_row_{}", uuid::Uuid::new_v4().simple());
            let mut stream = runner
                .run_view(&tenant, make_slow_view(&alias), ViewFilters::default())
                .await
                .expect("start slow view stream");
            let pattern = format!("%\"{alias}\"%");
            let abandoned_pid = wait_for_active_pid(&observer, &pattern).await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            use futures::FutureExt as _;
            assert!(
                stream.next().now_or_never().is_none(),
                "slow view must not have yielded row 1 before drop (budgeted={budgeted})"
            );
            drop(stream);

            let probe_start = std::time::Instant::now();
            let mut fast = runner
                .run_view(&tenant, simple_patient_view(), ViewFilters::default())
                .await
                .expect("follow-up fast view");
            let mut n = 0usize;
            while let Some(row) = fast.next().await {
                row.expect("fast row ok");
                n += 1;
            }
            assert_eq!(n, 8);
            assert!(
                probe_start.elapsed() < std::time::Duration::from_secs(3),
                "1-conn pool view probe stalled (budgeted={budgeted}): {:?}",
                probe_start.elapsed()
            );
            assert_pid_inactive_within(
                &observer,
                abandoned_pid,
                std::time::Duration::from_secs(3),
                &format!("abandoned run_view before first row (budgeted={budgeted})"),
            )
            .await;

            // Columnar stream dropped before first batch.
            let col_alias = format!("slow_vd_col_{}", uuid::Uuid::new_v4().simple());
            let mut col_stream = runner
                .run_view_columnar(&tenant, make_slow_view(&col_alias), ViewFilters::default())
                .await
                .expect("start slow columnar stream")
                .expect("columnar supported");
            let col_pattern = format!("%\"{col_alias}\"%");
            let col_pid = wait_for_active_pid(&observer, &col_pattern).await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert!(
                col_stream.next().now_or_never().is_none(),
                "slow columnar view must not have yielded batch 1 before drop (budgeted={budgeted})"
            );
            drop(col_stream);

            let col_probe_start = std::time::Instant::now();
            let mut fast_col = runner
                .run_view_columnar(&tenant, simple_patient_view(), ViewFilters::default())
                .await
                .expect("follow-up columnar view")
                .expect("columnar supported");
            let mut total_rows = 0usize;
            while let Some(batch) = fast_col.next().await {
                total_rows += batch.expect("batch ok").num_rows();
            }
            assert_eq!(total_rows, 8);
            assert!(
                col_probe_start.elapsed() < std::time::Duration::from_secs(3),
                "1-conn pool columnar probe stalled (budgeted={budgeted}): {:?}",
                col_probe_start.elapsed()
            );
            assert_pid_inactive_within(
                &observer,
                col_pid,
                std::time::Duration::from_secs(3),
                &format!("abandoned run_view_columnar before first batch (budgeted={budgeted})"),
            )
            .await;

            // Export-paged stream (`for_export_job`) dropped mid-page before row 1.
            let export_runner = runner.for_export_job().expect("export runner");
            let exp_alias = format!("slow_vd_exp_{}", uuid::Uuid::new_v4().simple());
            let mut exp_stream = export_runner
                .run_view(&tenant, make_slow_view(&exp_alias), ViewFilters::default())
                .await
                .expect("start slow export stream");
            let exp_pattern = format!("%\"{exp_alias}\"%");
            let exp_pid = wait_for_active_pid(&observer, &exp_pattern).await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert!(
                exp_stream.next().now_or_never().is_none(),
                "slow export view must not have yielded row 1 before drop (budgeted={budgeted})"
            );
            drop(exp_stream);

            let exp_probe_start = std::time::Instant::now();
            let mut fast_exp = export_runner
                .run_view(&tenant, simple_patient_view(), ViewFilters::default())
                .await
                .expect("follow-up export view");
            let mut exp_n = 0usize;
            while let Some(row) = fast_exp.next().await {
                row.expect("fast export row ok");
                exp_n += 1;
            }
            assert_eq!(exp_n, 8);
            assert!(
                exp_probe_start.elapsed() < std::time::Duration::from_secs(3),
                "1-conn pool export probe stalled (budgeted={budgeted}): {:?}",
                exp_probe_start.elapsed()
            );
            assert_pid_inactive_within(
                &observer,
                exp_pid,
                std::time::Duration::from_secs(3),
                &format!("abandoned for_export_job before first row (budgeted={budgeted})"),
            )
            .await;
        }

        obs_task.abort();
    }

    #[tokio::test]
    async fn cancel_on_drop_late_cancel_cannot_hit_recycled_session_and_clean_runs_reuse_pool() {
        use helios_persistence::sof::postgres::PgInDbRunner;

        let pg = shared_pg().await;
        let backend = create_backend().await;
        let tenant = test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p-late-cancel"}),
                FhirVersion::default_enabled(),
            )
            .await
            .expect("seed patient");

        let (observer, obs_task) = open_observer(pg).await;
        let pool = single_conn_pool(pg);
        let runner = PgInDbRunner::new(pool.clone());

        // 1. Clean runs disarm the guard and reuse the same pooled backend PID.
        runner
            .run_sql_query(
                &tenant,
                native_sql_query(
                    simple_patient_view(),
                    "SELECT COUNT(*) AS n FROM pts".into(),
                ),
            )
            .await
            .expect("clean run 1");
        let pid_1: i32 = pool
            .get()
            .await
            .expect("get conn 1")
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("pid 1")
            .get(0);

        runner
            .run_sql_query(
                &tenant,
                native_sql_query(
                    simple_patient_view(),
                    "SELECT COUNT(*) AS n FROM pts".into(),
                ),
            )
            .await
            .expect("clean run 2");
        let pid_2: i32 = pool
            .get()
            .await
            .expect("get conn 2")
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("pid 2")
            .get(0);
        assert_eq!(
            pid_1, pid_2,
            "clean SQL query runs must disarm the guard and reuse the pooled session"
        );

        // 2. Abandoning a query on `pid_1` detaches and closes `pid_1` so the
        //    next checkout receives a brand-new backend PID (`pid_3 != pid_1`),
        //    preventing any late CancelRequest from cancelling `pid_3` (#1826).
        let marker = format!("late_cancel_{}", uuid::Uuid::new_v4().simple());
        let slow_query = native_sql_query(
            simple_patient_view(),
            format!(
                "WITH RECURSIVE c(n) AS ( \
                   SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 40000000 \
                 ) SELECT COUNT(*) AS {marker} FROM c JOIN pts ON 1 = 1"
            ),
        );
        let pattern = format!("%{marker}%");
        let mut slow_fut = Box::pin(runner.run_sql_query(&tenant, slow_query));
        let active_pid = tokio::select! {
            res = &mut slow_fut => panic!("slow query finished unexpectedly: {:?}", res.map(|r| r.rows.len())),
            pid = async {
                let pid = wait_for_active_pid(&observer, &pattern).await;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                pid
            } => pid,
        };
        assert_eq!(
            active_pid, pid_1,
            "slow query must run on the pooled session"
        );
        drop(slow_fut);

        // Immediately check out from the 1-connection pool: must get a NEW pid
        // without stalling.
        let checkout_start = std::time::Instant::now();
        let pid_3: i32 = pool
            .get()
            .await
            .expect("get fresh conn after detach")
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("pid 3")
            .get(0);
        assert!(
            checkout_start.elapsed() < std::time::Duration::from_secs(3),
            "pool checkout stalled after detach: {:?}",
            checkout_start.elapsed()
        );
        assert_ne!(
            pid_3, pid_1,
            "abandoned session must be detached via Object::take and never re-pooled (#1826)"
        );

        // The detached backend `pid_1` must be completely closed (gone from
        // pg_stat_activity in any state, not lingering idle). Because `pid_1`
        // was detached and closed rather than returned to the pool, any late
        // CancelRequest targeting `(pid_1, secret_1)` cannot hit `pid_3`.
        let close_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let still_exists: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
                    &[&pid_1],
                )
                .await
                .expect("check pid gone")
                .get(0);
            if !still_exists {
                break;
            }
            assert!(
                std::time::Instant::now() < close_deadline,
                "detached backend pid {pid_1} stayed in pg_stat_activity past 3 s"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // Verify the replacement session `pid_3` executes cleanly and is reused.
        let res = runner
            .run_sql_query(
                &tenant,
                native_sql_query(
                    simple_patient_view(),
                    "WITH RECURSIVE c(n) AS ( \
                       SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 200000 \
                     ) SELECT COUNT(*) AS ok_after FROM c JOIN pts ON 1 = 1"
                        .into(),
                ),
            )
            .await
            .expect("post-detach query on new session must succeed");
        assert_eq!(res.rows, vec![vec![Some(json!(200000))]]);
        let pid_4: i32 = pool
            .get()
            .await
            .expect("get conn 4")
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("pid 4")
            .get(0);
        assert_eq!(pid_4, pid_3, "new clean session is reused normally");

        obs_task.abort();
    }

    #[tokio::test]
    async fn cancel_on_drop_clean_view_portal_limit_and_export_reuse_pool() {
        use helios_persistence::sof::postgres::PgInDbRunner;

        let pg = shared_pg().await;
        let backend = create_backend().await;
        let tenant = test_tenant();
        for idx in 0..10 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p-reuse-{idx:02}"),
                        "gender": if idx % 2 == 0 { "female" } else { "male" }
                    }),
                    FhirVersion::default_enabled(),
                )
                .await
                .expect("seed patient");
        }

        let union_view = json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Patient",
            "select": [{
                "unionAll": [
                    {"column": [{"name": "id", "path": "id", "type": "id"}]},
                    {"column": [{"name": "id", "path": "gender", "type": "code"}]}
                ]
            }]
        });

        let pool = single_conn_pool(pg);
        let current_pid = |pool: &deadpool_postgres::Pool| {
            let pool = pool.clone();
            async move {
                let conn = pool.get().await.expect("checkout pooled conn");
                let pid: i32 = conn
                    .query_one("SELECT pg_backend_pid()", &[])
                    .await
                    .expect("query pid")
                    .get(0);
                pid
            }
        };

        let baseline_pid = current_pid(&pool).await;

        for budgeted in [false, true] {
            let runner = if budgeted {
                PgInDbRunner::new(pool.clone())
                    .with_statement_timeout(std::time::Duration::from_secs(30))
            } else {
                PgInDbRunner::new(pool.clone())
            };

            // 1. Clean `run_view` reuses the pooled session.
            let mut stream = runner
                .run_view(&tenant, simple_patient_view(), ViewFilters::default())
                .await
                .expect("clean run_view");
            let mut rows = 0usize;
            while let Some(r) = stream.next().await {
                r.expect("row ok");
                rows += 1;
            }
            assert_eq!(rows, 10);
            assert_eq!(
                current_pid(&pool).await,
                baseline_pid,
                "clean run_view must reuse pooled session (budgeted={budgeted})"
            );

            // 2. Clean `run_view_columnar` reuses the pooled session.
            let mut col_stream = runner
                .run_view_columnar(&tenant, simple_patient_view(), ViewFilters::default())
                .await
                .expect("clean run_view_columnar")
                .expect("columnar supported");
            let mut col_rows = 0usize;
            while let Some(b) = col_stream.next().await {
                col_rows += b.expect("batch ok").num_rows();
            }
            assert_eq!(col_rows, 10);
            assert_eq!(
                current_pid(&pool).await,
                baseline_pid,
                "clean run_view_columnar must reuse pooled session (budgeted={budgeted})"
            );

            // 3. Client-side `_limit` truncation on a non-Direct (`unionAll`)
            //    view uses a bounded PostgreSQL portal (`max_rows`), returning
            //    exact rows and reusing the pooled session with zero cancel.
            let limited_filters = ViewFilters {
                limit: Some(3),
                ..Default::default()
            };
            let mut lim_stream = runner
                .run_view(&tenant, union_view.clone(), limited_filters.clone())
                .await
                .expect("limited union run_view");
            let mut lim_rows = 0usize;
            while let Some(r) = lim_stream.next().await {
                r.expect("limited row ok");
                lim_rows += 1;
            }
            assert_eq!(lim_rows, 3);
            assert_eq!(
                current_pid(&pool).await,
                baseline_pid,
                "portal-limited union run_view must reuse pooled session (budgeted={budgeted})"
            );

            let mut lim_col = runner
                .run_view_columnar(&tenant, union_view.clone(), limited_filters)
                .await
                .expect("limited union columnar")
                .expect("columnar supported");
            let mut lim_col_rows = 0usize;
            while let Some(b) = lim_col.next().await {
                lim_col_rows += b.expect("limited batch ok").num_rows();
            }
            assert_eq!(lim_col_rows, 3);
            assert_eq!(
                current_pid(&pool).await,
                baseline_pid,
                "portal-limited union run_view_columnar must reuse pooled session (budgeted={budgeted})"
            );

            // 4. `limit: Some(0)` returns 0 rows cleanly and reuses the session.
            let zero_filters = ViewFilters {
                limit: Some(0),
                ..Default::default()
            };
            let mut zero_stream = runner
                .run_view(&tenant, union_view.clone(), zero_filters.clone())
                .await
                .expect("zero-limit union run_view");
            assert!(zero_stream.next().await.is_none());
            let mut zero_col = runner
                .run_view_columnar(&tenant, union_view.clone(), zero_filters)
                .await
                .expect("zero-limit union columnar")
                .expect("columnar supported");
            assert!(zero_col.next().await.is_none());
            assert_eq!(
                current_pid(&pool).await,
                baseline_pid,
                "zero-limit view must reuse pooled session (budgeted={budgeted})"
            );

            // 5. Full `for_export_job` reuses the pooled session.
            let export_runner = runner.for_export_job().expect("export runner");
            let mut exp_stream = export_runner
                .run_view(&tenant, simple_patient_view(), ViewFilters::default())
                .await
                .expect("clean export run_view");
            let mut exp_rows = 0usize;
            while let Some(r) = exp_stream.next().await {
                r.expect("export row ok");
                exp_rows += 1;
            }
            assert_eq!(exp_rows, 10);
            assert_eq!(
                current_pid(&pool).await,
                baseline_pid,
                "clean for_export_job must reuse pooled session (budgeted={budgeted})"
            );

            // 6. Export stopped cleanly at `limit` (on page 1) and dropped as
            //    soon as the last row arrives still rolls back and reuses the
            //    pooled session rather than losing a `closed()` race.
            let export_small = if budgeted {
                PgInDbRunner::new(pool.clone())
                    .with_statement_timeout(std::time::Duration::from_secs(30))
                    .with_export_page_size(2)
            } else {
                PgInDbRunner::new(pool.clone()).with_export_page_size(2)
            };
            let mut limited_export = export_small
                .run_view(
                    &tenant,
                    simple_patient_view(),
                    ViewFilters {
                        limit: Some(2),
                        ..Default::default()
                    },
                )
                .await
                .expect("limited small-page export run_view");
            let r1 = limited_export
                .next()
                .await
                .expect("row 1")
                .expect("row 1 ok");
            let r2 = limited_export
                .next()
                .await
                .expect("row 2")
                .expect("row 2 ok");
            assert!(r1.get("id").is_some() && r2.get("id").is_some());
            drop(limited_export);
            assert_eq!(
                current_pid(&pool).await,
                baseline_pid,
                "export stopped at limit must roll back and reuse session (budgeted={budgeted})"
            );
        }

        // 7. A budgeted view whose statement finishes with a PostgreSQL error
        //    (here `57014` statement_timeout) is already settled on the server:
        //    dropping the stream immediately upon receiving the error must
        //    still roll back and reuse `baseline_pid` instead of detaching.
        let names: Vec<Value> = (0..30)
            .map(|i| json!({"family": format!("f-{i}")}))
            .collect();
        let telecoms: Vec<Value> = (0..30)
            .map(|i| json!({"value": format!("t-{i}")}))
            .collect();
        let addrs: Vec<Value> = (0..30).map(|i| json!({"city": format!("c-{i}")})).collect();
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "p-reuse-timeout",
                    "name": names,
                    "telecom": telecoms,
                    "address": addrs,
                }),
                FhirVersion::default_enabled(),
            )
            .await
            .expect("seed timeout patient");
        let tight_runner = PgInDbRunner::new(pool.clone())
            .with_statement_timeout(std::time::Duration::from_millis(5));
        let slow_view = json!({
            "resourceType": "ViewDefinition",
            "status": "active",
            "resource": "Patient",
            "select": [
                {"forEach": "name", "column": [{"name": "a", "path": "family", "type": "string"}]},
                {"forEach": "telecom", "column": [{"name": "b", "path": "value", "type": "string"}]},
                {"forEach": "address", "column": [{"name": "c", "path": "city", "type": "string"}]}
            ]
        });
        let mut timed_out = tight_runner
            .run_view(&tenant, slow_view, ViewFilters::default())
            .await
            .expect("start timed-out view");
        let first_err = timed_out
            .next()
            .await
            .expect("expected timeout error item")
            .expect_err("expected SofError::Timeout");
        assert!(
            matches!(
                first_err,
                helios_persistence::core::sof_runner::SofError::Timeout(_)
            ),
            "expected SofError::Timeout, got {first_err:?}"
        );
        // Drop immediately so `batcher.closed()` is ready before rollback runs.
        drop(timed_out);
        assert_eq!(
            current_pid(&pool).await,
            baseline_pid,
            "settled budgeted DB error must roll back cleanly and reuse pooled session"
        );
    }
}

/// #1752: the export reader (`SofRunner::for_export_job`) reads a view in
/// keyset pages over `id COLLATE "C"` instead of one `ORDER BY last_updated`
/// statement. Each test builds its own container and a runner with a tiny
/// page size so a handful of resources spans many pages.
mod export_paging {
    use std::collections::BTreeMap;

    use futures::StreamExt;
    use helios_fhir::FhirVersion;
    use helios_persistence::backends::postgres::{PostgresBackend, PostgresConfig};
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::core::sof_runner::{SofRunner, ViewFilters};
    use helios_persistence::sof::postgres::PgInDbRunner;
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use serde_json::{Value, json};
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::postgres::Postgres;

    struct Fixture {
        backend: PostgresBackend,
        pool: deadpool_postgres::Pool,
        observer: tokio_postgres::Client,
        _connection: tokio::task::JoinHandle<()>,
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    /// A dedicated PostgreSQL with `pg_stat_statements`, a backend, a pool for
    /// the paged runner and a raw observer connection.
    async fn start() -> Fixture {
        let container = super::container_cleanup::with_cleanup_label(
            Postgres::default()
                .with_tag("16-alpine")
                .with_label(
                    "github.run_id",
                    std::env::var("GITHUB_RUN_ID").unwrap_or_default(),
                )
                .with_cmd([
                    "postgres",
                    "-c",
                    "fsync=off",
                    "-c",
                    "shared_preload_libraries=pg_stat_statements",
                    "-c",
                    "compute_query_id=on",
                ]),
        )
        .start()
        .await
        .expect("start export paging PostgreSQL");
        let host = container.get_host().await.unwrap().to_string();
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let backend = PostgresBackend::new(PostgresConfig {
            host: host.clone(),
            port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            data_dir: Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        })
        .await
        .expect("create backend");
        backend.init_schema().await.expect("initialize schema");

        let mut pool_config = deadpool_postgres::Config::new();
        pool_config.host = Some(host.clone());
        pool_config.port = Some(port);
        pool_config.user = Some("postgres".into());
        pool_config.password = Some("postgres".into());
        pool_config.dbname = Some("postgres".into());
        let pool = pool_config
            .create_pool(
                Some(deadpool_postgres::Runtime::Tokio1),
                tokio_postgres::NoTls,
            )
            .expect("create export pool");

        let mut config = tokio_postgres::Config::new();
        config
            .host(&host)
            .port(port)
            .user("postgres")
            .password("postgres")
            .dbname("postgres");
        let (observer, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
        let handle = tokio::spawn(async move {
            connection.await.expect("observer connection");
        });
        observer
            .batch_execute("CREATE EXTENSION pg_stat_statements")
            .await
            .unwrap();
        Fixture {
            backend,
            pool,
            observer,
            _connection: handle,
            _container: container,
        }
    }

    /// #2577: a SQL query's statement budget governs the view's statement on
    /// PostgreSQL. It lifts a shorter session `statement_timeout` (the pool's
    /// `HFS_PG_STATEMENT_TIMEOUT_MS`) and cuts a longer one; a statement the
    /// server stops at either ends the view as `SofError::Timeout`, not as a
    /// backend fault; and the session value is untouched afterwards.
    #[tokio::test]
    async fn statement_budget_governs_the_view_statement() {
        use helios_persistence::core::sof_runner::SofError;
        use std::time::Duration;

        const ROWS: i32 = 300_000;
        let fx = start().await;
        let tenant = tenant();
        fx.observer
            .execute(
                "INSERT INTO resources (tenant_id, resource_type, id, version_id, data, last_updated)
                 SELECT $1, 'Observation', md5(g::text) || g::text, '1',
                        jsonb_build_object('resourceType','Observation','id',md5(g::text) || g::text,'status','final'),
                        now()
                 FROM generate_series(1, $2::int) g",
                &[&tenant.tenant_id().as_str(), &ROWS],
            )
            .await
            .expect("seed observations");
        // Connections the pool opens from here on carry a session timeout no
        // read of the type fits in; the observer, already connected, does not.
        fx.observer
            .batch_execute("ALTER ROLE postgres SET statement_timeout = '50ms'")
            .await
            .expect("set the session statement timeout");
        let view = json!({"resourceType":"ViewDefinition","resource":"Observation",
            "select":[{"column":[{"path":"id","name":"id"},{"path":"status","name":"status"}]}]});

        async fn read(
            runner: &dyn SofRunner,
            tenant: &TenantContext,
            view: &Value,
        ) -> (usize, Option<SofError>) {
            let mut stream = match runner
                .run_view(tenant, view.clone(), ViewFilters::default())
                .await
            {
                Ok(stream) => stream,
                Err(e) => return (0, Some(e)),
            };
            let mut rows = 0usize;
            while let Some(row) = stream.next().await {
                match row {
                    Ok(_) => rows += 1,
                    Err(e) => return (rows, Some(e)),
                }
            }
            (rows, None)
        }

        // No budget: the session timeout stops the statement, and it is
        // reported as a timeout.
        let unbudgeted = PgInDbRunner::new(fx.pool.clone());
        let (_, failure) = read(&unbudgeted, &tenant, &view).await;
        assert!(
            matches!(failure, Some(SofError::Timeout(_))),
            "the session statement timeout must end the view as a timeout, got {failure:?}"
        );

        // A budget above the session timeout lifts it for the view's statement.
        let generous = SofRunner::with_statement_timeout(&unbudgeted, Duration::from_secs(60))
            .expect("the PostgreSQL runner takes a statement budget");
        let (rows, failure) = read(generous.as_ref(), &tenant, &view).await;
        assert!(
            failure.is_none(),
            "a 60 s budget must outlive the read: {failure:?}"
        );
        assert_eq!(rows, ROWS as usize);

        // A budget below the session timeout cuts the statement at the budget.
        let tight = SofRunner::with_statement_timeout(&unbudgeted, Duration::from_millis(1))
            .expect("the PostgreSQL runner takes a statement budget");
        let (_, failure) = read(tight.as_ref(), &tenant, &view).await;
        assert!(
            matches!(failure, Some(SofError::Timeout(_))),
            "a 1 ms budget must end the view as a timeout, got {failure:?}"
        );

        // The budget was local to each view's transaction: the pool's
        // connections still carry the session value.
        let client = fx.pool.get().await.expect("pool connection");
        let session: String = client
            .query_one("SHOW statement_timeout", &[])
            .await
            .expect("show statement_timeout")
            .get(0);
        assert_eq!(session, "50ms", "the budget leaked into the session");
    }

    fn tenant() -> TenantContext {
        TenantContext::new(
            TenantId::new(format!("sof_pg_export_{}", uuid::Uuid::new_v4().simple())),
            TenantPermissions::full_access(),
        )
    }

    /// Ids whose bytewise order differs from a locale-aware one (uppercase
    /// sorts before lowercase under `COLLATE "C"`), created in scrambled order.
    fn scrambled_ids(count: usize) -> Vec<String> {
        (0..count)
            .map(|i| {
                let letter = if i % 2 == 0 { 'b' } else { 'B' };
                format!("p-{letter}{:03}", (i * 7) % count)
            })
            .collect()
    }

    async fn seed(backend: &PostgresBackend, tenant: &TenantContext, ids: &[String]) {
        for (i, id) in ids.iter().enumerate() {
            let names: Vec<Value> = (0..(i % 3) + 1)
                .map(|n| json!({"family": format!("F{i}-{n}"), "given": [format!("G{i}")]}))
                .collect();
            backend
                .create(
                    tenant,
                    "Patient",
                    json!({"resourceType":"Patient","id":id,"gender":"female",
                        "birthDate":"1990-01-01","name":names}),
                    FhirVersion::R4,
                )
                .await
                .expect("seed patient");
        }
    }

    async fn run(runner: &dyn SofRunner, tenant: &TenantContext, view: &Value) -> Vec<Value> {
        let mut stream = runner
            .run_view(tenant, view.clone(), ViewFilters::default())
            .await
            .expect("run_view");
        let mut rows = Vec::new();
        while let Some(row) = stream.next().await {
            rows.push(row.expect("row must succeed"));
        }
        rows
    }

    fn views() -> Vec<(&'static str, Value)> {
        vec![
            (
                "flat",
                json!({"resourceType":"ViewDefinition","resource":"Patient",
                    "select":[{"column":[{"path":"id","name":"id"},
                        {"path":"gender","name":"gender"}]}]}),
            ),
            (
                "foreach",
                json!({"resourceType":"ViewDefinition","resource":"Patient",
                    "select":[{"column":[{"path":"id","name":"id"}]},
                        {"forEach":"name","column":[{"path":"family","name":"family"}]}]}),
            ),
            (
                "unionall",
                json!({"resourceType":"ViewDefinition","resource":"Patient",
                "select":[{"unionAll":[
                    {"column":[{"path":"id","name":"id"},{"path":"gender","name":"v"}]},
                    {"column":[{"path":"id","name":"id"},{"path":"birthDate","name":"v"}]}
                ]}]}),
            ),
        ]
    }

    fn multiset(rows: &[Value]) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for row in rows {
            *counts.entry(row.to_string()).or_default() += 1;
        }
        counts
    }

    #[tokio::test]
    async fn export_paging_matches_unlimited_run_in_bytewise_id_order() {
        let fx = start().await;
        let tenant = tenant();
        let ids = scrambled_ids(23);
        seed(&fx.backend, &tenant, &ids).await;
        let plain = fx.backend.sof_runner().unwrap();
        // 23 resources at 4 per page: six pages, the last one short.
        let paged = PgInDbRunner::new(fx.pool.clone()).with_export_page_size(4);
        // The default hook also yields a paging runner.
        assert!(plain.for_export_job().is_some());

        let mut sorted = ids.clone();
        sorted.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));

        for (name, view) in views() {
            let expected = run(plain.as_ref(), &tenant, &view).await;
            let actual = run(&paged, &tenant, &view).await;
            assert!(!expected.is_empty(), "{name}: fixture must produce rows");
            assert_eq!(
                multiset(&actual),
                multiset(&expected),
                "{name}: paged export must return the same rows as the unlimited run"
            );
            if name == "unionall" {
                // Union views are unordered; global order is not part of
                // the contract, only the multiset.
                continue;
            }
            let got: Vec<&str> = actual.iter().map(|r| r["id"].as_str().unwrap()).collect();
            // Non-decreasing bytewise ids, and each resource's rows contiguous
            // (a resource is never split across a page boundary or revisited).
            assert!(
                got.windows(2).all(|w| w[0].as_bytes() <= w[1].as_bytes()),
                "{name}: rows must come out in bytewise id order: {got:?}"
            );
            let mut distinct = got.clone();
            distinct.dedup();
            assert_eq!(distinct, sorted, "{name}: each resource appears in one run");
            // Within a resource the row sequence equals the unlimited run's.
            for id in &sorted {
                let rows_of = |rows: &[Value]| -> Vec<Value> {
                    rows.iter()
                        .filter(|r| r["id"].as_str() == Some(id.as_str()))
                        .cloned()
                        .collect()
                };
                assert_eq!(rows_of(&actual), rows_of(&expected), "{name}: {id}");
            }
        }
    }

    /// #1752 reproduction: the same view over a large type, under a tight
    /// `statement_timeout`. The unpaged runner (what an export used before the
    /// fix) sorts the whole type before its first row and is cancelled; the
    /// paged export runner finishes. Heavy (1M rows), so run on demand:
    /// `cargo test -p helios-persistence --features postgres --test
    /// sof_pg_runner export_paging_large_type -- --ignored`.
    #[tokio::test]
    #[ignore = "seeds 1M rows; run on demand to reproduce #1752"]
    async fn export_paging_large_type_survives_a_statement_timeout_the_unpaged_read_does_not() {
        const ROWS: usize = 1_000_000;
        let fx = start().await;
        let tenant = tenant();
        fx.observer
            .execute(
                "INSERT INTO resources (tenant_id, resource_type, id, version_id, data, last_updated)
                 SELECT $1, 'Observation', md5(g::text) || g::text, '1',
                        jsonb_build_object('resourceType','Observation','id',md5(g::text) || g::text,'status','final'),
                        now() - (random() * 1e7 || ' seconds')::interval
                 FROM generate_series(1, $2::int) g",
                &[&tenant.tenant_id().as_str(), &(ROWS as i32)],
            )
            .await
            .expect("seed observations");
        fx.observer
            .batch_execute("VACUUM ANALYZE resources")
            .await
            .unwrap();
        // New connections (the pool has made none yet) inherit the timeout.
        fx.observer
            .batch_execute("ALTER DATABASE postgres SET statement_timeout = '200ms'")
            .await
            .unwrap();

        let view = json!({"resourceType":"ViewDefinition","resource":"Observation",
            "select":[{"column":[{"path":"id","name":"id"},{"path":"status","name":"status"}]}]});

        // Before the fix: one statement ordered by (last_updated, id).
        let unpaged = PgInDbRunner::new(fx.pool.clone());
        let mut stream = unpaged
            .run_view(&tenant, view.clone(), ViewFilters::default())
            .await
            .expect("run_view starts");
        let mut failure = None;
        while let Some(row) = stream.next().await {
            if let Err(e) = row {
                failure = Some(e.to_string());
                break;
            }
        }
        let failure = failure.expect("the unpaged read must hit the statement timeout");
        assert!(
            failure.contains("statement timeout"),
            "expected a statement timeout, got: {failure}"
        );

        // After the fix: the export runner reads the same view in id pages.
        let paged = unpaged
            .for_export_job()
            .expect("PostgreSQL provides a paged export runner");
        let mut stream = paged
            .run_view(&tenant, view, ViewFilters::default())
            .await
            .expect("paged run_view starts");
        let mut count = 0usize;
        while let Some(row) = stream.next().await {
            row.expect("every page stays inside the statement timeout");
            count += 1;
        }
        assert_eq!(count, ROWS);
    }

    #[tokio::test]
    async fn export_paging_honours_the_row_limit_across_pages() {
        let fx = start().await;
        let tenant = tenant();
        seed(&fx.backend, &tenant, &scrambled_ids(12)).await;
        let paged = PgInDbRunner::new(fx.pool.clone()).with_export_page_size(3);
        let (_, view) = views().remove(1);
        let all = run(&paged, &tenant, &view).await;
        let mut stream = paged
            .run_view(
                &tenant,
                view,
                ViewFilters {
                    limit: Some(7),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut limited = Vec::new();
        while let Some(row) = stream.next().await {
            limited.push(row.unwrap());
        }
        assert_eq!(limited, all[..7]);
    }

    #[tokio::test]
    async fn export_paging_statements_never_sort_by_last_updated_and_stop_on_drop() {
        let fx = start().await;
        let tenant = tenant();
        // More rows than the channel buffer (256) so a producer whose receiver
        // is gone is observable: it must stop instead of reading every page.
        let ids = scrambled_ids(400);
        seed(&fx.backend, &tenant, &ids).await;
        let paged = PgInDbRunner::new(fx.pool.clone()).with_export_page_size(5);

        let alias = format!("sof_pg_export_{}", uuid::Uuid::new_v4().simple());
        let full_view = json!({"resourceType":"ViewDefinition","resource":"Patient",
            "select":[{"column":[{"path":"id","name":alias}]}]});
        let rows = run(&paged, &tenant, &full_view).await;
        assert_eq!(rows.len(), 400);

        let pattern = format!("%\"{alias}\"%");
        let fetch = || async {
            fx.observer
                .query(
                    "SELECT query, calls FROM pg_stat_statements \
                     WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                     AND toplevel AND query LIKE $1",
                    &[&pattern],
                )
                .await
                .unwrap()
                .iter()
                .map(|r| (r.get::<_, String>(0), r.get::<_, i64>(1)))
                .collect::<Vec<_>>()
        };
        let mut statements = Vec::new();
        for _ in 0..20 {
            statements = fetch().await;
            if statements.iter().map(|(_, c)| *c).sum::<i64>() >= 80 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!statements.is_empty(), "page statement must be recorded");
        for (sql, _) in &statements {
            assert!(
                !sql.contains("ORDER BY r.last_updated")
                    && !sql.contains("ORDER BY res.last_updated"),
                "export must not sort by last_updated: {sql}"
            );
            assert!(
                sql.contains("ORDER BY r.id COLLATE \"C\"")
                    || sql.contains("ORDER BY res.id COLLATE \"C\""),
                "page must be served in id order: {sql}"
            );
        }
        let full_calls: i64 = statements.iter().map(|(_, c)| *c).sum();
        assert!(
            full_calls >= 80,
            "400 resources at 5 per page need at least 80 page statements, saw {full_calls}"
        );

        // Drop the stream after the first row: the producer must stop soon.
        let alias2 = format!("{alias}_dropped");
        let view2 = json!({"resourceType":"ViewDefinition","resource":"Patient",
            "select":[{"column":[{"path":"id","name":alias2}]}]});
        let mut stream = paged
            .run_view(&tenant, view2, ViewFilters::default())
            .await
            .unwrap();
        stream.next().await.expect("first row").expect("row ok");
        drop(stream);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let pattern2 = format!("%\"{alias2}\"%");
        let active: i64 = fx
            .observer
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                 AND pid <> pg_backend_pid() AND state = 'active' AND query LIKE $1",
                &[&pattern2],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(active, 0, "no page statement may keep running after drop");
        let dropped_calls: i64 = fx
            .observer
            .query(
                "SELECT calls FROM pg_stat_statements \
                 WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                 AND toplevel AND query LIKE $1",
                &[&pattern2],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<_, i64>(0))
            .sum();
        assert!(
            dropped_calls < 80,
            "a dropped export must not read every page; saw {dropped_calls} of 80"
        );
    }
}

#[cfg(feature = "R4")]
mod total_order_acceptance {
    use super::sof_prefix_matrix as matrix;
    use futures::StreamExt;
    use helios_persistence::backends::postgres::{PostgresBackend, PostgresConfig};
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::core::sof_runner::{SofError, SofRunner, ViewFilters};
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use testcontainers::{ImageExt, runners::AsyncRunner};
    use testcontainers_modules::postgres::Postgres;

    struct MatrixPg {
        host: String,
        port: u16,
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    impl MatrixPg {
        async fn start() -> Self {
            let container = super::container_cleanup::with_cleanup_label(
                Postgres::default()
                    .with_tag("16-alpine")
                    .with_shm_size(512 * 1024 * 1024)
                    .with_cmd([
                        "postgres",
                        "-c",
                        "autovacuum=off",
                        "-c",
                        "fsync=off",
                        "-c",
                        "synchronous_commit=off",
                        "-c",
                        "full_page_writes=off",
                        "-c",
                        "jit=off",
                    ]),
            )
            .start()
            .await
            .expect("start isolated PG16 matrix");
            Self {
                host: container.get_host().await.unwrap().to_string(),
                port: container.get_host_port_ipv4(5432).await.unwrap(),
                _container: container,
            }
        }
        async fn backend(&self, cache: &str) -> PostgresBackend {
            let config:PostgresConfig=serde_json::from_value(json!({"host":self.host,"port":self.port,"dbname":"postgres",
                "user":"postgres","password":"postgres","max_connections":3,"plan_cache_mode":cache,
                "data_dir":std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")})).unwrap();
            PostgresBackend::new(config)
                .await
                .expect("create fresh matrix pool")
        }
        async fn admin(&self) -> (tokio_postgres::Client, tokio::task::JoinHandle<()>) {
            let mut config = tokio_postgres::Config::new();
            config
                .host(&self.host)
                .port(self.port)
                .dbname("postgres")
                .user("postgres")
                .password("postgres");
            let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
            (
                client,
                tokio::spawn(async move { connection.await.expect("matrix admin connection") }),
            )
        }
    }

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

    async fn seed(client: &tokio_postgres::Client, fixture: &[matrix::FixtureResource]) {
        let types: Vec<String> = fixture.iter().map(|r| r.resource_type.into()).collect();
        let ids: Vec<_> = fixture.iter().map(|r| r.id.clone()).collect();
        let data: Vec<_> = fixture.iter().map(|r| r.data.clone()).collect();
        let at: Vec<_> = fixture.iter().map(|r| r.last_updated).collect();
        let deleted: Vec<_> = fixture.iter().map(|r| r.deleted).collect();
        let count=client.execute("INSERT INTO resources (tenant_id,resource_type,id,version_id,data,last_updated,is_deleted,deleted_at) SELECT 'total_order',t,i,'1',d,ts,del,CASE WHEN del THEN ts END FROM unnest($1::text[],$2::text[],$3::jsonb[],$4::timestamptz[],$5::bool[]) WITH ORDINALITY u(t,i,d,ts,del,ord) ORDER BY ord",
            &[&types,&ids,&data,&at,&deleted]).await.unwrap();
        assert_eq!(count as usize, fixture.len());
        client.execute("INSERT INTO resources (tenant_id,resource_type,id,version_id,data,last_updated,is_deleted,deleted_at) SELECT 'other',resource_type,id,version_id,data,last_updated,is_deleted,deleted_at FROM resources WHERE tenant_id='total_order'",&[]).await.unwrap();
        let noise = json!({"resourceType":"Group","id":"g-other","type":"person","actual":true,"member":[{"entity":{"reference":"Patient/p-large"}}]});
        client.execute("INSERT INTO resources (tenant_id,resource_type,id,version_id,data,last_updated,is_deleted) VALUES ('other','Group','g-other','1',$1,$2,false)",&[&noise,&matrix::base_timestamp()]).await.unwrap();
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

    async fn effective(client: &tokio_postgres::Client) -> BTreeMap<String, String> {
        let names: Vec<String> = matrix::WATCHED_SETTINGS
            .iter()
            .map(|name| (*name).into())
            .collect();
        client
            .query(
                "SELECT n,current_setting(n) FROM unnest($1::text[]) n",
                &[&names],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    }

    #[tokio::test]
    async fn total_order_pg_fourteen_planner_conditions_use_fixed_evaluator_oracle() {
        let fixture = matrix::fixture();
        let cases = matrix::ordering_cases();
        // Independent evaluator expectations, fixed before every SQL call.
        let oracle: Vec<_> = cases
            .iter()
            .map(|c| matrix::evaluator_oracle(&c.view, &fixture, &c.filters))
            .collect();
        let pg = MatrixPg::start().await;
        let initial = pg.backend("force_custom_plan").await;
        initial.init_schema().await.unwrap();
        let (admin, admin_task) = pg.admin().await;
        assert_eq!(
            admin
                .query_one("SHOW autovacuum", &[])
                .await
                .unwrap()
                .get::<_, String>(0),
            "off"
        );
        seed(&admin, &fixture).await;
        let defaults = effective(&initial.get_client().await.unwrap()).await;
        drop(initial);
        let conditions = matrix::planner_conditions();
        assert_eq!(conditions.len(), 14);
        for (index, condition) in conditions.iter().enumerate() {
            admin
                .batch_execute("ALTER DATABASE postgres RESET ALL")
                .await
                .unwrap();
            for (name, value) in condition.settings {
                admin
                    .batch_execute(&format!("ALTER DATABASE postgres SET {name} = '{value}'"))
                    .await
                    .unwrap();
            }
            // Backend startup options take precedence over database settings.
            admin
                .batch_execute(&format!(
                    "ALTER DATABASE postgres SET plan_cache_mode = '{}'",
                    condition.plan_cache_mode
                ))
                .await
                .unwrap();
            if condition.analyze_first {
                admin.batch_execute("ANALYZE resources").await.unwrap();
            }
            let tuples: i64 = admin
                .query_one(
                    "SELECT reltuples::bigint FROM pg_class WHERE oid='resources'::regclass",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(
                tuples >= 0,
                index >= 1,
                "{} statistics must not be created by autovacuum",
                condition.name
            );
            let backend = pg.backend(condition.plan_cache_mode).await;
            // Exhaust all pool slots to check each effective connection.
            let mut clients = Vec::new();
            for _ in 0..3 {
                clients.push(backend.get_client().await.unwrap());
            }
            for client in &clients {
                let observed = effective(client).await;
                for name in matrix::WATCHED_SETTINGS {
                    let expected = if name == "plan_cache_mode" {
                        condition.plan_cache_mode
                    } else {
                        condition
                            .settings
                            .iter()
                            .find(|(key, _)| *key == name)
                            .map_or(defaults[name].as_str(), |(_, value)| *value)
                    };
                    assert_eq!(
                        observed[name], expected,
                        "{} effective/reset {name}",
                        condition.name
                    );
                }
            }
            drop(clients);
            let runner = backend.sof_runner().unwrap();
            for (case, expected) in cases.iter().zip(&oracle) {
                check_case(runner.as_ref(), case, expected, condition.name).await;
            }
            println!(
                "PG condition {}: {} fixed oracles, six executions each",
                condition.name,
                cases.len()
            );
            drop(runner);
            drop(backend);
        }
        admin
            .batch_execute("ALTER DATABASE postgres RESET ALL")
            .await
            .unwrap();
        admin_task.abort();
    }

    #[tokio::test]
    async fn total_order_pg_exact_152_fixture_before_and_after_analyze() {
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
        let pg = MatrixPg::start().await;
        let backend = pg.backend("force_custom_plan").await;
        backend.init_schema().await.unwrap();
        let (admin, task) = pg.admin().await;
        seed(&admin, &fixture).await;
        for analyze in [false, true] {
            if analyze {
                admin.batch_execute("ANALYZE resources").await.unwrap();
            }
            let backend = pg.backend("force_custom_plan").await;
            let runner = backend.sof_runner().unwrap();
            for (case, expected) in cases.iter().zip(&oracle) {
                check_case(
                    runner.as_ref(),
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
        task.abort();
    }

    #[tokio::test]
    async fn total_order_pg_cells_preserve_objects_strings_and_legacy_multisets_with_debug_parallel()
     {
        let fixture = matrix::cell_fixture();
        let cases = matrix::cell_cases();
        let oracle: Vec<_> = cases
            .iter()
            .map(|(_, _, view, _)| {
                matrix::evaluator_oracle(view, &fixture, &ViewFilters::default())
            })
            .collect();
        let pg = MatrixPg::start().await;
        let initial = pg.backend("force_custom_plan").await;
        initial.init_schema().await.unwrap();
        let (admin, task) = pg.admin().await;
        seed(&admin, &fixture).await;
        drop(initial);
        for parallel in ["off", "on"] {
            admin
                .batch_execute("ALTER DATABASE postgres RESET ALL")
                .await
                .unwrap();
            admin
                .batch_execute(&format!(
                    "ALTER DATABASE postgres SET debug_parallel_query='{parallel}'"
                ))
                .await
                .unwrap();
            let backend = pg.backend("force_custom_plan").await;
            let mut clients = Vec::new();
            for _ in 0..3 {
                clients.push(backend.get_client().await.unwrap());
            }
            for client in &clients {
                assert_eq!(
                    client
                        .query_one("SHOW debug_parallel_query", &[])
                        .await
                        .unwrap()
                        .get::<_, String>(0),
                    parallel
                );
            }
            drop(clients);
            let runner = backend.sof_runner().unwrap();
            for ((name, view, _, ordered), expected) in cases.iter().zip(&oracle) {
                let actual = rows(runner.as_ref(), view.clone(), ViewFilters::default()).await;
                if *ordered {
                    matrix::assert_ordered(&actual, expected, name);
                } else {
                    matrix::assert_multiset_strict(&actual, expected, name);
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
        admin
            .batch_execute("ALTER DATABASE postgres RESET ALL")
            .await
            .unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn total_order_pg_literals_group_isolation_and_nul_validation() {
        let fixture = matrix::fixture();
        let anchor =
            "res.tenant_id = $1\n  AND res.resource_type = $2\n  AND res.is_deleted = false";
        let view = matrix::patient_view(
            json!([{"column":[{"path":"id","name":"id"},{"path":"'resources r'","name":"literal"},
            {"path":format!("'{anchor}'"),"name":"anchor"}]}]),
        );
        let filters = ViewFilters {
            patient: vec!["Patient/p-large".into()],
            since: Some(matrix::base_timestamp()),
            ..Default::default()
        };
        let expected = matrix::evaluator_oracle(&view, &fixture, &filters);
        let pg = MatrixPg::start().await;
        let backend = pg.backend("force_custom_plan").await;
        backend.init_schema().await.unwrap();
        let (admin, task) = pg.admin().await;
        seed(&admin, &fixture).await;
        let runner = backend.sof_runner().unwrap();
        matrix::assert_ordered(
            &rows(runner.as_ref(), view.clone(), filters).await,
            &expected,
            "literal anchors survive filters",
        );
        for group in ["Group/g-other", "Group/g-deleted", "Group/unknown"] {
            assert!(
                rows(
                    runner.as_ref(),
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
        task.abort();
    }

    #[tokio::test]
    async fn every_write_path_preserves_data_id_invariant_on_postgres() {
        let pg = MatrixPg::start().await;
        let backend = pg.backend("force_custom_plan").await;
        backend.init_schema().await.unwrap();
        let tenant = TenantContext::new(
            TenantId::new("pg-id-invariant"),
            TenantPermissions::full_access(),
        );
        let runner = backend.sof_runner().expect("in-DB runner");
        super::sof_id_invariant::run_id_invariant_suite(&backend, runner.as_ref(), &tenant).await;

        let (admin, task) = pg.admin().await;
        let mismatches: i64 = admin
            .query_one(
                "SELECT count(*) FROM resources \
                 WHERE tenant_id = $1 AND NOT is_deleted AND (data->>'id' IS DISTINCT FROM id)",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .expect("query mismatches")
            .get(0);
        assert_eq!(
            mismatches, 0,
            "every live PG row must satisfy data->>'id' == id"
        );
        task.abort();
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn postgres_search_index_prefilter_and_pending_index_fallback() {
        use futures::StreamExt;
        use helios_fhir::FhirVersion;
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
        use std::sync::{Arc, Once};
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
        let logged_count = |tenant: &str, needle: &str| -> usize {
            let buf = tracing_test::internal::global_buf().lock().unwrap();
            String::from_utf8_lossy(&buf)
                .lines()
                .filter(|l| l.contains(tenant) && l.contains(needle))
                .count()
        };

        let pg = MatrixPg::start().await;
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let base_config = PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            data_dir: Some(data_dir.clone()),
            ..Default::default()
        };
        let backend = PostgresBackend::new(base_config.clone())
            .await
            .expect("create pg backend");
        backend.init_schema().await.expect("init schema");

        let tenant_name = format!("pg-prefilter-{}", uuid::Uuid::new_v4());
        let tenant = TenantContext::new(
            TenantId::new(&tenant_name),
            TenantPermissions::full_access(),
        );
        let runner = backend.sof_runner().expect("pg sof runner");

        // Seed indexed observations:
        // - obs-rare-1, obs-rare-2: first coding is 5905-5 (match both W3 and W5)
        // - obs-second-coding: second coding is 5905-5 (matches W3, NOT W5's first().code -> tests exact recheck)
        // - 30 noise observations with code 718-7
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
        for i in 0..30 {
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

        // 1. Complete index: prefilter applies, W3 returns 3 rows, W5 returns 2 rows
        //    (exact FHIRPath recheck drops obs-second-coding).
        #[cfg(feature = "test-utils")]
        {
            let plan_applied = backend
                .explain_sql_query(
                    FhirVersion::R4,
                    &tenant,
                    make_w5_query(
                        w5_view.clone(),
                        "SELECT id FROM obs WHERE code_code = '5905-5'",
                    ),
                )
                .await
                .expect("explain prefiltered");
            assert!(
                plan_applied.to_string().contains("ANY ("),
                "expected search_index prefilter ANY(...) in EXPLAIN plan: {plan_applied}"
            );
        }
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
        assert!(
            logged(&tenant_name, "candidate_ids=3"),
            "expected 3 candidate IDs from search_index"
        );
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
        // selective code filter directly in PostgreSQL dialect without mutating
        // `view.where`, still planning `ANY (...)` via `search_index`.
        let w5_plain_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"}
            ]}]
        });
        #[cfg(feature = "test-utils")]
        {
            let plan_plain_applied = backend
                .explain_sql_query(
                    FhirVersion::R4,
                    &tenant,
                    make_w5_query(
                        w5_plain_view.clone(),
                        "SELECT id FROM obs WHERE code_code = '5905-5'",
                    ),
                )
                .await
                .expect("explain plain single-table prefiltered");
            assert!(
                plan_plain_applied.to_string().contains("ANY ("),
                "expected search_index prefilter ANY(...) on unmutated single-table view: {plan_plain_applied}"
            );
        }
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
        // Zero-match code still returns exact aggregate count = 0.
        let none_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "(code.coding.first().code) = 'no-such-code'"}],
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let count_res = runner
            .run_sql_query(
                &tenant,
                make_w5_query(none_view, "SELECT count(*) AS n FROM obs"),
            )
            .await
            .expect("zero-match aggregate");
        assert_eq!(count_res.rows, vec![vec![Some(json!(0))]]);
        assert!(
            logged(&tenant_name, "candidate_ids=0"),
            "expected 0 candidate IDs for missing code"
        );

        // 2. Write an unindexed Observation with defer_search_indexing = true
        //    WITHOUT creating any bulk_manifests row. The atomic
        //    `search_index_dirty` ledger must immediately force a full-scan
        //    fallback (`reason="index_incomplete"`) so obs-unindexed is visible.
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

        // 2b. A clean `$reindex` rebuilds Observation and clears the pre-captured
        //     `search_index_dirty` snapshot, restoring `search_index_prefilter`
        //     with all 4 matching candidate IDs.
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
                .expect("start Observation reindex");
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
            "clean reindex must restore search_index_prefilter with candidate_ids=4"
        );

        // 3. Real bulk-submit manifest (status = 'processing', then completed +
        //    index_pending = TRUE for Observation) must fall back with index_pending.
        let submission = SubmissionId::generate("sof-prefilter-pending");
        backend
            .create_submission(&tenant, &submission, None)
            .await
            .expect("create submission");
        let manifest_id = backend
            .add_manifest(&tenant, &submission, Some("http://provider/m.json"), None)
            .await
            .expect("add manifest")
            .manifest_id;
        let worker = WorkerId::new("sof-prefilter-worker");
        let lease = backend
            .claim_next_manifest(&worker, Duration::from_secs(60))
            .await
            .expect("claim manifest")
            .expect("manifest claimable");
        assert_eq!(lease.manifest_id, manifest_id);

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
            "expected index_pending fallback during in-flight processing manifest"
        );

        backend
            .finish_manifest(&lease)
            .await
            .expect("finish manifest");
        backend
            .mark_manifest_index_pending(&lease, &["Observation".to_string()])
            .await
            .expect("mark index_pending");

        #[cfg(feature = "test-utils")]
        {
            let plan_pending = backend
                .explain_sql_query(
                    FhirVersion::R4,
                    &tenant,
                    make_w5_query(
                        w5_view.clone(),
                        "SELECT id FROM obs WHERE code_code = '5905-5'",
                    ),
                )
                .await
                .expect("explain under index_pending");
            assert!(
                !plan_pending.to_string().contains("ANY ("),
                "index_pending must suppress ANY(...) prefilter: {plan_pending}"
            );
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

        // Condition-only index_pending_types does NOT block Observation prefiltering.
        backend
            .mark_manifest_index_pending(&lease, &["Condition".to_string()])
            .await
            .expect("mark Condition only pending");
        assert_eq!(
            collect_ids(runner.clone(), tenant.clone(), w3_view.clone()).await,
            vec![
                "obs-rare-1",
                "obs-rare-2",
                "obs-second-coding",
                "obs-unindexed"
            ]
        );
        backend
            .clear_manifest_index_pending(&tenant, &manifest_id)
            .await
            .expect("clear Condition index_pending");

        // 4a. Default schema leaves `search_index_deferred_indexes` absent;
        //     once created lazily, a deferred `patient_export_index` row (on
        //     `resources`) must NOT disable the `search_index` prefilter (only
        //     `scope = 'search_index'` drops `search_index` value indexes).
        let (admin, task) = pg.admin().await;
        let table_exists: bool = admin
            .query_one(
                "SELECT to_regclass('search_index_deferred_indexes') IS NOT NULL",
                &[],
            )
            .await
            .expect("check deferred table absent on default schema")
            .get(0);
        assert!(
            !table_exists,
            "default schema must not eagerly create search_index_deferred_indexes"
        );
        admin
            .batch_execute(
                "CREATE TABLE search_index_deferred_indexes (
                     index_name TEXT PRIMARY KEY,
                     definition TEXT NOT NULL,
                     dropped_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                     scope TEXT NOT NULL DEFAULT 'search_index'
                 );
                 INSERT INTO search_index_deferred_indexes (index_name, definition, scope) \
                 VALUES ('idx_resources_patient_refs_v1', \
                         'CREATE INDEX idx_resources_patient_refs_v1 ON resources (id)', \
                         'patient_export_index') \
                 ON CONFLICT (index_name) DO NOTHING",
            )
            .await
            .expect("seed patient_export_index deferred marker");
        assert_eq!(
            collect_ids(runner.clone(), tenant.clone(), w3_view.clone()).await,
            vec![
                "obs-rare-1",
                "obs-rare-2",
                "obs-second-coding",
                "obs-unindexed"
            ]
        );
        assert_eq!(
            logged_count(&tenant_name, "reason=\"reindex_active\""),
            0,
            "patient_export_index defer row must not trigger reindex_active fallback"
        );
        admin
            .execute("DELETE FROM search_index_deferred_indexes", &[])
            .await
            .expect("clear patient_export_index deferred marker");

        // 4b. Active `search_index` bulk index rebuild (scope = 'search_index')
        //     falls back safely with reindex_active.
        admin
            .batch_execute(
                "INSERT INTO search_index_deferred_indexes (index_name, definition, scope) \
                 VALUES ('idx_search_token_code', 'CREATE INDEX idx_search_token_code ON search_index (id)', 'search_index') \
                 ON CONFLICT (index_name) DO NOTHING",
            )
            .await
            .expect("seed deferred index marker");
        assert_eq!(
            collect_ids(runner.clone(), tenant.clone(), w3_view.clone()).await,
            vec![
                "obs-rare-1",
                "obs-rare-2",
                "obs-second-coding",
                "obs-unindexed"
            ]
        );
        let reindex_active_after_4b = logged_count(&tenant_name, "reason=\"reindex_active\"");
        assert!(
            reindex_active_after_4b >= 1,
            "expected reindex_active fallback log for scope = 'search_index'"
        );

        // 4c. Legacy `search_index_deferred_indexes` without a `scope` column:
        //     every row belongs to `search_index` and must fall back safely with
        //     `reindex_active`.
        admin
            .batch_execute(
                "DROP TABLE search_index_deferred_indexes;
                 CREATE TABLE search_index_deferred_indexes (
                     index_name TEXT PRIMARY KEY,
                     definition TEXT NOT NULL,
                     dropped_at TIMESTAMPTZ NOT NULL DEFAULT now()
                 );
                 INSERT INTO search_index_deferred_indexes (index_name, definition) \
                 VALUES ('idx_search_token_code', 'CREATE INDEX idx_search_token_code ON search_index (id)');",
            )
            .await
            .expect("seed legacy deferred table without scope");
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
            logged_count(&tenant_name, "reason=\"reindex_active\"") > reindex_active_after_4b,
            "expected legacy search_index_deferred_indexes row without scope to trigger reindex_active fallback"
        );
        admin
            .execute("DROP TABLE search_index_deferred_indexes", &[])
            .await
            .expect("drop legacy deferred table");

        // 5. Common code exceeding default PREFILTER_MAX_IDS (2,000) falls back with exceeded_cap.
        admin
            .execute(
                "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name, value_token_code) \
                 SELECT $1, 'Observation', 'syn-' || g::text, 'code', 'cap-common' \
                 FROM generate_series(1, 2005) AS g",
                &[&tenant_name],
            )
            .await
            .expect("seed cap-common rows");
        let cap_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "(code.coding.first().code) = 'cap-common'"}],
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        assert!(
            collect_ids(runner.clone(), tenant.clone(), cap_view)
                .await
                .is_empty()
        );
        assert!(
            logged(&tenant_name, "reason=\"exceeded_cap\""),
            "expected exceeded_cap fallback log when >2000 candidates match"
        );

        // 6. Export-mode runner (`for_export_job()`) falls back with export_mode
        //    even when running a native SQL query.
        let export_runner = runner.for_export_job().expect("pg export runner");
        let export_res = export_runner
            .run_sql_query(
                &tenant,
                make_w5_query(
                    w5_view.clone(),
                    "SELECT id FROM obs WHERE code_code = '5905-5' ORDER BY id",
                ),
            )
            .await
            .expect("export-mode native query");
        assert_eq!(
            export_res.rows,
            vec![
                vec![Some(json!("obs-rare-1"))],
                vec![Some(json!("obs-rare-2"))],
                vec![Some(json!("obs-unindexed"))],
            ]
        );
        assert!(
            logged(&tenant_name, "reason=\"export_mode\""),
            "for_export_job() runner must suppress prefiltering with export_mode"
        );

        // 7. search_offloaded = true MUST fall back to full scan and log search_offloaded.
        let offloaded_backend = PostgresBackend::new(PostgresConfig {
            search_offloaded: true,
            ..base_config
        })
        .await
        .expect("create offloaded backend");
        let offloaded_runner = offloaded_backend.sof_runner().expect("offloaded runner");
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

        task.abort();
    }

    #[tokio::test]
    async fn test_pg_prefilter_clear_only_and_search_parameter_churn_require_full_reindex() {
        use futures::StreamExt;
        use helios_fhir::FhirVersion;
        use helios_persistence::search::{ReindexOperation, ReindexRequest, ReindexStatus};
        use serde_json::Value;
        use std::sync::{Arc, Once};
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

        let pg = MatrixPg::start().await;
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let backend = PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            data_dir: Some(data_dir),
            ..Default::default()
        })
        .await
        .expect("create pg backend");
        backend.init_schema().await.expect("init schema");

        let tenant_name = format!("pg-ledger-{}", uuid::Uuid::new_v4());
        let tenant = TenantContext::new(
            TenantId::new(&tenant_name),
            TenantPermissions::full_access(),
        );
        let runner = backend.sof_runner().expect("pg sof runner");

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
        let run_reindex =
            |backend: &PostgresBackend, tenant: &TenantContext, req: ReindexRequest| {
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
                        .expect("start reindex");
                    for _ in 0..200 {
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

        // Baseline: prefilter applies cleanly.
        assert_eq!(
            run_ids(runner.clone(), tenant.clone(), view.clone()).await,
            vec!["obs-1"]
        );
        assert!(logged(&tenant_name, "candidate_ids=1"));

        // A. `$reindex` with `clearOnly = true` wipes `search_index` and MUST
        //    mark `search_index_dirty`, so the view still returns `obs-1` instead
        //    of 0 rows.
        run_reindex(
            &backend,
            &tenant,
            ReindexRequest::for_types(vec!["Observation"]).clear_only(),
        )
        .await;
        assert_eq!(
            run_ids(runner.clone(), tenant.clone(), view.clone()).await,
            vec!["obs-1"],
            "clearOnly must fall back to full scan and still return obs-1"
        );
        assert!(logged(&tenant_name, "reason=\"index_incomplete\""));

        // Clean full reindex restores prefiltering.
        run_reindex(
            &backend,
            &tenant,
            ReindexRequest::for_types(vec!["Observation"]),
        )
        .await;
        assert_eq!(
            run_ids(runner.clone(), tenant.clone(), view.clone()).await,
            vec!["obs-1"]
        );

        // B. Historical SearchParameter churn: create a shadowing SP narrowing
        //    Observation.code, insert `obs-shadowed` (not indexed under code!),
        //    then DELETE the shadowing SP so the live registry looks normal again.
        //    The dirty ledger MUST keep prefiltering disabled until a full reindex.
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
            .expect("create shadowing SearchParameter");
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
        backend
            .delete(&tenant, "SearchParameter", "shadow-obs-code")
            .await
            .expect("delete shadowing SearchParameter");

        // Even after deleting the shadowing SP, obs-shadowed has no search_index
        // row for 5905-5, so the view MUST still fall back and return BOTH rows.
        assert_eq!(
            run_ids(runner.clone(), tenant.clone(), view.clone()).await,
            vec!["obs-1", "obs-shadowed"],
            "historical SearchParameter churn must keep falling back until full reindex"
        );

        // A clean full reindex rebuilds obs-shadowed and restores prefiltering with 2 candidates.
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
            "full reindex after SP churn must restore prefilter with candidate_ids=2"
        );
    }

    /// A database written before the `search_index_dirty` ledger existed has
    /// no record of what left its search index incomplete. Opened by this
    /// build, every tenant it already holds must read as incomplete (a full
    /// scan, every row) until a clean tenant-wide `$reindex`; a new database
    /// and a tenant created afterwards use the prefilter at once.
    #[tokio::test]
    async fn pg_prefilter_on_a_database_older_than_the_ledger_scans_until_a_clean_reindex() {
        use futures::StreamExt;
        use helios_fhir::FhirVersion;
        use helios_persistence::search::{
            ReindexCoverage, ReindexError, ReindexOperation, ReindexRequest, ReindexStatus,
            ReindexTarget,
        };
        use serde_json::Value;
        use std::sync::{Arc, Once};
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

        let pg = MatrixPg::start().await;
        let (admin, _admin_connection) = pg.admin().await;
        let open = || async {
            let backend = PostgresBackend::new(PostgresConfig {
                host: pg.host.clone(),
                port: pg.port,
                dbname: "postgres".into(),
                user: "postgres".into(),
                password: Some("postgres".into()),
                max_connections: 5,
                data_dir: Some(
                    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data"),
                ),
                ..Default::default()
            })
            .await
            .expect("create pg backend");
            backend.init_schema().await.expect("init schema");
            backend
        };
        let ledger = |tenant: String| {
            let admin = &admin;
            async move {
                admin
                    .query(
                        "SELECT resource_type FROM search_index_dirty \
                         WHERE tenant_id = $1 ORDER BY 1",
                        &[&tenant],
                    )
                    .await
                    .expect("read ledger")
                    .into_iter()
                    .map(|row| row.get::<_, String>(0))
                    .collect::<Vec<_>>()
            }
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

        let old_name = format!("pg-older-{}", uuid::Uuid::new_v4());
        let old_tenant =
            TenantContext::new(TenantId::new(&old_name), TenantPermissions::full_access());

        // 1. A new database: no marker, and the prefilter is used at once.
        {
            let backend = open().await;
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
            assert!(
                ledger(old_name.clone()).await.is_empty(),
                "a new database has no marker"
            );
            let runner = backend.sof_runner().expect("pg sof runner");
            assert_eq!(
                run_ids(runner, old_tenant.clone(), view.clone()).await,
                matching
            );
            assert!(
                logged(&old_name, "candidate_ids=10"),
                "a new database must use the prefilter"
            );
        }

        // 2. Put the database in the state an earlier build leaves after a
        //    `clearOnly` `$reindex`: the tenant's index rows are gone, and
        //    there is no ledger table to say so.
        let cleared = admin
            .execute(
                "DELETE FROM search_index WHERE tenant_id = $1",
                &[&old_name],
            )
            .await
            .expect("clear the tenant's index");
        assert!(cleared > 0, "the tenant had index rows to clear");
        admin
            .batch_execute("DROP TABLE search_index_dirty")
            .await
            .expect("drop the ledger");

        // 3. This build opens it: the tenant is marked, the run scans, and
        //    every row comes back.
        let backend = open().await;
        let runner = backend.sof_runner().expect("pg sof runner");
        assert_eq!(ledger(old_name.clone()).await, vec!["*"]);
        assert_eq!(
            run_ids(runner.clone(), old_tenant.clone(), view.clone()).await,
            matching,
            "an index left incomplete before the ledger existed must not hide rows"
        );
        assert!(logged(&old_name, "reason=\"index_incomplete\""));

        // Opening it again adds nothing: the table is there now.
        drop(runner);
        drop(backend);
        let backend = open().await;
        let runner = backend.sof_runner().expect("pg sof runner");
        assert_eq!(ledger(old_name.clone()).await, vec!["*"]);

        // A tenant first written after the upgrade is not held back.
        let new_name = format!("pg-newer-{}", uuid::Uuid::new_v4());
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
        assert!(ledger(new_name.clone()).await.is_empty());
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
            assert_eq!(ledger(old_name.clone()).await, vec!["*"], "{request:?}");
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
        assert_eq!(ledger(old_name.clone()).await, vec!["*"]);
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
            ledger(old_name.clone()).await.is_empty(),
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

    /// A transaction that updates resources with indexing deferred (the
    /// bulk-submit batch) records them in `search_index_dirty` as one row per
    /// resource type, carrying the earliest update time, not one row per
    /// updated resource.
    #[tokio::test]
    async fn pg_deferred_updates_write_one_ledger_row_per_type_per_transaction() {
        use helios_fhir::FhirVersion;
        use helios_persistence::core::transaction::{
            Transaction, TransactionOptions, TransactionProvider,
        };

        let pg = MatrixPg::start().await;
        let (admin, _admin_connection) = pg.admin().await;
        let backend = PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            data_dir: Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        })
        .await
        .expect("create pg backend");
        backend.init_schema().await.expect("init schema");
        let name = format!("pg-deferred-{}", uuid::Uuid::new_v4());
        let tenant = TenantContext::new(TenantId::new(&name), TenantPermissions::full_access());
        let observation = |i: usize, status: &str| {
            json!({
                "resourceType": "Observation",
                "id": format!("o{i}"),
                "status": status,
                "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}]}
            })
        };
        let patient = |i: usize, gender: &str| json!({"resourceType": "Patient", "id": format!("p{i}"), "gender": gender});
        for i in 0..30 {
            backend
                .create(
                    &tenant,
                    "Observation",
                    observation(i, "preliminary"),
                    FhirVersion::R4,
                )
                .await
                .expect("seed observation");
        }
        for i in 0..5 {
            backend
                .create(&tenant, "Patient", patient(i, "female"), FhirVersion::R4)
                .await
                .expect("seed patient");
        }
        let ledger_of = |name: &str| {
            let admin = &admin;
            let name = name.to_string();
            async move {
                admin
                    .query(
                        "SELECT resource_type, COUNT(*), \
                                bool_and(min_affected_at IS NOT NULL AND min_affected_at <= ( \
                                    SELECT min(r.last_updated) FROM resources r \
                                    WHERE r.tenant_id = d.tenant_id \
                                      AND r.resource_type = d.resource_type)) \
                         FROM search_index_dirty d WHERE tenant_id = $1 GROUP BY 1 ORDER BY 1",
                        &[&name],
                    )
                    .await
                    .expect("read ledger")
                    .into_iter()
                    .map(|row| {
                        (
                            row.get::<_, String>(0),
                            row.get::<_, i64>(1),
                            row.get::<_, bool>(2),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        let ledger = || ledger_of(&name);
        assert!(ledger().await.is_empty(), "indexed writes leave no row");

        // One transaction with indexing deferred updates all 35 resources.
        let mut tx = backend
            .begin_transaction(
                &tenant,
                TransactionOptions::new().defer_search_indexing(true),
            )
            .await
            .expect("begin deferred tx");
        for i in 0..30 {
            let current = backend
                .read(&tenant, "Observation", &format!("o{i}"))
                .await
                .expect("read observation")
                .expect("observation exists");
            tx.update(&current, observation(i, "final"))
                .await
                .expect("deferred update");
        }
        for i in 0..5 {
            let current = backend
                .read(&tenant, "Patient", &format!("p{i}"))
                .await
                .expect("read patient")
                .expect("patient exists");
            tx.update(&current, patient(i, "male"))
                .await
                .expect("deferred update");
        }
        Box::new(tx).commit().await.expect("commit deferred tx");
        assert_eq!(
            ledger().await,
            vec![
                ("Observation".to_string(), 1, true),
                ("Patient".to_string(), 1, true)
            ],
            "35 deferred updates must leave one row per resource type, no later than the \
             earliest update"
        );
        let stale_index_rows: i64 = admin
            .query_one(
                "SELECT COUNT(*) FROM search_index WHERE tenant_id = $1",
                &[&name],
            )
            .await
            .expect("count index rows")
            .get(0);
        assert_eq!(
            stale_index_rows, 0,
            "a deferred update removes the resource's stale index rows"
        );

        // A transaction that is rolled back records nothing.
        let mut tx = backend
            .begin_transaction(
                &tenant,
                TransactionOptions::new().defer_search_indexing(true),
            )
            .await
            .expect("begin deferred tx");
        let current = backend
            .read(&tenant, "Patient", "p0")
            .await
            .expect("read patient")
            .expect("patient exists");
        tx.update(&current, patient(0, "other"))
            .await
            .expect("deferred update");
        Box::new(tx).rollback().await.expect("rollback");
        assert_eq!(ledger().await.len(), 2);
        assert!(ledger().await.iter().all(|(_, rows, _)| *rows == 1));

        // Creates follow the same rule. A transaction sends them to the
        // database in batches; 300 of one type take several, and still leave
        // one row for the type.
        let created_name = format!("pg-deferred-creates-{}", uuid::Uuid::new_v4());
        let created_tenant = TenantContext::new(
            TenantId::new(&created_name),
            TenantPermissions::full_access(),
        );
        let mut tx = backend
            .begin_transaction(
                &created_tenant,
                TransactionOptions::new().defer_search_indexing(true),
            )
            .await
            .expect("begin deferred tx");
        for i in 0..300 {
            tx.create("Observation", observation(i, "final"))
                .await
                .expect("deferred create");
        }
        for i in 0..3 {
            tx.create("Patient", patient(i, "female"))
                .await
                .expect("deferred create");
        }
        Box::new(tx).commit().await.expect("commit deferred tx");
        assert_eq!(
            ledger_of(&created_name).await,
            vec![
                ("Observation".to_string(), 1, true),
                ("Patient".to_string(), 1, true)
            ],
            "303 deferred creates must leave one row per resource type, no later than the \
             earliest create"
        );
    }

    /// A search-offloaded write skips the local index and says so in
    /// `search_index_dirty`. That record stays one row per tenant and resource
    /// type however many resources are written, and a clean tenant-wide
    /// reindex clears it once the index is maintained locally again.
    #[tokio::test]
    async fn pg_offloaded_writes_keep_one_ledger_row_per_type_until_a_clean_local_reindex() {
        use helios_fhir::FhirVersion;
        use helios_persistence::search::{ReindexOperation, ReindexRequest, ReindexStatus};
        use std::sync::Arc;
        use std::time::Duration;

        let pg = MatrixPg::start().await;
        let (admin, _admin_connection) = pg.admin().await;
        let open = |search_offloaded: bool| {
            let pg = &pg;
            async move {
                let backend = PostgresBackend::new(PostgresConfig {
                    host: pg.host.clone(),
                    port: pg.port,
                    dbname: "postgres".into(),
                    user: "postgres".into(),
                    password: Some("postgres".into()),
                    max_connections: 5,
                    search_offloaded,
                    data_dir: Some(
                        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data"),
                    ),
                    ..Default::default()
                })
                .await
                .expect("create pg backend");
                backend.init_schema().await.expect("init schema");
                backend
            }
        };
        let name = format!("pg-offloaded-{}", uuid::Uuid::new_v4());
        let tenant = TenantContext::new(TenantId::new(&name), TenantPermissions::full_access());
        let ledger = || {
            let admin = &admin;
            let name = name.clone();
            async move {
                admin
                    .query(
                        "SELECT resource_type, COUNT(*) FROM search_index_dirty \
                         WHERE tenant_id = $1 GROUP BY 1 ORDER BY 1",
                        &[&name],
                    )
                    .await
                    .expect("read ledger")
                    .into_iter()
                    .map(|row| (row.get::<_, String>(0), row.get::<_, i64>(1)))
                    .collect::<Vec<_>>()
            }
        };
        let index_rows = || {
            let admin = &admin;
            let name = name.clone();
            async move {
                admin
                    .query_one(
                        "SELECT COUNT(*) FROM search_index WHERE tenant_id = $1",
                        &[&name],
                    )
                    .await
                    .expect("count index rows")
                    .get::<_, i64>(0)
            }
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
            let offloaded = open(true).await;
            for i in 0..40 {
                offloaded
                    .create(
                        &tenant,
                        "Observation",
                        observation(i, "preliminary"),
                        FhirVersion::R4,
                    )
                    .await
                    .expect("offloaded create");
            }
            for i in 0..5 {
                offloaded
                    .create(
                        &tenant,
                        "Patient",
                        json!({"resourceType": "Patient", "id": format!("p{i}")}),
                        FhirVersion::R4,
                    )
                    .await
                    .expect("offloaded create");
            }
            for i in 0..10 {
                offloaded
                    .create_or_update(
                        &tenant,
                        "Observation",
                        &format!("o{i}"),
                        observation(i, "final"),
                        FhirVersion::R4,
                    )
                    .await
                    .expect("offloaded update");
            }
            offloaded
                .delete(&tenant, "Patient", "p0")
                .await
                .expect("offloaded delete");
            assert_eq!(
                ledger().await,
                one_row_per_type,
                "56 offloaded writes must leave one row per resource type"
            );
            assert_eq!(index_rows().await, 0);
        }

        // The same database with search served locally again: the index is
        // still incomplete, and a clean tenant-wide reindex both rebuilds it
        // and clears the record.
        let local = open(false).await;
        assert_eq!(ledger().await, one_row_per_type);
        let reindex =
            ReindexOperation::new(Arc::new(local.clone()), local.tenant_registries().clone());
        let job_id = reindex
            .start(tenant.clone(), ReindexRequest::all(), None)
            .await
            .expect("start reindex");
        let mut completed = false;
        for _ in 0..400 {
            let progress = reindex.get_progress(&job_id).await.expect("progress");
            if progress.status == ReindexStatus::Completed {
                assert!(!progress.has_errors(), "reindex had errors: {progress:?}");
                completed = true;
                break;
            }
            assert_ne!(progress.status, ReindexStatus::Failed, "{progress:?}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(completed, "reindex did not complete in time");
        assert_eq!(ledger().await, Vec::<(String, i64)>::new());
        assert!(index_rows().await > 0);
    }

    /// Exactness test for PostgreSQL inner `forEach` pre-filtering across all
    /// JSONB value shapes: missing key, empty array `[]`, JSON `null`,
    /// non-array singleton object, non-array scalar, and multi-element array,
    /// plus `forEachOrNull` preservation of missing/empty rows.
    #[tokio::test]
    async fn pg_foreach_prefilter_exact_for_null_empty_singleton_and_array() {
        use futures::StreamExt;
        use helios_fhir::FhirVersion;
        use serde_json::Value;

        let pg = MatrixPg::start().await;
        let backend = PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            ..Default::default()
        })
        .await
        .expect("create pg backend");
        backend.init_schema().await.expect("init schema");

        let tenant = TenantContext::new(
            TenantId::new(format!("pg-fe-prefilter-{}", uuid::Uuid::new_v4())),
            TenantPermissions::full_access(),
        );
        let runner = backend.sof_runner().expect("pg sof runner");

        let fixtures = [
            (
                "obs-missing",
                json!({"resourceType": "Observation", "id": "obs-missing", "status": "final"}),
            ),
            (
                "obs-empty",
                json!({"resourceType": "Observation", "id": "obs-empty", "status": "final", "component": []}),
            ),
            (
                "obs-json-null",
                json!({"resourceType": "Observation", "id": "obs-json-null", "status": "final", "component": null}),
            ),
            (
                "obs-singleton-obj",
                json!({
                    "resourceType": "Observation",
                    "id": "obs-singleton-obj",
                    "status": "final",
                    "component": {"code": {"text": "singleton-bp"}}
                }),
            ),
            (
                "obs-singleton-scalar",
                json!({
                    "resourceType": "Observation",
                    "id": "obs-singleton-scalar",
                    "status": "final",
                    "component": "raw-scalar"
                }),
            ),
            (
                "obs-array",
                json!({
                    "resourceType": "Observation",
                    "id": "obs-array",
                    "status": "final",
                    "component": [
                        {"code": {"text": "sys"}},
                        {"code": {"text": "dia"}}
                    ]
                }),
            ),
        ];
        for (_, doc) in &fixtures {
            backend
                .create(&tenant, "Observation", doc.clone(), FhirVersion::R4)
                .await
                .expect("seed observation");
        }

        let inner_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{
                "column": [{"name": "id", "path": "id", "type": "id"}],
                "select": [{
                    "forEach": "component",
                    "column": [
                        {"name": "txt", "path": "code.text", "type": "string"},
                        {"name": "raw", "path": "$this", "type": "string"}
                    ]
                }]
            }]
        });
        let mut inner_rows = Vec::new();
        let mut stream = runner
            .run_view(&tenant, inner_view, ViewFilters::default())
            .await
            .expect("run inner forEach");
        while let Some(row) = stream.next().await {
            let row = row.expect("row");
            inner_rows.push((
                row["id"].as_str().unwrap().to_string(),
                row["txt"].as_str().map(str::to_string),
                row["raw"].clone(),
            ));
        }
        inner_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        assert_eq!(
            inner_rows,
            vec![
                (
                    "obs-array".to_string(),
                    Some("dia".to_string()),
                    json!("{\"code\": {\"text\": \"dia\"}}")
                ),
                (
                    "obs-array".to_string(),
                    Some("sys".to_string()),
                    json!("{\"code\": {\"text\": \"sys\"}}")
                ),
                ("obs-json-null".to_string(), None, Value::Null),
                (
                    "obs-singleton-obj".to_string(),
                    Some("singleton-bp".to_string()),
                    json!("{\"code\": {\"text\": \"singleton-bp\"}}")
                ),
                (
                    "obs-singleton-scalar".to_string(),
                    None,
                    json!("raw-scalar")
                ),
            ],
            "inner forEach pre-filter must drop missing and [] while preserving JSON null, singletons, and arrays"
        );

        let outer_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{
                "column": [{"name": "id", "path": "id", "type": "id"}],
                "select": [{
                    "forEachOrNull": "component",
                    "column": [{"name": "txt", "path": "code.text", "type": "string"}]
                }]
            }]
        });
        let mut outer_ids = Vec::new();
        let mut stream = runner
            .run_view(&tenant, outer_view, ViewFilters::default())
            .await
            .expect("run forEachOrNull");
        while let Some(row) = stream.next().await {
            let row = row.expect("row");
            outer_ids.push((
                row["id"].as_str().unwrap().to_string(),
                row["txt"].as_str().map(str::to_string),
            ));
        }
        outer_ids.sort();
        assert_eq!(
            outer_ids,
            vec![
                ("obs-array".to_string(), Some("dia".to_string())),
                ("obs-array".to_string(), Some("sys".to_string())),
                ("obs-empty".to_string(), None),
                ("obs-json-null".to_string(), None),
                ("obs-missing".to_string(), None),
                (
                    "obs-singleton-obj".to_string(),
                    Some("singleton-bp".to_string())
                ),
                ("obs-singleton-scalar".to_string(), None),
            ],
            "forEachOrNull must still preserve missing and empty-array rows"
        );
    }

    /// Randomized differential test for double eager aggregation: generates
    /// deterministic PRNG datasets with NULL join keys, NULL group keys,
    /// heavy duplicates on both sides, disjoint keys, empty-side cases,
    /// multi-column joins, and boolean/integer/text types, then executes BOTH
    /// the rewritten SQL (`peek: false, export: false`) and the unrewritten
    /// reference SQL (`peek: false, export: true`, which bypasses the rewrite)
    /// and asserts exact column + multiset/ordered row equality across every
    /// case.
    #[tokio::test]
    async fn pg_double_eager_agg_randomized_differential_against_unrewritten() {
        use helios_fhir::FhirVersion;
        use helios_persistence::core::sof_runner::{
            NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder,
        };
        use std::time::Duration;

        let pg = MatrixPg::start().await;
        let backend = PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            ..Default::default()
        })
        .await
        .expect("create pg backend");
        backend.init_schema().await.expect("init schema");
        let runner = backend.sof_runner().expect("pg sof runner");

        let obs_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "subject_id", "path": "subject.reference", "type": "string"},
                {"name": "category_code", "path": "category.coding.first().code", "type": "code"},
                {"name": "status", "path": "status", "type": "code"},
                {"name": "val_int", "path": "valueInteger", "type": "integer"},
                {"name": "val_dec", "path": "valueQuantity.value", "type": "decimal"},
                {"name": "flag", "path": "valueBoolean", "type": "boolean"},
                {"name": "eff_time", "path": "effectiveDateTime", "type": "dateTime"},
                {"name": "extra_txt", "path": "note.first().text", "type": "string"},
                {"name": "CatCode", "path": "category.coding.first().code", "type": "code"}
            ]}]
        });
        let proc_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Procedure",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "subject_id", "path": "subject.reference", "type": "string"},
                {"name": "proc_code", "path": "code.coding.first().code", "type": "code"},
                {"name": "val_int", "path": "usedCode.first().coding.first().code", "type": "integer"},
                {"name": "val_dec", "path": "focalDevice.first().action.coding.first().code", "type": "decimal"},
                {"name": "flag", "path": "status", "type": "boolean"},
                {"name": "perf_time", "path": "performedDateTime", "type": "dateTime"},
                {"name": "extra_txt", "path": "note.first().text", "type": "string"}
            ]}]
        });

        let mut seed: u64 = 0x5EED_E46E_2026_0401;
        let mut next_u64 = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let subjects = [
            None,
            Some("Patient/p1"),
            Some("Patient/p2"),
            Some("Patient/p3"),
            Some("Patient/p4"),
            Some("Patient/p5"),
        ];
        let categories = [
            None,
            Some("vital-signs"),
            Some("laboratory"),
            Some("imaging"),
        ];
        let statuses = ["final", "amended", "preliminary"];
        let proc_codes = [None, Some("proc-a"), Some("proc-b"), Some("proc-c")];
        let decimals = [
            None,
            Some("1.0"),
            Some("1.00"),
            Some("2.5"),
            Some("-0.0"),
            Some("0.0"),
        ];
        let timestamps = [
            None,
            Some("2024-01-01T00:00:00Z"),
            Some("2024-01-01T01:00:00+01:00"),
            Some("2024-06-15T12:30:00Z"),
        ];
        let extras = [None, Some("10"), Some("0"), Some("bad"), Some("")];

        // Seed 6 distinct edge-case & skewed tenants once, then fuzz 2,400+ random queries across them.
        let mut tenants = Vec::new();
        for round in 0..6usize {
            let tenant = TenantContext::new(
                TenantId::new(format!("pg-ea-fuzz-{round}-{}", uuid::Uuid::new_v4())),
                TenantPermissions::full_access(),
            );
            let (n_obs, n_proc) = match round {
                0 => (20, 0),  // empty right table
                1 => (0, 20),  // empty left table
                2 => (15, 15), // all NULL join keys
                3 => (20, 20), // disjoint join keys (0 matches)
                4 => (35, 35), // dense duplicates, NULLs, numeric twins, tz offsets, bad cast strings
                _ => (50, 45), // broad random skewed corpus
            };

            for i in 0..n_obs {
                let subj = match round {
                    2 => None,
                    3 => Some(format!("Patient/obs-only-{}", i % 4)),
                    4 => match i % 5 {
                        0 => None,
                        1 | 2 => Some("Patient/p1".to_string()),
                        3 => Some("Patient/p2".to_string()),
                        _ => Some("Patient/p3".to_string()),
                    },
                    _ => subjects[(next_u64() as usize) % subjects.len()].map(str::to_string),
                };
                let cat = categories[(next_u64() as usize) % categories.len()];
                let status = statuses[(next_u64() as usize) % statuses.len()];
                let val_int: Option<i64> = match next_u64() % 5 {
                    0 => None,
                    1 => Some(0),
                    2 => Some(1),
                    3 => Some(2),
                    _ => Some(-1),
                };
                let val_dec = decimals[(next_u64() as usize) % decimals.len()];
                let flag: Option<bool> = match next_u64() % 3 {
                    0 => None,
                    1 => Some(true),
                    _ => Some(false),
                };
                let eff = timestamps[(next_u64() as usize) % timestamps.len()];
                let extra = extras[(next_u64() as usize) % extras.len()];
                let mut doc = json!({
                    "resourceType": "Observation",
                    "id": format!("o-{round}-{i}"),
                    "status": status,
                });
                if let Some(s) = subj {
                    doc["subject"] = json!({"reference": s});
                }
                if let Some(c) = cat {
                    doc["category"] = json!([{"coding": [{"code": c}]}]);
                }
                if let Some(v) = val_int {
                    doc["valueInteger"] = json!(v);
                }
                if let Some(d) = val_dec {
                    doc["valueQuantity"] =
                        json!({"value": serde_json::from_str::<serde_json::Value>(d).unwrap()});
                }
                if let Some(b) = flag {
                    doc["valueBoolean"] = json!(b);
                }
                if let Some(t) = eff {
                    doc["effectiveDateTime"] = json!(t);
                }
                if let Some(e) = extra {
                    doc["note"] = json!([{"text": e}]);
                }
                backend
                    .create(&tenant, "Observation", doc, FhirVersion::R4)
                    .await
                    .expect("create obs");
            }

            for i in 0..n_proc {
                let subj = match round {
                    2 => None,
                    3 => Some(format!("Patient/proc-only-{}", i % 4)),
                    4 => match i % 5 {
                        0 => None,
                        1 | 2 => Some("Patient/p1".to_string()),
                        3 => Some("Patient/p2".to_string()),
                        _ => Some("Patient/p3".to_string()),
                    },
                    _ => subjects[(next_u64() as usize) % subjects.len()].map(str::to_string),
                };
                let code = proc_codes[(next_u64() as usize) % proc_codes.len()];
                let val_int: Option<i64> = match next_u64() % 5 {
                    0 => None,
                    1 => Some(0),
                    2 => Some(1),
                    3 => Some(2),
                    _ => Some(-1),
                };
                let val_dec = decimals[(next_u64() as usize) % decimals.len()];
                let flag: Option<bool> = match next_u64() % 3 {
                    0 => None,
                    1 => Some(true),
                    _ => Some(false),
                };
                let perf = timestamps[(next_u64() as usize) % timestamps.len()];
                let extra = extras[(next_u64() as usize) % extras.len()];
                let mut doc = json!({
                    "resourceType": "Procedure",
                    "id": format!("p-{round}-{i}"),
                });
                if let Some(s) = subj {
                    doc["subject"] = json!({"reference": s});
                }
                if let Some(c) = code {
                    doc["code"] = json!({"coding": [{"code": c}]});
                }
                if let Some(v) = val_int {
                    doc["usedCode"] = json!([{"coding": [{"code": v.to_string()}]}]);
                }
                if let Some(d) = val_dec {
                    doc["focalDevice"] = json!([{"action": {"coding": [{"code": d}]}}]);
                }
                if let Some(b) = flag {
                    doc["status"] = json!(if b { "true" } else { "false" });
                }
                if let Some(t) = perf {
                    doc["performedDateTime"] = json!(t);
                }
                if let Some(e) = extra {
                    doc["note"] = json!([{"text": e}]);
                }
                backend
                    .create(&tenant, "Procedure", doc, FhirVersion::R4)
                    .await
                    .expect("create proc");
            }
            tenants.push(tenant);
        }

        // Deterministic generator producing 2,400 diverse SQL queries:
        // ~65% expected-rewritten shapes (covering NULLs, duplicates, empty
        // sides, multi-key joins, text/int/bool/dateTime keys, total WHERE
        // predicates, alias/parenthesized-alias/ordinal/COUNT(*) ORDER BY,
        // LIMIT/OFFSET) + ~35% boundary/negative shapes (outer joins, numeric
        // keys, cross-type keys, HAVING, DISTINCT, COUNT(col), SUM, fallible
        // WHERE casts/division/timestamptz, GROUP BY (1), empty GROUP BY).
        let obs_group_cols = [
            "o.category_code",
            "o.status",
            "o.subject_id",
            "o.val_int",
            "o.flag",
            "o.eff_time",
            "o.val_dec",
            "o.\"CatCode\"",
        ];
        let proc_group_cols = [
            "p.proc_code",
            "p.subject_id",
            "p.val_int",
            "p.flag",
            "p.perf_time",
            "p.val_dec",
        ];
        let join_conds = [
            "o.subject_id = p.subject_id",
            "p.subject_id = o.subject_id",
            "(o.subject_id = p.subject_id)",
            "o.val_int = p.val_int",
            "o.flag = p.flag",
            "o.eff_time = p.perf_time",
            "o.subject_id = p.subject_id AND o.val_int = p.val_int",
            "p.flag = o.flag AND o.subject_id = p.subject_id",
            "o.subject_id = p.subject_id AND p.subject_id = o.subject_id",
            "o.val_dec = p.val_dec",
            "o.subject_id = p.subject_id AND o.status = 'final'",
        ];
        let obs_wheres = [
            "",
            "WHERE o.status = 'final'",
            "WHERE o.status = 'final' OR o.status = 'amended'",
            "WHERE o.category_code IS NULL OR o.status = 'final'",
            "WHERE o.category_code IS NOT NULL AND o.val_int >= 0",
            "WHERE o.status IN ('final', 'preliminary')",
            "WHERE o.val_int BETWEEN -1 AND 2",
            "WHERE o.status LIKE 'f%'",
            "WHERE o.status ILIKE '%AM%'",
            "WHERE o.flag IS TRUE",
            "WHERE o.flag IS NOT FALSE",
            "WHERE o.category_code IS DISTINCT FROM 'imaging'",
            "WHERE NOT (o.status = 'amended')",
            "WHERE status = 'preliminary'",
            "WHERE o.extra_txt::bigint > 0",
            "WHERE 10 / o.val_int > 1",
            "WHERE o.eff_time::timestamptz >= TIMESTAMPTZ '2024-01-01T00:00:00Z'",
            "WHERE p.proc_code = 'proc-a'",
            "WHERE o.status = 'final' AND p.flag IS TRUE",
        ];
        let proc_wheres = [
            "",
            "WHERE p.proc_code = 'proc-a'",
            "WHERE p.proc_code IS NULL OR p.flag IS TRUE",
            "WHERE p.val_int IN (0, 1, 2)",
            "WHERE p.proc_code IS NOT NULL AND p.val_int <> -1",
            "WHERE p.extra_txt::bigint > 0",
            "WHERE o.status = 'final'",
        ];

        // Explicit edge-case regression suite at the front.
        let mut all_cases: Vec<(usize, String, bool)> = vec![
            (
                4,
                "SELECT o.val_int AS grp, COUNT(*) AS val_int FROM obs o JOIN proc p ON p.subject_id = o.subject_id GROUP BY o.val_int ORDER BY (val_int) ASC, grp ASC NULLS LAST LIMIT 2".into(),
                true,
            ),
            (
                4,
                "SELECT o.category_code, COUNT(*) AS n FROM obs o JOIN proc p ON p.subject_id = o.subject_id GROUP BY (1)".into(),
                false,
            ),
            (
                0,
                "SELECT o.category_code, COUNT(*) AS n FROM obs o JOIN proc p ON p.subject_id = o.subject_id WHERE o.extra_txt::bigint > 0 GROUP BY o.category_code".into(),
                false,
            ),
            (
                0,
                "SELECT o.category_code, COUNT(*) AS n FROM obs o JOIN proc p ON p.subject_id = o.subject_id WHERE 10 / o.val_int > 0 GROUP BY o.category_code".into(),
                false,
            ),
            (
                4,
                "SELECT o.val_dec, COUNT(*) AS n FROM obs o JOIN proc p ON o.val_dec = p.val_dec GROUP BY o.val_dec".into(),
                false,
            ),
            (
                4,
                "SELECT o.eff_time, COUNT(*) AS n FROM obs o JOIN proc p ON o.eff_time = p.perf_time GROUP BY o.eff_time".into(),
                false,
            ),
        ];

        let total_random = 2_400usize;
        for _ in 0..total_random {
            let tidx = (next_u64() as usize) % tenants.len();
            let join_kw = match next_u64() % 20 {
                0 => "LEFT JOIN",
                1 => "RIGHT JOIN",
                2 => "FULL JOIN",
                _ => "JOIN",
            };
            let on_clause = join_conds[(next_u64() as usize) % join_conds.len()];
            let right_group = (next_u64() % 3) == 0;
            let (gcols, wheres) = if right_group {
                (&proc_group_cols[..], &proc_wheres[..])
            } else {
                (&obs_group_cols[..], &obs_wheres[..])
            };
            let g1 = gcols[(next_u64() as usize) % gcols.len()];
            let g2 = gcols[(next_u64() as usize) % gcols.len()];
            let two_groups = (next_u64() % 4) == 0 && g1 != g2;
            let where_clause = wheres[(next_u64() as usize) % wheres.len()];

            let shape = next_u64() % 20;
            let (select_clause, group_clause, having_clause, order_clause, deterministic_order) =
                match shape {
                    // Invalid constant GROUP BY (1)
                    0 => (
                        format!("SELECT {g1}, COUNT(*) AS n"),
                        "GROUP BY (1)".to_string(),
                        String::new(),
                        String::new(),
                        false,
                    ),
                    // Empty GROUP BY (global aggregate)
                    1 => (
                        "SELECT COUNT(*) AS n".to_string(),
                        String::new(),
                        String::new(),
                        String::new(),
                        false,
                    ),
                    // HAVING clause
                    2 => (
                        format!("SELECT {g1}, COUNT(*) AS n"),
                        format!("GROUP BY {g1}"),
                        if next_u64() % 2 == 0 {
                            "HAVING COUNT(*) > 1".to_string()
                        } else {
                            format!("HAVING {g1} IS NOT NULL")
                        },
                        String::new(),
                        false,
                    ),
                    // DISTINCT / non-COUNT(*) aggregates / FILTER
                    3 => {
                        let sel = match next_u64() % 4 {
                            0 => format!("SELECT DISTINCT {g1}, COUNT(*) AS n"),
                            1 => format!("SELECT {g1}, COUNT(o.status) AS n"),
                            2 => format!("SELECT {g1}, SUM(o.val_int) AS n"),
                            _ => {
                                format!("SELECT {g1}, COUNT(*) FILTER (WHERE o.flag IS TRUE) AS n")
                            }
                        };
                        (
                            sel,
                            format!("GROUP BY {g1}"),
                            String::new(),
                            String::new(),
                            false,
                        )
                    }
                    // Cross-side grouping
                    4 => (
                        "SELECT o.category_code, p.proc_code, COUNT(*) AS n".to_string(),
                        "GROUP BY o.category_code, p.proc_code".to_string(),
                        String::new(),
                        String::new(),
                        false,
                    ),
                    // Colliding parenthesized output alias `ORDER BY (val_int)`
                    5 => {
                        let lim = match next_u64() % 4 {
                            0 => "",
                            1 => " LIMIT 0",
                            2 => " LIMIT 1",
                            _ => " LIMIT 3 OFFSET 1",
                        };
                        (
                            format!("SELECT {g1} AS grp, COUNT(*) AS val_int"),
                            format!("GROUP BY {g1}"),
                            String::new(),
                            format!("ORDER BY (val_int) ASC, grp ASC NULLS LAST{lim}"),
                            true,
                        )
                    }
                    // Normal & edge eager-agg-eligible shapes (70% of fuzz!)
                    _ => {
                        let count_first = (next_u64() % 5) == 0;
                        let dup_count = (next_u64() % 7) == 0;
                        let no_alias = (next_u64() % 6) == 0;
                        let sel = if two_groups {
                            if count_first {
                                format!("SELECT COUNT(*) AS n, {g1} AS g1, {g2} AS g2")
                            } else if no_alias {
                                format!("SELECT {g1} AS g1, {g2} AS g2, COUNT(*)")
                            } else {
                                format!("SELECT {g1} AS g1, {g2} AS g2, COUNT(*) AS n")
                            }
                        } else if dup_count {
                            format!("SELECT {g1} AS g1, COUNT(*) AS n, COUNT(*) AS n2")
                        } else if count_first {
                            format!("SELECT COUNT(*) AS n, {g1} AS g1")
                        } else if no_alias {
                            format!("SELECT {g1} AS g1, COUNT(*)")
                        } else {
                            format!("SELECT {g1} AS g1, COUNT(*) AS n")
                        };

                        let grp = if two_groups {
                            match next_u64() % 3 {
                                0 => {
                                    if count_first {
                                        "GROUP BY 2, 3".to_string()
                                    } else {
                                        "GROUP BY 1, 2".to_string()
                                    }
                                }
                                1 => format!("GROUP BY ({g1}), {g2}"),
                                _ => format!("GROUP BY {g1}, {g2}"),
                            }
                        } else {
                            match next_u64() % 3 {
                                0 => {
                                    if count_first {
                                        "GROUP BY 2".to_string()
                                    } else {
                                        "GROUP BY 1".to_string()
                                    }
                                }
                                1 => format!("GROUP BY ({g1})"),
                                _ => format!("GROUP BY {g1}"),
                            }
                        };

                        let count_ref = if no_alias { "COUNT(*)" } else { "n" };
                        let tie = if two_groups {
                            format!("{g1} ASC NULLS FIRST, {g2} ASC NULLS LAST")
                        } else {
                            format!("{g1} ASC NULLS LAST")
                        };
                        let (ord, is_det) = match next_u64() % 8 {
                            0 => (String::new(), false),
                            1 => (format!("ORDER BY {count_ref} DESC, {tie}"), true),
                            2 => (
                                if no_alias {
                                    format!("ORDER BY COUNT(*) ASC, {tie} LIMIT 2")
                                } else {
                                    format!("ORDER BY ({count_ref}) ASC, {tie} LIMIT 2")
                                },
                                true,
                            ),
                            3 => (
                                format!("ORDER BY {count_ref} DESC, {tie} LIMIT 3 OFFSET 1"),
                                true,
                            ),
                            4 => (format!("ORDER BY 1 ASC NULLS FIRST, {tie} LIMIT 5"), true),
                            5 => (format!("ORDER BY COUNT(*) DESC, {tie} LIMIT 0"), true),
                            6 => (format!("ORDER BY ({g1}) DESC NULLS FIRST, {tie}"), true),
                            _ => (format!("ORDER BY {tie} LIMIT 4 OFFSET 1"), true),
                        };
                        (sel, grp, String::new(), ord, is_det)
                    }
                };

            let sql = format!(
                "{select_clause} FROM obs o {join_kw} proc p ON {on_clause} {where_clause} {group_clause} {having_clause} {order_clause}"
            );
            all_cases.push((tidx, sql, deterministic_order));
        }

        // Second burst: 600 strictly-eligible shapes exercising mixed-case quoted
        // identifiers, NOT IN, IS NOT DISTINCT FROM, OFFSET past end, and multi-key
        // joins across all 6 edge-case tenants.
        let eligible_obs_cols = [
            "o.category_code",
            "o.status",
            "o.subject_id",
            "o.val_int",
            "o.flag",
            "o.eff_time",
            "o.\"CatCode\"",
        ];
        let eligible_joins = [
            "o.subject_id = p.subject_id",
            "p.val_int = o.val_int",
            "o.flag = p.flag",
            "o.eff_time = p.perf_time",
            "o.subject_id = p.subject_id AND o.val_int = p.val_int",
            "p.flag = o.flag AND p.subject_id = o.subject_id",
        ];
        let eligible_wheres = [
            "",
            "WHERE o.status NOT IN ('amended')",
            "WHERE o.category_code IS NOT DISTINCT FROM 'laboratory'",
            "WHERE o.val_int BETWEEN -1 AND 1 AND o.flag IS NOT TRUE",
            "WHERE o.\"CatCode\" IS NULL OR o.status = 'final'",
            "WHERE o.status LIKE 'p%' OR o.val_int <> 0",
        ];
        for _ in 0..600usize {
            let tidx = (next_u64() as usize) % tenants.len();
            let on_clause = eligible_joins[(next_u64() as usize) % eligible_joins.len()];
            let g1 = eligible_obs_cols[(next_u64() as usize) % eligible_obs_cols.len()];
            let where_clause = eligible_wheres[(next_u64() as usize) % eligible_wheres.len()];
            let tail = match next_u64() % 5 {
                0 => format!("GROUP BY {g1}"),
                1 => format!("GROUP BY 1 ORDER BY (n) DESC, {g1} ASC NULLS FIRST LIMIT 3 OFFSET 1"),
                2 => format!(
                    "GROUP BY {g1} ORDER BY COUNT(*) ASC, {g1} DESC NULLS LAST LIMIT 2 OFFSET 99"
                ),
                3 => format!("GROUP BY ({g1}) ORDER BY 2 DESC, {g1} ASC NULLS LAST LIMIT 5"),
                _ => format!("GROUP BY {g1} ORDER BY ({g1}) ASC NULLS FIRST LIMIT 1"),
            };
            let ordered = tail.contains("ORDER BY");
            let sql = format!(
                "SELECT {g1}, COUNT(*) AS n FROM obs o JOIN proc p ON {on_clause} {where_clause} {tail}"
            );
            all_cases.push((tidx, sql, ordered));
        }

        // Count how many fuzz queries actually exercise the eager-agg rewrite.
        let mut rewritten_count = 0usize;
        let mut error_parity_count = 0usize;
        let obs_schema =
            helios_sof::sqlquery::TableSchema::try_from_view_definition(&obs_view).unwrap();
        let proc_schema =
            helios_sof::sqlquery::TableSchema::try_from_view_definition(&proc_view).unwrap();
        let mut leaf_schemas = std::collections::HashMap::new();
        leaf_schemas.insert("obs".to_string(), obs_schema);
        leaf_schemas.insert("proc".to_string(), proc_schema);
        let relations_set: std::collections::HashSet<String> =
            ["obs".to_string(), "proc".to_string()]
                .into_iter()
                .collect();

        for (idx, (tidx, sql, ordered)) in all_cases.iter().enumerate() {
            if let Ok(prep) = helios_sof::sqlquery::prepare_native_sql_with_options(
                sql,
                helios_sof::sqlquery::NativeDialect::Postgres,
                &relations_set,
                &[],
                1,
                helios_sof::sqlquery::NativeSqlOptions {
                    materialize_expensive_join_ctes: false,
                    decorrelate_select_subqueries: false,
                    eager_agg_schemas: Some(&leaf_schemas),
                    declared_labels: None,
                },
            ) && prep.statement.contains("__sof_ea_g")
            {
                rewritten_count += 1;
            }

            let make_query = |export: bool| NativeSqlQuery {
                relations: vec![
                    NativeRelation {
                        name: "__sof_node_0".to_string(),
                        display: "obs".to_string(),
                        labels: vec!["obs".to_string()],
                        source: NativeRelationSource::View(obs_view.clone()),
                        slice: None,
                    },
                    NativeRelation {
                        name: "__sof_node_1".to_string(),
                        display: "proc".to_string(),
                        labels: vec!["proc".to_string()],
                        source: NativeRelationSource::View(proc_view.clone()),
                        slice: None,
                    },
                ],
                sql: sql.clone(),
                bindings: Vec::new(),
                filters: ViewFilters::default(),
                max_rows: 1000,
                timeout: Duration::from_secs(30),
                peek: false,
                peek_order: PeekOrder::Preserve,
                export,
            };

            let rewritten = runner
                .run_sql_query(&tenants[*tidx], make_query(false))
                .await;
            let reference = runner
                .run_sql_query(&tenants[*tidx], make_query(true))
                .await;

            match (rewritten, reference) {
                (Ok(rew), Ok(ref_res)) => {
                    assert_eq!(
                        rew.columns, ref_res.columns,
                        "column names diverged on case={idx} tenant={tidx}: {sql}"
                    );
                    assert_eq!(
                        rew.column_types, ref_res.column_types,
                        "column types diverged on case={idx} tenant={tidx}: {sql}"
                    );
                    let canon = |rows: &[Vec<Option<serde_json::Value>>]| -> Vec<String> {
                        let mut out: Vec<String> = rows
                            .iter()
                            .map(|r| serde_json::to_string(r).unwrap())
                            .collect();
                        if !*ordered {
                            out.sort();
                        }
                        out
                    };
                    assert_eq!(
                        canon(&rew.rows),
                        canon(&ref_res.rows),
                        "rows diverged on case={idx} tenant={tidx}: {sql}"
                    );
                }
                (Err(_), Err(_)) => {
                    error_parity_count += 1;
                }
                (Ok(rew), Err(ref_err)) => {
                    panic!(
                        "rewritten succeeded ({} rows) while unrewritten errored ({ref_err}) on case={idx} tenant={tidx}: {sql}",
                        rew.rows.len()
                    );
                }
                (Err(rew_err), Ok(ref_res)) => {
                    panic!(
                        "rewritten errored ({rew_err}) while unrewritten succeeded ({} rows) on case={idx} tenant={tidx}: {sql}",
                        ref_res.rows.len()
                    );
                }
            }
        }

        assert!(
            rewritten_count >= 1_200,
            "fuzz must heavily exercise the eager-agg rewrite (only {rewritten_count}/{} rewritten)",
            all_cases.len()
        );
        eprintln!(
            "double eager agg fuzz passed: total={} rewritten={} error_parity={}",
            all_cases.len(),
            rewritten_count,
            error_parity_count
        );
    }
}
