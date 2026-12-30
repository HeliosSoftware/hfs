//! The cooperative validation engine.
//!
//! Validation never flattens schemas: it builds a *set* of schemas (the
//! *schemata*) for every data node — root schema from `resourceType`,
//! profiles, plus every transitively referenced `base` and complex `type` —
//! and every member of the set judges the same node together. See
//! `docs/guide/mental-model.md` in the FHIR Schema repo for the model, and
//! `walk.rs` for the deterministic error-emission order.

mod bounds;
mod errors;
mod path;
mod primitives;
mod references;
pub(crate) mod slicing;
mod walk;

pub(crate) use primitives::pin_core_pattern;
pub(crate) use walk::{MAX_SCHEMA_CHAIN_DEPTH, resolve_element_reference};

pub use errors::{ErrorKind, Severity, ValidationError};
pub use path::dotted_to_fhirpath;

/// Crate-internal access to the effect-issue message templates (the full
/// template catalog lives in `errors.rs`, the single source of truth).
pub(crate) mod messages {
    pub(crate) use super::errors::{
        msg_constraint_not_evaluable as constraint_not_evaluable,
        msg_constraints_not_reached as constraints_not_reached,
        msg_constraints_not_run as constraints_not_run,
        msg_fhirpath_constraint as fhirpath_constraint,
        msg_terminology_binding as terminology_binding,
        msg_terminology_unavailable as terminology_unavailable,
    };
}

use crate::effects::{Deferred, EffectHandlers, TerminologyProvider};
use crate::resolver::SchemaResolver;
use crate::terminology::SliceTerminologySource;
use crate::terminology::{AnsweredTerminology, TerminologyQuestions};
use helios_fhir::FhirVersion;
use serde_json::Value;
use std::sync::Arc;

/// Policy for profile references (`meta.profile` / caller-supplied) that the
/// resolver cannot resolve, or that pin a version (`url|version`) other than
/// the one loaded under the URL. The loaded version is applied either way.
///
/// Elsewhere — a `base`, a profile slice — a pinned version that is not
/// loaded is always a warning: the instance did not ask for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnknownProfilePolicy {
    /// Report as a warning-severity issue (default).
    #[default]
    Warn,
    /// Report as an error-severity issue.
    Error,
    /// Skip silently.
    Ignore,
}

/// Options for one validation run.
///
/// `slice_terminology_provider` and `slice_constraints` are trait objects
/// without `Debug`, so the manual impl names only whether each is set.
#[derive(Clone)]
pub struct ValidationOptions {
    /// Extra profile canonicals/names to layer on, in addition to the root
    /// schema and (optionally) `meta.profile`.
    pub profiles: Vec<String>,
    /// Layer on the profiles the resource claims in `meta.profile`.
    pub use_meta_profiles: bool,
    /// What to do when a profile reference cannot be resolved, or resolves
    /// at another version than it pins.
    pub unknown_profile: UnknownProfilePolicy,
    /// Warn when a known extension sits at a resource root outside its
    /// declared context (#615). Off by default: HL7's own publisher places
    /// `structuredefinition-*` metadata extensions on CodeSystem/ValueSet
    /// roots throughout the published spec, so a faithful check flags
    /// hundreds of canonical resources — useful to a profile author,
    /// noise to everyone else.
    pub check_extension_context: bool,
    /// When set, a binding discriminator whose payload is a ValueSet URL
    /// consults this source at slice mark time. Takes precedence over
    /// [`Self::slice_binding_version`].
    pub slice_terminology: Option<SliceTerminologySource>,
    /// When set and [`Self::slice_terminology`] is absent, binding
    /// discriminators consult the embedded core pack for this version.
    /// Unset (the default) leaves a ValueSet URL unmatched unless the
    /// instance literally carries that URL.
    pub slice_binding_version: Option<FhirVersion>,
    /// Extra resources a `resolve-ref` discriminator may search, besides
    /// `contained` resources and Bundle entries. The engine does not read
    /// storage; a caller that has a store prefetches relative `Type/id`
    /// targets here.
    pub resolution_resources: Vec<Value>,
    /// Terminology that slice matching asks about coded values, beyond the
    /// offline sources above: typically the terminology server. Read by
    /// [`Validator::validate`], which asks it before the walk it reports;
    /// [`Validator::validate_sync`] cannot wait on it and leaves those
    /// questions unknown.
    pub slice_terminology_provider: Option<Arc<dyn TerminologyProvider>>,
    /// Evaluates the invariants of a profile while slice matching checks
    /// whether an item conforms to it, as the terminology above checks its
    /// required bindings. Without it, invariants are not checked during
    /// slice matching, and an item that fits a profile with invariants
    /// structurally is not known to conform to it.
    pub slice_constraints: Option<Arc<dyn crate::effects::ConstraintEvaluator>>,
    /// The FHIR version `slice_constraints` evaluates against.
    pub fhir_version: FhirVersion,
}

