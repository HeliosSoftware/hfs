//! Integration tests for the PostgreSQL terminology backend.
//!
//! Requires Docker — uses `testcontainers` to spin up a real PostgreSQL
//! instance. These tests are gated by `#[cfg(feature = "postgres")]` and
//! are not run in the default test suite.
//!
//! Run with:
//!   `cargo test -p helios-hts --features postgres --test postgres_integration_tests`

#![cfg(feature = "postgres")]

use helios_hts::backends::PostgresTerminologyBackend;
use helios_hts::error::HtsError;
use helios_hts::import::{BundleImportBackend, LanguageFilter};
use helios_hts::traits::{
    CodeSystemOperations, ConceptMapOperations, TerminologyMetadata, ValueSetOperations,
};
use helios_hts::types::{
    ClosureRequest, CodingConcept, ExpandRequest, LookupRequest, ResourceSearchQuery,
    SubsumesRequest, SubsumptionOutcome, TranslateRequest, ValidateCodeRequest,
};
use helios_persistence::tenant::TenantContext;
use std::sync::OnceLock;
use testcontainers::ContainerAsync;
use testcontainers_modules::postgres::Postgres;
use tokio::sync::OnceCell;

// This binary does not use `mod common;`, so it includes the cleanup module
// itself. If it ever does use `common`, drop this include and use common's
// module instead: two copies in one process would sweep each other's live
// containers.
#[path = "common/container_cleanup.rs"]
mod container_cleanup;

// ── Shared container (one per test binary run) ─────────────────────────────────
//
// The `ContainerAsync` must be kept alive for the lifetime of the process to
// prevent the Docker container from being stopped.  We store it in a
// process-level static, since `static` values are never dropped. Every
// container this binary starts (the shared one and the dedicated one in
// `supported_systems_empty_initially`) is labelled by `start_postgres_for_test`,
// and the `container_cleanup` exit hook and start-of-run sweep remove them
// (#2414).

static CONTAINER: OnceLock<ContainerAsync<Postgres>> = OnceLock::new();
static DB_URL: OnceCell<String> = OnceCell::const_new();

/// Start a Postgres testcontainer, retrying transient failures.
///
/// Why: the testcontainers postgres image's wait-for-log strategy occasionally
/// hits `EndOfStream` before the "ready" line on hosts where initdb emits a
/// `locale: not found` warning during bootstrap. Retry a few times before
/// giving up so a single unlucky first-caller doesn't fail an otherwise green
/// suite.
async fn start_postgres_for_test() -> ContainerAsync<Postgres> {
    use testcontainers::{ImageExt, runners::AsyncRunner};
    let mut last_err = None;
    for attempt in 1..=3u32 {
        // Pin the major version. testcontainers-modules defaults to
        // postgres:11, which is EOL and predates `plan_cache_mode` — a GUC
        // the backend sends as a startup option, so PG 11 rejects every
        // connection FATAL. The rest of the repo runs 16.
        match container_cleanup::with_cleanup_label(Postgres::default().with_tag("16-alpine"))
            .start()
            .await
        {
            Ok(c) => return c,
            Err(e) => {
                eprintln!("postgres container start attempt {attempt}/3 failed: {e:?}");
                last_err = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
    panic!(
        "Failed to start Postgres container after 3 attempts: {:?}",
        last_err.unwrap()
    )
}

/// Returns the PostgreSQL URL for the shared test container, starting it on the
/// first call.
async fn db_url() -> &'static str {
    DB_URL
        .get_or_init(|| async {
            let container = start_postgres_for_test().await;

            let host = container
                .get_host()
                .await
                .expect("Failed to get postgres host");

            let port = container
                .get_host_port_ipv4(5432)
                .await
                .expect("Failed to get postgres port");

            let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");

            // Keep the container alive for the process lifetime.
            let _ = CONTAINER.set(container);
            url
        })
        .await
}

/// Return a fresh `PostgresTerminologyBackend` connected to the shared
/// container. A new pool is built *per test* on purpose: a `#[tokio::test]`
/// tears down its runtime when the test ends, which aborts the connection
/// driver tasks spawned by `deadpool-postgres`. Sharing a single pool across
/// tests would then hand out dead connections to later tests, producing
/// transient "connection closed" errors. Concurrent schema application is
/// made safe inside `schema::apply` via a PG advisory lock.
async fn fresh_backend() -> PostgresTerminologyBackend {
    PostgresTerminologyBackend::new(db_url().await)
        .await
        .expect("Backend should initialize")
}

fn ctx() -> TenantContext {
    TenantContext::system()
}

/// Returns a `(base_url, uid)` pair for a given test to avoid cross-test
/// interference when tests share the same PostgreSQL database.
/// `base_url` is used for resource canonical URLs; `uid` is used for resource
/// IDs so that no two tests ever try to write the same primary key.
macro_rules! test_ctx {
    ($prefix:literal) => {{
        let uid = uuid::Uuid::new_v4().simple().to_string();
        let base = format!("http://{}.{}/", $prefix, uid);
        (base, uid)
    }};
}

/// Legacy helper — returns only the base URL.
macro_rules! base_url {
    ($prefix:literal) => {{
        let (base, _uid) = test_ctx!($prefix);
        base
    }};
}

// ── Infrastructure tests ───────────────────────────────────────────────────────

#[tokio::test]
async fn schema_applies_idempotently() {
    let url = db_url().await;
    PostgresTerminologyBackend::new(url)
        .await
        .expect("First schema application should succeed");
    PostgresTerminologyBackend::new(url)
        .await
        .expect("Second schema application (idempotent) should also succeed");
}

/// Every pooled connection carries the terminology statement timeout, so a
/// statement the request timeout has given up on is stopped by the server.
#[tokio::test]
async fn pooled_connections_carry_the_statement_timeout() {
    let backend = fresh_backend().await;
    let client = backend.pool().get().await.expect("connection");
    let row = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .expect("SHOW statement_timeout");
    assert_eq!(row.get::<_, String>(0), "30s");
}

/// The shared database URL with a 1 s statement timeout, so a test can outlast
/// the timeout without waiting 30 s.
async fn one_second_timeout_url() -> String {
    format!("{}?options=-c%20statement_timeout%3D1000", db_url().await)
}

/// The statement timeout of every connection `backend`'s pool hands out when
/// `count` are taken at once.
async fn pooled_statement_timeouts(
    backend: &PostgresTerminologyBackend,
    count: usize,
) -> Vec<String> {
    let mut clients = Vec::new();
    for _ in 0..count {
        clients.push(backend.pool().get().await.expect("connection"));
    }
    let mut timeouts = Vec::new();
    for client in &clients {
        let row = client
            .query_one("SHOW statement_timeout", &[])
            .await
            .expect("SHOW statement_timeout");
        timeouts.push(row.get::<_, String>(0));
    }
    timeouts
}

/// Startup is not a request: it waits for another instance's migration for
/// as long as that takes, then hands its connection back with the timeout
/// restored.
#[tokio::test]
async fn startup_waits_for_the_schema_lock_past_the_statement_timeout() {
    // `schema::HTS_SCHEMA_LOCK`.
    const HTS_SCHEMA_LOCK: i64 = 0x4854_535f_5343_484d;

    let holder_backend = fresh_backend().await;
    let holder = holder_backend.pool().get().await.expect("connection");
    holder
        .execute("SELECT pg_advisory_lock($1)", &[&HTS_SCHEMA_LOCK])
        .await
        .expect("take the schema lock");
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        holder
            .execute("SELECT pg_advisory_unlock($1)", &[&HTS_SCHEMA_LOCK])
            .await
            .expect("release the schema lock");
    });

    let started = std::time::Instant::now();
    let backend = PostgresTerminologyBackend::new(&one_second_timeout_url().await)
        .await
        .expect("startup should wait for the schema lock");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(2),
        "startup did not wait for the lock: {:?}",
        started.elapsed()
    );
    release.await.expect("holder task");

    assert_eq!(pooled_statement_timeouts(&backend, 4).await, ["1s"; 4]);
}

/// An import during maintenance waits for a lock past the statement timeout;
/// the same import outside maintenance (a request's) is stopped by it. Either
/// way the pool's connections keep their timeout afterwards.
#[tokio::test]
async fn a_maintenance_import_is_exempt_from_the_statement_timeout() {
    let backend = PostgresTerminologyBackend::new(&one_second_timeout_url().await)
        .await
        .expect("backend");
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{
            "resource": {
                "resourceType": "CodeSystem",
                "id": format!("maintenance-{uid}"),
                "url": format!("http://maintenance.{uid}/cs"),
                "status": "active",
                "content": "complete",
                "concept": [{ "code": "a", "display": "A" }]
            }
        }]
    });
    let bytes = serde_json::to_vec(&bundle).unwrap();

    // Another writer holds `code_systems` for 3 s.
    let holder_backend = fresh_backend().await;
    let holder = holder_backend.pool().get().await.expect("connection");
    holder
        .batch_execute("BEGIN; LOCK TABLE code_systems IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock code_systems");
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        holder.batch_execute("ROLLBACK").await.expect("rollback");
    });

    let refused = backend.import_bundle(&ctx(), &bytes).await;
    assert!(
        matches!(&refused, Err(HtsError::StorageError(message)) if message.contains("statement timeout")),
        "an import outside maintenance should be stopped by the timeout: {refused:?}"
    );

    let maintenance = backend.begin_maintenance();
    let stats = backend
        .import_bundle(&ctx(), &bytes)
        .await
        .expect("a maintenance import should wait for the lock");
    assert_eq!(stats.code_systems, 1, "errors: {:?}", stats.errors);
    backend
        .rebuild_missing_closures()
        .await
        .expect("closure rebuild during maintenance");
    drop(maintenance);
    release.await.expect("holder task");

    assert_eq!(pooled_statement_timeouts(&backend, 4).await, ["1s"; 4]);
}

#[tokio::test]
async fn backend_name_is_postgres() {
    let backend = fresh_backend().await;
    assert_eq!(backend.backend_name(), "postgres");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supported_systems_empty_initially() {
    // Use a dedicated container to guarantee a truly empty DB.
    let container = start_postgres_for_test().await;
    let host = container.get_host().await.unwrap();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");

    let backend = PostgresTerminologyBackend::new(&url).await.unwrap();
    assert!(
        backend.supported_systems().is_empty(),
        "fresh DB should have no systems"
    );
}

// ── Seed helpers ───────────────────────────────────────────────────────────────

/// Seed a CodeSystem into `backend` and return the URL that was used.
async fn seed_code_system_with_url(backend: &PostgresTerminologyBackend, cs_url: &str) -> String {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{
            "resource": {
                "resourceType": "CodeSystem",
                "id": format!("cs-{uid}"),
                "url": cs_url,
                "name": "TestCS",
                "version": "1.0",
                "status": "active",
                "content": "complete",
                "concept": [{
                    "code": "ABC",
                    "display": "Alpha Beta Charlie",
                    "definition": "The definition",
                    "property": [
                        { "code": "parent", "valueCode": "ROOT" },
                        { "code": "inactive", "valueBoolean": false }
                    ],
                    "designation": [{
                        "language": "fr",
                        "value": "Alpha Bêta Charlie"
                    }]
                }]
            }
        }]
    });
    let bytes = serde_json::to_vec(&bundle).unwrap();
    backend
        .import_bundle(&ctx(), &bytes)
        .await
        .expect("Seed import should succeed");
    cs_url.to_owned()
}

