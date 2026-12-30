//! Resource validation service: the REST layer's bridge to
//! `helios-fhir-validator`.
//!
//! Owns the per-version core validators (embedded schema packs), the
//! FHIRPath constraint evaluator, the optional terminology provider,
//! per-tenant profile registries fed from stored StructureDefinitions, and
//! the mapping from validator issues onto FHIR `OperationOutcome` issues.
//!
//! The `$validate` operation uses [`ValidationService::validate_resource`]
//! unconditionally; a client-supplied body on the write path
//! (create/update/batch/transaction) goes through
//! [`ValidationService::prepare_write`], which removes empty elements (#2554)
//! and runs [`ValidationService::check_write`], gated by
//! `HFS_VALIDATION_MODE` (`off` | `log` | `enforce`).

use crate::config::ValidationConfig;
use crate::error::RestError;
use crate::responses::operation_outcome::{
    Issue, IssueSeverity, IssueType, OperationOutcomeBuilder,
};
use async_trait::async_trait;
use dashmap::DashMap;
use helios_fhir::FhirVersion;
use helios_fhir_validator::fhirpath_effects::FhirPathConstraintEvaluator;
use helios_fhir_validator::{
    CodedValue, CompositeResolver, EffectHandlers, ErrorKind, Membership, SchemaRegistry,
    SchemaResolver, Severity, TerminologyError, TerminologyProvider, UnknownProfilePolicy,
    ValidationError, ValidationOptions, Validator, dotted_to_fhirpath,
};
use helios_observability::redact::redact_url;
use helios_persistence::core::bulk_submit_input::redact_urls_in;
use helios_persistence::core::{SearchProvider, drop_empty_elements};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_persistence::types::SearchQuery;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// A resource with more JSON values than this is validated off the async
/// workers (see [`ValidationService::validate_resource`]). Below it a
/// validation is a few milliseconds at most and moving it costs more than
/// it gives back.
const OFF_WORKER_VALUES: usize = 2_000;

/// Whether validating `resource` should leave the async worker it is on:
/// it is large, and the runtime has other workers to hand this one's tasks
/// to (`block_in_place` panics on a current-thread runtime).
fn runs_off_the_async_workers(resource: &Value) -> bool {
    /// Counts the values of `value` down from `budget`; `false` once more
    /// than `budget` were seen, without visiting the rest.
    fn within(value: &Value, budget: &mut usize) -> bool {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        match value {
            Value::Array(items) => items.iter().all(|item| within(item, budget)),
            Value::Object(map) => map.values().all(|item| within(item, budget)),
            _ => true,
        }
    }

    let multi_threaded = tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
        runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    });
    let mut budget = OFF_WORKER_VALUES;
    multi_threaded && !within(resource, &mut budget)
}

/// The FHIRPath constraint evaluator with `HFS_VALIDATION_CONSTRAINT_BUDGET_MS`
/// applied (`0` = no limit).
fn constraint_evaluator(budget_ms: u64) -> FhirPathConstraintEvaluator {
    FhirPathConstraintEvaluator::new()
        .with_time_budget((budget_ms > 0).then(|| Duration::from_millis(budget_ms)))
}

/// Per-tenant, per-version profile registries fed from stored
/// StructureDefinitions.
type TenantProfileMap = DashMap<(String, FhirVersion), Arc<RwLock<SchemaRegistry>>>;

/// A tenant's profile registry for one FHIR version.
type ProfileKey = (String, FhirVersion);

/// What a load read from storage: the registry (`None` when nothing
/// registered) and the reference each StructureDefinition id is known by.
type ReadProfiles = (Option<Arc<RwLock<SchemaRegistry>>>, HashMap<String, String>);

/// A StructureDefinition change this process handled: when, and what the
/// resource became (`None` = deleted).
type RecentChange = (Instant, Option<(FhirVersion, Value)>);

/// StructureDefinitions asked for per page when a tenant's stored profiles
/// are loaded.
const STORED_PROFILE_PAGE: u32 = 50;

/// How often a load is repeated when StructureDefinition writes land while
/// it reads. Past that the validation proceeds and the next one loads.
const STORED_PROFILE_LOAD_ATTEMPTS: usize = 3;

/// How long a failed load is left alone before a validation retries it.
const STORED_PROFILE_RETRY: Duration = Duration::from_secs(30);

/// How long after a StructureDefinition write or delete the storage read of
/// a load is not trusted to show it. The source reads through the backend's
/// search, which on a backend with a separate search index trails the write
/// by the index's refresh interval. Within this time a load takes the
/// definitions this process wrote or deleted from its own record instead,
/// and is repeated once the time has passed.
const STORED_PROFILE_SETTLE: Duration = Duration::from_secs(30);

/// One page of a tenant's stored StructureDefinitions.
pub struct StoredProfilePage {
    /// The StructureDefinition resources of this page.
    pub definitions: Vec<Value>,
    /// The cursor of the next page, `None` on the last one.
    pub next: Option<String>,
}

/// Where the validation service reads a tenant's stored StructureDefinitions
/// from, so its profile registry reflects storage rather than only the
/// writes this process handled.
#[async_trait]
pub trait StoredProfileSource: Send + Sync {
    /// One page of the current (not deleted) StructureDefinitions stored for
    /// `tenant` under `version`, starting at `cursor` (`None` = the first
    /// page).
    async fn page(
        &self,
        tenant: &str,
        version: FhirVersion,
        cursor: Option<String>,
    ) -> Result<StoredProfilePage, String>;
}

/// [`StoredProfileSource`] over a storage backend's search.
pub struct StorageProfileSource<S> {
    storage: Arc<S>,
}

impl<S> StorageProfileSource<S> {
    /// A source reading StructureDefinitions from `storage`.
    pub fn new(storage: Arc<S>) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl<S> StoredProfileSource for StorageProfileSource<S>
where
    S: SearchProvider + Send + Sync + 'static,
{
    async fn page(
        &self,
        tenant: &str,
        version: FhirVersion,
        cursor: Option<String>,
    ) -> Result<StoredProfilePage, String> {
        let context = TenantContext::new(
            TenantId::new(tenant.to_string()),
            TenantPermissions::full_access(),
        );
        let mut query = SearchQuery::new("StructureDefinition")
            .with_fhir_version(version)
            .with_count(STORED_PROFILE_PAGE);
        query.cursor = cursor;
        let result = self
            .storage
            .search(&context, &query)
            .await
            .map_err(|e| e.to_string())?;
        let (items, page_info) = (result.resources.items, result.resources.page_info);
        Ok(StoredProfilePage {
            definitions: items
                .into_iter()
                .filter(|stored| stored.fhir_version() == version)
                .map(|stored| stored.into_content())
                .collect(),
            next: page_info.next_cursor.filter(|_| page_info.has_next),
        })
    }
}

/// What the service knows about how its tenant registries relate to storage.
#[derive(Default)]
struct ProfileSync {
    /// Bumped by every StructureDefinition write and removal the service is
    /// told about; a load that read storage across a bump is discarded.
    generation: u64,
    /// Registries loaded from storage and not invalidated since.
    loaded: HashSet<ProfileKey>,
    /// Per registry, the reference (`url`, else `name`) each stored
    /// StructureDefinition id was last registered under.
    references: HashMap<ProfileKey, HashMap<String, String>>,
    /// Registries whose last load failed, and when to try again.
    retry_after: HashMap<ProfileKey, Instant>,
    /// Per tenant, the StructureDefinition writes and deletes this process
    /// handled within the settle time, by resource id. A load prefers these
    /// to what storage returns for the same id.
    recent: HashMap<String, HashMap<String, RecentChange>>,
    /// Per tenant, when its stored StructureDefinitions last changed through
    /// this process.
    changed_at: HashMap<String, Instant>,
    /// Loaded registries whose load ran within the settle time of a change,
    /// and when to load them again.
    recheck_at: HashMap<ProfileKey, Instant>,
}

impl ProfileSync {
    /// Whether the registry for `key` should be loaded from storage now.
    fn load_is_due(&self, key: &ProfileKey) -> bool {
        let now = Instant::now();
        let wanted =
            !self.loaded.contains(key) || self.recheck_at.get(key).is_some_and(|at| now >= *at);
        wanted && self.retry_after.get(key).is_none_or(|at| now >= *at)
    }

