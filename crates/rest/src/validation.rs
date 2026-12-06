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
    CodedValue, CompositeResolver, EffectHandlers, ErrorKind, SchemaRegistry, SchemaResolver,
    Severity, TerminologyError, TerminologyProvider, UnknownProfilePolicy, ValidationError,
    ValidationOptions, Validator, dotted_to_fhirpath,
};
use helios_observability::redact::redact_url;
use helios_persistence::core::bulk_submit_input::redact_urls_in;
use helios_persistence::core::drop_empty_elements;
use serde_json::{Value, json};
use std::sync::{Arc, RwLock};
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
    constraint_evaluator: Option<FhirPathConstraintEvaluator>,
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
}

impl Default for ValidationService {
    fn default() -> Self {
        Self {
            mode: ValidationMode::Off,
            constraint_evaluator: Some(constraint_evaluator(
                ValidationConfig::default().constraint_budget_ms,
            )),
            terminology: None,
            suppress_constraints: vec!["dom-6".to_string()],
            terminology_fail_closed: false,
            use_meta_profiles: true,
            unknown_profile: UnknownProfilePolicy::Warn,
            tenant_profiles: Some(DashMap::new()),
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
                .then(|| constraint_evaluator(config.constraint_budget_ms)),
            terminology,
            suppress_constraints: config.suppress_constraints.clone(),
            terminology_fail_closed: config.terminology_fail == "closed",
            use_meta_profiles: config.meta_profiles,
            unknown_profile,
            tenant_profiles: config.stored_profiles.then(DashMap::new),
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
            ..Default::default()
        };
        let handlers = EffectHandlers {
            constraints: self
                .constraint_evaluator
                .as_ref()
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
    /// the validator flags (`ele-1`) is still a `422`; what passes is cleaned
    /// afterwards, so the stored copy carries none of the empty members the
    /// validator does not flag (`[]`, `null`). Under `off` and `log` the body
    /// is cleaned first, so `log` reports what is actually stored.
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

    /// Fold a stored StructureDefinition into the tenant's profile registry
    /// (called after successful StructureDefinition writes). Conversion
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
        match helios_fhir_validator::converter::convert(sd) {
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
    cache: DashMap<String, (bool, Instant)>,
}

/// How long `$validate-code` verdicts are cached.
const CACHE_TTL: Duration = Duration::from_secs(300);

impl RemoteTerminologyProvider {
    /// `base_url` is the terminology server root (e.g. `http://hts:8090`).
    pub fn new(base_url: String, timeout: Duration) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .expect("reqwest client builds"),
            cache: DashMap::new(),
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
    async fn validate_code(
        &self,
        value_set: &str,
        coded: &CodedValue,
    ) -> Result<bool, TerminologyError> {
        let key = format!("{value_set}|{coded:?}");
        if let Some(entry) = self.cache.get(&key) {
            let (verdict, at) = *entry;
            if at.elapsed() < CACHE_TTL {
                return Ok(verdict);
            }
        }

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
            return Err(TerminologyError(format!(
                "{} returned {}",
                redact_url(&url),
                response.status()
            )));
        }
        let body: Value = response.json().await.map_err(|e| {
            TerminologyError(format!(
                "invalid $validate-code response: {}",
                redact_urls_in(&e.to_string())
            ))
        })?;
        let verdict = body
            .get("parameter")
            .and_then(Value::as_array)
            .and_then(|params| {
                params
                    .iter()
                    .find(|p| p.get("name").and_then(Value::as_str) == Some("result"))
            })
            .and_then(|p| p.get("valueBoolean"))
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                TerminologyError("no boolean 'result' parameter in response".to_string())
            })?;

        self.cache.insert(key, (verdict, Instant::now()));
        Ok(verdict)
    }
}

// ---------------------------------------------------------------------
// OperationOutcome mapping
// ---------------------------------------------------------------------

/// Map one validator issue onto an OperationOutcome issue.
pub fn to_outcome_issue(error: &ValidationError) -> Issue {
    let code = match error.kind {
        ErrorKind::Required => IssueType::Required,
        ErrorKind::FixedValue | ErrorKind::PatternValue | ErrorKind::PrimitiveValue => {
            IssueType::Value
        }
        ErrorKind::FhirpathConstraint => IssueType::Invariant,
        // A known extension outside its declared context (#615): invalid
        // content by placement, not a structural malformation.
        ErrorKind::ExtensionContext => IssueType::Invalid,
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
        | ErrorKind::Choice
        | ErrorKind::ChoiceExcluded => IssueType::Structure,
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
}