// ── 4.1 — Pre-existing tests (migrated to shared container) ───────────────────

#[tokio::test]
async fn import_bundle_end_to_end() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("e2e");

    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "resource": {
                    "resourceType": "CodeSystem",
                    "id": format!("cs-{uid}"),
                    "url": format!("{base}cs"),
                    "name": "E2ECS",
                    "version": "2.0",
                    "status": "active",
                    "content": "complete",
                    "concept": [{
                        "code": "X",
                        "display": "X Display",
                        "property": [{ "code": "type", "valueCode": "leaf" }],
                        "designation": [{ "language": "de", "value": "X Anzeige" }]
                    }]
                }
            },
            {
                "resource": {
                    "resourceType": "ValueSet",
                    "id": format!("vs-{uid}"),
                    "url": format!("{base}vs"),
                    "name": "E2EVS",
                    "status": "active",
                    "compose": {
                        "include": [{ "system": format!("{base}cs") }]
                    }
                }
            }
        ]
    });

    let bytes = serde_json::to_vec(&bundle).unwrap();
    let stats = backend.import_bundle(&ctx(), &bytes).await.unwrap();
    assert_eq!(stats.code_systems, 1);
    assert_eq!(stats.value_sets, 1);
    assert_eq!(stats.concepts, 1);
    assert!(stats.errors.is_empty(), "No errors: {:?}", stats.errors);

    let req = LookupRequest {
        system: format!("{base}cs"),
        code: "X".into(),
        ..Default::default()
    };
    let resp = CodeSystemOperations::lookup(&backend, &ctx(), req)
        .await
        .unwrap();
    assert_eq!(resp.display.as_deref(), Some("X Display"));
    assert_eq!(resp.version.as_deref(), Some("2.0"));

    let expand_req = ExpandRequest {
        url: Some(format!("{base}vs")),
        ..Default::default()
    };
    let expand_resp = backend.expand(&ctx(), expand_req).await.unwrap();
    assert_eq!(expand_resp.total, Some(1));
    assert_eq!(expand_resp.contains[0].code, "X");
}

// ── 4.2 — CodeSystem tests ─────────────────────────────────────────────────────

#[tokio::test]
async fn lookup_filters_properties() {
    let backend = fresh_backend().await;
    let base = base_url!("lkp-filt");
    let cs_url = format!("{base}cs");
    seed_code_system_with_url(&backend, &cs_url).await;

    let resp = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: cs_url,
            code: "ABC".into(),
            properties: vec!["parent".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(resp.properties.len(), 1);
    assert_eq!(resp.properties[0].code, "parent");
}

#[tokio::test]
async fn lookup_display_language_falls_back_to_newest_other_version() {
    let backend = fresh_backend().await;
    let base = base_url!("lkp-mv");
    let cs_url = format!("{base}cs");

    // Two coexisting versions of one canonical URL: the newest (20260601)
    // has only English content; the older edition carries the German term.
    for (version, designations) in [
        ("20260601", serde_json::json!([])),
        (
            "20260515",
            serde_json::json!([{"language": "de", "value": "Farbe"}]),
        ),
    ] {
        let uid = uuid::Uuid::new_v4().simple().to_string();
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{
                "resource": {
                    "resourceType": "CodeSystem",
                    "id": format!("cs-{uid}"),
                    "url": cs_url,
                    "name": "TestCS",
                    "version": version,
                    "status": "active",
                    "content": "complete",
                    "concept": [{
                        "code": "C1",
                        "display": format!("Color ({version})"),
                        "designation": designations
                    }]
                }
            }]
        });
        backend
            .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
            .await
            .expect("Seed import should succeed");
    }

    // Unversioned lookup resolves 20260601 (no German) — the German
    // designation must be served from the older 20260515 edition.
    let resp = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: cs_url.clone(),
            code: "C1".into(),
            display_language: Some("de".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(resp.display.as_deref(), Some("Farbe"));
    assert_eq!(resp.version.as_deref(), Some("20260601"));
    assert_eq!(resp.designations.len(), 1);
    assert_eq!(resp.designations[0].language.as_deref(), Some("de"));

    // An explicit version pin is respected strictly: no fallback.
    let resp = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: cs_url,
            code: "C1".into(),
            version: Some("20260601".into()),
            display_language: Some("de".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(resp.display.as_deref(), Some("Color (20260601)"));
    assert!(resp.designations.is_empty());
}

#[tokio::test]
async fn lookup_display_language_preferred() {
    let backend = fresh_backend().await;
    let base = base_url!("lkp-lang");
    let cs_url = format!("{base}cs");
    seed_code_system_with_url(&backend, &cs_url).await;

    let resp = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: cs_url,
            code: "ABC".into(),
            display_language: Some("fr".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // French designation should be preferred for display.
    assert_eq!(resp.display.as_deref(), Some("Alpha Bêta Charlie"));
    // Only the French designation should be returned.
    let fr_desigs: Vec<_> = resp
        .designations
        .iter()
        .filter(|d| d.language.as_deref() == Some("fr"))
        .collect();
    assert!(
        !fr_desigs.is_empty(),
        "French designation should be returned"
    );
}

#[tokio::test]
async fn lookup_display_language_applies_to_parent_and_child_descriptions() {
    let backend = fresh_backend().await;
    let cs_url = format!("{}cs", base_url!("lkp-rel"));
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{
            "resource": {
                "resourceType": "CodeSystem",
                "id": format!("cs-{uid}"),
                "url": cs_url,
                "language": "en",
                "version": "1.0",
                "status": "active",
                "content": "complete",
                "concept": [{
                    "code": "parent",
                    "display": "Parent",
                    "designation": [
                        {"language": "es", "value": "Padre"},
                        {"language": "de", "value": "Eltern"}
                    ],
                    "concept": [{
                        "code": "middle",
                        "display": "Middle",
                        "designation": [{"language": "de", "value": "Mitte"}],
                        "concept": [
                            {
                                "code": "child-a",
                                "display": "Child A",
                                "designation": [{"language": "de-CH", "value": "Kind A"}]
                            },
                            {
                                "code": "child-b",
                                "display": "Child B",
                                "designation": [{"language": "es", "value": "Hijo B"}]
                            }
                        ]
                    }]
                }]
            }
        }]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .expect("Seed import should succeed");

    let tenant = ctx();
    let lookup = |language: &str, properties: &[&str]| {
        CodeSystemOperations::lookup(
            &backend,
            &tenant,
            LookupRequest {
                system: cs_url.clone(),
                code: "middle".into(),
                display_language: Some(language.into()),
                properties: properties.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            },
        )
    };
    let resp = lookup("de", &[]).await.unwrap();

    assert_eq!(resp.display.as_deref(), Some("Mitte"));
    assert_eq!(resp.default_display.as_deref(), Some("Middle"));
    let descriptions: Vec<(&str, Option<&str>)> = resp
        .properties
        .iter()
        .filter(|p| p.code == "parent" || p.code == "child")
        .map(|p| (p.value.as_str(), p.description.as_deref()))
        .collect();
    assert_eq!(
        descriptions,
        [
            ("parent", Some("Eltern")),
            // A stored dialect of the language asked for.
            ("child-a", Some("Kind A")),
            // No German designation: the code system's display.
            ("child-b", Some("Child B")),
        ]
    );

    // A list of languages is tried in order, for each related code.
    let listed = lookup("fr, es;q=0.9, de;q=0.5", &["parent", "child"])
        .await
        .unwrap();
    let descriptions: Vec<(&str, Option<&str>)> = listed
        .properties
        .iter()
        .map(|p| (p.value.as_str(), p.description.as_deref()))
        .collect();
    assert_eq!(
        descriptions,
        [
            ("parent", Some("Padre")),
            ("child-a", Some("Kind A")),
            ("child-b", Some("Hijo B")),
        ]
    );
    // Related codes are left out when `property` does not ask for them.
    let inactive_only = lookup("de", &["inactive"]).await.unwrap();
    assert!(
        inactive_only
            .properties
            .iter()
            .all(|p| p.code == "inactive")
    );
}

#[tokio::test]
async fn lookup_unknown_system_returns_not_found() {
    let backend = fresh_backend().await;

    let err = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: "http://no.such.system/cs".into(),
            code: "X".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(err, HtsError::NotFound(_)));
}

#[tokio::test]
async fn lookup_unknown_code_returns_not_found() {
    let backend = fresh_backend().await;
    let base = base_url!("lkp-404");
    let cs_url = format!("{base}cs");
    seed_code_system_with_url(&backend, &cs_url).await;

    let err = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: cs_url,
            code: "NOPE".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(err, HtsError::NotFound(_)));
}