    /// Notes that `tenant`'s StructureDefinition `id` became `change` just
    /// now (`None` = deleted; no `id` = a change that names none), and
    /// forgets changes older than `settle`.
    fn note_change(
        &mut self,
        tenant: &str,
        id: Option<&str>,
        change: Option<(FhirVersion, Value)>,
        settle: Duration,
    ) {
        let now = Instant::now();
        self.changed_at.insert(tenant.to_string(), now);
        let recent = self.recent.entry(tenant.to_string()).or_default();
        recent.retain(|_, (at, _)| now.duration_since(*at) < settle);
        if let Some(id) = id {
            recent.insert(id.to_string(), (now, change));
        }
    }

    /// The tenant's changes younger than `settle`, by resource id.
    fn recent_changes(
        &self,
        tenant: &str,
        settle: Duration,
    ) -> HashMap<String, Option<(FhirVersion, Value)>> {
        let now = Instant::now();
        self.recent
            .get(tenant)
            .into_iter()
            .flatten()
            .filter(|(_, (at, _))| now.duration_since(*at) < settle)
            .map(|(id, (_, change))| (id.clone(), change.clone()))
            .collect()
    }
}

/// The reference a stored StructureDefinition is known by: its `url`, else
/// its `name`.
fn profile_reference(sd: &Value) -> Option<String> {
    ["url", "name"]
        .into_iter()
        .find_map(|key| {
            sd.get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
        .map(str::to_string)
}

/// Write-path behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ValidationMode {
    /// Skip write-path validation entirely.
    #[default]
    Off,
    /// Validate, log issues, and proceed.
    Log,
    /// Reject invalid resources with `422 Unprocessable Entity`.
    Enforce,
}

/// The validation service. Cheap to construct (core registries load lazily,
/// once per process); hold one in `AppState` for the AST cache to pay off.
pub struct ValidationService {
    mode: ValidationMode,
    constraint_evaluator: Option<Arc<FhirPathConstraintEvaluator>>,
    terminology: Option<Arc<dyn TerminologyProvider>>,
    /// Constraint ids never evaluated (default: `dom-6`, the narrative
    /// warning that fires on almost every machine-generated resource).
    suppress_constraints: Vec<String>,
    /// Escalate terminology-service failures to errors.
    terminology_fail_closed: bool,
    /// Validate against `meta.profile` claims.
    use_meta_profiles: bool,
    unknown_profile: UnknownProfilePolicy,
    /// Per-tenant profile overlays, fed from stored StructureDefinition
    /// writes. `None` disables the feature.
    tenant_profiles: Option<TenantProfileMap>,
    /// Where a tenant's stored StructureDefinitions are loaded from on its
    /// first validation. Unset, registries hold only what
    /// [`Self::upsert_stored_profile`] was handed.
    profile_source: OnceLock<Arc<dyn StoredProfileSource>>,
    profile_sync: RwLock<ProfileSync>,
    /// Serializes loads, so concurrent first validations read storage once.
    profile_load: tokio::sync::Mutex<()>,
    /// See [`STORED_PROFILE_SETTLE`].
    profile_settle: Duration,
}

impl Default for ValidationService {
    fn default() -> Self {
        Self {
            mode: ValidationMode::Off,
            constraint_evaluator: Some(Arc::new(constraint_evaluator(
                ValidationConfig::default().constraint_budget_ms,
            ))),
            terminology: None,
            suppress_constraints: vec!["dom-6".to_string()],
            terminology_fail_closed: false,
            use_meta_profiles: true,
            unknown_profile: UnknownProfilePolicy::Warn,
            tenant_profiles: Some(DashMap::new()),
            profile_source: OnceLock::new(),
            profile_sync: RwLock::default(),
            profile_load: tokio::sync::Mutex::new(()),
            profile_settle: STORED_PROFILE_SETTLE,
        }
    }
}

impl ValidationService {
    /// A service with the default posture: write path off, constraints on
    /// (dom-6 suppressed, the default time budget), meta.profile honored,
    /// unresolvable profiles warned, stored profiles on, no terminology
    /// provider.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a service from `HFS_VALIDATION_*` configuration.
    /// `terminology_server` is `HFS_TERMINOLOGY_SERVER` (required for
    /// `terminology = remote`; the config validator enforces the pairing).
    pub fn from_config(
        config: &ValidationConfig,
        terminology_server: Option<&str>,
        version: helios_fhir::FhirVersion,
    ) -> Self {
        let mode = match config.mode.as_str() {
            "log" => ValidationMode::Log,
            "enforce" => ValidationMode::Enforce,
            _ => ValidationMode::Off,
        };
        let unknown_profile = match config.unknown_profile.as_str() {
            "error" => UnknownProfilePolicy::Error,
            "ignore" => UnknownProfilePolicy::Ignore,
            _ => UnknownProfilePolicy::Warn,
        };
        let terminology: Option<Arc<dyn TerminologyProvider>> =
            match (config.terminology.as_str(), terminology_server) {
                ("remote", Some(base)) => Some(Arc::new(RemoteTerminologyProvider::new(
                    base.to_string(),
                    Duration::from_millis(config.terminology_timeout_ms),
                ))),
                // Offline required-binding checks against the FHIR core value
                // sets embedded in helios-fhir-validator (no server needed).
                ("embedded", _) => {
                    let provider: Arc<dyn TerminologyProvider> =
                        helios_fhir_validator::core_terminology(version);
                    Some(provider)
                }
                _ => None,
            };
        Self {
            mode,
            constraint_evaluator: config
                .constraints
                .then(|| Arc::new(constraint_evaluator(config.constraint_budget_ms))),
            terminology,
            suppress_constraints: config.suppress_constraints.clone(),
            terminology_fail_closed: config.terminology_fail == "closed",
            use_meta_profiles: config.meta_profiles,
            unknown_profile,
            tenant_profiles: config.stored_profiles.then(DashMap::new),
            profile_source: OnceLock::new(),
            profile_sync: RwLock::default(),
            profile_load: tokio::sync::Mutex::new(()),
            profile_settle: STORED_PROFILE_SETTLE,
        }
    }

    /// Replace the terminology provider (bindings stay unchecked without one).
    pub fn with_terminology(mut self, provider: Arc<dyn TerminologyProvider>) -> Self {
        self.terminology = Some(provider);
        self
    }

    /// The configured write-path mode.
    pub fn mode(&self) -> ValidationMode {
        self.mode
    }

    /// Validate a resource against the core pack for `version` (overlaid
    /// with the tenant's stored profiles) plus any extra profile canonicals.
    /// Structural issues first, then constraint issues, then binding issues.
    pub async fn validate_resource(
        &self,
        version: FhirVersion,
        resource: &Value,
        profiles: Vec<String>,
        tenant: Option<&str>,
    ) -> Vec<ValidationError> {
        if let Some(tenant) = tenant {
            self.ensure_stored_profiles_loaded(tenant, version).await;
        }
        let core = helios_fhir_validator::packs::core_registry(version);
        let resolver: Arc<dyn SchemaResolver> = match self.tenant_overlay(tenant, version) {
            Some(overlay) => Arc::new(CompositeResolver::new(vec![overlay, core])),
            None => core,
        };
        let validator = Validator::new(resolver);
        let opts = ValidationOptions {
            profiles,
            use_meta_profiles: self.use_meta_profiles,
            unknown_profile: self.unknown_profile,
            // A slice told apart by a required binding is sorted by the core
            // value sets embedded for this version. They cover core bindings
            // only: `upsert_stored_profile` emits the matchers that read them.
            slice_binding_version: Some(version),
            // Slice matching asks the same terminology provider as the
            // binding checks, and checks profile invariants with the same
            // evaluator, so a profile slice holds only the items that
            // conform to its profile (#3404).
            slice_terminology_provider: self.terminology.clone(),
            slice_constraints: self
                .constraint_evaluator
                .as_ref()
                .map(|e| Arc::clone(e) as Arc<dyn helios_fhir_validator::ConstraintEvaluator>),
            fhir_version: version,
            ..Default::default()
        };
        let handlers = EffectHandlers {
            constraints: self
                .constraint_evaluator
                .as_deref()
                .map(|e| e as &dyn helios_fhir_validator::ConstraintEvaluator),
            terminology: self.terminology.as_deref(),
            suppress_constraints: &self.suppress_constraints,
            terminology_fail_closed: self.terminology_fail_closed,
        };
        let validation = validator.validate(resource, version, &opts, &handlers);
        if runs_off_the_async_workers(resource) {
            // The walk and the constraint evaluation are synchronous CPU
            // work, and a large resource has seconds of it (bounded by
            // `HFS_VALIDATION_CONSTRAINT_BUDGET_MS`). `block_in_place` hands
            // this worker's other tasks to another thread for the duration,
            // so the requests queued behind this one keep being served.
            tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(validation))
        } else {
            validation.await
        }
    }

    /// The one entry point for a client-supplied resource body on a REST
    /// write (create, update, conditional update, batch and transaction
    /// `POST`/`PUT` entries): removes its empty objects, arrays, strings and
    /// `null` members (#2554, see [`drop_empty_elements`]) and runs the
    /// write-path gate, [`Self::check_write`].
    ///
    /// The order follows the mode. Under `enforce` the client asked for
    /// strict checking, so the body is validated as sent and an empty element
    /// the validator flags (an empty object, array or string) is a `422`;
    /// what passes is cleaned afterwards, so the stored copy carries none of
    /// the empty members the validator does not flag (`null`). Under `off`
    /// and `log` the body is cleaned first, so `log` reports what is actually
    /// stored.
    ///
    /// `Ok(())` = proceed with the write, `resource` cleaned; `Err` = reject.
    pub async fn prepare_write(
        &self,
        tenant: &str,
        version: FhirVersion,
        resource_type: &str,
        resource: &mut Value,
    ) -> Result<(), RestError> {
        if self.mode == ValidationMode::Enforce {
            self.check_write(tenant, version, resource_type, resource)
                .await?;
            drop_empty_elements(resource);
        } else {
            drop_empty_elements(resource);
            self.check_write(tenant, version, resource_type, resource)
                .await?;
        }
        Ok(())
    }

    /// Write-path gate. `Ok(())` = proceed with the write; `Err` = reject
    /// (enforce mode with error-severity issues → `422` carrying the full
    /// OperationOutcome).
    ///
    /// A client-supplied body goes through [`Self::prepare_write`] instead;
    /// this is called directly only for content the server already cleaned,
    /// such as a PATCH result.
    pub async fn check_write(
        &self,
        tenant: &str,
        version: FhirVersion,
        resource_type: &str,
        resource: &Value,
    ) -> Result<(), RestError> {
        if self.mode == ValidationMode::Off {
            return Ok(());
        }
        let issues = self
            .validate_resource(version, resource, Vec::new(), Some(tenant))
            .await;
        if issues.is_empty() {
            return Ok(());
        }
        match self.mode {
            ValidationMode::Off => Ok(()),
            ValidationMode::Log => {
                for issue in &issues {
                    warn!(
                        tenant = %tenant,
                        resource_type = %resource_type,
                        path = %issue.path,
                        kind = ?issue.kind,
                        "validation (log mode): {}",
                        issue.message
                    );
                }
                Ok(())
            }
            ValidationMode::Enforce => {
                if has_errors(&issues) {
                    debug!(
                        tenant = %tenant,
                        resource_type = %resource_type,
                        issues = issues.len(),
                        "rejecting write: validation failed"
                    );
                    Err(RestError::ValidationFailed {
                        outcome: validation_outcome(&issues),
                    })
                } else {
                    // Warnings only: proceed, but leave a trace.
                    for issue in &issues {
                        warn!(
                            tenant = %tenant,
                            resource_type = %resource_type,
                            path = %issue.path,
                            "validation warning on write: {}",
                            issue.message
                        );
                    }
                    Ok(())
                }
            }
        }
    }

    /// Sets where tenants' stored StructureDefinitions are loaded from. The
    /// first source set stays; later calls change nothing.
    pub fn attach_profile_source(&self, source: Arc<dyn StoredProfileSource>) {
        let _ = self.profile_source.set(source);
    }

    /// Fold a stored StructureDefinition into the tenant's profile registry
    /// (called after successful StructureDefinition writes), in place of what
    /// the previous version of the same resource registered. Conversion
    /// failures are logged, never fatal — the write itself already
    /// succeeded.
    ///
    /// The profile is resolvable by its canonical `url` only, never by its
    /// `name`. A StructureDefinition whose `url` is a key of the core pack
    /// (a core canonical, or a bare core type or resource name) is not
    /// registered, so core names and canonicals always resolve to the core
    /// pack.
    pub fn upsert_stored_profile(&self, tenant: &str, version: FhirVersion, sd: &Value) {
        let Some(registries) = &self.tenant_profiles else {
            return;
        };
        self.supersede_stored_profile(registries, tenant, version, sd);
        Self::register_stored_profile(registries, tenant, version, sd);
    }

    /// Withdraw a deleted StructureDefinition from the tenant's profile
    /// registries (called after a successful delete or purge of
    /// `StructureDefinition/{id}`). The tenant's registries are loaded from
    /// storage again on its next validation, which restores a definition the
    /// deleted one shadowed.
    pub fn remove_stored_profile(&self, tenant: &str, id: &str) {
        let Some(registries) = &self.tenant_profiles else {
            return;
        };
        let mut sync = self
            .profile_sync
            .write()
            .expect("stored profile state lock");
        sync.generation += 1;
        sync.note_change(tenant, Some(id), None, self.profile_settle);
        sync.loaded.retain(|(held, _)| held.as_str() != tenant);
        let mut retired = Vec::new();
        for ((held, version), known) in sync.references.iter_mut() {
            if held.as_str() == tenant
                && let Some(reference) = known.remove(id)
            {
                retired.push((*version, reference));
            }
        }
        for (version, reference) in retired {
            let Some(registry) = registries
                .get(&(tenant.to_string(), version))
                .map(|held| Arc::clone(held.value()))
            else {
                continue;
            };
            registry
                .write()
                .expect("tenant profile registry lock")
                .remove(&reference);
            debug!(tenant = %tenant, id = %id, "tenant profile withdrawn");
        }
    }

    /// Drop everything registered for the tenant (called when its stored
    /// StructureDefinitions changed in a way that names no single id, such as
    /// a type-level purge). The registries are loaded from storage again on
    /// the tenant's next validation.
    pub fn reset_stored_profiles(&self, tenant: &str) {
        let Some(registries) = &self.tenant_profiles else {
            return;
        };
        let mut sync = self
            .profile_sync
            .write()
            .expect("stored profile state lock");
        sync.generation += 1;
        sync.recent.remove(tenant);
        sync.note_change(tenant, None, None, self.profile_settle);
        sync.recheck_at
            .retain(|(held, _), _| held.as_str() != tenant);
        sync.loaded.retain(|(held, _)| held.as_str() != tenant);
        sync.references
            .retain(|(held, _), _| held.as_str() != tenant);
        sync.retry_after
            .retain(|(held, _), _| held.as_str() != tenant);
        registries.retain(|(held, _), _| held.as_str() != tenant);
    }

    /// Records the reference `sd` is registered under and withdraws the
    /// schema the previous version of the same resource registered. A
    /// changed reference also schedules a reload, which restores a definition
    /// the previous one shadowed.
    fn supersede_stored_profile(
        &self,
        registries: &TenantProfileMap,
        tenant: &str,
        version: FhirVersion,
        sd: &Value,
    ) {
        let key = (tenant.to_string(), version);
        let mut sync = self
            .profile_sync
            .write()
            .expect("stored profile state lock");
        sync.generation += 1;
        let id = sd.get("id").and_then(Value::as_str);
        sync.note_change(tenant, id, Some((version, sd.clone())), self.profile_settle);
        let Some(id) = id else {
            return;
        };
        let reference = profile_reference(sd);
        let known = sync.references.entry(key.clone()).or_default();
        let previous = match &reference {
            Some(reference) => known.insert(id.to_string(), reference.clone()),
            None => known.remove(id),
        };
        let Some(previous) = previous else {
            return;
        };
        if let Some(registry) = registries.get(&key).map(|held| Arc::clone(held.value())) {
            registry
                .write()
                .expect("tenant profile registry lock")
                .remove(&previous);
        }
        if reference.as_deref() != Some(previous.as_str()) {
            sync.loaded.remove(&key);
        }
    }

    /// Loads the tenant's stored StructureDefinitions into its registry when
    /// that has not happened since the service started or since the registry
    /// was last invalidated. A failed load is logged and retried after
    /// [`STORED_PROFILE_RETRY`]; the validation proceeds with what is
    /// registered.
    async fn ensure_stored_profiles_loaded(&self, tenant: &str, version: FhirVersion) {
        let (Some(registries), Some(source)) = (&self.tenant_profiles, self.profile_source.get())
        else {
            return;
        };
        let key = (tenant.to_string(), version);
        if !self
            .profile_sync
            .read()
            .expect("stored profile state lock")
            .load_is_due(&key)
        {
            return;
        }
        let _loading = self.profile_load.lock().await;
        for _ in 0..STORED_PROFILE_LOAD_ATTEMPTS {
            let (generation, recent) = {
                let sync = self.profile_sync.read().expect("stored profile state lock");
                if !sync.load_is_due(&key) {
                    return;
                }
                (
                    sync.generation,
                    sync.recent_changes(tenant, self.profile_settle),
                )
            };
            let (registry, references) = match Self::read_stored_profiles(
                &**source, tenant, version, &recent,
            )
            .await
            {
                Ok(read) => read,
                Err(error) => {
                    warn!(
                        tenant = %tenant,
                        "stored StructureDefinitions could not be loaded into the profile registry: {error}"
                    );
                    self.profile_sync
                        .write()
                        .expect("stored profile state lock")
                        .retry_after
                        .insert(key, Instant::now() + STORED_PROFILE_RETRY);
                    return;
                }
            };
            let mut sync = self
                .profile_sync
                .write()
                .expect("stored profile state lock");
            if sync.generation != generation {
                continue;
            }
            debug!(
                tenant = %tenant,
                definitions = references.len(),
                "tenant profile registry loaded from storage"
            );
            match registry {
                Some(registry) => {
                    registries.insert(key.clone(), registry);
                }
                None => {
                    registries.remove(&key);
                }
            }
            sync.references.insert(key.clone(), references);
            sync.retry_after.remove(&key);
            // A load this soon after a change may have read storage before
            // the change was visible there: it stands for now and is
            // repeated once the settle time has passed.
            match sync
                .changed_at
                .get(tenant)
                .map(|changed| *changed + self.profile_settle)
                .filter(|settled| Instant::now() < *settled)
            {
                Some(settled) => {
                    sync.recheck_at.insert(key.clone(), settled);
                }
                None => {
                    sync.recheck_at.remove(&key);
                }
            }
            sync.loaded.insert(key);
            return;
        }
        debug!(
            tenant = %tenant,
            "StructureDefinition writes kept interrupting the profile registry load; the next validation retries"
        );
    }

    /// Reads every StructureDefinition `source` holds for the tenant into a
    /// fresh registry (`None` when none registered), with the reference each
    /// resource id is known by.
    ///
    /// `recent` holds the changes this process handled within the settle
    /// time, by resource id. They replace what `source` returns for the same
    /// id, which may predate them: a deleted id is left out, a written one is
    /// registered as it was written.
    async fn read_stored_profiles(
        source: &dyn StoredProfileSource,
        tenant: &str,
        version: FhirVersion,
        recent: &HashMap<String, Option<(FhirVersion, Value)>>,
    ) -> Result<ReadProfiles, String> {
        let scratch = TenantProfileMap::new();
        let mut references = HashMap::new();
        let mut register = |sd: &Value| {
            Self::register_stored_profile(&scratch, tenant, version, sd);
            if let (Some(id), Some(reference)) =
                (sd.get("id").and_then(Value::as_str), profile_reference(sd))
            {
                references.insert(id.to_string(), reference);
            }
        };
        let mut cursor: Option<String> = None;
        loop {
            let page = source.page(tenant, version, cursor.clone()).await?;
            for sd in &page.definitions {
                let changed_here = sd
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| recent.contains_key(id));
                if !changed_here {
                    register(sd);
                }
            }
            match page.next {
                Some(next) if cursor.as_ref() != Some(&next) => cursor = Some(next),
                _ => break,
            }
        }
        for (written_as, sd) in recent.values().flatten() {
            if *written_as == version {
                register(sd);
            }
        }
        let registry = scratch
            .remove(&(tenant.to_string(), version))
            .map(|(_, registry)| registry);
        Ok((registry, references))
    }

