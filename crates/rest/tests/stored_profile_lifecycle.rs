//! The tenant profile registry follows the StructureDefinitions stored for
//! the tenant: loaded from storage on first use, replaced on update, and
//! withdrawn on delete.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::ServerConfig;
use helios_rest::config::ValidationConfig;
use helios_rest::validation::{
    StoredProfilePage, StoredProfileSource, ValidationService, has_errors,
};
use serde_json::{Value, json};

const GOLD: &str = "http://example.org/StructureDefinition/gold";
const SILVER: &str = "http://example.org/StructureDefinition/silver";

/// A Patient profile that requires `birthDate`.
fn profile(id: &str, url: &str, name: &str) -> Value {
    json!({
        "resourceType":"StructureDefinition",
        "id":id,
        "url":url,
        "name":name,
        "status":"active",
        "kind":"resource",
        "abstract":false,
        "type":"Patient",
        "baseDefinition":"http://hl7.org/fhir/StructureDefinition/Patient",
        "derivation":"constraint",
        "differential":{"element":[
            {"id":"Patient","path":"Patient"},
            {"id":"Patient.birthDate","path":"Patient.birthDate","min":1}
        ]}
    })
}

/// A Patient that claims `url` and breaks the profile above.
fn patient_claiming(url: &str) -> Value {
    json!({"resourceType":"Patient","meta":{"profile":[url]}})
}

// ---------------------------------------------------------------------
// Over HTTP, against SQLite
// ---------------------------------------------------------------------

fn backend() -> Arc<SqliteBackend> {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(data_dir),
            ..Default::default()
        },
    )
    .unwrap();
    backend.init_schema().unwrap();
    Arc::new(backend)
}

/// A server with its own validation service over `backend`: a second call
/// with the same backend stands for a restart, or a second instance.
fn server_over(backend: Arc<SqliteBackend>) -> TestServer {
    let config = ServerConfig {
        validation: ValidationConfig {
            mode: "enforce".to_string(),
            ..Default::default()
        },
        ..ServerConfig::for_testing()
    };
    TestServer::new(helios_rest::routing::fhir_routes::create_routes(
        helios_rest::AppState::new(backend, config),
    ))
    .unwrap()
}

async fn put_profile(server: &TestServer, id: &str, url: &str, name: &str) -> TestResponse {
    server
        .put(&format!("/StructureDefinition/{id}"))
        .json(&profile(id, url, name))
        .await
}

async fn create_patient_claiming(server: &TestServer, url: &str) -> TestResponse {
    server.post("/Patient").json(&patient_claiming(url)).await
}

async fn server_with_gold() -> TestServer {
    let server = server_over(backend());
    put_profile(&server, "gold", GOLD, "Gold")
        .await
        .assert_status(StatusCode::CREATED);
    create_patient_claiming(&server, GOLD)
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    server
}

#[tokio::test]
async fn a_deleted_profile_stops_applying() {
    let server = server_with_gold().await;

    server
        .delete("/StructureDefinition/gold")
        .await
        .assert_status(StatusCode::NO_CONTENT);

    create_patient_claiming(&server, GOLD)
        .await
        .assert_status(StatusCode::CREATED);
}

#[tokio::test]
async fn a_conditionally_deleted_profile_stops_applying() {
    let server = server_with_gold().await;

    server
        .delete("/StructureDefinition?_id=gold")
        .await
        .assert_status(StatusCode::NO_CONTENT);

    create_patient_claiming(&server, GOLD)
        .await
        .assert_status(StatusCode::CREATED);
}

async fn delete_through_bundle(kind: &str) {
    let server = server_with_gold().await;

    server
        .post("/")
        .json(&json!({"resourceType":"Bundle","type":kind,"entry":[
            {"request":{"method":"DELETE","url":"StructureDefinition/gold"}}
        ]}))
        .await
        .assert_status(StatusCode::OK);

    create_patient_claiming(&server, GOLD)
        .await
        .assert_status(StatusCode::CREATED);
}