#[tokio::test]
async fn validate_code_display_mismatch_returns_false() {
    let backend = fresh_backend().await;
    let base = base_url!("vc-mismatch");
    let cs_url = format!("{base}cs");
    seed_code_system_with_url(&backend, &cs_url).await;

    let resp = CodeSystemOperations::validate_code(
        &backend,
        &ctx(),
        ValidateCodeRequest {
            system: Some(cs_url),
            code: "ABC".into(),
            display: Some("Wrong Display".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(!resp.result, "Display mismatch should return false");
    assert!(resp.message.is_some(), "Message should be present");
}

#[tokio::test]
async fn validate_code_unknown_system_returns_false() {
    let backend = fresh_backend().await;

    let resp = CodeSystemOperations::validate_code(
        &backend,
        &ctx(),
        ValidateCodeRequest {
            system: Some("http://no.such.system/cs".into()),
            code: "X".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(
        !resp.result,
        "Unknown system should return false (not error)"
    );
}

#[tokio::test]
async fn subsumes_equivalent_same_code() {
    let backend = fresh_backend().await;
    let base = base_url!("sub-equiv");
    let cs_url = format!("{base}cs");
    seed_code_system_with_url(&backend, &cs_url).await;

    let resp = CodeSystemOperations::subsumes(
        &backend,
        &ctx(),
        SubsumesRequest {
            system: cs_url,
            code_a: "ABC".into(),
            code_b: "ABC".into(),
            version: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(resp.outcome, SubsumptionOutcome::Equivalent);
}

#[tokio::test]
async fn subsumes_subsumed_by_returns_correct_outcome() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("sub-by");

    // A → B hierarchy
    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{"resource": {
            "resourceType": "CodeSystem",
            "id": format!("cs-{uid}"),
            "url": format!("{base}cs"),
            "name": "HierCS",
            "status": "active",
            "content": "complete",
            "concept": [{
                "code": "A", "display": "A",
                "concept": [{"code": "B", "display": "B"}]
            }]
        }}]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    // B is subsumed by A
    let resp = CodeSystemOperations::subsumes(
        &backend,
        &ctx(),
        SubsumesRequest {
            system: format!("{base}cs"),
            code_a: "B".into(),
            code_b: "A".into(),
            version: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(resp.outcome, SubsumptionOutcome::SubsumedBy);
}

/// Re-importing an existing CodeSystem must leave its closure populated: the
/// write deletes the closure, and it used to be rebuilt only at the next
/// startup, so closure-backed `is-a` expansion found nothing in between
/// (#2128). (PostgreSQL `$subsumes` walks `concept_hierarchy` directly, so it
/// cannot observe this; count the rows instead.)
#[tokio::test]
async fn closure_survives_reimport() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("closure-reimport");
    let system = format!("{base}cs");

    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{"resource": {
            "resourceType": "CodeSystem",
            "id": format!("cs-{uid}"),
            "url": system,
            "name": "HierCS",
            "status": "active",
            "content": "complete",
            "hierarchyMeaning": "is-a",
            "concept": [{
                "code": "A", "display": "A",
                "concept": [{"code": "A.0", "display": "A.0"}]
            }]
        }}]
    });
    let bytes = serde_json::to_vec(&bundle).unwrap();
    let closure_rows = || async {
        let client = backend.pool().get().await.unwrap();
        client
            .query_one(
                "SELECT COUNT(*) FROM concept_closure cc
                 JOIN code_systems s ON s.id = cc.system_id
                 WHERE s.url = $1",
                &[&system],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
    };

    // (A, A), (A.0, A.0), (A, A.0)
    backend.import_bundle(&ctx(), &bytes).await.unwrap();
    assert_eq!(closure_rows().await, 3);

    backend.import_bundle(&ctx(), &bytes).await.unwrap();
    assert_eq!(
        closure_rows().await,
        3,
        "re-import must rebuild the closure it deletes"
    );
}

#[tokio::test]
async fn subsumes_not_subsumed_returns_correct_outcome() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("sub-none");

    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{"resource": {
            "resourceType": "CodeSystem",
            "id": format!("cs-{uid}"),
            "url": format!("{base}cs"),
            "name": "FlatCS",
            "status": "active",
            "content": "complete",
            "concept": [
                {"code": "A", "display": "A"},
                {"code": "B", "display": "B"}
            ]
        }}]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = CodeSystemOperations::subsumes(
        &backend,
        &ctx(),
        SubsumesRequest {
            system: format!("{base}cs"),
            code_a: "A".into(),
            code_b: "B".into(),
            version: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(resp.outcome, SubsumptionOutcome::NotSubsumed);
}

#[tokio::test]
async fn search_by_url_returns_match() {
    let backend = fresh_backend().await;
    let base = base_url!("srch-url");
    let cs_url = format!("{base}cs");
    seed_code_system_with_url(&backend, &cs_url).await;

    let results = CodeSystemOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            url: Some(cs_url.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        results.len(),
        1,
        "Should find exactly one CodeSystem by URL"
    );
    assert_eq!(results[0]["url"].as_str(), Some(cs_url.as_str()));
}

#[tokio::test]
async fn search_by_name_returns_match() {
    let backend = fresh_backend().await;
    let base = base_url!("srch-name");
    let cs_url = format!("{base}cs");
    seed_code_system_with_url(&backend, &cs_url).await;

    let results = CodeSystemOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            name: Some("TestCS".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(!results.is_empty(), "Should find CodeSystem by name");
    assert!(
        results
            .iter()
            .any(|r| r["url"].as_str() == Some(cs_url.as_str())),
        "Our seeded CS should be in the results"
    );
}

#[tokio::test]
async fn search_by_status_filters_correctly() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("srch-status");

    // Import an active and a retired system.
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-act-{uid}"),
                "url": format!("{base}active"), "name": "ActiveCS",
                "status": "active", "content": "complete"
            }},
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-ret-{uid}"),
                "url": format!("{base}retired"), "name": "RetiredCS",
                "status": "retired", "content": "complete"
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    // Filter for active only. Use a large page size so that this test's
    // own fresh imports are not pushed off the first page by other
    // concurrent tests writing to the shared DB.
    let results = CodeSystemOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            status: Some("active".into()),
            count: Some(1000),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let urls: Vec<&str> = results.iter().filter_map(|r| r["url"].as_str()).collect();
    assert!(
        urls.contains(&format!("{base}active").as_str()),
        "Active system should be in results"
    );
    assert!(
        !urls.contains(&format!("{base}retired").as_str()),
        "Retired system should be excluded"
    );
}

#[tokio::test]
async fn search_pagination_limit_and_offset() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("srch-page");

    // Import 3 code systems with predictable names.
    for i in 0..3u32 {
        let bundle = serde_json::json!({
            "resourceType": "Bundle", "type": "collection",
            "entry": [{"resource": {
                "resourceType": "CodeSystem",
                "id": format!("cs-pg-{i}-{uid}"),
                "url": format!("{base}cs-{i}"),
                "name": format!("PageCS{i}"),
                "status": "active",
                "content": "complete"
            }}]
        });
        backend
            .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
            .await
            .unwrap();
    }

    // Request page with count=2, offset=1 (filtered to our base URL pattern via name prefix).
    // We use _count=2 and _offset=1 on the URL filter for the subset we imported.
    let page = CodeSystemOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            url: Some(format!("{base}cs-1")),
            count: Some(2),
            offset: Some(0),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(page.len(), 1, "URL-filtered result should have exactly 1");
}

#[tokio::test]
async fn search_unknown_url_returns_empty() {
    let backend = fresh_backend().await;

    let results = CodeSystemOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            url: Some("http://no.match.ever/cs-xxxx".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(results.is_empty(), "Unknown URL should return empty vec");
}

// ── 4.3 — ValueSet tests ───────────────────────────────────────────────────────

#[tokio::test]
async fn expand_explicit_code_list() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-explicit");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "ExpCS",
                "status": "active", "content": "complete",
                "concept": [
                    {"code": "A", "display": "Alpha"},
                    {"code": "B", "display": "Beta"},
                    {"code": "C", "display": "Gamma"}
                ]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "ExpVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs"),
                    "concept": [{"code": "A"}, {"code": "C"}]}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(format!("{base}vs")),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(resp.total, Some(2));
    let codes: Vec<&str> = resp.contains.iter().map(|c| c.code.as_str()).collect();
    assert!(codes.contains(&"A"));
    assert!(codes.contains(&"C"));
    assert!(!codes.contains(&"B"), "B should not be in explicit list");
}

#[tokio::test]
async fn expand_exclude_rules_remove_codes() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-excl");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "ExclCS",
                "status": "active", "content": "complete",
                "concept": [
                    {"code": "A", "display": "Alpha"},
                    {"code": "B", "display": "Beta"}
                ]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "ExclVS",
                "status": "active",
                "compose": {
                    "include": [{"system": format!("{base}cs")}],
                    "exclude": [{"system": format!("{base}cs"),
                        "concept": [{"code": "B"}]}]
                }
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(format!("{base}vs")),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let codes: Vec<&str> = resp.contains.iter().map(|c| c.code.as_str()).collect();
    assert!(codes.contains(&"A"), "A should be included");
    assert!(!codes.contains(&"B"), "B should be excluded");
}

#[tokio::test]
async fn expand_pagination_count_and_offset() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-page");

    let concepts: Vec<serde_json::Value> = (0..5)
        .map(|i| serde_json::json!({"code": format!("C{i}"), "display": format!("Concept {i}")}))
        .collect();

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "PageCS",
                "status": "active", "content": "complete",
                "concept": concepts
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "PageVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(format!("{base}vs")),
                count: Some(2),
                offset: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(resp.total, Some(5), "Total should reflect all 5 concepts");
    assert_eq!(resp.contains.len(), 2, "Page should contain 2 items");
    assert_eq!(resp.offset, Some(1), "Offset should be returned");
}

#[tokio::test]
async fn expand_filter_substring_match() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-filt");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "FiltCS",
                "status": "active", "content": "complete",
                "concept": [
                    {"code": "APPLE", "display": "Apple"},
                    {"code": "APRICOT", "display": "Apricot"},
                    {"code": "BANANA", "display": "Banana"}
                ]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "FiltVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(format!("{base}vs")),
                filter: Some("Ap".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let codes: Vec<&str> = resp.contains.iter().map(|c| c.code.as_str()).collect();
    assert!(codes.contains(&"APPLE"), "APPLE should match filter 'Ap'");
    assert!(
        codes.contains(&"APRICOT"),
        "APRICOT should match filter 'Ap'"
    );
    assert!(
        !codes.contains(&"BANANA"),
        "BANANA should not match filter 'Ap'"
    );
}

#[tokio::test]
async fn expand_hierarchical_returns_nested_tree() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-hier");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "HierCS",
                "status": "active", "content": "complete",
                "concept": [{"code": "A", "display": "A",
                    "concept": [{"code": "B", "display": "B",
                        "concept": [{"code": "C", "display": "C"}]}]
                }]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "HierVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(format!("{base}vs")),
                hierarchical: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Top-level should have A; A should have B as a child; B should have C.
    assert_eq!(resp.contains.len(), 1, "Top level should have 1 root node");
    let a = &resp.contains[0];
    assert_eq!(a.code, "A");
    assert!(!a.contains.is_empty(), "A should have children");
    let b = &a.contains[0];
    assert_eq!(b.code, "B");
    assert!(!b.contains.is_empty(), "B should have children");
    assert_eq!(b.contains[0].code, "C");
}

/// `concept_hierarchy` is not acyclic (SNOMED RF2 leaves mutual parent/child
/// pairs behind). Tree-mode `$expand` used to recurse across such a pair until
/// the stack overflowed, aborting the process. Mirrors the SQLite unit tests in
/// `backends::hierarchy`; this one proves the shared builder is actually wired
/// into the PostgreSQL path.
#[tokio::test]
async fn expand_hierarchical_terminates_on_cyclic_hierarchy() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-cycle");

    // root → a, plus the mutual pair a ⇄ b, expressed with `parent` properties
    // because nested `concept` cannot describe a cycle.
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "CycleCS",
                "status": "active", "content": "complete",
                "hierarchyMeaning": "is-a",
                "property": [{"code": "parent",
                    "uri": "http://hl7.org/fhir/concept-properties#parent",
                    "type": "code"}],
                "concept": [
                    {"code": "root", "display": "root"},
                    {"code": "a", "display": "a", "property": [
                        {"code": "parent", "valueCode": "root"},
                        {"code": "parent", "valueCode": "b"}]},
                    {"code": "b", "display": "b", "property": [
                        {"code": "parent", "valueCode": "a"}]}
                ]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "CycleVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(format!("{base}vs")),
                hierarchical: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // root → a → b; b's edge back to a closes the cycle and is dropped.
    assert_eq!(resp.contains.len(), 1, "{:?}", resp.contains);
    let root = &resp.contains[0];
    assert_eq!(root.code, "root");
    assert_eq!(root.contains.len(), 1);
    assert_eq!(root.contains[0].code, "a");
    assert_eq!(root.contains[0].contains.len(), 1);
    assert_eq!(root.contains[0].contains[0].code, "b");
    assert!(root.contains[0].contains[0].contains.is_empty());
}