    /// Converts `sd` and registers its schema in `registries` for the tenant.
    ///
    /// A conversion that panics is contained and treated as a failed one.
    /// The definition is already stored, and a load converts it again on
    /// every start: left to unwind, one such definition would end every
    /// request that validates for its tenant.
    fn register_stored_profile(
        registries: &TenantProfileMap,
        tenant: &str,
        version: FhirVersion,
        sd: &Value,
    ) {
        let converted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Required-binding slices are matched against the core value
            // sets `validate_resource` hands the engine. `resolve()` slices
            // stay dormant: nothing here prefetches the resources a
            // reference names.
            helios_fhir_validator::converter::convert_with(
                sd,
                &helios_fhir_validator::converter::ConvertOptions {
                    binding_matchers: true,
                    ..Default::default()
                },
            )
        }));
        let converted = match converted {
            Ok(converted) => converted,
            Err(_) => {
                let id = sd.get("id").and_then(Value::as_str).unwrap_or_default();
                warn!(
                    tenant = %tenant,
                    id = %id,
                    "stored StructureDefinition could not be converted (the conversion panicked); not registered"
                );
                return;
            }
        };
        match converted {
            Ok(conversion) => {
                for w in &conversion.warnings {
                    warn!(tenant = %tenant, "profile conversion warning: {w}");
                }
                if let Some(url) = conversion.schema.url.as_deref()
                    && helios_fhir_validator::packs::core_registry(version)
                        .resolve(url)
                        .is_some()
                {
                    warn!(
                        tenant = %tenant,
                        url = %url,
                        "stored StructureDefinition uses a core definition's url; not registered"
                    );
                    return;
                }
                let registry = registries
                    .entry((tenant.to_string(), version))
                    .or_insert_with(|| Arc::new(RwLock::new(SchemaRegistry::new())))
                    .clone();
                let inserted = registry
                    .write()
                    .expect("tenant profile registry lock")
                    .insert_by_url(conversion.schema);
                if inserted {
                    debug!(tenant = %tenant, url = ?sd.get("url"), "tenant profile registered");
                } else {
                    warn!(tenant = %tenant, "stored StructureDefinition has no url; not registered");
                }
            }
            Err(e) => {
                warn!(tenant = %tenant, "stored StructureDefinition failed to convert: {e}");
            }
        }
    }

    fn tenant_overlay(
        &self,
        tenant: Option<&str>,
        version: FhirVersion,
    ) -> Option<Arc<dyn SchemaResolver>> {
        let registries = self.tenant_profiles.as_ref()?;
        let tenant = tenant?;
        let registry = registries.get(&(tenant.to_string(), version))?.clone();
        Some(Arc::new(LockedRegistryResolver(registry)))
    }
}

