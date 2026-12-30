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

use crate::effects::{Deferred, EffectHandlers};
use crate::resolver::SchemaResolver;
use crate::terminology::SliceTerminologySource;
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
#[derive(Debug, Clone)]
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
    /// Instant used as "now" when evaluating a Duration `minValue` /
    /// `maxValue` on a `date` / `dateTime` / `instant`, as milliseconds since
    /// the Unix epoch. Unset (the default) uses the time the walk starts, so
    /// every bound in one run shares one clock.
    pub now_unix_ms: Option<i64>,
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
            now_unix_ms: None,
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
        let SyncOutcome {
            mut errors,
            deferred,
        } = self.validate_sync(resource, opts);
        crate::effects::execute(resource, version, &deferred, effects, &mut errors).await;
        errors
    }
}