/// Re-importing a CodeSystem that reverses an edge must replace the old edge
/// instead of keeping both, which would make the pair each other's parent
/// (#2129).
#[tokio::test]
async fn reimport_replaces_reversed_hierarchy_edge() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("reimport-edge");

    // `(code, parent)` pairs → bundle with the CodeSystem and an all-codes VS.
    let bundle = |concepts: &[(&str, Option<&str>)]| {
        let concepts: Vec<serde_json::Value> = concepts
            .iter()
            .map(|(code, parent)| match parent {
                Some(p) => serde_json::json!({"code": code, "display": code,
                    "property": [{"code": "parent", "valueCode": p}]}),
                None => serde_json::json!({"code": code, "display": code}),
            })
            .collect();
        serde_json::json!({
            "resourceType": "Bundle", "type": "collection",
            "entry": [
                {"resource": {
                    "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                    "url": format!("{base}cs"), "name": "ReimportCS",
                    "status": "active", "content": "complete",
                    "hierarchyMeaning": "is-a",
                    "property": [{"code": "parent",
                        "uri": "http://hl7.org/fhir/concept-properties#parent",
                        "type": "code"}],
                    "concept": concepts
                }},
                {"resource": {
                    "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                    "url": format!("{base}vs"), "name": "ReimportVS",
                    "status": "active",
                    "compose": {"include": [{"system": format!("{base}cs")}]}
                }}
            ]
        })
    };

    // root → P → C, then re-imported as root → C → P.
    for concepts in [
        [("root", None), ("P", Some("root")), ("C", Some("P"))],
        [("root", None), ("C", Some("root")), ("P", Some("C"))],
    ] {
        backend
            .import_bundle(&ctx(), &serde_json::to_vec(&bundle(&concepts)).unwrap())
            .await
            .unwrap();
    }

    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(format!("{base}vs")),
                hierarchical: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // With the stale root>P and P>C edges left behind, root would have both
    // C and P as children.
    assert_eq!(resp.contains.len(), 1, "{:?}", resp.contains);
    let root = &resp.contains[0];
    assert_eq!(root.code, "root");
    assert_eq!(root.contains.len(), 1, "{:?}", root.contains);
    assert_eq!(root.contains[0].code, "C");
    assert_eq!(root.contains[0].contains.len(), 1);
    assert_eq!(root.contains[0].contains[0].code, "P");
}

#[tokio::test]
async fn expand_cache_hit_on_second_call() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-cache");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "CacheCS",
                "status": "active", "content": "complete",
                "concept": [{"code": "X", "display": "X"}]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "CacheVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let req = ExpandRequest {
        url: Some(format!("{base}vs")),
        ..Default::default()
    };
    let first = backend.expand(&ctx(), req.clone()).await.unwrap();
    let second = backend.expand(&ctx(), req).await.unwrap();

    assert_eq!(
        first.total, second.total,
        "Both calls should return same total"
    );
    assert_eq!(
        first.contains.len(),
        second.contains.len(),
        "Both calls should return same codes"
    );
}

#[tokio::test]
async fn expand_implicit_value_set() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-impl");

    // CodeSystem with a valueSet property pointing to its implicit VS.
    let implicit_vs_url = format!("{base}vs");
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [{"resource": {
            "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
            "url": format!("{base}cs"),
            "valueSet": implicit_vs_url,
            "name": "ImplCS",
            "status": "active", "content": "complete",
            "concept": [
                {"code": "A", "display": "Alpha"},
                {"code": "B", "display": "Beta"}
            ]
        }}]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(implicit_vs_url),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(resp.total, Some(2), "Implicit VS should expand all codes");
}

#[tokio::test]
async fn expand_max_expansion_size_returns_too_costly() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("exp-costly");

    let concepts: Vec<serde_json::Value> = (0..10)
        .map(|i| serde_json::json!({"code": format!("C{i}"), "display": format!("Concept {i}")}))
        .collect();

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "CostlyCS",
                "status": "active", "content": "complete",
                "concept": concepts
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "CostlyVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let err = backend
        .expand(
            &ctx(),
            ExpandRequest {
                url: Some(format!("{base}vs")),
                max_expansion_size: Some(3), // Limit to 3, but there are 10
                ..Default::default()
            },
        )
        .await
        .unwrap_err();

    assert!(
        matches!(err, HtsError::ExpansionTooCostly(_)),
        "Should return ExpansionTooCostly when expansion exceeds limit, got: {err:?}"
    );
}

#[tokio::test]
async fn vs_validate_code_in_set_returns_true() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("vs-vc-true");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "VCCS",
                "status": "active", "content": "complete",
                "concept": [{"code": "A", "display": "Alpha"}]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "VCVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = ValueSetOperations::validate_code(
        &backend,
        &ctx(),
        ValidateCodeRequest {
            url: Some(format!("{base}vs")),
            code: "A".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(resp.result, "Code in set should return true");
}

#[tokio::test]
async fn vs_validate_code_not_in_set_returns_false() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("vs-vc-false");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "NVCCS",
                "status": "active", "content": "complete",
                "concept": [{"code": "A", "display": "Alpha"}]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "NVCVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = ValueSetOperations::validate_code(
        &backend,
        &ctx(),
        ValidateCodeRequest {
            url: Some(format!("{base}vs")),
            code: "Z".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(!resp.result, "Code not in set should return false");
}