/// Resolver adapter over a shared, mutable registry.
struct LockedRegistryResolver(Arc<RwLock<SchemaRegistry>>);

impl SchemaResolver for LockedRegistryResolver {
    fn resolve(&self, reference: &str) -> Option<Arc<helios_fhir_validator::FhirSchema>> {
        self.0
            .read()
            .expect("tenant profile registry lock")
            .resolve(reference)
    }
}

// ---------------------------------------------------------------------
// Remote terminology provider
// ---------------------------------------------------------------------

/// `TerminologyProvider` backed by a FHIR terminology server's
/// `ValueSet/$validate-code`, with a small in-memory TTL cache (neither the
/// fhirpath nor the search terminology clients cache).
pub struct RemoteTerminologyProvider {
    base_url: String,
    client: reqwest::Client,
    /// `(valueSet, coded-token)` → validity, cached for [`CACHE_TTL`].
    cache: DashMap<String, (Membership, Instant)>,
    /// Largest 2xx response body read, in decoded bytes.
    max_response_bytes: u64,
}

/// How long `$validate-code` verdicts are cached.
const CACHE_TTL: Duration = Duration::from_secs(300);

/// Largest `$validate-code` response body read, in bytes after decompression.
/// The answer is a small `Parameters` resource.
const VALIDATE_CODE_MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

