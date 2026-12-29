//! # helios-fhir-validator
//!
//! FHIR resource validation for the Helios FHIR server, built on the
//! [FHIR Schema](https://fhir-schema.github.io/fhir-schema/) approach: a
//! JSON-Schema-like, differential-by-design compiled form of FHIR
//! StructureDefinitions, validated via **cooperative schema sets** rather
//! than snapshot flattening.
//!
//! ## Quick start
//!
//! ```
//! use helios_fhir_validator::{FhirSchema, SchemaRegistry, ValidationOptions, Validator};
//! use std::sync::Arc;
//!
//! let mut registry = SchemaRegistry::new();
//! registry.insert_named(
//!     "string",
//!     serde_json::from_str::<FhirSchema>(r#"{ "kind": "primitive-type" }"#).unwrap(),
//! );
//! registry.insert_named(
//!     "Patient",
//!     serde_json::from_str::<FhirSchema>(
//!         r#"{ "kind": "resource", "type": "Patient", "elements": { "resourceType": {"type": "string"}, "status": {"type": "string"} } }"#,
//!     )
//!     .unwrap(),
//! );
//!
//! let validator = Validator::new(Arc::new(registry));
//! let resource = serde_json::json!({ "resourceType": "Patient", "status": "active" });
//! let outcome = validator.validate_sync(&resource, &ValidationOptions::default());
//! assert!(outcome.errors.is_empty());
//! ```
//!
//! The engine walks raw `serde_json::Value` — deliberately, since the typed
//! `helios-fhir` models deserialize leniently and cannot surface unknown
//! elements. Structural validation is pure and synchronous; FHIRPath
//! constraints and terminology bindings are collected as [`Deferred`]
//! obligations for an async effects pass.
//!
//! The behavioral contract is the vendored FHIR Schema conformance suite in
//! `tests/fixtures/upstream/` (exact ordered error matching), plus Helios
//! extended fixtures in `tests/fixtures/extended/`.
//!
//! ## Current limitations (hardening backlog)
//!
//! - Slice matchers: `pattern` (both FHIR `value` and `pattern` discriminators
//!   compile to it), `type`, `profile`, `binding`, `exists`, and
//!   `extension('url')` are evaluated. A path through a repeating element
//!   matches when one array item does. `resolve()` follows References already
//!   in the instance (`contained`, Bundle entries) and any resources passed in
//!   `ValidationOptions::resolution_resources`. An unresolved reference does
//!   not match; the engine does not read storage. `binding` comes from a
//!   `value`/`pattern` discriminator whose slice has a required binding and no
//!   constant (the R5/R6 definition, applied on every version; FHIR has no
//!   binding discriminator type). A `type`, `profile`, or `binding` path may
//!   step through `extension('url')`.
//!   `binding` and `resolve()` matchers are emitted only with
//!   `converter::ConvertOptions::{binding_matchers, resolve_matchers}` (off by
//!   default; they need a terminology source / `resolution_resources` the
//!   caller must supply). R5/R6 `position` discriminators are not translated. A binding matcher
//!   whose payload is a ValueSet URL consults
//!   `ValidationOptions::slice_terminology` when set, otherwise the embedded
//!   core pack for `slice_binding_version`, otherwise answers gathered from
//!   `slice_terminology_provider` during [`Validator::validate`]. With none
//!   of those, that URL matches only when the instance literally carries it.
//!   A profile slice consults the same terminology for the profile's
//!   required bindings, and `slice_constraints` for its invariants. A code
//!   the terminology cannot judge is unknown: the item is not ruled out of
//!   the slice, and the slice's `min` is not enforced. Mixed-kind discriminator
//!   sets AND together as `type: "all"`.
//! - `refers` (reference target types) is enforced only where the reference
//!   names its target type (`Type/id`, an absolute URL ending in one, or
//!   `Reference.type`). `canonical` targets, and whether the target exists
//!   or conforms to a target *profile*, are not checked.
//! - `minValue[x]` / `maxValue[x]` report only when the order is certain.
//!   Dates of different precision that agree as far as both go, date-times in
//!   different time zones, and Quantities with a `comparator` or another unit
//!   than the bound are not compared (`engine/bounds.rs`).
//! - `extensible`-strength bindings are never checked (only `required`,
//!   per the FHIR Schema spec); a warning mode may come later.
//! - Constraint evaluation resolves `%resource`/`%rootResource` (and
//!   `%context`) to the root resource, so invariants relying on
//!   nested-resource `%resource` semantics can misfire (helios-fhirpath
//!   limitation; see `fhirpath_effects`).
//! - Schema sets are assembled per node without cross-resource memoization;
//!   structural validation of a typical Patient measures ~300µs in debug
//!   builds (see `tests/pack_smoke.rs`), so this has not been worth it yet.
//! - Core extension definitions (`extension-definitions.json`) are not in
//!   the vendored spec bundles, so pack profiles whose `extensions` sugar
//!   references core extension URLs report `unknown-schema` when exercised.

pub mod converter;
pub mod editor;
pub mod effects;
pub mod engine;
pub mod packs;
pub mod resolver;
pub mod schema;
pub mod terminology;

#[cfg(feature = "fhirpath")]
pub mod fhirpath_effects;

pub use editor::{
    Addable, AddableKind, ElementChild, Path, Present, Step, add_element, add_extension, addable,
    choose_type, element_children, node_at, path_from_string, path_to_string, present_children,
    remove_at, schema_at, set_value,
};
pub use effects::{
    CodedValue, ConstraintEvaluator, ConstraintOutcome, Deferred, DeferredConstraint,
    EffectHandlers, Membership, TerminologyError, TerminologyProvider,
};
pub use engine::{
    ErrorKind, Severity, SyncOutcome, UnknownProfilePolicy, ValidationError, ValidationOptions,
    Validator, dotted_to_fhirpath,
};
pub use resolver::{CompositeResolver, SchemaRegistry, SchemaResolver, strip_canonical_version};
pub use schema::{Binding, Constraint, FhirSchema, Match, Slice, Slicing};
pub use terminology::{
    CoreTerminology, SliceTerminology, SliceTerminologySource, core_terminology,
};