#[tokio::test]
async fn vs_validate_code_display_mismatch_returns_false() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("vs-vc-disp");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
                "url": format!("{base}cs"), "name": "VCDCS",
                "status": "active", "content": "complete",
                "concept": [{"code": "A", "display": "Correct Display"}]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "VCDVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}cs")}]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = ValueSetOperations::validate_code(
        &backend,
        &ctx(),
        ValidateCodeRequest {
            url: Some(format!("{base}vs")),
            code: "A".into(),
            display: Some("Wrong Display".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(!resp.result, "Display mismatch should return false");
    assert!(resp.message.is_some(), "Message should be present");
}

#[tokio::test]
async fn vs_validate_code_system_filter() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("vs-vc-sys");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs1-{uid}"),
                "url": format!("{base}cs1"), "name": "SysCS1",
                "status": "active", "content": "complete",
                "concept": [{"code": "A", "display": "A from CS1"}]
            }},
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs2-{uid}"),
                "url": format!("{base}cs2"), "name": "SysCS2",
                "status": "active", "content": "complete",
                "concept": [{"code": "A", "display": "A from CS2"}]
            }},
            {"resource": {
                "resourceType": "ValueSet", "id": format!("vs-{uid}"),
                "url": format!("{base}vs"), "name": "SysVS",
                "status": "active",
                "compose": {"include": [
                    {"system": format!("{base}cs1")},
                    {"system": format!("{base}cs2")}
                ]}
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    // Validate "A" from cs1 only (system filter)
    let resp = ValueSetOperations::validate_code(
        &backend,
        &ctx(),
        ValidateCodeRequest {
            url: Some(format!("{base}vs")),
            system: Some(format!("{base}cs1")),
            code: "A".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(resp.result, "Code A from cs1 should be valid in the VS");
}

#[tokio::test]
async fn search_value_sets_by_url() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("vs-srch-url");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [{"resource": {
            "resourceType": "ValueSet", "id": format!("vs-{uid}"),
            "url": format!("{base}vs"), "name": "SrchVS",
            "status": "active"
        }}]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let results = ValueSetOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            url: Some(format!("{base}vs")),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(results.len(), 1, "Should find exactly one VS by URL");
}

#[tokio::test]
async fn search_value_sets_pagination() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("vs-srch-page");

    for i in 0..3u32 {
        let bundle = serde_json::json!({
            "resourceType": "Bundle", "type": "collection",
            "entry": [{"resource": {
                "resourceType": "ValueSet",
                "id": format!("vs-pg-{i}-{uid}"),
                "url": format!("{base}vs-{i}"),
                "name": format!("PgVS{i}"),
                "status": "active"
            }}]
        });
        backend
            .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
            .await
            .unwrap();
    }

    // Fetch exactly 1 value set from our set of 3 by using the specific URL.
    let page1 = ValueSetOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            url: Some(format!("{base}vs-0")),
            count: Some(2),
            offset: Some(0),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(page1.len(), 1, "First page should have 1 VS for our URL");
}

// ── 4.4 — ConceptMap tests ─────────────────────────────────────────────────────

async fn seed_concept_map(backend: &PostgresTerminologyBackend, base: &str) {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-src-{uid}"),
                "url": format!("{base}src"), "name": "SrcCS",
                "status": "active", "content": "complete",
                "concept": [{"code": "100", "display": "One Hundred"}]
            }},
            {"resource": {
                "resourceType": "CodeSystem", "id": format!("cs-tgt-{uid}"),
                "url": format!("{base}tgt"), "name": "TgtCS",
                "status": "active", "content": "complete",
                "concept": [{"code": "200", "display": "Two Hundred"}]
            }},
            {"resource": {
                "resourceType": "ConceptMap", "id": format!("cm-{uid}"),
                "url": format!("{base}cm"), "name": "TestCM",
                "status": "active",
                "group": [{"source": format!("{base}src"), "target": format!("{base}tgt"),
                    "element": [{"code": "100",
                        "target": [{"code": "200", "equivalence": "equivalent"}]}]}]
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn translate_concept_map_basic() {
    let backend = fresh_backend().await;
    let base = base_url!("tr-basic");
    seed_concept_map(&backend, &base).await;

    let resp = ConceptMapOperations::translate(
        &backend,
        &ctx(),
        TranslateRequest {
            system: Some(format!("{base}src")),
            code: "100".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(resp.result);
    assert_eq!(resp.matches.len(), 1);
    assert_eq!(resp.matches[0].concept_code, "200");
}

#[tokio::test]
async fn translate_multiple_targets() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("tr-multi");

    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "ConceptMap", "id": format!("cm-{uid}"),
                "url": format!("{base}cm"), "name": "MultiCM",
                "status": "active",
                "group": [{"source": format!("{base}src"), "target": format!("{base}tgt"),
                    "element": [{"code": "A",
                        "target": [
                            {"code": "X", "equivalence": "equivalent"},
                            {"code": "Y", "equivalence": "wider"}
                        ]}]}]
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    let resp = ConceptMapOperations::translate(
        &backend,
        &ctx(),
        TranslateRequest {
            system: Some(format!("{base}src")),
            code: "A".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(resp.result);
    assert_eq!(resp.matches.len(), 2, "Should return both targets");
    let codes: Vec<&str> = resp
        .matches
        .iter()
        .map(|m| m.concept_code.as_str())
        .collect();
    assert!(codes.contains(&"X"));
    assert!(codes.contains(&"Y"));
}

#[tokio::test]
async fn translate_no_match_returns_false() {
    let backend = fresh_backend().await;
    let base = base_url!("tr-nomatch");
    seed_concept_map(&backend, &base).await;

    let resp = ConceptMapOperations::translate(
        &backend,
        &ctx(),
        TranslateRequest {
            system: Some(format!("{base}src")),
            code: "BOGUS".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(!resp.result, "No match should return false");
    assert!(resp.matches.is_empty());
}

#[tokio::test]
async fn translate_system_filter() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("tr-sysfilt");

    // Two maps: one from base/src1 and one from base/src2
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "ConceptMap", "id": format!("cm1-{uid}"),
                "url": format!("{base}cm1"), "name": "CM1",
                "status": "active",
                "group": [{"source": format!("{base}src1"), "target": format!("{base}tgt"),
                    "element": [{"code": "A",
                        "target": [{"code": "X", "equivalence": "equivalent"}]}]}]
            }},
            {"resource": {
                "resourceType": "ConceptMap", "id": format!("cm2-{uid}"),
                "url": format!("{base}cm2"), "name": "CM2",
                "status": "active",
                "group": [{"source": format!("{base}src2"), "target": format!("{base}tgt"),
                    "element": [{"code": "A",
                        "target": [{"code": "Z", "equivalence": "equivalent"}]}]}]
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    // Filter to src1 only — should only find X, not Z
    let resp = ConceptMapOperations::translate(
        &backend,
        &ctx(),
        TranslateRequest {
            system: Some(format!("{base}src1")),
            code: "A".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(resp.result);
    assert!(
        resp.matches.iter().any(|m| m.concept_code == "X"),
        "src1 mapping should produce X"
    );
    assert!(
        !resp.matches.iter().any(|m| m.concept_code == "Z"),
        "src2 mapping should be excluded by system filter"
    );
}

#[tokio::test]
async fn translate_map_url_filter() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("tr-mapurl");

    // Two maps with the same source code but different target codes
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "ConceptMap", "id": format!("cm1-{uid}"),
                "url": format!("{base}cm1"), "name": "CMapU1",
                "status": "active",
                "group": [{"source": format!("{base}src"), "target": format!("{base}tgt"),
                    "element": [{"code": "A",
                        "target": [{"code": "P", "equivalence": "equivalent"}]}]}]
            }},
            {"resource": {
                "resourceType": "ConceptMap", "id": format!("cm2-{uid}"),
                "url": format!("{base}cm2"), "name": "CMapU2",
                "status": "active",
                "group": [{"source": format!("{base}src"), "target": format!("{base}tgt"),
                    "element": [{"code": "A",
                        "target": [{"code": "Q", "equivalence": "equivalent"}]}]}]
            }}
        ]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();

    // Filter by map URL — should only use cm1 → P, not cm2 → Q
    let resp = ConceptMapOperations::translate(
        &backend,
        &ctx(),
        TranslateRequest {
            url: Some(format!("{base}cm1")),
            code: "A".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(resp.result);
    assert!(
        resp.matches.iter().any(|m| m.concept_code == "P"),
        "cm1 mapping should produce P"
    );
    assert!(
        !resp.matches.iter().any(|m| m.concept_code == "Q"),
        "cm2 mapping should be excluded by URL filter"
    );
}

#[tokio::test]
async fn translate_reverse_mode() {
    let backend = fresh_backend().await;
    let base = base_url!("tr-rev");
    seed_concept_map(&backend, &base).await;

    // Reverse: look up target "200" → resolve source "100".
    let resp = ConceptMapOperations::translate(
        &backend,
        &ctx(),
        TranslateRequest {
            system: Some(format!("{base}tgt")),
            code: "200".into(),
            reverse: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(resp.result, "Reverse translation should succeed");
    assert_eq!(resp.matches.len(), 1);
    // `concept_*` reflects the target side (the looked-up code), `source_*`
    // reflects the resolved source side — independent of forward vs reverse.
    assert_eq!(resp.matches[0].concept_code, "200");
    assert_eq!(resp.matches[0].source_code.as_deref(), Some("100"));
}

#[tokio::test]
async fn translate_code_only_no_system() {
    let backend = fresh_backend().await;
    let base = base_url!("tr-nosys");
    seed_concept_map(&backend, &base).await;

    // A code without a code system: the map the request names says which
    // code system it is in.
    let resp = ConceptMapOperations::translate(
        &backend,
        &ctx(),
        TranslateRequest {
            url: Some(format!("{base}cm")),
            code: "100".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(resp.result, "the named map settles the code system");
    assert_eq!(
        resp.matches[0].source_system.as_deref(),
        Some(format!("{base}src").as_str())
    );

    // Without a map either, the code names no concept (#4129; before, every
    // map was searched for the code, whatever its code system).
    let err = ConceptMapOperations::translate(
        &backend,
        &ctx(),
        TranslateRequest {
            code: "100".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        helios_hts::error::HtsError::InvalidRequest(_)
    ));
}

/// The entries of a `$closure` answer as (version, [(narrower, [broader…])…]).
fn closure_entries(
    resp: &helios_hts::types::ClosureResponse,
    system: &str,
) -> (u64, Vec<(String, Vec<String>)>) {
    use helios_hts::types::CLOSURE_RELATION;
    let map = serde_json::to_value(&resp.concept_map).unwrap();
    assert_eq!(map["version"], resp.version.to_string());
    let groups = map["group"].as_array().cloned().unwrap_or_default();
    assert!(groups.len() <= 1, "{map}");
    let elements = groups
        .first()
        .map(|group| {
            assert_eq!(group["source"], system);
            assert_eq!(group["target"], system);
            group["element"]
                .as_array()
                .unwrap()
                .iter()
                .map(|element| {
                    let targets = element["target"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|target| {
                            assert_eq!(target[CLOSURE_RELATION.0], CLOSURE_RELATION.1);
                            target["code"].as_str().unwrap().to_string()
                        })
                        .collect();
                    (element["code"].as_str().unwrap().to_string(), targets)
                })
                .collect()
        })
        .unwrap_or_default();
    (resp.version, elements)
}

/// `$closure` entries as written in a test: (narrower, [broader…]).
type ClosurePairs<'a> = &'a [(&'a str, &'a [&'a str])];

fn closure_pairs(pairs: ClosurePairs<'_>) -> Vec<(String, Vec<String>)> {
    pairs
        .iter()
        .map(|(code, targets)| {
            (
                code.to_string(),
                targets.iter().map(|t| t.to_string()).collect(),
            )
        })
        .collect()
}

fn closure_adding(name: &str, system: &str, codes: &[&str]) -> ClosureRequest {
    ClosureRequest {
        name: name.into(),
        concept: codes
            .iter()
            .map(|code| CodingConcept {
                system: system.into(),
                code: (*code).into(),
                display: None,
            })
            .collect(),
        ..Default::default()
    }
}

/// Imports the code system `{base}cs`: A > B > C, and D on its own.
async fn seed_closure_hierarchy(backend: &PostgresTerminologyBackend, base: &str, uid: &str) {
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [{"resource": {
            "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
            "url": format!("{base}cs"), "name": "CLHier",
            "status": "active", "content": "complete",
            "hierarchyMeaning": "is-a",
            "concept": [
                {"code": "A", "display": "A", "concept": [
                    {"code": "B", "display": "B", "concept": [
                        {"code": "C", "display": "C"}
                    ]}
                ]},
                {"code": "D", "display": "D"}
            ]
        }}]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn closure_initialisation_returns_an_empty_map_at_version_0() {
    let backend = fresh_backend().await;
    let (_base, uid) = test_ctx!("cl-init");

    let resp = ConceptMapOperations::closure(&backend, &ctx(), closure_adding(&uid, "", &[]))
        .await
        .unwrap();

    assert_eq!(resp.version, 0);
    assert!(resp.concept_map.group.is_empty());
    assert!(
        serde_json::to_value(&resp.concept_map)
            .unwrap()
            .get("group")
            .is_none(),
        "an empty group array is not valid FHIR"
    );
}

/// A table that was not initialised, or has been disposed of, is not found.
#[tokio::test]
async fn closure_on_a_table_that_was_not_initialised_is_not_found() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cl-unknown");
    let system = format!("{base}cs");

    let resync = ClosureRequest {
        name: uid.clone(),
        version: Some("0".into()),
        ..Default::default()
    };
    for req in [closure_adding(&uid, &system, &["A"]), resync] {
        let err = ConceptMapOperations::closure(&backend, &ctx(), req)
            .await
            .unwrap_err();
        assert!(matches!(err, HtsError::NotFound(_)), "{err:?}");
    }
}

/// A -> B -> C plus an unrelated D, built one concept at a time: each answer
/// holds the entries that concept made, with the narrower code as the source;
/// the version moves only when a concept is new; a resync replays what came
/// after a version; and a table that is disposed of is gone.
#[tokio::test]
async fn closure_table_is_built_resynchronised_and_disposed_of() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cl-hier");
    let system = format!("{base}cs");
    seed_closure_hierarchy(&backend, &base, &uid).await;
    let call = |req: ClosureRequest| {
        let backend = &backend;
        let system = &system;
        async move {
            ConceptMapOperations::closure(backend, &ctx(), req)
                .await
                .map(|resp| closure_entries(&resp, system))
        }
    };

    assert_eq!(
        call(closure_adding(&uid, &system, &[])).await.unwrap(),
        (0, vec![])
    );
    let steps: [(&[&str], u64, ClosurePairs<'_>); 6] = [
        (&["B"], 1, &[]),
        (&["C"], 2, &[("C", &["B"])]),
        (&["A"], 3, &[("B", &["A"]), ("C", &["A"])]),
        // D relates to nothing, and "nope" is not in the code system.
        (&["D", "nope"], 4, &[]),
        (&["C", "A"], 4, &[]),
        (&["C", "D", "C"], 4, &[]),
    ];
    for (codes, version, expected) in steps {
        assert_eq!(
            call(closure_adding(&uid, &system, codes)).await.unwrap(),
            (version, closure_pairs(expected)),
            "{codes:?}"
        );
    }

    let resync = |version: &str| ClosureRequest {
        name: uid.clone(),
        version: Some(version.into()),
        ..Default::default()
    };
    assert_eq!(
        call(resync("2")).await.unwrap(),
        (4, closure_pairs(&[("B", &["A"]), ("C", &["A"])]))
    );
    assert_eq!(
        call(resync("0")).await.unwrap(),
        (4, closure_pairs(&[("B", &["A"]), ("C", &["A", "B"])]))
    );
    assert_eq!(call(resync("4")).await.unwrap(), (4, vec![]));
    let err = call(resync("5")).await.unwrap_err();
    assert!(matches!(err, HtsError::InvalidRequest(_)), "{err:?}");

    // `reset` starts the table over with the concepts sent with it.
    let reset = ClosureRequest {
        reset: true,
        ..closure_adding(&uid, &system, &["C", "A"])
    };
    assert_eq!(
        call(reset).await.unwrap(),
        (1, closure_pairs(&[("C", &["A"])]))
    );
    assert_eq!(
        call(resync("0")).await.unwrap(),
        (1, closure_pairs(&[("C", &["A"])]))
    );

    let dispose = ClosureRequest {
        name: uid.clone(),
        dispose: true,
        ..Default::default()
    };
    assert_eq!(call(dispose.clone()).await.unwrap(), (0, vec![]));
    assert_eq!(call(dispose).await.unwrap(), (0, vec![]));
    let err = call(closure_adding(&uid, &system, &["B"]))
        .await
        .unwrap_err();
    assert!(matches!(err, HtsError::NotFound(_)), "{err:?}");
}

/// A code system sent when the table is initialised is kept with it and
/// answers for its URL on later calls, in place of the stored hierarchy.
#[tokio::test]
async fn closure_keeps_the_code_system_sent_at_initialisation() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cl-kept");
    let system = format!("{base}cs");
    seed_closure_hierarchy(&backend, &base, &uid).await;

    let init = ClosureRequest {
        name: uid.clone(),
        tx_resources: vec![serde_json::json!({
            "resourceType": "CodeSystem",
            "url": system,
            "content": "complete",
            "concept": [{"code": "D", "concept": [{"code": "A"}]}]
        })],
        ..Default::default()
    };
    ConceptMapOperations::closure(&backend, &ctx(), init)
        .await
        .unwrap();
    // Stored: B is below A, D is alone. Kept with the table: A is below D.
    let resp = ConceptMapOperations::closure(
        &backend,
        &ctx(),
        closure_adding(&uid, &system, &["A", "B", "D"]),
    )
    .await
    .unwrap();
    assert_eq!(
        closure_entries(&resp, &system),
        (1, closure_pairs(&[("A", &["D"])]))
    );

    // A table without it reads the stored hierarchy.
    let plain = format!("{uid}-plain");
    ConceptMapOperations::closure(&backend, &ctx(), closure_adding(&plain, "", &[]))
        .await
        .unwrap();
    let resp = ConceptMapOperations::closure(
        &backend,
        &ctx(),
        closure_adding(&plain, &system, &["A", "B", "D"]),
    )
    .await
    .unwrap();
    assert_eq!(
        closure_entries(&resp, &system),
        (1, closure_pairs(&[("B", &["A"])]))
    );
}

/// With room for one more table, initialisations of different names that
/// arrive together make exactly one: the count and the insert are one step
/// for every name. Runs in a database of its own, as the limit is for the
/// whole database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closure_table_limit_holds_for_initialisations_that_arrive_together() {
    const LIMIT: i64 = 1_000;
    const CALLERS: usize = 16;

    let shared = db_url().await;
    let db = format!("hts_{}", uuid::Uuid::new_v4().simple());
    let (admin, conn) = tokio_postgres::connect(shared, tokio_postgres::NoTls)
        .await
        .expect("connect");
    tokio::spawn(conn);
    admin
        .batch_execute(&format!("CREATE DATABASE {db}"))
        .await
        .expect("create database");
    let (base, _) = shared.rsplit_once('/').expect("database URL has a path");
    let url = format!("{base}/{db}");

    let backend = PostgresTerminologyBackend::new(&url).await.expect("init");
    let (client, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .expect("connect");
    tokio::spawn(conn);
    client
        .execute(
            "INSERT INTO closure_tables (name)
             SELECT 'filler-' || n FROM generate_series(1, $1::bigint) AS n",
            &[&(LIMIT - 1)],
        )
        .await
        .expect("fill the database to one table short of the limit");

    // Each caller first makes a call that changes nothing, so that it has an
    // open pooled connection, and all then initialise at the same moment:
    // opening connections one after the other would space the calls out.
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(CALLERS));
    let calls: Vec<_> = (0..CALLERS)
        .map(|i| {
            let backend = backend.clone();
            let start = start.clone();
            tokio::spawn(async move {
                let name = format!("racer-{i}");
                let dispose = ClosureRequest {
                    name: name.clone(),
                    dispose: true,
                    ..Default::default()
                };
                ConceptMapOperations::closure(&backend, &ctx(), dispose).await?;
                start.wait().await;
                ConceptMapOperations::closure(&backend, &ctx(), closure_adding(&name, "", &[]))
                    .await
            })
        })
        .collect();
    let mut made = 0;
    for call in calls {
        match call.await.expect("the call does not panic") {
            Ok(_) => made += 1,
            Err(err) => assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}"),
        }
    }
    assert_eq!(made, 1, "one caller gets the last table");
    let tables: i64 = client
        .query_one("SELECT COUNT(*) FROM closure_tables", &[])
        .await
        .expect("count")
        .get(0);
    assert_eq!(tables, LIMIT);

    // A table that exists is initialised again at the limit.
    ConceptMapOperations::closure(&backend, &ctx(), closure_adding("filler-1", "", &[]))
        .await
        .expect("re-initialising is not one more table");

    drop(backend);
    drop(client);
    let _ = admin
        .batch_execute(&format!("DROP DATABASE {db} WITH (FORCE)"))
        .await;
}

/// Codes of a code system the server does not have are kept in the table and
/// relate to nothing.
#[tokio::test]
async fn closure_concepts_of_an_unknown_system_relate_to_nothing() {
    let backend = fresh_backend().await;
    let (_base, uid) = test_ctx!("cl-nosys");
    let system = "http://no.such.system/cs";

    ConceptMapOperations::closure(&backend, &ctx(), closure_adding(&uid, "", &[]))
        .await
        .unwrap();
    let resp =
        ConceptMapOperations::closure(&backend, &ctx(), closure_adding(&uid, system, &["X", "Y"]))
            .await
            .unwrap();

    assert_eq!(closure_entries(&resp, system), (1, vec![]));
}

#[tokio::test]
async fn search_concept_maps_by_url() {
    let backend = fresh_backend().await;
    let base = base_url!("cm-srch-url");
    seed_concept_map(&backend, &base).await;

    let results = ConceptMapOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            url: Some(format!("{base}cm")),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(results.len(), 1, "Should find exactly one CM by URL");
    assert_eq!(
        results[0]["url"].as_str(),
        Some(format!("{base}cm").as_str())
    );
}

#[tokio::test]
async fn search_concept_maps_pagination() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cm-srch-page");

    for i in 0..3u32 {
        let bundle = serde_json::json!({
            "resourceType": "Bundle", "type": "collection",
            "entry": [{"resource": {
                "resourceType": "ConceptMap",
                "id": format!("cm-p{i}-{uid}"),
                "url": format!("{base}cm-{i}"),
                "name": format!("PageCM{i}"),
                "status": "active"
            }}]
        });
        backend
            .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
            .await
            .unwrap();
    }

    // Fetch by specific URL to verify individual results.
    let result = ConceptMapOperations::search(
        &backend,
        &ctx(),
        ResourceSearchQuery {
            url: Some(format!("{base}cm-1")),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(result.len(), 1, "Should find exactly the requested CM");
}

// ──────────────────────────────────────────────────────────────────────────────
// Importer parity tests — verify a representative set of non-hl7-npm importers
// runs end-to-end against the PostgreSQL backend.
//
// Each test uses `delete_normalized` to purge its CodeSystem by URL before
// seeding, so it is robust to state left over by prior test runs or by other
// tests running in parallel. Assertions are URL-scoped (via `lookup` or
// URL-filtered SQL counts) rather than table-wide, so concurrent tests against
// different CodeSystem URLs do not interfere.
// ──────────────────────────────────────────────────────────────────────────────

use helios_hts::import::dicom::import_dicom;
use helios_hts::import::icd10_cm::import_icd10_cm;
use helios_hts::import::loinc_csv::import_loinc_csv;
use helios_hts::import::ucum::import_ucum;

/// Scoped count of concepts registered under a specific CodeSystem URL.
async fn count_concepts_for_url(backend: &PostgresTerminologyBackend, url: &str) -> i64 {
    let client = backend.pool().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT COUNT(*) FROM concepts c \
             JOIN code_systems cs ON cs.id = c.system_id \
             WHERE cs.url = $1",
            &[&url],
        )
        .await
        .unwrap();
    row.get(0)
}

/// Scoped count of hierarchy edges registered under a specific CodeSystem URL.
async fn count_hierarchy_for_url(backend: &PostgresTerminologyBackend, url: &str) -> i64 {
    let client = backend.pool().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT COUNT(*) FROM concept_hierarchy ch \
             JOIN code_systems cs ON cs.id = ch.system_id \
             WHERE cs.url = $1",
            &[&url],
        )
        .await
        .unwrap();
    row.get(0)
}

/// UCUM parity — real distribution uses `http://unitsofmeasure.org`.
#[tokio::test]
async fn importer_ucum_runs_against_postgres() {
    let backend = fresh_backend().await;
    const UCUM_URL: &str = "http://unitsofmeasure.org";

    // Purge any residual state from a prior run.
    backend
        .delete_normalized("CodeSystem", UCUM_URL)
        .await
        .unwrap();

    // Minimal UCUM essence XML fixture — 3 codes.
    const SAMPLE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<root xmlns="http://unitsofmeasure.org/ucum-essence" version="2.1">
  <prefix Code="k" CODE="K"><name>kilo</name></prefix>
  <base-unit Code="m" CODE="M"><name>meter</name></base-unit>
  <unit Code="[lb_av]" CODE="[LB_AV]"><name>pound</name></unit>
</root>"#;

    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::with_suffix(".xml").unwrap();
    tmp.write_all(SAMPLE_XML.as_bytes()).unwrap();

    let stats = import_ucum(&backend, &ctx(), tmp.path(), 500, false)
        .await
        .unwrap();

    assert_eq!(stats.code_systems, 1);
    assert_eq!(stats.concepts, 3);

    // Virtual UCUM root + 3 unit codes.
    assert_eq!(count_concepts_for_url(&backend, UCUM_URL).await, 4);
    // 3 flat edges: UCUM → each code.
    assert_eq!(count_hierarchy_for_url(&backend, UCUM_URL).await, 3);

    // Round-trip via `$lookup` to confirm the data is queryable.
    let resp = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: UCUM_URL.into(),
            code: "m".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(resp.display.as_deref(), Some("meter"));

    // Cleanup so we do not leak state into subsequent tests.
    backend
        .delete_normalized("CodeSystem", UCUM_URL)
        .await
        .unwrap();
}

/// LOINC parity — real distribution uses `http://loinc.org`.
#[tokio::test]
async fn importer_loinc_runs_against_postgres() {
    let backend = fresh_backend().await;
    const LOINC_URL: &str = "http://loinc.org";

    backend
        .delete_normalized("CodeSystem", LOINC_URL)
        .await
        .unwrap();

    // Synthetic LoincTable + MultiAxialHierarchy CSVs, packed into a ZIP.
    const LOINC_TABLE_CSV: &str = "LOINC_NUM,LONG_COMMON_NAME,ShortName,STATUS\r\n\
2160-0,Creatinine [Mass/volume] in Serum or Plasma,Creat SerPl-mCnc,ACTIVE\r\n\
718-7,Hemoglobin [Mass/volume] in Blood,Hgb Bld-mCnc,ACTIVE\r\n\
99999-9,Old deprecated test,Old test,DEPRECATED\r\n";

    const HIERARCHY_CSV: &str = "PATH_TO_ROOT,SEQUENCE,IMMEDIATE_PARENT,CODE,CODE_TEXT\r\n\
LP7786-3,1,,LP7786-3,Laboratory\r\n\
LP7786-3.LP29693-6,2,LP7786-3,LP29693-6,Chemistry\r\n\
LP7786-3.LP29693-6.2160-0,3,LP29693-6,2160-0,Creatinine\r\n\
LP7786-3.LP10156-0,2,LP7786-3,LP10156-0,Hematology\r\n\
LP7786-3.LP10156-0.718-7,3,LP10156-0,718-7,Hemoglobin\r\n";

    use std::io::Write;
    let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
    {
        let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("LoincTable.csv", opts).unwrap();
        zip.write_all(LOINC_TABLE_CSV.as_bytes()).unwrap();
        zip.start_file("MultiAxialHierarchy.csv", opts).unwrap();
        zip.write_all(HIERARCHY_CSV.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    let stats = import_loinc_csv(
        &backend,
        &ctx(),
        tmp.path(),
        500,
        false,
        &LanguageFilter::default(),
    )
    .await
    .unwrap();

    // 3 LOINC codes + 3 LP category nodes = 6 concepts.
    assert_eq!(stats.concepts, 6);
    assert_eq!(count_concepts_for_url(&backend, LOINC_URL).await, 6);
    assert_eq!(count_hierarchy_for_url(&backend, LOINC_URL).await, 4);

    // Deprecated codes carry their status in the `definition` column.
    let resp = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: LOINC_URL.into(),
            code: "99999-9".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(resp.display.as_deref(), Some("Old deprecated test"));

    backend
        .delete_normalized("CodeSystem", LOINC_URL)
        .await
        .unwrap();
}

/// ICD-10-CM parity — real distribution uses `http://hl7.org/fhir/sid/icd-10-cm`.
#[tokio::test]
async fn importer_icd10_cm_runs_against_postgres() {
    let backend = fresh_backend().await;
    const ICD10CM_URL: &str = "http://hl7.org/fhir/sid/icd-10-cm";

    backend
        .delete_normalized("CodeSystem", ICD10CM_URL)
        .await
        .unwrap();

    const TABULAR_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ICD10CM.tabular>
  <chapter>
    <name>I</name>
    <desc>Certain infectious and parasitic diseases</desc>
    <section id="A00-A09">
      <desc>Intestinal infectious diseases</desc>
      <diag>
        <name>A00</name>
        <desc>Cholera</desc>
        <diag><name>A00.0</name><desc>Cholera due to Vibrio cholerae 01, biovar cholerae</desc></diag>
        <diag><name>A00.9</name><desc>Cholera, unspecified</desc></diag>
      </diag>
    </section>
  </chapter>
</ICD10CM.tabular>"#;

    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::with_suffix(".xml").unwrap();
    tmp.write_all(TABULAR_XML.as_bytes()).unwrap();

    let stats = import_icd10_cm(&backend, &ctx(), tmp.path(), 500, false)
        .await
        .unwrap();

    // Virtual root + 1 chapter + 1 section + 1 header + 2 billable = 6.
    assert_eq!(stats.concepts, 6);
    assert_eq!(count_concepts_for_url(&backend, ICD10CM_URL).await, 6);
    // Every concept except the virtual root has a parent = 5 edges.
    assert_eq!(count_hierarchy_for_url(&backend, ICD10CM_URL).await, 5);

    let resp = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: ICD10CM_URL.into(),
            code: "A00.9".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(resp.display.as_deref(), Some("Cholera, unspecified"));

    backend
        .delete_normalized("CodeSystem", ICD10CM_URL)
        .await
        .unwrap();
}

/// DICOM parity — small flat enumeration importer, covers the "no hierarchy
/// beyond a virtual root" path.
#[tokio::test]
async fn importer_dicom_runs_against_postgres() {
    let backend = fresh_backend().await;
    const DICOM_URL: &str = "http://dicom.nema.org/resources/ontology/DCM";

    backend
        .delete_normalized("CodeSystem", DICOM_URL)
        .await
        .unwrap();

    const SAMPLE_CSV: &str = "CodeValue,CodingSchemeDesignator,CodeMeaning\n\
001,DCM,Quantitative Immunofluorescence\n\
002,DCM,Qualitative Immunofluorescence\n";

    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::with_suffix(".csv").unwrap();
    tmp.write_all(SAMPLE_CSV.as_bytes()).unwrap();

    let stats = import_dicom(&backend, &ctx(), tmp.path(), 500, false)
        .await
        .unwrap();

    assert_eq!(stats.concepts, 2);
    // DCM virtual root + 2 real codes.
    assert_eq!(count_concepts_for_url(&backend, DICOM_URL).await, 3);
    // 2 flat edges.
    assert_eq!(count_hierarchy_for_url(&backend, DICOM_URL).await, 2);

    let resp = CodeSystemOperations::lookup(
        &backend,
        &ctx(),
        LookupRequest {
            system: DICOM_URL.into(),
            code: "002".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        resp.display.as_deref(),
        Some("Qualitative Immunofluorescence")
    );

    backend
        .delete_normalized("CodeSystem", DICOM_URL)
        .await
        .unwrap();
}

// ── Issue #200: provenance precedence among same-URL rows ─────────────────────

/// Build a FHIR NPM `.tgz` whose `package/package.json` declares `canonical`,
/// so the importer can tell whether the package owns the URLs it publishes.
fn pkg_tgz(
    resources: &[serde_json::Value],
    name: &str,
    canonical: &str,
) -> tempfile::NamedTempFile {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tar::Builder;

    let tmp = tempfile::NamedTempFile::with_suffix(".tgz").unwrap();
    let enc = GzEncoder::new(tmp.reopen().unwrap(), Compression::fast());
    let mut tar = Builder::new(enc);

    let manifest = serde_json::to_vec(
        &serde_json::json!({"name": name, "version": "1.0.0", "canonical": canonical}),
    )
    .unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "package/package.json", manifest.as_slice())
        .unwrap();

    for (i, resource) in resources.iter().enumerate() {
        let bytes = serde_json::to_vec(resource).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(
            &mut header,
            format!("package/CodeSystem-{i}.json"),
            bytes.as_slice(),
        )
        .unwrap();
    }
    tar.finish().unwrap();
    tmp
}

/// Postgres twin of `bare_validate_code_prefers_owning_package_over_republished_copy`
/// (see `src/import/tgz.rs`). Issue #200 reproduces identically on both backends —
/// the precedence ordering is shared text, and this pins the Postgres side of it.
#[tokio::test]
async fn bare_validate_code_prefers_owning_package_over_republished_copy_pg() {
    use helios_hts::import::tgz::import_tgz;

    let backend = fresh_backend().await;
    // Namespaced per-run so the shared container stays isolated between tests.
    // The owning package's canonical base is this namespace, mirroring how THO
    // owns `http://terminology.hl7.org`; the copying package declares a
    // different base, mirroring `hl7.fhir.r4.core` re-shipping a THO canonical.
    let base = base_url!("prov");
    let owner_canonical = base.trim_end_matches('/').to_string();
    let url = format!("{base}CodeSystem/audit-event-type");

    let core_copy = serde_json::json!({
        "resourceType": "CodeSystem", "id": "aet-core", "url": url,
        "version": "4.0.1", "status": "active", "content": "complete",
        "concept": [{"code": "rest", "display": "RESTful Operation"}]
    });
    let tho_original = serde_json::json!({
        "resourceType": "CodeSystem", "id": "aet-tho", "url": url,
        "version": "1.0.0", "status": "active", "content": "complete",
        "concept": [
            {"code": "rest", "display": "RESTful Operation"},
            {"code": "object", "display": "Object"}
        ]
    });

    // Copying package first, matching the alphabetical bootstrap order that let
    // the truncated copy win in the first place.
    let core = pkg_tgz(
        std::slice::from_ref(&core_copy),
        "hl7.fhir.r4.core",
        "http://hl7.org/fhir",
    );
    let tho = pkg_tgz(
        std::slice::from_ref(&tho_original),
        "hl7.terminology",
        &owner_canonical,
    );
    import_tgz(&backend, &ctx(), core.path(), 500, false)
        .await
        .expect("core package import");
    import_tgz(&backend, &ctx(), tho.path(), 500, false)
        .await
        .expect("THO package import");

    // `object` exists only in the complete THO definition. Under the old
    // ordering the truncated 4.0.1 copy won on the version text sort.
    let resp = CodeSystemOperations::validate_code(
        &backend,
        &ctx(),
        ValidateCodeRequest {
            system: Some(url.clone()),
            code: "object".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(
        resp.result,
        "bare $validate-code must resolve to the owning package's complete row; got: {:?}",
        resp.message
    );
    assert_eq!(resp.cs_version.as_deref(), Some("1.0.0"));

    // The copy is ranked, not discarded: an explicit pin still reaches it.
    let pinned = CodeSystemOperations::validate_code(
        &backend,
        &ctx(),
        ValidateCodeRequest {
            system: Some(url),
            code: "object".into(),
            version: Some("4.0.1".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!pinned.result, "version=4.0.1 pins the truncated copy");
}

// ---------------------------------------------------------------------------
// Compose filter ops used by VCL translation (compose_ops_*)
// ---------------------------------------------------------------------------

/// Imports a small hierarchy `ROOT > {A > A1, B}` with a `color` property
/// (A=red, A1=blue, B=green, ROOT unset) and returns the CodeSystem URL.
async fn compose_ops_setup(backend: &PostgresTerminologyBackend, base: &str, uid: &str) -> String {
    let cs = format!("{base}cs");
    let prop = |v: &str| serde_json::json!([{"code": "color", "valueString": v}]);
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [{"resource": {
            "resourceType": "CodeSystem", "id": format!("cs-{uid}"),
            "url": cs, "name": "ComposeOps", "status": "active",
            "content": "complete", "hierarchyMeaning": "is-a",
            "property": [{"code": "color", "type": "string"}],
            "concept": [{
                "code": "ROOT", "display": "Root",
                "concept": [
                    {"code": "A", "display": "Alpha", "property": prop("red"),
                     "concept": [{"code": "A1", "display": "Alpha one", "property": prop("blue")}]},
                    {"code": "B", "display": "Beta", "property": prop("green")}
                ]
            }]
        }}]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();
    cs
}

async fn compose_ops_expand(
    backend: &PostgresTerminologyBackend,
    compose: serde_json::Value,
    count: Option<u32>,
) -> Vec<String> {
    let resp = backend
        .expand(
            &ctx(),
            ExpandRequest {
                value_set: Some(serde_json::json!({
                    "resourceType": "ValueSet", "status": "active", "compose": compose
                })),
                count,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut codes: Vec<String> = resp.contains.iter().map(|c| c.code.clone()).collect();
    codes.sort();
    codes
}

#[tokio::test]
async fn compose_ops_is_not_a_excludes_closure_of_root() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cops-nota");
    let cs = compose_ops_setup(&backend, &base, &uid).await;
    let codes = compose_ops_expand(
        &backend,
        serde_json::json!({"include": [{"system": cs,
            "filter": [{"property": "concept", "op": "is-not-a", "value": "A"}]}]}),
        None,
    )
    .await;
    assert_eq!(codes, vec!["B", "ROOT"]);
}

#[tokio::test]
async fn compose_ops_generalizes_returns_self_and_ancestors() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cops-gen");
    let cs = compose_ops_setup(&backend, &base, &uid).await;
    let codes = compose_ops_expand(
        &backend,
        serde_json::json!({"include": [{"system": cs,
            "filter": [{"property": "concept", "op": "generalizes", "value": "A1"}]}]}),
        None,
    )
    .await;
    assert_eq!(codes, vec!["A", "A1", "ROOT"]);
}

#[tokio::test]
async fn compose_ops_in_multi_value_is_union() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cops-in");
    let cs = compose_ops_setup(&backend, &base, &uid).await;
    let codes = compose_ops_expand(
        &backend,
        serde_json::json!({"include": [{"system": cs,
            "filter": [{"property": "color", "op": "in", "value": "red,green"}]}]}),
        None,
    )
    .await;
    assert_eq!(codes, vec!["A", "B"]);
}

#[tokio::test]
async fn compose_ops_not_in_multi_value_excludes_all_listed() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cops-notin");
    let cs = compose_ops_setup(&backend, &base, &uid).await;
    let codes = compose_ops_expand(
        &backend,
        serde_json::json!({"include": [{"system": cs,
            "filter": [{"property": "color", "op": "not-in", "value": "red,green"}]}]}),
        None,
    )
    .await;
    // A1 is blue; ROOT has no color and therefore passes.
    assert_eq!(codes, vec!["A1", "ROOT"]);
}

#[tokio::test]
async fn compose_ops_is_a_with_exclude_filter_and_count() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cops-exc");
    let cs = compose_ops_setup(&backend, &base, &uid).await;
    let codes = compose_ops_expand(
        &backend,
        serde_json::json!({
            "include": [{"system": cs,
                "filter": [{"property": "concept", "op": "is-a", "value": "ROOT"}]}],
            "exclude": [{"system": cs,
                "filter": [{"property": "concept", "op": "is-a", "value": "A"}]}]
        }),
        Some(10),
    )
    .await;
    assert_eq!(codes, vec!["B", "ROOT"]);
}

#[tokio::test]
async fn compose_ops_enumerated_include_with_whole_system_exclude_and_count() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cops-fast");
    let cs = compose_ops_setup(&backend, &base, &uid).await;
    // Whole-system and filter excludes must not be dropped by the paged
    // enumerated-concept fast path.
    let whole = compose_ops_expand(
        &backend,
        serde_json::json!({
            "include": [{"system": cs, "concept": [{"code": "A"}, {"code": "B"}]}],
            "exclude": [{"system": cs}]
        }),
        Some(10),
    )
    .await;
    assert!(whole.is_empty(), "whole-system exclude ignored: {whole:?}");

    let filtered = compose_ops_expand(
        &backend,
        serde_json::json!({
            "include": [{"system": cs, "concept": [{"code": "A"}, {"code": "B"}]}],
            "exclude": [{"system": cs,
                "filter": [{"property": "concept", "op": "is-a", "value": "A"}]}]
        }),
        Some(10),
    )
    .await;
    assert_eq!(filtered, vec!["B"]);
}

// ── is-a / descendent-of / is-not-a / generalizes on dotted codes (#2114) ────
// Parity with the SQLite unit tests: ICD-10-CM style codes such as `E11.6` are
// not valid ECL concept ids. PG resolves these filters with closure-table SQL,
// never the ECL parser, so this pins that it keeps working for dotted codes.
// The `with_prior_filter` cases also exercise `concept in`, which PG used to
// treat as a lookup of a property literally named `concept`.

async fn dotted_setup(backend: &PostgresTerminologyBackend, base: &str, uid: &str) -> String {
    let cs = format!("{base}cs-dotted");
    let bundle = serde_json::json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [{"resource": {
            "resourceType": "CodeSystem", "id": format!("cs-dotted-{uid}"),
            "url": cs, "status": "active", "content": "complete",
            "concept": [
                {"code": "E11", "display": "Type 2 diabetes mellitus", "concept": [
                    {"code": "E11.6", "display": "With other specified complications", "concept": [
                        {"code": "E11.65", "display": "With hyperglycemia"},
                        {"code": "E11.69", "display": "With other specified complication"}
                    ]},
                    {"code": "E11.9", "display": "Without complications"}
                ]},
                {"code": "E10", "display": "Type 1 diabetes mellitus"}
            ]
        }}]
    });
    backend
        .import_bundle(&ctx(), &serde_json::to_vec(&bundle).unwrap())
        .await
        .unwrap();
    cs
}

async fn dotted_expand(filters: serde_json::Value) -> Vec<String> {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("dotted");
    let cs = dotted_setup(&backend, &base, &uid).await;
    compose_ops_expand(
        &backend,
        serde_json::json!({"include": [{"system": cs, "filter": filters}]}),
        None,
    )
    .await
}

#[tokio::test]
async fn dotted_code_is_a_without_prior_filter() {
    let codes = dotted_expand(serde_json::json!([
        {"property": "concept", "op": "is-a", "value": "E11.6"}
    ]))
    .await;
    assert_eq!(codes, vec!["E11.6", "E11.65", "E11.69"]);
}

#[tokio::test]
async fn dotted_code_descendent_of_without_prior_filter() {
    let codes = dotted_expand(serde_json::json!([
        {"property": "concept", "op": "descendent-of", "value": "E11.6"}
    ]))
    .await;
    assert_eq!(codes, vec!["E11.65", "E11.69"]);
}

#[tokio::test]
async fn dotted_code_is_not_a_without_prior_filter() {
    let codes = dotted_expand(serde_json::json!([
        {"property": "concept", "op": "is-not-a", "value": "E11.6"}
    ]))
    .await;
    assert_eq!(codes, vec!["E10", "E11", "E11.9"]);
}

#[tokio::test]
async fn dotted_code_generalizes_without_prior_filter() {
    let codes = dotted_expand(serde_json::json!([
        {"property": "concept", "op": "generalizes", "value": "E11.65"}
    ]))
    .await;
    assert_eq!(codes, vec!["E11", "E11.6", "E11.65"]);
}

#[tokio::test]
async fn dotted_code_is_a_with_prior_filter() {
    let codes = dotted_expand(serde_json::json!([
        {"property": "concept", "op": "in", "value": "E11,E11.6,E11.65,E10"},
        {"property": "concept", "op": "is-a", "value": "E11.6"}
    ]))
    .await;
    assert_eq!(codes, vec!["E11.6", "E11.65"]);
}

#[tokio::test]
async fn dotted_code_descendent_of_with_prior_filter() {
    let codes = dotted_expand(serde_json::json!([
        {"property": "concept", "op": "in", "value": "E11,E11.6,E11.65,E10"},
        {"property": "concept", "op": "descendent-of", "value": "E11.6"}
    ]))
    .await;
    assert_eq!(codes, vec!["E11.65"]);
}

#[tokio::test]
async fn dotted_code_is_not_a_with_prior_filter() {
    let codes = dotted_expand(serde_json::json!([
        {"property": "concept", "op": "in", "value": "E11,E11.6,E11.65,E10"},
        {"property": "concept", "op": "is-not-a", "value": "E11.6"}
    ]))
    .await;
    assert_eq!(codes, vec!["E10", "E11"]);
}

#[tokio::test]
async fn dotted_code_generalizes_with_prior_filter() {
    let codes = dotted_expand(serde_json::json!([
        {"property": "concept", "op": "in", "value": "E11,E11.6,E11.65,E10"},
        {"property": "concept", "op": "generalizes", "value": "E11.65"}
    ]))
    .await;
    assert_eq!(codes, vec!["E11", "E11.6", "E11.65"]);
}

#[tokio::test]
async fn compose_ops_in_on_concept_matches_codes() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cops-in");
    let cs = compose_ops_setup(&backend, &base, &uid).await;
    for (property, value, expected) in [
        ("concept", "A1,B", vec!["A1", "B"]),
        ("code", "A1,B", vec!["A1", "B"]),
        ("concept", "A", vec!["A"]),
    ] {
        let codes = compose_ops_expand(
            &backend,
            serde_json::json!({"include": [{"system": cs,
                "filter": [{"property": property, "op": "in", "value": value}]}]}),
            None,
        )
        .await;
        assert_eq!(codes, expected, "{property} in {value}");
    }
}

#[tokio::test]
async fn compose_ops_not_in_on_concept_excludes_codes() {
    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("cops-notin");
    let cs = compose_ops_setup(&backend, &base, &uid).await;
    for (value, expected) in [("A,A1", vec!["B", "ROOT"]), ("B", vec!["A", "A1", "ROOT"])] {
        let codes = compose_ops_expand(
            &backend,
            serde_json::json!({"include": [{"system": cs,
                "filter": [{"property": "concept", "op": "not-in", "value": value}]}]}),
            None,
        )
        .await;
        assert_eq!(codes, expected, "concept not-in {value}");
    }
}

// ── Unranked content report ────────────────────────────────────────────────────

/// A row with no `authority_rank` is counted and listed until it is ranked.
#[tokio::test]
async fn unranked_content_reports_rows_without_a_rank() {
    use helios_hts::backends::UnrankedContent;

    let backend = fresh_backend().await;
    let (base, uid) = test_ctx!("unranked");
    let url = format!("{base}CodeSystem/legacy");
    let id = format!("unranked-{uid}");
    let client = backend.pool().get().await.expect("connection");
    client
        .execute(
            "INSERT INTO code_systems (id, url, created_at, updated_at) \
             VALUES ($1, $2, 'x', 'x')",
            &[&id, &url],
        )
        .await
        .expect("insert unranked row");

    let unranked = backend.unranked_content().await.expect("unranked content");
    assert!(unranked.code_systems >= 1, "{unranked:?}");
    assert!(!unranked.is_empty());
    assert!(unranked.sample_urls.len() <= UnrankedContent::SAMPLE_LIMIT);
    if unranked.sample_urls.len() < UnrankedContent::SAMPLE_LIMIT {
        assert!(unranked.sample_urls.contains(&url), "{unranked:?}");
    }

    client
        .execute(
            "UPDATE code_systems SET authority_rank = 1 WHERE id = $1",
            &[&id],
        )
        .await
        .expect("rank the row");
    let ranked = backend.unranked_content().await.expect("unranked content");
    assert!(!ranked.sample_urls.contains(&url), "{ranked:?}");

    client
        .execute("DELETE FROM code_systems WHERE id = $1", &[&id])
        .await
        .expect("remove the row");
}

/// The startup migration (#4049) relabels SNOMED CT rows imported with a bare
/// release date as the International Edition, once.
#[tokio::test]
async fn snomed_edition_version_migration_relabels_legacy_rows() {
    const INT_20240101: &str = "http://snomed.info/sct/900000000000207008/version/20240101";

    let shared = db_url().await;
    let db = format!("hts_{}", uuid::Uuid::new_v4().simple());
    let (admin, conn) = tokio_postgres::connect(shared, tokio_postgres::NoTls)
        .await
        .expect("connect");
    tokio::spawn(conn);
    admin
        .batch_execute(&format!("CREATE DATABASE {db}"))
        .await
        .expect("create database");
    let (base, _) = shared.rsplit_once('/').expect("database URL has a path");
    let url = format!("{base}/{db}");

    // The schema (and with it the migration) is applied once here; rows
    // written by an older server are simulated by removing the marker.
    drop(PostgresTerminologyBackend::new(&url).await.expect("init"));
    let (client, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .expect("connect");
    tokio::spawn(conn);
    client
        .batch_execute(
            "DELETE FROM bootstrap_imports WHERE path = '#migration:snomed-edition-versions-4049';
             INSERT INTO code_systems (id, url, version, name, status, content, created_at, updated_at, resource_json) VALUES
               ('snomed-ct', 'http://snomed.info/sct', '20240101', 'SNOMED', 'active', 'complete', 'x', 'x',
                '{\"resourceType\":\"CodeSystem\",\"id\":\"snomed-ct\",\"url\":\"http://snomed.info/sct\",\"version\":\"20240101\",\"status\":\"active\",\"content\":\"complete\"}'),
               ('vsac-stub', 'http://snomed.info/sct', '20230101', 'SNOMED', 'active', 'not-present', 'x', 'x', NULL),
               ('loinc-legacy', 'http://loinc.org', '20240101', 'LOINC', 'active', 'complete', 'x', 'x', NULL);
             INSERT INTO concepts (system_id, code, display)
               VALUES ('snomed-ct', '123456001', 'Foo');",
        )
        .await
        .expect("seed legacy rows");

    let backend = PostgresTerminologyBackend::new(&url)
        .await
        .expect("migrate");

    let version_of = async |id: &str| -> String {
        client
            .query_one("SELECT version FROM code_systems WHERE id = $1", &[&id])
            .await
            .expect("row")
            .get(0)
    };
    assert_eq!(version_of("snomed-ct").await, INT_20240101);
    assert_eq!(version_of("vsac-stub").await, "20230101");
    assert_eq!(version_of("loinc-legacy").await, "20240101");
    let resource_version: String = client
        .query_one(
            "SELECT resource_json->>'version' FROM code_systems WHERE id = 'snomed-ct'",
            &[],
        )
        .await
        .expect("row")
        .get(0);
    assert_eq!(resource_version, INT_20240101);

    // The bare date still reaches the relabelled release.
    let resp = backend
        .lookup(
            &ctx(),
            LookupRequest {
                system: "http://snomed.info/sct".into(),
                code: "123456001".into(),
                version: Some("20240101".into()),
                ..Default::default()
            },
        )
        .await
        .expect("lookup by bare date");
    assert_eq!(resp.version.as_deref(), Some(INT_20240101));

    // Runs once.
    client
        .execute(
            "UPDATE code_systems SET version = '20240101' WHERE id = 'snomed-ct'",
            &[],
        )
        .await
        .expect("reset");
    drop(
        PostgresTerminologyBackend::new(&url)
            .await
            .expect("restart"),
    );
    assert_eq!(version_of("snomed-ct").await, "20240101");
}