/// The `$validate-code` response limit under a terminology response limit of
/// `configured` bytes (`HFS_TERMINOLOGY_MAX_RESPONSE_BYTES`): the smaller of
/// the two.
fn validate_code_response_limit(configured: u64) -> u64 {
    configured.min(VALIDATE_CODE_MAX_RESPONSE_BYTES)
}

impl RemoteTerminologyProvider {
    /// `base_url` is the terminology server root (e.g. `http://hts:8090`).
    ///
    /// A redirect is followed only within the origin of the request (same
    /// scheme, host and port); any other 3xx fails the call with that status.
    ///
    /// A 2xx response body larger than 1 MiB, or than
    /// `HFS_TERMINOLOGY_MAX_RESPONSE_BYTES` when that is smaller, fails the
    /// check instead of being read.
    pub fn new(base_url: String, timeout: Duration) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::builder()
                .redirect(crate::terminology::same_origin_redirects())
                .timeout(timeout)
                .build()
                .expect("reqwest client builds"),
            cache: DashMap::new(),
            max_response_bytes: validate_code_response_limit(
                crate::terminology::max_response_bytes(),
            ),
        }
    }

    fn payload(value_set: &str, coded: &CodedValue) -> Value {
        let mut parameter = vec![json!({ "name": "url", "valueUri": value_set })];
        match coded {
            CodedValue::Code(code) => {
                parameter.push(json!({ "name": "inferSystem", "valueBoolean": true }));
                parameter.push(json!({ "name": "code", "valueCode": code }));
            }
            CodedValue::Coding(coding) => {
                parameter.push(json!({ "name": "coding", "valueCoding": coding }));
            }
            CodedValue::CodeableConcept(concept) => {
                parameter
                    .push(json!({ "name": "codeableConcept", "valueCodeableConcept": concept }));
            }
        }
        json!({ "resourceType": "Parameters", "parameter": parameter })
    }
}

#[async_trait]
impl TerminologyProvider for RemoteTerminologyProvider {
    /// [`Self::validate_code`] reads unknown as "not disproved", as the
    /// embedded core terminology does for a ValueSet it does not hold.
    async fn membership(&self, value_set: &str, coded: &CodedValue) -> Membership {
        match self.answer(value_set, coded).await {
            Ok(verdict) => verdict,
            Err(e) => Membership::Unknown(e.0),
        }
    }

    async fn validate_code(
        &self,
        value_set: &str,
        coded: &CodedValue,
    ) -> Result<bool, TerminologyError> {
        match self.answer(value_set, coded).await? {
            Membership::InSet | Membership::Unknown(_) => Ok(true),
            Membership::NotInSet => Ok(false),
        }
    }
}

impl RemoteTerminologyProvider {
    /// The cached `$validate-code` answer. A failure to get one is an error.
    async fn answer(
        &self,
        value_set: &str,
        coded: &CodedValue,
    ) -> Result<Membership, TerminologyError> {
        let key = format!("{value_set}|{coded:?}");
        if let Some(entry) = self.cache.get(&key) {
            let (verdict, at) = &*entry;
            if at.elapsed() < CACHE_TTL {
                return Ok(verdict.clone());
            }
        }
        // A failure is not cached: the next call asks again.
        let verdict = self.ask(value_set, coded).await?;
        self.cache.insert(key, (verdict.clone(), Instant::now()));
        Ok(verdict)
    }

    /// Ask `$validate-code` and read the answer.
    ///
    /// A server that lacks the ValueSet answers an error status. One that
    /// lacks a CodeSystem the ValueSet draws on answers `result: false`
    /// with `x-unknown-system` or `x-caused-by-unknown-system`: the code
    /// was not checked, so that is unknown too, not "not in the set".
    async fn ask(
        &self,
        value_set: &str,
        coded: &CodedValue,
    ) -> Result<Membership, TerminologyError> {
        let url = format!("{}/ValueSet/$validate-code", self.base_url);
        let response = self
            .client
            .post(&url)
            .json(&Self::payload(value_set, coded))
            .send()
            .await
            .map_err(|e| {
                TerminologyError(format!(
                    "request to {} failed: {}",
                    redact_url(&url),
                    redact_urls_in(&e.to_string())
                ))
            })?;
        if !response.status().is_success() {
            // HTTP errors stay errors for `validate_code` (fail-closed
            // bindings still fire). `membership` maps them to unknown, so
            // slice matching does not treat a missing ValueSet as "not in
            // the set". Failures are not cached.
            return Err(TerminologyError(format!(
                "{} returned {}",
                redact_url(&url),
                response.status()
            )));
        }
        let body = crate::terminology::read_json(response, self.max_response_bytes)
            .await
            .map_err(|e| match e {
                crate::terminology::TerminologyError::ResponseTooLarge { limit } => {
                    TerminologyError(format!(
                        "$validate-code response from {} is larger than the {limit}-byte limit",
                        redact_url(&url)
                    ))
                }
                crate::terminology::TerminologyError::Network(detail)
                | crate::terminology::TerminologyError::Parse(detail) => TerminologyError(format!(
                    "invalid $validate-code response: {}",
                    redact_urls_in(&detail)
                )),
                other => TerminologyError(format!(
                    "invalid $validate-code response: {}",
                    redact_urls_in(&other.to_string())
                )),
            })?;
        let params = body
            .get("parameter")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let named = |name: &str| {
            params
                .iter()
                .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
        };
        let verdict = named("result")
            .and_then(|p| p.get("valueBoolean"))
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                TerminologyError("no boolean 'result' parameter in response".to_string())
            })?;
        if verdict {
            return Ok(Membership::InSet);
        }
        let unknown_system = params.iter().any(|p| {
            matches!(
                p.get("name").and_then(Value::as_str),
                Some("x-unknown-system" | "x-caused-by-unknown-system")
            )
        });
        if unknown_system {
            let message = named("message")
                .and_then(|p| p.get("valueString"))
                .and_then(Value::as_str)
                .unwrap_or("a CodeSystem the ValueSet draws on is not held");
            return Ok(Membership::Unknown(message.to_string()));
        }
        Ok(Membership::NotInSet)
    }
}

// ---------------------------------------------------------------------
// OperationOutcome mapping
// ---------------------------------------------------------------------

/// Map one validator issue onto an OperationOutcome issue.
pub fn to_outcome_issue(error: &ValidationError) -> Issue {
    let code = match error.kind {
        ErrorKind::Required => IssueType::Required,
        ErrorKind::FixedValue
        | ErrorKind::PatternValue
        | ErrorKind::PrimitiveValue
        | ErrorKind::MaxLength
        | ErrorKind::MinValue
        | ErrorKind::MaxValue => IssueType::Value,
        ErrorKind::FhirpathConstraint => IssueType::Invariant,
        // A known extension outside its declared context (#615): invalid
        // content by placement, not a structural malformation.
        ErrorKind::ExtensionContext => IssueType::Invalid,
        // A reference to a resource type the element does not allow
        // (#3612): well-formed content that breaks a rule of the element.
        ErrorKind::ReferenceTarget => IssueType::Invalid,
        ErrorKind::TerminologyBinding => IssueType::CodeInvalid,
        ErrorKind::UnknownSchema | ErrorKind::UnknownProfile => IssueType::NotSupported,
        // Everything structural: unknown-element, shape, cardinality,
        // slicing, choices, wrong container type.
        ErrorKind::UnknownElement
        | ErrorKind::NotArray
        | ErrorKind::NotSingular
        | ErrorKind::Type
        | ErrorKind::Excluded
        | ErrorKind::Min
        | ErrorKind::Max
        | ErrorKind::SliceCardinality
        | ErrorKind::SliceUnmatched
        | ErrorKind::SliceOrder
        | ErrorKind::SliceAmbiguous
        | ErrorKind::Choice
        | ErrorKind::ChoiceExcluded
        | ErrorKind::EmptyObject
        | ErrorKind::EmptyArray => IssueType::Structure,
    };
    let severity = match error.severity {
        Severity::Error => IssueSeverity::Error,
        Severity::Warning => IssueSeverity::Warning,
    };
    Issue::new(severity, code, error.message.clone())
        .with_expression(dotted_to_fhirpath(&error.path))
}

/// Build the `$validate` OperationOutcome: the mapped issues, or the
/// canonical all-clear information issue when there are none.
pub fn validation_outcome(errors: &[ValidationError]) -> Value {
    let mut builder = OperationOutcomeBuilder::new();
    if errors.is_empty() {
        builder = builder.information(IssueType::Informational, "Validation successful");
    } else {
        for error in errors {
            builder = builder.add_issue(to_outcome_issue(error));
        }
    }
    builder.build()
}