#[tokio::test]
async fn a_profile_deleted_by_a_batch_entry_stops_applying() {
    delete_through_bundle("batch").await;
}

#[tokio::test]
async fn a_profile_deleted_by_a_transaction_entry_stops_applying() {
    delete_through_bundle("transaction").await;
}

#[tokio::test]
async fn a_stored_profile_applies_after_a_restart() {
    let backend = backend();
    let first = server_over(Arc::clone(&backend));
    put_profile(&first, "gold", GOLD, "Gold")
        .await
        .assert_status(StatusCode::CREATED);

    let restarted = server_over(backend);

    create_patient_claiming(&restarted, GOLD)
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_profile_deleted_before_a_restart_does_not_come_back() {
    let backend = backend();
    let first = server_over(Arc::clone(&backend));
    put_profile(&first, "gold", GOLD, "Gold")
        .await
        .assert_status(StatusCode::CREATED);
    first
        .delete("/StructureDefinition/gold")
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let restarted = server_over(backend);

    create_patient_claiming(&restarted, GOLD)
        .await
        .assert_status(StatusCode::CREATED);
}

#[tokio::test]
async fn an_update_that_changes_the_url_retires_the_old_one() {
    let server = server_with_gold().await;

    put_profile(&server, "gold", SILVER, "Silver")
        .await
        .assert_status(StatusCode::OK);

    create_patient_claiming(&server, GOLD)
        .await
        .assert_status(StatusCode::CREATED);
    create_patient_claiming(&server, SILVER)
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn deleting_a_profile_restores_the_one_it_shadowed() {
    let server = server_over(backend());
    put_profile(&server, "gold-a", GOLD, "GoldA")
        .await
        .assert_status(StatusCode::CREATED);
    put_profile(&server, "gold-b", GOLD, "GoldB")
        .await
        .assert_status(StatusCode::CREATED);

    server
        .delete("/StructureDefinition/gold-b")
        .await
        .assert_status(StatusCode::NO_CONTENT);

    create_patient_claiming(&server, GOLD)
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
}

/// A profile whose slice discriminator paths overlap, which the converter
/// panics on (#3403).
fn unconvertible_profile() -> Value {
    json!({
        "resourceType":"StructureDefinition",
        "id":"odd-slices",
        "url":"http://example.org/StructureDefinition/odd-slices",
        "name":"OddSlices",
        "status":"active",
        "kind":"resource",
        "abstract":false,
        "type":"Patient",
        "baseDefinition":"http://hl7.org/fhir/StructureDefinition/Patient",
        "derivation":"constraint",
        "differential":{"element":[
            {"id":"Patient","path":"Patient"},
            {"id":"Patient.identifier","path":"Patient.identifier",
             "slicing":{"discriminator":[
                 {"type":"value","path":"system"},
                 {"type":"value","path":"system.value"}],"rules":"open"}},
            {"id":"Patient.identifier:S","path":"Patient.identifier","sliceName":"S","min":1},
            {"id":"Patient.identifier:S.system","path":"Patient.identifier.system",
             "fixedUri":"http://example.org/ids"},
            {"id":"Patient.identifier:S.system.value",
             "path":"Patient.identifier.system.value","fixedString":"x"}
        ]}
    })
}

#[tokio::test]
async fn a_stored_definition_the_converter_panics_on_leaves_validation_working() {
    let backend = backend();
    let first = server_over(Arc::clone(&backend));
    first
        .put("/StructureDefinition/odd-slices")
        .json(&unconvertible_profile())
        .await
        .assert_status(StatusCode::CREATED);
    put_profile(&first, "gold", GOLD, "Gold")
        .await
        .assert_status(StatusCode::CREATED);

    let restarted = server_over(backend);

    restarted
        .post("/Patient")
        .json(&json!({"resourceType":"Patient","active":true}))
        .await
        .assert_status(StatusCode::CREATED);
    create_patient_claiming(&restarted, GOLD)
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
}

// ---------------------------------------------------------------------
// The service against a scripted source
// ---------------------------------------------------------------------

const TENANT: &str = "acme";

/// Serves `pages` one per call, the cursor being the page index.
#[derive(Default)]
struct ScriptedSource {
    pages: Mutex<Vec<Vec<Value>>>,
    calls: AtomicUsize,
    fails: bool,
    /// Run once, during the first call: a write landing while the load reads.
    during_first_call: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl ScriptedSource {
    fn serving(pages: Vec<Vec<Value>>) -> Self {
        Self {
            pages: Mutex::new(pages),
            ..Default::default()
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl StoredProfileSource for ScriptedSource {
    async fn page(
        &self,
        _tenant: &str,
        _version: FhirVersion,
        cursor: Option<String>,
    ) -> Result<StoredProfilePage, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fails {
            return Err("storage unavailable".to_string());
        }
        let index = cursor.map_or(0, |cursor| cursor.parse::<usize>().unwrap());
        let (definitions, last) = {
            let pages = self.pages.lock().unwrap();
            (
                pages.get(index).cloned().unwrap_or_default(),
                index + 1 >= pages.len(),
            )
        };
        let interruption = self.during_first_call.lock().unwrap().take();
        if let Some(interruption) = interruption {
            interruption();
        }
        Ok(StoredProfilePage {
            definitions,
            next: (!last).then(|| (index + 1).to_string()),
        })
    }
}

async fn applies(service: &ValidationService, url: &str) -> bool {
    let issues = service
        .validate_resource(
            FhirVersion::default(),
            &patient_claiming(url),
            Vec::new(),
            Some(TENANT),
        )
        .await;
    has_errors(&issues)
}

#[tokio::test]
async fn stored_profiles_are_loaded_once_and_across_pages() {
    let source = Arc::new(ScriptedSource::serving(vec![
        vec![profile("gold", GOLD, "Gold")],
        vec![profile("silver", SILVER, "Silver")],
    ]));
    let service = ValidationService::new();
    service.attach_profile_source(source.clone());

    assert!(applies(&service, GOLD).await);
    assert!(applies(&service, SILVER).await);
    assert_eq!(
        source.calls(),
        2,
        "one call per page, on the first use only"
    );
}

#[tokio::test]
async fn a_failed_load_does_not_fail_the_validation_and_is_not_repeated_at_once() {
    let source = Arc::new(ScriptedSource {
        fails: true,
        ..Default::default()
    });
    let service = ValidationService::new();
    service.attach_profile_source(source.clone());

    assert!(!applies(&service, GOLD).await);
    assert!(!applies(&service, GOLD).await);
    assert_eq!(source.calls(), 1);
}

#[tokio::test]
async fn a_removed_profile_stops_applying_and_storage_is_read_again() {
    let source = Arc::new(ScriptedSource::serving(vec![vec![
        profile("gold", GOLD, "Gold"),
        profile("silver", SILVER, "Silver"),
    ]]));
    let service = ValidationService::new();
    service.attach_profile_source(source.clone());
    assert!(applies(&service, GOLD).await);

    *source.pages.lock().unwrap() = vec![vec![profile("silver", SILVER, "Silver")]];
    service.remove_stored_profile(TENANT, "gold");

    assert!(!applies(&service, GOLD).await);
    assert!(applies(&service, SILVER).await);
    assert_eq!(source.calls(), 2);
}

#[tokio::test]
async fn a_profile_is_removed_without_a_source() {
    let service = ValidationService::new();
    service.upsert_stored_profile(
        TENANT,
        FhirVersion::default(),
        &profile("gold", GOLD, "Gold"),
    );
    assert!(applies(&service, GOLD).await);

    service.remove_stored_profile(TENANT, "gold");

    assert!(!applies(&service, GOLD).await);
}

#[tokio::test]
async fn removing_one_tenants_profile_leaves_another_tenants() {
    let service = ValidationService::new();
    service.upsert_stored_profile(
        "other",
        FhirVersion::default(),
        &profile("gold", GOLD, "Gold"),
    );
    service.upsert_stored_profile(
        TENANT,
        FhirVersion::default(),
        &profile("gold", GOLD, "Gold"),
    );

    service.remove_stored_profile("other", "gold");

    assert!(applies(&service, GOLD).await);
}

#[tokio::test]
async fn reset_drops_every_profile_of_the_tenant() {
    let service = ValidationService::new();
    service.upsert_stored_profile(
        TENANT,
        FhirVersion::default(),
        &profile("gold", GOLD, "Gold"),
    );
    service.upsert_stored_profile(
        TENANT,
        FhirVersion::default(),
        &profile("silver", SILVER, "Silver"),
    );

    service.reset_stored_profiles(TENANT);

    assert!(!applies(&service, GOLD).await);
    assert!(!applies(&service, SILVER).await);
}

#[tokio::test]
async fn a_write_that_lands_during_the_load_is_not_lost() {
    let service = Arc::new(ValidationService::new());
    let source = Arc::new(ScriptedSource::serving(vec![vec![profile(
        "gold", GOLD, "Gold",
    )]]));
    let written = {
        let service = Arc::clone(&service);
        let source = Arc::clone(&source);
        move || {
            *source.pages.lock().unwrap() = vec![vec![
                profile("gold", GOLD, "Gold"),
                profile("silver", SILVER, "Silver"),
            ]];
            service.upsert_stored_profile(
                TENANT,
                FhirVersion::default(),
                &profile("silver", SILVER, "Silver"),
            );
        }
    };
    *source.during_first_call.lock().unwrap() = Some(Box::new(written));
    service.attach_profile_source(source.clone());

    assert!(applies(&service, GOLD).await);
    assert!(applies(&service, SILVER).await);
    assert_eq!(
        source.calls(),
        2,
        "the load that read across the write is repeated"
    );
}

// A source that trails the writes the service was told about, as a search
// index does until it refreshes.

#[tokio::test]
async fn a_profile_written_before_storage_shows_it_survives_the_load() {
    let source = Arc::new(ScriptedSource::serving(vec![vec![]]));
    let service = ValidationService::new();
    service.attach_profile_source(source.clone());
    service.upsert_stored_profile(
        TENANT,
        FhirVersion::default(),
        &profile("gold", GOLD, "Gold"),
    );

    assert!(applies(&service, GOLD).await);
    assert_eq!(source.calls(), 1);
}

#[tokio::test]
async fn a_removed_profile_does_not_come_back_from_a_read_that_still_has_it() {
    let source = Arc::new(ScriptedSource::serving(vec![vec![
        profile("gold", GOLD, "Gold"),
        profile("silver", SILVER, "Silver"),
    ]]));
    let service = ValidationService::new();
    service.attach_profile_source(source.clone());
    assert!(applies(&service, GOLD).await);

    service.remove_stored_profile(TENANT, "gold");

    assert!(!applies(&service, GOLD).await);
    assert!(applies(&service, SILVER).await);
    assert_eq!(source.calls(), 2);
}

#[tokio::test]
async fn an_update_is_kept_over_the_older_version_a_read_still_returns() {
    let source = Arc::new(ScriptedSource::serving(vec![vec![profile(
        "gold", GOLD, "Gold",
    )]]));
    let service = ValidationService::new();
    service.attach_profile_source(source.clone());
    assert!(applies(&service, GOLD).await);

    service.upsert_stored_profile(
        TENANT,
        FhirVersion::default(),
        &profile("gold", SILVER, "Silver"),
    );

    assert!(applies(&service, SILVER).await);
    assert!(!applies(&service, GOLD).await);
    assert_eq!(source.calls(), 2, "the changed url schedules one reload");
}

#[tokio::test]
async fn a_definition_the_converter_panics_on_does_not_stop_the_load() {
    let source = Arc::new(ScriptedSource::serving(vec![
        vec![unconvertible_profile()],
        vec![profile("gold", GOLD, "Gold")],
    ]));
    let service = ValidationService::new();
    service.attach_profile_source(source.clone());

    assert!(applies(&service, GOLD).await);
    assert!(applies(&service, GOLD).await);
    assert_eq!(source.calls(), 2, "loaded once");
}