impl std::fmt::Debug for ValidationOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidationOptions")
            .field("profiles", &self.profiles)
            .field("use_meta_profiles", &self.use_meta_profiles)
            .field("unknown_profile", &self.unknown_profile)
            .field("check_extension_context", &self.check_extension_context)
            .field("slice_terminology", &self.slice_terminology)
            .field("slice_binding_version", &self.slice_binding_version)
            .field("resolution_resources", &self.resolution_resources.len())
            .field(
                "slice_terminology_provider",
                &self.slice_terminology_provider.is_some(),
            )
            .field("slice_constraints", &self.slice_constraints.is_some())
            .field("fhir_version", &self.fhir_version)
            .finish()
    }
}

impl Default for ValidationOptions {
    fn default() -> Self {
        Self {
            profiles: Vec::new(),
            use_meta_profiles: true,
            check_extension_context: false,
            unknown_profile: UnknownProfilePolicy::default(),
            slice_terminology: None,
            slice_binding_version: None,
            resolution_resources: Vec::new(),
            slice_terminology_provider: None,
            slice_constraints: None,
            fhir_version: FhirVersion::default_enabled(),
        }
    }
}

/// Result of the pure synchronous walk.
#[derive(Debug, Default)]
pub struct SyncOutcome {
    /// Structural issues, in deterministic emission order.
    pub errors: Vec<ValidationError>,
    /// Constraint/binding obligations for the async effects pass (Phase 4).
    pub deferred: Vec<Deferred>,
}

/// Rounds of terminology questions one validation asks at most. Each round
/// places items one slicing level deeper, and real profiles nest a handful.
const MAX_TERMINOLOGY_ROUNDS: usize = 8;

/// The validator: a resolver plus the walk.
pub struct Validator {
    resolver: Arc<dyn SchemaResolver>,
}

impl Validator {
    pub fn new(resolver: Arc<dyn SchemaResolver>) -> Self {
        Self { resolver }
    }

    /// Pure, synchronous structural validation. No I/O, no FHIRPath —
    /// constraint/binding obligations are returned as [`Deferred`] entries
    /// instead of being executed.
    pub fn validate_sync(&self, resource: &Value, opts: &ValidationOptions) -> SyncOutcome {
        walk::validate(self.resolver.as_ref(), resource, opts)
    }

    /// Full validation: the structural walk plus execution of the deferred
    /// FHIRPath constraints and terminology bindings through `effects`.
    /// Structural issues come first, then constraint issues, then binding
    /// issues (each in walk order).
    pub async fn validate(
        &self,
        resource: &Value,
        version: FhirVersion,
        opts: &ValidationOptions,
        effects: &EffectHandlers<'_>,
    ) -> Vec<ValidationError> {
        // Slice matching asks terminology questions the synchronous walk
        // cannot answer itself. Walk to collect them, ask, and walk again
        // only while answers are new; an answer can place an item in a
        // slice whose own profile raises further questions.
        let mut owned;
        let opts = if opts.fhir_version == version {
            opts
        } else {
            owned = opts.clone();
            owned.fhir_version = version;
            &owned
        };
        let answered = opts
            .slice_terminology_provider
            .clone()
            .map(AnsweredTerminology::new);
        let questions = TerminologyQuestions::default();
        let SyncOutcome {
            mut errors,
            deferred,
        } = match &answered {
            Some(answered) => {
                // Keep the walk that had nothing new to ask: a second walk
                // after `answer` returns 0 would repeat it. Resources with
                // no slice-terminology questions (the usual $validate) walk
                // once, as they did before a provider was wired.
                let mut outcome = walk::validate_asking(
                    self.resolver.as_ref(),
                    resource,
                    opts,
                    answered,
                    &questions,
                );
                for _ in 0..MAX_TERMINOLOGY_ROUNDS {
                    if answered.answer(&questions).await == 0 {
                        break;
                    }
                    outcome = walk::validate_asking(
                        self.resolver.as_ref(),
                        resource,
                        opts,
                        answered,
                        &questions,
                    );
                }
                outcome
            }
            None => self.validate_sync(resource, opts),
        };
        crate::effects::execute(resource, version, &deferred, effects, &mut errors).await;
        errors
    }
}