/// Whether any issue is error severity (drives `$validate` reporting and
/// enforce-mode rejection).
pub fn has_errors(errors: &[ValidationError]) -> bool {
    errors.iter().any(|e| e.severity == Severity::Error)
}

#[cfg(test)]
mod large_resource_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn patient(contacts: usize) -> Value {
        let contacts: Vec<_> = (0..contacts)
            .map(|i| {
                json!({
                    "name": {"family": format!("c{i}"), "given": ["a"]},
                    "telecom": [{"system": "phone", "value": "555"}],
                    "address": {"line": ["1 Main St"], "city": "X"},
                    "period": {"start": "2020-01-01"}
                })
            })
            .collect();
        json!({"resourceType": "Patient", "contact": contacts})
    }

    /// The configured budget reaches the evaluator: a resource that runs it
    /// out is reported invalid, with the constraints that did not run.
    #[tokio::test]
    async fn a_resource_that_runs_out_the_constraint_budget_is_an_error() {
        let config = ValidationConfig {
            constraint_budget_ms: 1,
            ..Default::default()
        };
        let service = ValidationService::from_config(&config, None, FhirVersion::R4);
        let issues = service
            .validate_resource(FhirVersion::R4, &patient(3000), Vec::new(), None)
            .await;

        assert!(has_errors(&issues), "{issues:?}");
        assert!(
            issues.iter().any(|issue| {
                issue.path == "Patient"
                    && issue
                        .message
                        .contains("FHIRPath constraints were not evaluated")
                    && issue.message.contains("(1 ms)")
            }),
            "{issues:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn only_a_large_resource_leaves_the_worker() {
        assert!(!runs_off_the_async_workers(&patient(10)));
        assert!(runs_off_the_async_workers(&patient(1000)));
    }

    #[tokio::test]
    async fn nothing_leaves_a_current_thread_runtime() {
        assert!(!runs_off_the_async_workers(&patient(1000)));
    }

    /// With one worker, a task validating a large resource used to be the
    /// only thing that worker did until it finished (#3207). Another task
    /// now keeps running meanwhile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn other_tasks_run_while_a_large_resource_is_validated() {
        let service = Arc::new(ValidationService::new());
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticker = tokio::spawn({
            let ticks = Arc::clone(&ticks);
            async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        let resource = patient(1500);
        let (issues, took, ticked) = tokio::spawn({
            let ticks = Arc::clone(&ticks);
            async move {
                let before = ticks.load(Ordering::Relaxed);
                let started = Instant::now();
                let issues = service
                    .validate_resource(FhirVersion::R4, &resource, Vec::new(), None)
                    .await;
                let took = started.elapsed();
                (issues, took, ticks.load(Ordering::Relaxed) - before)
            }
        })
        .await
        .unwrap();
        ticker.abort();

        assert_eq!(issues, vec![], "the resource is valid");
        assert!(
            took < Duration::from_millis(20) || ticked > 0,
            "no other task ran in the {took:?} the validation took"
        );
    }
}

#[cfg(test)]
mod remote_terminology_redaction_tests {
    use super::*;

    /// A terminology-server failure reaches the client in the validation
    /// OperationOutcome, so its message must not carry the configured URL's
    /// credentials or query (#2149).
    fn assert_redacted(message: &str, host: &str) {
        assert!(!message.contains("SECRET"), "credential leaked: {message}");
        assert!(message.contains(host), "host missing: {message}");
    }

    #[tokio::test]
    async fn unreachable_server_error_omits_the_url_credentials() {
        // Port 1 on loopback refuses the connection immediately.
        let provider = RemoteTerminologyProvider::new(
            "http://tx:PASS-SECRET@127.0.0.1:1?token=QUERY-SECRET".to_string(),
            Duration::from_secs(5),
        );
        let err = provider
            .validate_code(
                "http://hl7.org/fhir/ValueSet/administrative-gender",
                &CodedValue::Code("male".to_string()),
            )
            .await
            .expect_err("nothing listens on port 1");
        assert_redacted(&err.0, "127.0.0.1:1");
    }

    #[tokio::test]
    async fn error_status_message_omits_the_url_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app =
            axum::Router::new().fallback(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE });
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider = RemoteTerminologyProvider::new(
            format!("http://tx:PASS-SECRET@{addr}/fhir"),
            Duration::from_secs(5),
        );
        let err = provider
            .validate_code(
                "http://hl7.org/fhir/ValueSet/administrative-gender",
                &CodedValue::Code("male".to_string()),
            )
            .await
            .expect_err("the server answers 503");
        assert_redacted(&err.0, &addr.to_string());
        assert!(err.0.contains("503"), "{}", err.0);
    }

    #[tokio::test]
    async fn a_redirect_to_another_origin_is_not_followed() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let other = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resourceType": "Parameters",
                "parameter": [{"name": "result", "valueBoolean": true}]
            })))
            .mount(&other)
            .await;
        let location = format!("{}/elsewhere", other.uri());
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(307).insert_header("Location", location.as_str()))
            .mount(&server)
            .await;

        let provider = RemoteTerminologyProvider::new(server.uri(), Duration::from_secs(5));
        let coded = CodedValue::Code("male".to_string());
        let value_set = "http://hl7.org/fhir/ValueSet/administrative-gender";
        for _ in 0..2 {
            let err = provider
                .validate_code(value_set, &coded)
                .await
                .expect_err("the redirect is not followed");
            assert!(err.0.contains("307"), "{}", err.0);
        }

        assert_eq!(other.received_requests().await.unwrap().len(), 0);
        // The refusal is not cached as a verdict.
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[cfg(test)]
mod remote_terminology_response_limit_tests {
    use super::*;

    const VALUE_SET: &str = "http://hl7.org/fhir/ValueSet/administrative-gender";

    fn male() -> CodedValue {
        CodedValue::Code("male".to_string())
    }

    #[test]
    fn the_limit_never_exceeds_the_configured_terminology_limit() {
        assert_eq!(
            validate_code_response_limit(64 * 1024 * 1024),
            VALIDATE_CODE_MAX_RESPONSE_BYTES
        );
        assert_eq!(
            validate_code_response_limit(u64::MAX),
            VALIDATE_CODE_MAX_RESPONSE_BYTES
        );
        assert_eq!(validate_code_response_limit(4096), 4096);
    }

    #[tokio::test]
    async fn a_body_declared_above_the_limit_fails_the_check() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let answer = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "result", "valueBoolean": true}]
        });
        let length = serde_json::to_vec(&answer).unwrap().len() as u64;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;

        let mut provider = RemoteTerminologyProvider::new(server.uri(), Duration::from_secs(5));
        assert!(provider.max_response_bytes <= VALIDATE_CODE_MAX_RESPONSE_BYTES);

        provider.max_response_bytes = length - 1;
        let err = provider
            .validate_code(VALUE_SET, &male())
            .await
            .expect_err("the body is above the limit");
        assert!(
            err.0
                .contains(&format!("larger than the {}-byte limit", length - 1)),
            "{}",
            err.0
        );
        assert!(err.0.contains("$validate-code"), "{}", err.0);

        provider.max_response_bytes = length;
        assert!(provider.validate_code(VALUE_SET, &male()).await.unwrap());
    }

    /// Serves one connection: answers `200` with a chunked body, without a
    /// `Content-Length`, of up to `total` bytes of JSON whitespace. The handle
    /// yields how many body bytes were written before the peer closed the
    /// connection.
    async fn chunked_body_server(total: usize) -> (String, tokio::task::JoinHandle<usize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/fhir+json\r\n\
                        Transfer-Encoding: chunked\r\n\r\n";
            socket.write_all(head.as_bytes()).await.unwrap();

            const CHUNK: usize = 16 * 1024;
            let mut frame = format!("{CHUNK:x}\r\n").into_bytes();
            frame.resize(frame.len() + CHUNK, b' ');
            frame.extend_from_slice(b"\r\n");
            let mut sent = 0;
            while sent < total {
                if socket.write_all(&frame).await.is_err() {
                    return sent;
                }
                sent += CHUNK;
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
            sent
        });
        (uri, handle)
    }

    #[tokio::test]
    async fn a_streamed_body_is_dropped_once_it_passes_the_limit() {
        const STREAMED_BODY_BYTES: usize = 32 * 1024 * 1024;

        let (uri, served) = chunked_body_server(STREAMED_BODY_BYTES).await;
        let provider = RemoteTerminologyProvider::new(uri, Duration::from_secs(30));
        let limit = provider.max_response_bytes;
        assert!(limit <= VALIDATE_CODE_MAX_RESPONSE_BYTES);

        let err = provider
            .validate_code(VALUE_SET, &male())
            .await
            .expect_err("the body is above the limit");

        assert!(
            err.0
                .contains(&format!("larger than the {limit}-byte limit")),
            "{}",
            err.0
        );
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }
}

#[cfg(test)]
mod slice_binding_tests {
    use super::*;

    const PROFILE: &str = "http://example.org/StructureDefinition/lab-observation";

    /// An Observation profile whose `category` slice `lab` (1..*) is told
    /// apart only by the required `observation-category` binding.
    fn lab_observation_profile() -> Value {
        json!({
            "resourceType": "StructureDefinition",
            "id": "lab-observation",
            "url": PROFILE,
            "name": "LabObservation",
            "status": "active",
            "kind": "resource",
            "abstract": false,
            "type": "Observation",
            "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
            "derivation": "constraint",
            "differential": { "element": [
                { "id": "Observation", "path": "Observation" },
                { "id": "Observation.category", "path": "Observation.category",
                  "slicing": { "discriminator": [{ "type": "value", "path": "$this" }],
                               "rules": "open" } },
                { "id": "Observation.category:lab", "path": "Observation.category",
                  "sliceName": "lab", "min": 1,
                  "type": [{ "code": "CodeableConcept" }],
                  "binding": { "strength": "required",
                               "valueSet": "http://hl7.org/fhir/ValueSet/observation-category" } }
            ] }
        })
    }

    fn observation(category_code: &str) -> Value {
        json!({
            "resourceType": "Observation",
            "status": "final",
            "code": { "text": "probe" },
            "category": [{ "coding": [{
                "system": "http://terminology.hl7.org/CodeSystem/observation-category",
                "code": category_code
            }] }]
        })
    }

    async fn slice_issues(code: &str) -> Vec<ValidationError> {
        let service = ValidationService::new();
        service.upsert_stored_profile("t", FhirVersion::R4, &lab_observation_profile());
        service
            .validate_resource(
                FhirVersion::R4,
                &observation(code),
                vec![PROFILE.to_string()],
                Some("t"),
            )
            .await
            .into_iter()
            .filter(|issue| issue.kind == helios_fhir_validator::ErrorKind::SliceCardinality)
            .collect()
    }

    /// A stored profile that slices by a required binding sorts items with the
    /// core value set for the request's version: a code in the set fills the
    /// slice, a code outside it leaves the slice short of its minimum.
    #[tokio::test]
    async fn a_stored_required_binding_slice_uses_the_core_value_set() {
        assert_eq!(slice_issues("laboratory").await, vec![]);
        let short = slice_issues("not-in-the-value-set").await;
        assert_eq!(short.len(), 1, "{short:?}");
    }
}

#[cfg(test)]
mod value_bound_tests {
    use super::*;
    use helios_fhir_validator::ErrorKind;

    const PROFILE: &str = "http://example.org/StructureDefinition/bounded-patient";

    /// A Patient profile that bounds a name's length, the birth date and the
    /// number of births.
    fn bounded_patient_profile() -> Value {
        json!({
            "resourceType": "StructureDefinition",
            "id": "bounded-patient",
            "url": PROFILE,
            "name": "BoundedPatient",
            "status": "active",
            "kind": "resource",
            "abstract": false,
            "type": "Patient",
            "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
            "derivation": "constraint",
            "differential": { "element": [
                { "id": "Patient", "path": "Patient" },
                { "id": "Patient.name.family", "path": "Patient.name.family", "maxLength": 5 },
                { "id": "Patient.birthDate", "path": "Patient.birthDate",
                  "minValueDate": "1900-01-01" },
                { "id": "Patient.multipleBirth[x]", "path": "Patient.multipleBirth[x]",
                  "type": [{ "code": "integer" }], "maxValueInteger": 9 }
            ] }
        })
    }

    /// Each bound a stored profile sets is reported as a `value` issue.
    #[tokio::test]
    async fn a_stored_profile_reports_its_bounds_as_value_issues() {
        let service = ValidationService::new();
        service.upsert_stored_profile("t", FhirVersion::R4, &bounded_patient_profile());
        let patient = json!({
            "resourceType": "Patient",
            "name": [{ "family": "Abcdef" }],
            "birthDate": "1899-12-31",
            "multipleBirthInteger": 10
        });
        let issues = service
            .validate_resource(
                FhirVersion::R4,
                &patient,
                vec![PROFILE.to_string()],
                Some("t"),
            )
            .await;

        for kind in [
            ErrorKind::MaxLength,
            ErrorKind::MinValue,
            ErrorKind::MaxValue,
        ] {
            let issue = issues
                .iter()
                .find(|issue| issue.kind == kind)
                .unwrap_or_else(|| panic!("no {kind:?} issue in {issues:?}"));
            assert_eq!(to_outcome_issue(issue).code, IssueType::Value, "{kind:?}");
        }
    }
}

#[cfg(test)]
mod stored_profile_tests {
    use super::*;

    const TENANT: &str = "t1";
    const PROFILE: &str = "http://example.org/StructureDefinition/birthdate-required";

    fn invalid_patient() -> Value {
        json!({"resourceType": "Patient", "birthDate": "not-a-date", "gender": 5})
    }

    fn permissive_patient(url: &str, name: &str) -> Value {
        json!({
            "resourceType": "StructureDefinition",
            "id": "shadow",
            "url": url,
            "name": name,
            "status": "active",
            "kind": "resource",
            "abstract": false,
            "type": "Patient",
            "derivation": "specialization",
            "differential": {"element": [
                {"id": "Patient", "path": "Patient"},
                {"id": "Patient.birthDate", "path": "Patient.birthDate",
                 "type": [{"code": "string"}]},
                {"id": "Patient.gender", "path": "Patient.gender",
                 "type": [{"code": "integer"}]}
            ]}
        })
    }

    async fn issues_for(service: &ValidationService, resource: &Value) -> Vec<ValidationError> {
        service
            .validate_resource(FhirVersion::R4, resource, Vec::new(), Some(TENANT))
            .await
    }

    /// A stored StructureDefinition whose `name` is a core resource name does
    /// not replace the core schema of that name.
    #[tokio::test]
    async fn a_profile_named_like_a_core_type_does_not_replace_it() {
        let service = ValidationService::new();
        assert!(has_errors(&issues_for(&service, &invalid_patient()).await));

        service.upsert_stored_profile(
            TENANT,
            FhirVersion::R4,
            &permissive_patient(
                "https://example.invalid/StructureDefinition/anything",
                "Patient",
            ),
        );

        let issues = issues_for(&service, &invalid_patient()).await;
        assert!(has_errors(&issues), "{issues:?}");
        assert!(
            issues.iter().any(|issue| issue.path == "Patient.birthDate"),
            "{issues:?}"
        );
    }

    /// A stored StructureDefinition whose `url` is a core canonical, or a bare
    /// core name, is not registered.
    #[tokio::test]
    async fn a_profile_with_a_core_url_is_not_registered() {
        for url in ["http://hl7.org/fhir/StructureDefinition/Patient", "Patient"] {
            let service = ValidationService::new();
            service.upsert_stored_profile(
                TENANT,
                FhirVersion::R4,
                &permissive_patient(url, "Shadow"),
            );

            let overlay_hit = service
                .tenant_overlay(Some(TENANT), FhirVersion::R4)
                .and_then(|overlay| overlay.resolve(url));
            assert!(overlay_hit.is_none(), "{url} was registered");

            let issues = issues_for(&service, &invalid_patient()).await;
            assert!(has_errors(&issues), "{url}: {issues:?}");
        }
    }

    /// A stored profile is still applied when a resource claims its canonical
    /// url, and is reachable under that url only.
    #[tokio::test]
    async fn a_profile_is_resolved_by_its_canonical_url() {
        let service = ValidationService::new();
        service.upsert_stored_profile(
            TENANT,
            FhirVersion::R4,
            &json!({
                "resourceType": "StructureDefinition",
                "id": "birthdate-required",
                "url": PROFILE,
                "name": "BirthDateRequired",
                "status": "active",
                "kind": "resource",
                "abstract": false,
                "type": "Patient",
                "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
                "derivation": "constraint",
                "differential": {"element": [
                    {"id": "Patient", "path": "Patient"},
                    {"id": "Patient.birthDate", "path": "Patient.birthDate", "min": 1}
                ]}
            }),
        );

        let overlay = service
            .tenant_overlay(Some(TENANT), FhirVersion::R4)
            .expect("tenant overlay");
        assert!(overlay.resolve(PROFILE).is_some());
        assert!(overlay.resolve("BirthDateRequired").is_none());

        let plain = json!({"resourceType": "Patient"});
        assert!(!has_errors(&issues_for(&service, &plain).await));

        let claiming = json!({"resourceType": "Patient", "meta": {"profile": [PROFILE]}});
        let issues = issues_for(&service, &claiming).await;
        assert!(has_errors(&issues), "{issues:?}");
    }

    /// Serves whatever `definitions` holds, on one page.
    #[derive(Default)]
    struct MutableSource {
        definitions: std::sync::Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl StoredProfileSource for MutableSource {
        async fn page(
            &self,
            _tenant: &str,
            _version: FhirVersion,
            _cursor: Option<String>,
        ) -> Result<StoredProfilePage, String> {
            Ok(StoredProfilePage {
                definitions: self.definitions.lock().unwrap().clone(),
                next: None,
            })
        }
    }

    fn birthdate_required() -> Value {
        json!({
            "resourceType": "StructureDefinition",
            "id": "birthdate-required",
            "url": PROFILE,
            "name": "BirthdateRequired",
            "status": "active",
            "kind": "resource",
            "abstract": false,
            "type": "Patient",
            "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
            "derivation": "constraint",
            "differential": {"element": [
                {"id": "Patient", "path": "Patient"},
                {"id": "Patient.birthDate", "path": "Patient.birthDate", "min": 1}
            ]}
        })
    }

    /// A load that ran within the settle time of a change is repeated once
    /// that time has passed, so a storage read that trailed the change (here
    /// a purge that names no id) does not stand.
    #[tokio::test]
    async fn a_load_soon_after_a_change_is_repeated_when_storage_has_settled() {
        let source = Arc::new(MutableSource::default());
        *source.definitions.lock().unwrap() = vec![birthdate_required()];
        let service = ValidationService {
            profile_settle: Duration::from_millis(200),
            ..Default::default()
        };
        service.attach_profile_source(source.clone());
        let claiming = json!({"resourceType": "Patient", "meta": {"profile": [PROFILE]}});
        assert!(has_errors(&issues_for(&service, &claiming).await));

        // Purged, but the source still returns the definition for a while.
        service.reset_stored_profiles(TENANT);
        assert!(has_errors(&issues_for(&service, &claiming).await));

        source.definitions.lock().unwrap().clear();
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(!has_errors(&issues_for(&service, &claiming).await));
    }
}

#[cfg(test)]
mod slice_terminology_answer_tests {
    use super::*;
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn provider_answering(
        status: u16,
        body: Value,
    ) -> (MockServer, RemoteTerminologyProvider) {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        let provider = RemoteTerminologyProvider::new(server.uri(), Duration::from_secs(5));
        (server, provider)
    }

    fn lab_code() -> CodedValue {
        CodedValue::Coding(json!({ "system": "http://loinc.org", "code": "882-1" }))
    }

    const EDD: &str = "http://hl7.org/fhir/uv/ips/ValueSet/edd-method-uv-ips";

    /// HTS answers `result: false` when it lacks a CodeSystem the ValueSet
    /// draws on, and says so with `x-unknown-system`. The code was not
    /// checked, so slice matching must read that as unknown.
    #[tokio::test]
    async fn a_code_in_a_system_the_server_lacks_is_unknown() {
        let (_server, provider) = provider_answering(
            200,
            json!({ "resourceType": "Parameters", "parameter": [
                { "name": "result", "valueBoolean": false },
                { "name": "message", "valueString": "A definition for CodeSystem 'http://loinc.org' could not be found, so the code cannot be validated" },
                { "name": "x-caused-by-unknown-system", "valueCanonical": "http://loinc.org" }
            ] }),
        )
        .await;
        assert!(matches!(
            provider.membership(EDD, &lab_code()).await,
            Membership::Unknown(_)
        ));
        // Bindings treat an unchecked system as "not disproved", matching
        // the embedded core pack, rather than as a failed membership.
        assert!(provider.validate_code(EDD, &lab_code()).await.unwrap());
    }

    #[tokio::test]
    async fn a_value_set_the_server_does_not_hold_is_unknown() {
        let (_server, provider) = provider_answering(
            404,
            json!({ "resourceType": "OperationOutcome", "issue": [
                { "severity": "error", "code": "not-found", "diagnostics": "not found" }
            ] }),
        )
        .await;
        assert!(matches!(
            provider.membership(EDD, &lab_code()).await,
            Membership::Unknown(_)
        ));
        // Bindings still see an HTTP error, so fail-closed can report it.
        assert!(provider.validate_code(EDD, &lab_code()).await.is_err());
    }

    #[tokio::test]
    async fn a_checked_code_is_in_or_out_of_the_set() {
        let (_server, out) = provider_answering(
            200,
            json!({ "resourceType": "Parameters", "parameter": [
                { "name": "result", "valueBoolean": false },
                { "name": "message", "valueString": "The provided code 'http://loinc.org#882-1' was not found in the value set" }
            ] }),
        )
        .await;
        assert_eq!(out.membership(EDD, &lab_code()).await, Membership::NotInSet);
        assert!(!out.validate_code(EDD, &lab_code()).await.unwrap());

        let (_server, inside) = provider_answering(
            200,
            json!({ "resourceType": "Parameters", "parameter": [
                { "name": "result", "valueBoolean": true }
            ] }),
        )
        .await;
        assert_eq!(inside.membership(EDD, &lab_code()).await, Membership::InSet);
    }

    #[tokio::test]
    async fn a_server_failure_is_unknown_to_slice_matching_and_an_error_to_bindings() {
        let (_server, provider) =
            provider_answering(503, json!({ "resourceType": "OperationOutcome" })).await;
        assert!(matches!(
            provider.membership(EDD, &lab_code()).await,
            Membership::Unknown(_)
        ));
        assert!(provider.validate_code(EDD, &lab_code()).await.is_err());
    }

    /// Optional local check against a running terminology server. CI does
    /// not set `HFS_SLICE_TEST_TERMINOLOGY`; a developer who has HTS (or
    /// another `$validate-code` endpoint) locally sets that to the base URL.
    ///
    /// `male` in `administrative-gender` must not come back as not-in-set:
    /// a seed HTS that holds the core ValueSet answers in-set, and one that
    /// cannot judge it answers unknown. The IPS EDD ValueSet need not be
    /// stored. A 404 or unknown-system answer is unknown to slice matching,
    /// never not-in-set; bindings then see either an HTTP error (fail-closed)
    /// or "not disproved", matching the mock cases above.
    #[tokio::test]
    async fn local_terminology_server_when_configured() {
        let Ok(base) = std::env::var("HFS_SLICE_TEST_TERMINOLOGY") else {
            return;
        };
        let provider = RemoteTerminologyProvider::new(base, Duration::from_secs(5));
        let gender = CodedValue::Coding(json!({
            "system": "http://hl7.org/fhir/administrative-gender",
            "code": "male"
        }));
        assert_ne!(
            provider
                .membership(
                    "http://hl7.org/fhir/ValueSet/administrative-gender",
                    &gender
                )
                .await,
            Membership::NotInSet,
            "administrative-gender must be in-set or unknown, not a false exclusion"
        );
        match provider.membership(EDD, &lab_code()).await {
            Membership::Unknown(_) => match provider.validate_code(EDD, &lab_code()).await {
                Ok(true) => {}
                Err(_) => {}
                Ok(false) => panic!(
                    "a ValueSet the server could not judge must not fail a binding as not-in-set"
                ),
            },
            Membership::InSet | Membership::NotInSet => {}
        }
    }
}
