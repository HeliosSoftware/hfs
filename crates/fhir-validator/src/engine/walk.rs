//! The cooperative validation walk.
//!
//! Port of the FHIR Schema validation algorithm (`docs/algorythm.md` and the
//! reference validator `fhirschema-js/src/index.js`), with the divergences
//! called out inline. The behavioral contract is the vendored conformance
//! suite; where the reference validator and this port differ, no fixture
//! distinguishes them and the difference is documented.
//!
//! # Deterministic error-emission order
//!
//! 1. Schema sets iterate in insertion order, ancestors first: a schema's
//!    `base` chain is added before the schema itself (pinned by fixture
//!    `4_required.json`: the base's `required` errors precede the profile's).
//! 2. Within one schema, keyword validators run in the canonical order
//!    `fixed, pattern, constraints, required, excluded, binding, refers,
//!    elements, choices` (the reference validator follows JSON key
//!    declaration order; no fixture distinguishes).
//! 3. Data keys are walked in document order (`serde_json`'s
//!    `preserve_order`), array items in index order.
//! 4. Node-level keyword errors precede per-key errors; choice-conflict
//!    errors (`postValidate`) come last for each node.
//!
//! # Known divergences from the reference validator
//!
//! - Unresolvable schema references produce an `unknown-schema` error and
//!   validation continues; the reference validator throws.
//! - `excluded` is enforced (the reference implementation crashes on it).
//! - Dynamic `Resource` schemas are resolved per array item; the reference
//!   validator leaks them into the shared element set across siblings.
//! - `refers` is enforced where the reference names its target type (see
//!   [`super::references`]); the reference validator does not read it.
//! - A choice branch declared by several layers is counted once per node in
//!   the multiple-choices-present check (the reference validator counts it
//!   once per layer, which would false-positive on real profiles).
//! - The choice-group *declarer* schema joins a branch element's set under
//!   the key `{layer}.{group}` (the reference validator uses `{layer}.{key}`,
//!   which silently overwrites the branch schema and loses its constraints).
//! - Empty JSON objects and arrays are structural errors (#3973). FHIR JSON
//!   forbids both; the FHIR Schema reference validator does not check them.

use super::errors::{self, ErrorKind, Severity, ValidationError};
use super::path::PathTracker;
use super::{SyncOutcome, UnknownProfilePolicy, ValidationOptions};
use crate::effects::Deferred;
use crate::resolver::SchemaResolver;
use crate::schema::FhirSchema;
use crate::terminology::SliceTerminology;
use indexmap::IndexMap;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::Arc;

/// The special element type resolved dynamically from `data.resourceType`.
const RESOURCE_TYPE_NAME: &str = "Resource";

/// A cooperative schema set (the *schemata*): insertion-ordered, ancestors
/// first, deduplicated both by resolution key and by schema identity.
#[derive(Clone, Default)]
pub(super) struct SchemaSet {
    map: IndexMap<String, Arc<FhirSchema>>,
    /// Identity dedup (`Arc` pointer): the same schema reachable under
    /// several aliases (name and canonical URL) is added once.
    seen: HashSet<usize>,
    /// Registry targets of the `elementReference`s already followed, by
    /// `Arc` pointer. The schema added for a reference is a fresh copy
    /// without cardinality, so `seen` cannot recognise it; this set ends a
    /// reference that leads back to one already followed.
    followed: HashSet<usize>,
}

impl SchemaSet {
    fn new() -> Self {
        Self::default()
    }

    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn contains_key(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    fn iter(&self) -> impl Iterator<Item = (&str, &Arc<FhirSchema>)> {
        self.map.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub(super) fn schemas(&self) -> impl Iterator<Item = &Arc<FhirSchema>> {
        self.map.values()
    }
}

pub(super) struct WalkCtx<'a> {
    pub(super) resolver: &'a dyn SchemaResolver,
    /// The resource (or Bundle) the walk started at. In-scope `resolve()`
    /// discriminators search its `contained` resources and, when it is a
    /// Bundle, `entry.resource`.
    pub(super) root: &'a Value,
    /// Caller-prefetched resources for `resolve-ref` (`Type/id`).
    pub(super) resolution_resources: &'a [Value],
    errors: Vec<ValidationError>,
    deferred: Vec<Deferred>,
    pub(super) path: PathTracker,
    /// Opt-in extension-context warnings (#615).
    check_extension_context: bool,
    /// Binding discriminators. Package or other caller terminology wins;
    /// otherwise the embedded core pack for `slice_binding_version`.
    pub(super) terminology: Option<Arc<dyn SliceTerminology>>,
    /// Set by a `binding` slice matcher that could not judge an item (its
    /// value set is unknown to `terminology`). The slicing pass clears it
    /// before each item/slice test and reads it after.
    pub(super) slice_undecided: Cell<bool>,
    /// Set by a `profile` slice matcher that put an item in a slice without
    /// knowing that it belongs there: it fits the profile structurally
    /// ([`conforms_to`]) but does not claim it or, under `verify_claims`,
    /// claims it but does not fit. Cleared and read together with
    /// `slice_undecided`.
    pub(super) slice_inferred: Cell<bool>,
    /// Makes a `profile` slice matcher check a `meta.profile` claim against
    /// the profile. Set only while the slicing pass re-tests an item that
    /// matched several slices, so other items cost no extra walk.
    pub(super) verify_claims: Cell<bool>,
    /// This walk is a [`conforms_to`] side walk.
    side_walk: bool,
    /// Pinned canonicals that resolved to another version. Side walks share
    /// the walk's list, so each canonical is reported once.
    version_notes: &'a RefCell<VersionNotes>,
    /// Terminology answers gathered before this walk, asked first.
    answered: Option<&'a dyn SliceTerminology>,
    /// Where the walk records terminology questions `answered` has no
    /// answer for.
    questions: Option<&'a crate::terminology::TerminologyQuestions>,
    /// Checks profile invariants during slice matching.
    slice_constraints: Option<&'a dyn crate::effects::ConstraintEvaluator>,
    fhir_version: helios_fhir::FhirVersion,
}

/// See [`WalkCtx::version_notes`].
#[derive(Default)]
struct VersionNotes {
    seen: HashSet<String>,
    /// Warnings reported at the root once the walk ends.
    pending: Vec<String>,
}

/// The version `reference` pins (`url|version`) and the one `schema` was
/// loaded at, when they differ. A schema without a version is not compared.
fn version_mismatch<'s>(reference: &'s str, schema: &'s FhirSchema) -> Option<(&'s str, &'s str)> {
    let (_, requested) = reference.split_once('|')?;
    let requested = requested.split_once('#').map_or(requested, |(v, _)| v);
    let loaded = schema.version.as_deref()?;
    (requested != loaded).then_some((requested, loaded))
}

impl WalkCtx<'_> {
    /// Notes that `reference` resolved to `schema` of another version. The
    /// schema is applied either way; the walk ends with one warning per
    /// canonical.
    pub(super) fn note_version(&self, reference: &str, schema: &FhirSchema) {
        let Some((requested, loaded)) = version_mismatch(reference, schema) else {
            return;
        };
        let mut notes = self.version_notes.borrow_mut();
        if notes.seen.insert(reference.to_string()) {
            notes
                .pending
                .push(errors::msg_version_not_loaded(reference, requested, loaded));
        }
    }

    /// Whether any terminology source is configured for slice matching.
    /// With none, a binding discriminator keeps its literal-URL contract.
    pub(super) fn has_terminology(&self) -> bool {
        self.terminology.is_some() || self.answered.is_some() || self.questions.is_some()
    }

    /// Is `coded` in `value_set`? The offline terminology answers first;
    /// otherwise the answers gathered before the walk. `None` when neither
    /// can tell, and the question is recorded for the next round.
    pub(super) fn member(
        &self,
        value_set: &str,
        coded: &crate::effects::CodedValue,
    ) -> Option<bool> {
        if let Some(tx) = self.terminology.as_deref()
            && let Some(answer) = tx.member(value_set, coded)
        {
            return Some(answer);
        }
        if let Some(answered) = self.answered
            && let Some(answer) = answered.member(value_set, coded)
        {
            return Some(answer);
        }
        if let Some(questions) = self.questions {
            questions.record(value_set, coded);
        }
        None
    }

    pub(super) fn error(&mut self, kind: ErrorKind, message: String) {
        self.errors.push(ValidationError::new(
            kind,
            self.path.render_dotted(),
            message,
        ));
    }

    pub(super) fn error_with_severity(
        &mut self,
        kind: ErrorKind,
        message: String,
        severity: Severity,
    ) {
        self.errors.push(
            ValidationError::new(kind, self.path.render_dotted(), message).with_severity(severity),
        );
    }
}

pub(super) fn validate(
    resolver: &dyn SchemaResolver,
    resource: &Value,
    opts: &ValidationOptions,
) -> SyncOutcome {
    validate_with(resolver, resource, opts, None, None)
}

/// [`validate`] with terminology answers gathered before the walk; the
/// questions it could not answer are recorded in `questions`.
pub(super) fn validate_asking(
    resolver: &dyn SchemaResolver,
    resource: &Value,
    opts: &ValidationOptions,
    answered: &dyn SliceTerminology,
    questions: &crate::terminology::TerminologyQuestions,
) -> SyncOutcome {
    validate_with(resolver, resource, opts, Some(answered), Some(questions))
}

fn validate_with(
    resolver: &dyn SchemaResolver,
    resource: &Value,
    opts: &ValidationOptions,
    answered: Option<&dyn SliceTerminology>,
    questions: Option<&crate::terminology::TerminologyQuestions>,
) -> SyncOutcome {
    let resource_type = resource
        .get("resourceType")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let terminology = opts
        .slice_terminology
        .as_ref()
        .map(crate::terminology::SliceTerminologySource::arc)
        .or_else(|| {
            opts.slice_binding_version.map(|version| {
                crate::terminology::core_terminology(version) as Arc<dyn SliceTerminology>
            })
        });
    let version_notes = RefCell::new(VersionNotes::default());
    let mut ctx = WalkCtx {
        resolver,
        root: resource,
        resolution_resources: &opts.resolution_resources,
        errors: Vec::new(),
        deferred: Vec::new(),
        path: PathTracker::new(resource_type),
        check_extension_context: opts.check_extension_context,
        terminology,
        slice_undecided: Cell::new(false),
        slice_inferred: Cell::new(false),
        verify_claims: Cell::new(false),
        side_walk: false,
        version_notes: &version_notes,
        answered,
        questions,
        slice_constraints: opts.slice_constraints.as_deref(),
        fhir_version: opts.fhir_version,
    };

    // Root schema-set: resourceType, then meta.profile claims, then
    // caller-supplied profiles (the draft-algorithm order).
    let mut set = SchemaSet::new();
    if !resource_type.is_empty() {
        match resource_type_schema(resolver, resource_type) {
            Some(schema) => add_schemas_to_set(&mut ctx, &mut set, schema, resource_type),
            None => ctx.error(
                ErrorKind::UnknownSchema,
                errors::msg_unknown_schema(resource_type),
            ),
        }
    }
    if opts.use_meta_profiles {
        for profile in meta_profiles(resource) {
            add_profile(&mut ctx, &mut set, &profile, opts.unknown_profile);
        }
    }
    for profile in &opts.profiles {
        add_profile(&mut ctx, &mut set, profile, opts.unknown_profile);
    }

    validate_node(&mut ctx, &set, resource);

    for message in std::mem::take(&mut version_notes.borrow_mut().pending) {
        ctx.error_with_severity(ErrorKind::UnknownProfile, message, Severity::Warning);
    }

    SyncOutcome {
        errors: ctx.errors,
        deferred: ctx.deferred,
    }
}

/// Does `data` conform to the profile `schema` (canonical `profile`)?
/// Used by `profile` slice matchers.
///
/// A side walk over `data` checks its structure; its findings are
/// discarded. Its deferred effects are then judged: required bindings
/// against the walk's terminology, and invariants by
/// `slice_constraints`. A binding the terminology cannot judge, or an
/// invariant with no evaluator to run it, leaves the answer
/// [`Conformance::Unknown`].
/// Inside a side walk the answer is [`Conformance::Conforms`] without a
/// further walk (the type was checked by the caller): otherwise a profile
/// that slices by a profile of its own type would walk a nested value once
/// per enclosing level, twice over.
pub(super) fn conforms_to(
    ctx: &WalkCtx<'_>,
    schema: Arc<FhirSchema>,
    profile: &str,
    data: &Value,
) -> Conformance {
    if ctx.side_walk {
        return Conformance::Conforms;
    }
    let resource_type = data.get("resourceType").and_then(Value::as_str);
    let mut side = WalkCtx {
        resolver: ctx.resolver,
        root: ctx.root,
        resolution_resources: ctx.resolution_resources,
        errors: Vec::new(),
        deferred: Vec::new(),
        path: PathTracker::new(resource_type.unwrap_or_default()),
        check_extension_context: false,
        terminology: ctx.terminology.clone(),
        slice_undecided: Cell::new(false),
        slice_inferred: Cell::new(false),
        verify_claims: Cell::new(false),
        side_walk: true,
        version_notes: ctx.version_notes,
        answered: ctx.answered,
        questions: ctx.questions,
        slice_constraints: ctx.slice_constraints,
        fhir_version: ctx.fhir_version,
    };
    let mut set = SchemaSet::new();
    if let Some(resource_type) = resource_type {
        // A side walk discards its findings, so an unknown type has to fail
        // the conformance check here rather than as a reported error.
        let Some(base) = resource_type_schema(side.resolver, resource_type) else {
            return Conformance::DoesNot;
        };
        add_schemas_to_set(&mut side, &mut set, base, resource_type);
    }
    add_schemas_to_set(&mut side, &mut set, schema, profile);
    validate_node(&mut side, &set, data);
    if side
        .errors
        .iter()
        .any(|error| error.severity == Severity::Error)
    {
        return Conformance::DoesNot;
    }
    judge_deferred(ctx, data, &side.deferred)
}

/// Whether an item conforms to a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Conformance {
    Conforms,
    DoesNot,
    /// Nothing checked says it does not, but a required binding or an
    /// invariant could not be judged.
    Unknown,
}

/// Judge the required bindings and invariants a side walk deferred.
///
/// A binding fails when the value carries no code, or when terminology
/// places its code outside the ValueSet. An invariant fails when it fails.
/// Either that terminology or the invariant evaluator cannot judge leaves
/// the answer unknown; warnings and invariants that cannot be evaluated do
/// not count against the item, as they do not fail validation.
fn judge_deferred(ctx: &WalkCtx<'_>, data: &Value, deferred: &[Deferred]) -> Conformance {
    use crate::effects::{ConstraintOutcome, DeferredConstraint};
    let mut unknown = false;
    let mut constraints = Vec::new();
    for d in deferred {
        match d {
            Deferred::Binding {
                binding,
                value,
                type_hint,
                ..
            } if binding.strength.as_deref() == Some("required") => {
                let Some(coded) = crate::effects::coded_value(value, type_hint.as_deref()) else {
                    continue;
                };
                if !super::slicing::carries_a_code(&coded) {
                    return Conformance::DoesNot;
                }
                match ctx.member(&binding.value_set, &coded) {
                    Some(true) => {}
                    Some(false) => return Conformance::DoesNot,
                    None => unknown = true,
                }
            }
            Deferred::Binding { .. } => {}
            Deferred::Constraint {
                path,
                id,
                expression,
                severity,
                ..
            } => {
                if matches!(severity.as_deref(), None | Some("error")) {
                    constraints.push(DeferredConstraint {
                        path,
                        id,
                        expression,
                    });
                }
            }
        }
    }
    if !constraints.is_empty() {
        match ctx.slice_constraints {
            Some(evaluator) => {
                for outcome in evaluator.evaluate_all(data, ctx.fhir_version, &constraints) {
                    match outcome {
                        ConstraintOutcome::Failed | ConstraintOutcome::EvaluationFailed(_) => {
                            return Conformance::DoesNot;
                        }
                        ConstraintOutcome::ResourceNotLoaded(_)
                        | ConstraintOutcome::BudgetExhausted(_) => unknown = true,
                        ConstraintOutcome::Passed | ConstraintOutcome::NotEvaluable(_) => {}
                    }
                }
            }
            // Without an evaluator the invariants are not judged, so
            // conformance stays unknown.
            None => unknown = true,
        }
    }
    if unknown {
        Conformance::Unknown
    } else {
        Conformance::Conforms
    }
}

/// Schema for a `resourceType` value, or `None` when the string is not the
/// name of a resource type the resolver knows (#3975).
///
/// An IG profile may take the type's own name (`pdex-provenance` is named
/// `Provenance`). Overlay lookup then returns the constraint, which is not a
/// resource type. The type itself is still at its core canonical.
fn resource_type_schema(resolver: &dyn SchemaResolver, name: &str) -> Option<Arc<FhirSchema>> {
    if super::references::is_known_resource_type(resolver, name) {
        return resolver.resolve(name);
    }
    if !super::references::is_type_name(name) {
        return None;
    }
    let url = format!("http://hl7.org/fhir/StructureDefinition/{name}");
    resolver.resolve(&url).filter(|schema| {
        schema.kind.as_deref() == Some(crate::schema::kind::RESOURCE)
            && schema.type_.as_deref() == Some(name)
            && schema.derivation.as_deref() != Some("constraint")
    })
}

/// `meta.profile` entries, in document order.
fn meta_profiles(resource: &Value) -> Vec<String> {
    resource
        .get("meta")
        .and_then(|m| m.get("profile"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn add_profile(
    ctx: &mut WalkCtx<'_>,
    set: &mut SchemaSet,
    profile: &str,
    policy: UnknownProfilePolicy,
) {
    match ctx.resolver.resolve(profile) {
        Some(schema) => {
            // The pinned version is not loaded, so the instance is held to
            // the one that is; the policy for unknown profiles says how
            // loudly to report that.
            if let Some((requested, loaded)) = version_mismatch(profile, &schema)
                && ctx
                    .version_notes
                    .borrow_mut()
                    .seen
                    .insert(profile.to_string())
            {
                let message = errors::msg_version_not_loaded(profile, requested, loaded);
                match policy {
                    UnknownProfilePolicy::Warn => ctx.error_with_severity(
                        ErrorKind::UnknownProfile,
                        message,
                        Severity::Warning,
                    ),
                    UnknownProfilePolicy::Error => ctx.error(ErrorKind::UnknownProfile, message),
                    UnknownProfilePolicy::Ignore => {}
                }
            }
            add_schemas_to_set(ctx, set, schema, profile)
        }
        None => match policy {
            UnknownProfilePolicy::Warn => ctx.error_with_severity(
                ErrorKind::UnknownProfile,
                errors::msg_unknown_profile(profile),
                Severity::Warning,
            ),
            UnknownProfilePolicy::Error => ctx.error(
                ErrorKind::UnknownProfile,
                errors::msg_unknown_profile(profile),
            ),
            UnknownProfilePolicy::Ignore => {}
        },
    }
}

/// Longest chain of `base`, `type` and `elementReference` hops
/// [`add_schemas_to_set`] follows from one schema.
///
/// The closure recurses once per hop, so the registry's content would
/// otherwise set the stack it needs, and a tenant profile can declare a chain
/// of any length. Chains in the core packs and published profiles are a
/// handful of hops long.
pub(crate) const MAX_SCHEMA_CHAIN_DEPTH: usize = 64;

/// Pull `schema` into `set` together with everything it references:
/// its `base` chain first (ancestors-first ordering), then its complex
/// `type` (skipped for primitive leaves), then any `elementReference`
/// target, then the schema itself.
///
/// A chain longer than [`MAX_SCHEMA_CHAIN_DEPTH`] is reported as an
/// [`ErrorKind::UnknownSchema`] error and not followed further.
pub(super) fn add_schemas_to_set(
    ctx: &mut WalkCtx<'_>,
    set: &mut SchemaSet,
    schema: Arc<FhirSchema>,
    key: &str,
) {
    add_schemas_at_depth(ctx, set, schema, key, 0);
}

fn add_schemas_at_depth(
    ctx: &mut WalkCtx<'_>,
    set: &mut SchemaSet,
    schema: Arc<FhirSchema>,
    key: &str,
    depth: usize,
) {
    if depth > MAX_SCHEMA_CHAIN_DEPTH {
        ctx.error(
            ErrorKind::UnknownSchema,
            errors::msg_schema_chain_too_deep(key, MAX_SCHEMA_CHAIN_DEPTH),
        );
        return;
    }
    let identity = Arc::as_ptr(&schema) as usize;
    if !set.seen.insert(identity) {
        return;
    }

    if let Some(base) = schema.base.clone()
        && !set.contains_key(&base)
    {
        match ctx.resolver.resolve(&base) {
            Some(base_schema) => {
                ctx.note_version(&base, &base_schema);
                add_schemas_at_depth(ctx, set, base_schema, &base, depth + 1)
            }
            None => ctx.error(ErrorKind::UnknownSchema, errors::msg_unknown_schema(&base)),
        }
    }

    // A type's own schema names itself in `type`, so that hop adds nothing.
    // It is skipped, not followed: an overlay profile may carry the type's
    // name (`pdex-provenance` is named `Provenance`), and the bare name then
    // resolves to that profile. Following it would mark the profile as seen
    // without keeping it in the set, and an instance that claims the profile
    // would no longer be held to it.
    let names_itself = schema.derivation.as_deref() != Some("constraint")
        && schema.name.is_some()
        && schema.name == schema.type_;
    if let Some(type_ref) = schema.type_.clone()
        && !schema.is_primitive()
        && !names_itself
        && !set.contains_key(&type_ref)
    {
        match ctx.resolver.resolve(&type_ref) {
            Some(type_schema) => add_schemas_at_depth(ctx, set, type_schema, &type_ref, depth + 1),
            None => ctx.error(
                ErrorKind::UnknownSchema,
                errors::msg_unknown_schema(&type_ref),
            ),
        }
    }

    // `elementReference` pulls another element's schema into the set —
    // the mechanism behind recursive structures like Questionnaire.item.
    // Each target is followed once per set, keyed on its registry `Arc`:
    // the copy added for it is new every time, so a reference cycle is
    // ended here rather than by the identity dedup above.
    if let Some(segments) = schema.element_reference.clone() {
        let ref_key = segments.join(".");
        match resolve_element_reference(ctx.resolver, &segments) {
            Some(target) => {
                if set.followed.insert(Arc::as_ptr(&target) as usize) {
                    let stripped = Arc::new(target.without_cardinality());
                    add_schemas_at_depth(ctx, set, stripped, &ref_key, depth + 1);
                }
            }
            None => ctx.error(
                ErrorKind::UnknownSchema,
                errors::msg_unknown_schema(&ref_key),
            ),
        }
    }

    set.map.insert(key.to_string(), schema);
}

/// Navigate an element reference: `["Questionnaire", "elements", "item"]` —
/// a root schema name followed by alternating `"elements"` / element-name
/// segments.
pub(crate) fn resolve_element_reference(
    resolver: &dyn SchemaResolver,
    segments: &[String],
) -> Option<Arc<FhirSchema>> {
    let (root, rest) = segments.split_first()?;
    let mut current = resolver.resolve(root)?;
    let mut iter = rest.iter();
    while let Some(marker) = iter.next() {
        if marker != "elements" {
            return None;
        }
        let name = iter.next()?;
        let next = current.elements.as_ref()?.get(name)?.clone();
        current = next;
    }
    Some(current)
}

/// Report `value` when it is an empty object or array, which FHIR JSON
/// forbids (#3973). `true` means the caller stops there: any other finding
/// on an empty container, `ele-1` included, only restates that it is empty.
fn report_if_empty(ctx: &mut WalkCtx<'_>, value: &Value) -> bool {
    match value {
        Value::Object(members) if members.is_empty() => {
            ctx.error(ErrorKind::EmptyObject, errors::msg_empty_object());
            true
        }
        Value::Array(items) if items.is_empty() => {
            ctx.error(ErrorKind::EmptyArray, errors::msg_empty_array());
            true
        }
        _ => false,
    }
}

/// Validate one data node against a cooperative schema set.
pub(super) fn validate_node(ctx: &mut WalkCtx<'_>, set: &SchemaSet, data: &Value) {
    if report_if_empty(ctx, data) {
        return;
    }

    // Dynamic `Resource` resolution: an element typed `Resource` takes its
    // concrete schema from the nested `resourceType` at validation time
    // (Bundle.entry.resource, contained, Parameters.parameter.resource).
    let mut extended;
    let set = if data.is_object()
        && set
            .schemas()
            .any(|s| s.type_.as_deref() == Some(RESOURCE_TYPE_NAME))
    {
        extended = set.clone();
        match data.get("resourceType") {
            Some(Value::String(rt)) => match resource_type_schema(ctx.resolver, rt) {
                Some(schema) => add_schemas_to_set(ctx, &mut extended, schema, rt),
                None => ctx.error(ErrorKind::UnknownSchema, errors::msg_unknown_schema(rt)),
            },
            // Not a string: the base `Resource` layer reports the type.
            Some(_) => {}
            // An inline resource has to say what it is. Without the type
            // there is no schema to check it against, and the typed model
            // cannot load the resource that holds it. The static layers
            // (e.g. the base `Resource` schema) still apply.
            None => ctx.error(ErrorKind::Required, errors::msg_required("resourceType")),
        }
        &extended
    } else {
        set
    };

    eval_validators(ctx, set, data);

    let Some(obj) = data.as_object() else {
        return;
    };

    // Choice branches seen on this node, keyed by choice group, in first-
    // encounter order.
    let mut multi_choice: IndexMap<String, Vec<String>> = IndexMap::new();

    for (key, value) in obj {
        ctx.path.push_key(key);
        // `_foo` sidecars carry the Element part (id/extension) of a
        // primitive `foo` — they pair with the base element rather than
        // resolving as elements themselves.
        if let Some(base_key) = key.strip_prefix('_')
            && !base_key.is_empty()
        {
            let has_value = obj.contains_key(base_key);
            handle_sidecar(ctx, set, &mut multi_choice, key, base_key, value, has_value);
        } else {
            eval_element(ctx, set, &mut multi_choice, key, value, obj);
        }
        ctx.path.pop();
    }

    // postValidate: more than one branch of the same choice group present.
    for (group, branches) in &multi_choice {
        if branches.len() > 1 {
            ctx.path.push_key(group);
            ctx.error(ErrorKind::Choice, errors::msg_choice(group, branches));
            ctx.path.pop();
        }
    }
}

/// Run every keyword validator of every schema in the set against the node.
fn eval_validators(ctx: &mut WalkCtx<'_>, set: &SchemaSet, data: &Value) {
    // Clone the Arcs up front: keyword validators need `&mut ctx` while the
    // set is borrowed, and Arc clones are cheap.
    let schemas: Vec<Arc<FhirSchema>> = set.schemas().cloned().collect();
    for schema in &schemas {
        if schema.is_primitive() {
            super::primitives::validate_primitive(ctx, schema, data);
        }
        if let Some(fixed) = &schema.fixed
            && data != fixed
        {
            ctx.error(ErrorKind::FixedValue, errors::msg_fixed_value(fixed, data));
        }
        if let Some(pattern) = &schema.pattern
            && !is_partial_match(data, pattern)
        {
            ctx.error(
                ErrorKind::PatternValue,
                errors::msg_pattern_value(pattern, data),
            );
        }
        super::bounds::validate_bounds(ctx, schema, data);
        if let Some(constraints) = &schema.constraints {
            let path = ctx.path.render_dotted();
            for (id, c) in constraints {
                ctx.deferred.push(Deferred::Constraint {
                    path: path.clone(),
                    id: id.clone(),
                    expression: c.expression.clone(),
                    human: c.human.clone(),
                    severity: c.severity.clone(),
                });
            }
        }
        if let Some(required) = &schema.required {
            validate_required(ctx, set, required, data);
        }
        if let Some(excluded) = &schema.excluded {
            validate_excluded(ctx, set, excluded, data);
        }
        if let Some(binding) = &schema.binding {
            ctx.deferred.push(Deferred::Binding {
                path: ctx.path.render_dotted(),
                binding: binding.clone(),
                value: data.clone(),
                type_hint: schema.type_.clone(),
            });
        }
        super::references::validate_reference_target(ctx, schema, data);
        if schema.elements.is_some() && !data.is_object() {
            ctx.error(
                ErrorKind::Type,
                errors::msg_expected_object_comma(errors::json_type_name(data)),
            );
        }
        if let Some(choices) = &schema.choices {
            // Runs when a choice-group declarer joins a branch element's
            // set; the branch key is the last named path segment.
            if let Some(branch) = ctx.path.last_key()
                && !choices.iter().any(|c| c == branch)
            {
                let message = errors::msg_choice_excluded(branch);
                ctx.error(ErrorKind::ChoiceExcluded, message);
            }
        }
    }
}

fn validate_required(ctx: &mut WalkCtx<'_>, set: &SchemaSet, required: &[String], data: &Value) {
    let Some(obj) = data.as_object() else {
        ctx.error(
            ErrorKind::Type,
            errors::msg_expected_object_no_comma(errors::json_type_name(data)),
        );
        return;
    };
    for key in required {
        ctx.path.push_key(key);
        // FHIR JSON represents a primitive that has an id or extensions but
        // no value as `_key` alone (a data-absent-reason is the usual case).
        // The element is present. A choice group is satisfied by any branch,
        // including a primitive branch that exists only as `_branch`.
        if !obj.contains_key(key)
            && !primitive_sidecar_present(ctx, set, key, obj)
            && !choice_branch_satisfies(ctx, set, key, obj)
        {
            ctx.error(ErrorKind::Required, errors::msg_required(key));
        }
        ctx.path.pop();
    }
}

/// Helios extension: a required key that is a choice group (`foo` for
/// `foo[x]`) is satisfied by any declared branch (`fooBoolean`, ...) being
/// present. The converter maps `min >= 1` on `foo[x]` to `required: ["foo"]`,
/// and the literal key never appears in data. No upstream fixture combines
/// `required` with choices, so conformance is unaffected.
fn choice_branch_satisfies(
    ctx: &WalkCtx<'_>,
    set: &SchemaSet,
    key: &str,
    obj: &serde_json::Map<String, Value>,
) -> bool {
    set.schemas().any(|schema| {
        schema
            .elements
            .as_ref()
            .and_then(|els| els.get(key))
            .and_then(|el| el.choices.as_ref())
            .is_some_and(|branches| {
                branches.iter().any(|branch| {
                    obj.contains_key(branch) || primitive_sidecar_present(ctx, set, branch, obj)
                })
            })
    })
}

/// `true` when `_key` carries a primitive element whose value was omitted.
///
/// A complex element keeps extensions inside its object, so a `_key` next to
/// one does not count: it is an unknown property, reported by
/// [`handle_sidecar`]. A sidecar without content carries no element (see
/// [`is_sidecar_element`]).
fn primitive_sidecar_present(
    ctx: &WalkCtx<'_>,
    set: &SchemaSet,
    key: &str,
    obj: &serde_json::Map<String, Value>,
) -> bool {
    let Some(side) = obj.get(&format!("_{key}")) else {
        return false;
    };
    if !sidecar_has_element(side) {
        return false;
    }
    element_is_primitive(ctx, set, key)
}

/// Whether a sidecar carries an element: a singular one is a single item, an
/// array carries one when any of its items does.
fn sidecar_has_element(side: &Value) -> bool {
    match side {
        Value::Array(items) => items.iter().any(is_sidecar_element),
        other => is_sidecar_element(other),
    }
}

/// Whether one sidecar item is an element: an object with content. `{}` and
/// `{"extension": []}` say nothing about the primitive, so they neither
/// satisfy `required` nor count toward `min`/`max` (#3973).
fn is_sidecar_element(item: &Value) -> bool {
    item.is_object() && has_content(item)
}

/// Whether anything is left of `value` once empty objects, arrays, strings
/// and `null`s are removed.
fn has_content(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => items.iter().any(has_content),
        Value::Object(members) => members.values().any(has_content),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

/// Whether some layer declares `key` as a primitive. Mirrors the test
/// [`handle_sidecar`] applies to the base element, without collecting the
/// element's schema set (which would also compile extension slices and could
/// report their errors twice).
fn element_is_primitive(ctx: &WalkCtx<'_>, set: &SchemaSet, key: &str) -> bool {
    set.schemas().any(|schema| {
        let Some(element) = schema.elements.as_ref().and_then(|els| els.get(key)) else {
            return false;
        };
        if element.choices.is_some() {
            return false;
        }
        if element.is_primitive() {
            return true;
        }
        element.type_.as_deref().is_some_and(|type_name| {
            ctx.resolver
                .resolve(type_name)
                .is_some_and(|resolved| resolved.is_primitive())
        })
    })
}

/// Element count of a primitive array.
///
/// Value-only arrays keep `values.len()`, including JSON `null` placeholders.
/// Sidecar-only arrays count the items that are elements (see
/// [`is_sidecar_element`]). When both arrays are present, a position counts
/// when it has a non-null value or a sidecar item that is an element.
fn primitive_array_count(values: Option<&[Value]>, sidecar: Option<&[Value]>) -> usize {
    match (values, sidecar) {
        (Some(values), None) => values.len(),
        (None, Some(sidecar)) => sidecar
            .iter()
            .filter(|item| is_sidecar_element(item))
            .count(),
        (Some(values), Some(sidecar)) => {
            let n = values.len().max(sidecar.len());
            (0..n)
                .filter(|&i| {
                    values.get(i).is_some_and(|item| !item.is_null())
                        || sidecar.get(i).is_some_and(is_sidecar_element)
                })
                .count()
        }
        (None, None) => 0,
    }
}

/// Report `min`/`max` violations for a collection of `count` items against
/// every schema of the element's set.
fn check_cardinality<'a>(
    ctx: &mut WalkCtx<'_>,
    schemas: impl IntoIterator<Item = &'a Arc<FhirSchema>>,
    count: usize,
) {
    for schema in schemas {
        if let Some(min) = schema.min
            && (count as u64) < min
        {
            ctx.error(ErrorKind::Min, errors::msg_min(min, count));
        }
        if let Some(max) = schema.max
            && (count as u64) > max
        {
            ctx.error(ErrorKind::Max, errors::msg_max(max, count));
        }
    }
}

fn validate_excluded(ctx: &mut WalkCtx<'_>, set: &SchemaSet, excluded: &[String], data: &Value) {
    let Some(obj) = data.as_object() else {
        ctx.error(
            ErrorKind::Type,
            errors::msg_expected_object_no_comma(errors::json_type_name(data)),
        );
        return;
    };
    for key in excluded {
        ctx.path.push_key(key);
        // A primitive written only as `_key` is still the element (#3970).
        // A prohibited choice group (`deceased` for `deceased[x]`) is present
        // when any branch is, including a primitive branch that exists only
        // as `_branch`.
        if obj.contains_key(key)
            || primitive_sidecar_present(ctx, set, key, obj)
            || choice_branch_satisfies(ctx, set, key, obj)
        {
            ctx.error(ErrorKind::Excluded, errors::msg_excluded(key));
        }
        ctx.path.pop();
    }
}

/// Validate one data key against the element schemas collected from every
/// layer of the set.
fn eval_element(
    ctx: &mut WalkCtx<'_>,
    set: &SchemaSet,
    multi_choice: &mut IndexMap<String, Vec<String>>,
    key: &str,
    value: &Value,
    parent: &serde_json::Map<String, Value>,
) {
    let mut elset = SchemaSet::new();
    collect_schemas_for_element(ctx, set, &mut elset, multi_choice, key);

    if elset.is_empty() {
        ctx.error(ErrorKind::UnknownElement, errors::msg_unknown_element(key));
        return;
    }

    if report_if_empty(ctx, value) {
        return;
    }

    // Array-ness is cooperative: an element is an array if ANY layer says so.
    let expect_array = elset.schemas().any(|s| s.array == Some(true));
    match (expect_array, value.is_array()) {
        (true, false) => ctx.error(ErrorKind::NotArray, errors::msg_not_array(key)),
        (false, true) => ctx.error(ErrorKind::NotSingular, errors::msg_not_singular(key)),
        _ => {}
    }
    // The walk continues after a shape mismatch, mirroring the reference
    // validator (the mismatched value still validates against the set).

    if let Some(items) = value.as_array() {
        // A known extension used outside its declared context draws a
        // warning (#615). Runs for every item, sliced or not — placement is
        // orthogonal to slicing.
        if ctx.check_extension_context && (key == "extension" || key == "modifierExtension") {
            check_extension_context(ctx, items);
        }

        // Whole-collection keywords, per schema: min then max.
        // A primitive array's `id`/`extension` live in the parallel `_key`
        // array. Its extra positions are elements too, so the count is taken
        // from both arrays; slice matchers that read them need it (#3974).
        let is_primitive = elset.schemas().any(|s| s.is_primitive());
        let sidecar = if is_primitive {
            parent
                .get(&format!("_{key}"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
        } else {
            None
        };
        let count = if is_primitive {
            primitive_array_count(Some(items), sidecar)
        } else {
            items.len()
        };
        check_cardinality(ctx, elset.schemas(), count);

        // Slicing (mark/sweep). Items validated cooperatively with their
        // matched slice schemas are consumed — the plain per-item pass below
        // skips them so base-set errors are not emitted twice.
        let consumed = super::slicing::validate_slices(ctx, &elset, items, sidecar);

        for (index, item) in items.iter().enumerate() {
            if consumed.contains(&index) {
                continue;
            }
            ctx.path.push_index(index);
            validate_node(ctx, &elset, item);
            ctx.path.pop();
        }
    } else {
        validate_node(ctx, &elset, value);
    }

    report_element_part_required(ctx, &elset, key, parent);
}

/// What a primitive's Element part requires lives in its `_key` sidecar,
/// which [`handle_sidecar`] judges only when it is present. With the value
/// present and no sidecar, report each required name under `_key`.
///
/// Most elements have no Element part, so the sidecar key is only built once
/// some layer's part requires something.
fn report_element_part_required(
    ctx: &mut WalkCtx<'_>,
    elset: &SchemaSet,
    key: &str,
    parent: &serde_json::Map<String, Value>,
) {
    let mut missing: Vec<&str> = Vec::new();
    for part in elset.schemas().filter_map(|s| s.element_part.as_ref()) {
        for name in part.required.iter().flatten() {
            if !missing.contains(&name.as_str()) {
                missing.push(name);
            }
        }
    }
    if missing.is_empty() {
        return;
    }
    let sidecar_key = format!("_{key}");
    if parent.contains_key(&sidecar_key) {
        return;
    }
    ctx.path.pop();
    ctx.path.push_key(&sidecar_key);
    for name in missing {
        ctx.path.push_key(name);
        ctx.error(ErrorKind::Required, errors::msg_required(name));
        ctx.path.pop();
    }
    ctx.path.pop();
    ctx.path.push_key(key);
}

/// Warn when an extension item is used outside its declared context (#615).
///
/// Conservative on purpose, twice over. Only extensions at the **resource
/// root** are judged: an element-level instance path cannot be compared to a
/// declared context without mapping it back to the StructureDefinition path
/// (recursive elements — `Questionnaire.item.item` — collapse to
/// `Questionnaire.item` there, and the spec's own examples falsified the
/// naive comparison at scale). And only element-type contexts that read as
/// resource-rooted paths are judged: a context naming a datatype
/// (`HumanName`), an `Element`/`Resource`/`DomainResource` catch-all, or a
/// FHIRPath expression makes the extension unjudgeable here and passes
/// silently. Unknown urls and relative (sub-extension) urls always pass.
fn check_extension_context(ctx: &mut WalkCtx<'_>, items: &[Value]) {
    let parent = ctx.path.parent_element_path();
    // Root only: the parent path is bare `ResourceType` with no dots.
    if parent.is_empty() || parent.contains('.') {
        return;
    }

    for (index, item) in items.iter().enumerate() {
        let Some(url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        if !url.contains("://") {
            continue;
        }
        let Some(schema) = ctx.resolver.resolve(url) else {
            continue;
        };
        let Some(contexts) = schema.context.as_ref().filter(|c| !c.is_empty()) else {
            continue;
        };

        let judgeable = |c: &String| {
            // A resource-rooted element path: dotted segments, the first of
            // which resolves to a resource schema. Everything else (datatype
            // names, catch-alls, FHIRPath) is out of this check's reach.
            !matches!(c.as_str(), "Element" | "Resource" | "DomainResource")
                && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '.')
                && c.split('.')
                    .next()
                    .and_then(|head| ctx.resolver.resolve(head))
                    .is_some_and(|s| crate::editor::is_resource(&s))
        };
        if !contexts.iter().all(judgeable) {
            continue;
        }
        // An element-type context names one exact spot: `Patient` is the
        // resource root, `Patient.name` that element — not "anywhere in
        // Patient".
        if contexts.contains(&parent) {
            continue;
        }

        ctx.path.push_index(index);
        let message = errors::msg_extension_context(url, &parent, contexts);
        ctx.error_with_severity(ErrorKind::ExtensionContext, message, Severity::Warning);
        ctx.path.pop();
    }
}

/// Validate a `_foo` primitive-extension sidecar.
///
/// The sidecar pairs with the base element `foo`: it is only legal when some
/// layer declares `foo` with a primitive type, it mirrors `foo`'s
/// array-vs-singular shape, and its content (per item for arrays, with
/// `null` gaps allowed) validates against the resolver's `Element` schema
/// together with every layer's [`FhirSchema::element_part`] for `foo`.
///
/// `has_value` says whether `foo` itself is in the data. When it is not, the
/// sidecar is the whole element and an array's `min`/`max` use
/// [`primitive_array_count`], since the value array's own cardinality check
/// never runs. When the value is present, [`eval_element`] already counted
/// both arrays.
///
/// A sidecar-only primitive choice branch is an occurrence of that branch.
/// When the value key is also present, [`eval_element`] already recorded it.
fn handle_sidecar(
    ctx: &mut WalkCtx<'_>,
    set: &SchemaSet,
    multi_choice: &mut IndexMap<String, Vec<String>>,
    key: &str,
    base_key: &str,
    value: &Value,
    has_value: bool,
) {
    // Collect the base element's sub-set. Choice bookkeeping goes into a
    // scratch map first: a stray sidecar is not a branch occurrence.
    let mut scratch: IndexMap<String, Vec<String>> = IndexMap::new();
    let mut base_elset = SchemaSet::new();
    collect_schemas_for_element(ctx, set, &mut base_elset, &mut scratch, base_key);

    // Stray sidecar, or sidecar on a non-primitive element: unknown.
    if base_elset.is_empty() || !base_elset.schemas().any(|s| s.is_primitive()) {
        ctx.error(ErrorKind::UnknownElement, errors::msg_unknown_element(key));
        return;
    }

    if report_if_empty(ctx, value) {
        return;
    }

    // The value key is absent and the sidecar carries an Element: this is
    // the branch. Record it in `multi_choice` so a second branch is reported.
    if !has_value && sidecar_has_element(value) {
        for (group, branches) in scratch {
            let entry = multi_choice.entry(group).or_default();
            for branch in branches {
                if !entry.iter().any(|seen| seen == &branch) {
                    entry.push(branch);
                }
            }
        }
    }

    // The sidecar mirrors the base element's shape.
    let expect_array = base_elset.schemas().any(|s| s.array == Some(true));
    match (expect_array, value.is_array()) {
        (true, false) => ctx.error(ErrorKind::NotArray, errors::msg_not_array(key)),
        (false, true) => ctx.error(ErrorKind::NotSingular, errors::msg_not_singular(key)),
        _ => {}
    }

    // A count of zero is left to `validate_required`. The error path names
    // the base element, as it does for a present value.
    if !has_value && let Value::Array(items) = value {
        let count = primitive_array_count(None, Some(items));
        if count > 0 {
            ctx.path.pop();
            ctx.path.push_key(base_key);
            check_cardinality(ctx, base_elset.schemas(), count);
            ctx.path.pop();
            ctx.path.push_key(key);
        }
    }

    // Validate the Element part(s). Without a resolvable `Element` schema
    // (core packs always carry one) the content is left unchecked.
    let Some(element_schema) = ctx.resolver.resolve("Element") else {
        return;
    };
    let mut element_set = SchemaSet::new();
    add_schemas_to_set(ctx, &mut element_set, element_schema, "Element");
    // Keyed per layer: the set is a map by name, so one shared key would keep
    // only the last layer's part.
    for (layer_name, schema) in base_elset.iter() {
        if let Some(part) = &schema.element_part {
            let part_key = format!("{layer_name}.elementPart");
            add_schemas_to_set(ctx, &mut element_set, Arc::clone(part), &part_key);
        }
    }

    match value {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if item.is_null() {
                    continue;
                }
                ctx.path.push_index(index);
                validate_node(ctx, &element_set, item);
                ctx.path.pop();
            }
        }
        Value::Null => {}
        other => validate_node(ctx, &element_set, other),
    }
}

/// Gather the element sub-set for `key` across all layers: each layer's
/// `elements[key]` (plus its transitive `base`/`type`), and — when the key
/// is a choice branch — every layer's declarer schema for the choice group.
fn collect_schemas_for_element(
    ctx: &mut WalkCtx<'_>,
    set: &SchemaSet,
    elset: &mut SchemaSet,
    multi_choice: &mut IndexMap<String, Vec<String>>,
    key: &str,
) {
    let layers: Vec<(String, Arc<FhirSchema>)> = set
        .iter()
        .map(|(name, schema)| (name.to_string(), Arc::clone(schema)))
        .collect();

    // Every layer's `extensions` map compiles into a synthetic slicing on
    // the `extension` element, matched by `{url}` — authoring sugar rewritten
    // into the core slicing primitive at validation time.
    if key == "extension" {
        compile_extensions(ctx, &layers, elset);
    }

    // A profile may constrain a choice group without listing its branches
    // (the types are inherited), so its declarer has no `choices`. The key is
    // a group declarer when any layer says so.
    let is_declarer = layers.iter().any(|(_, layer)| {
        layer
            .elements
            .as_ref()
            .and_then(|els| els.get(key))
            .is_some_and(|subschema| subschema.choices.is_some())
    });
    let mut choice_group: Option<String> = None;
    for (layer_name, layer) in &layers {
        let Some(subschema) = layer.elements.as_ref().and_then(|els| els.get(key)) else {
            continue;
        };
        // Choice-group declarers are not element schemas for their own key:
        // a bare group key in data (e.g. `"choice": ...`) is unknown.
        if !is_declarer {
            let subset_key = format!("{layer_name}.{key}");
            add_schemas_to_set(ctx, elset, Arc::clone(subschema), &subset_key);
        }
        if let Some(group) = &subschema.choice_of {
            choice_group = Some(group.clone());
            let entry = multi_choice.entry(group.clone()).or_default();
            // Count each branch once per node, even when several layers
            // declare it.
            if !entry.iter().any(|k| k == key) {
                entry.push(key.to_string());
            }
        }
    }

    // The key is a choice branch: every layer's declarer for the group joins
    // the branch's set, so `choices` narrowing applies cooperatively.
    if let Some(group) = choice_group {
        for (layer_name, layer) in &layers {
            if let Some(declarer) = layer.elements.as_ref().and_then(|els| els.get(&group)) {
                let subset_key = format!("{layer_name}.{group}");
                add_schemas_to_set(ctx, elset, Arc::clone(declarer), &subset_key);
            }
        }
    }
}

/// Compile `extensions` maps from every layer into one synthetic
/// slicing-bearing schema on the `extension` element. Each entry becomes a
/// slice matched by `{url: <ext.url>}` carrying the entry's `min`/`max`; its
/// slice schema is the entry (minus url/min/max) overlaid by the schema the
/// extension's url resolves to.
///
/// An unresolvable extension url is reported as `unknown-schema` and the
/// entry-only schema is used (the reference validator throws instead).
fn compile_extensions(
    ctx: &mut WalkCtx<'_>,
    layers: &[(String, Arc<FhirSchema>)],
    elset: &mut SchemaSet,
) {
    use crate::schema::{Match, Slice, Slicing};

    let mut slices: IndexMap<String, Slice> = IndexMap::new();
    for (_, layer) in layers {
        let Some(extensions) = &layer.extensions else {
            continue;
        };
        for (ext_name, entry) in extensions {
            let Some(url) = entry.url.clone() else {
                continue;
            };
            let resolved = ctx.resolver.resolve(&url);
            if resolved.is_none() {
                ctx.error(ErrorKind::UnknownSchema, errors::msg_unknown_schema(&url));
            }
            let merged = merge_extension_schema(entry, resolved.as_deref());
            slices.insert(
                ext_name.clone(),
                Slice {
                    match_: Some(Match {
                        type_: Some("pattern".to_string()),
                        value: Some(serde_json::json!({ "url": url })),
                        resolve_ref: None,
                    }),
                    min: entry.min,
                    max: entry.max,
                    order: None,
                    reslice: None,
                    slice_is_constraining: None,
                    schema: Some(Arc::new(merged)),
                },
            );
        }
    }

    if !slices.is_empty() {
        let synthetic = FhirSchema {
            slicing: Some(Slicing {
                slices,
                rules: None,
                ordered: None,
            }),
            ..Default::default()
        };
        add_schemas_to_set(ctx, elset, Arc::new(synthetic), "extension");
    }
}

/// Shallow overlay merge for extension slice schemas, mirroring the
/// reference validator's `Object.assign(entry-minus-url/min/max, resolved)`:
/// fields present on the resolved extension schema win; entry fields fill
/// the gaps.
fn merge_extension_schema(entry: &FhirSchema, resolved: Option<&FhirSchema>) -> FhirSchema {
    let mut out = entry.clone();
    out.url = None;
    out.min = None;
    out.max = None;

    let Some(r) = resolved else {
        return out;
    };

    macro_rules! overlay {
        ($($field:ident),* $(,)?) => {
            $(if r.$field.is_some() {
                out.$field = r.$field.clone();
            })*
        };
    }
    overlay!(
        url,
        name,
        base,
        kind,
        derivation,
        type_,
        array,
        scalar,
        min,
        max,
        elements,
        required,
        excluded,
        element_reference,
        choices,
        choice_of,
        fixed,
        pattern,
        max_length,
        min_value,
        max_value,
        binding,
        constraints,
        refers,
        slicing,
        extensions,
        modifier,
        must_support,
        summary,
        short,
        context,
        regex,
    );
    out
}

/// Lodash-style `_.isMatch`: partial deep match. Every key present in
/// `pattern` must exist in `data` and match recursively; extra data keys are
/// permitted. Each pattern array item must match at least one data array item,
/// in any order (FHIR pattern[x]); scalars by equality.
pub(crate) fn is_partial_match(data: &Value, pattern: &Value) -> bool {
    match pattern {
        Value::Object(pattern_map) => {
            let Some(data_map) = data.as_object() else {
                return false;
            };
            pattern_map
                .iter()
                .all(|(k, pv)| data_map.get(k).is_some_and(|dv| is_partial_match(dv, pv)))
        }
        Value::Array(pattern_items) => {
            let Some(data_items) = data.as_array() else {
                return false;
            };
            pattern_items
                .iter()
                .all(|pv| data_items.iter().any(|dv| is_partial_match(dv, pv)))
        }
        scalar => data == scalar,
    }
}

/// Slice membership for a `value`/`pattern` discriminator. The discriminator
/// path is FHIRPath, so it reaches every item of a repeating element: where
/// the data holds an array and the converter could not infer that shape from
/// a sparse differential, one matching item is enough.
pub(crate) fn is_slice_match(data: &Value, pattern: &Value) -> bool {
    match (data, pattern) {
        (Value::Array(items), p) if !p.is_array() => items.iter().any(|d| is_slice_match(d, p)),
        (Value::Array(items), Value::Array(p)) => p
            .iter()
            .all(|pv| items.iter().any(|d| is_slice_match(d, pv))),
        (Value::Object(d), Value::Object(p)) => p
            .iter()
            .all(|(k, pv)| d.get(k).is_some_and(|dv| is_slice_match(dv, pv))),
        _ => is_partial_match(data, pattern),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn primitive_array_count_uses_both_arrays_when_present() {
        let values = json!(["a", "b", "c"]);
        let sidecar = json!([null, null, null, {"id": "g4"}]);
        assert_eq!(
            primitive_array_count(
                values.as_array().map(Vec::as_slice),
                sidecar.as_array().map(Vec::as_slice)
            ),
            4
        );

        let short = json!(["a"]);
        let filled = json!([null, {"id": "g2"}]);
        assert_eq!(
            primitive_array_count(
                short.as_array().map(Vec::as_slice),
                filled.as_array().map(Vec::as_slice)
            ),
            2
        );

        let value_only = json!(["a", null]);
        assert_eq!(
            primitive_array_count(value_only.as_array().map(Vec::as_slice), None),
            2
        );

        let sidecar_only = json!([{"id": "g1"}, null, {"id": "g3"}]);
        assert_eq!(
            primitive_array_count(None, sidecar_only.as_array().map(Vec::as_slice)),
            2
        );
    }

    /// #3973: `required` and `min`/`max` share one rule for what a sidecar
    /// item is.
    #[test]
    fn sidecar_items_without_content_are_not_elements() {
        for empty in [
            json!(null),
            json!("x"),
            json!({}),
            json!({"id": ""}),
            json!({"extension": []}),
            json!({"extension": [{}]}),
        ] {
            assert!(!sidecar_has_element(&empty), "{empty}");
            assert!(!sidecar_has_element(&json!([null, empty])), "{empty}");
            let sidecar = [empty.clone(), json!({"id": "g2"})];
            assert_eq!(primitive_array_count(None, Some(&sidecar)), 1, "{empty}");
            assert_eq!(
                primitive_array_count(Some(&[json!(null)]), Some(&sidecar)),
                1,
                "{empty}"
            );
        }
        for element in [
            json!({"id": "s1"}),
            json!({"extension": [{"url": "http://example.org/x", "valueBoolean": false}]}),
        ] {
            assert!(sidecar_has_element(&element), "{element}");
        }
    }

    /// #615: a known extension outside its declared element context draws a
    /// warning; in context, or unknown, it stays silent.
    #[test]
    fn extension_context_mismatch_warns() {
        use crate::engine::Validator;
        let validator = Validator::new(crate::packs::core_registry(helios_fhir::FhirVersion::R4));
        let opts = crate::ValidationOptions {
            check_extension_context: true,
            ..Default::default()
        };
        let birthplace = "http://hl7.org/fhir/StructureDefinition/patient-birthPlace";

        let warnings = |resource: &serde_json::Value| {
            validator
                .validate_sync(resource, &opts)
                .errors
                .into_iter()
                .filter(|e| e.kind == ErrorKind::ExtensionContext)
                .collect::<Vec<_>>()
        };

        // In context (the Patient root): silent.
        let ok = json!({
            "resourceType": "Patient",
            "extension": [{ "url": birthplace, "valueAddress": {"city": "X"} }]
        });
        assert!(warnings(&ok).is_empty());

        // Out of context (an Observation): one warning, warning-severity.
        let wrong = json!({
            "resourceType": "Observation", "status": "final", "code": {"text": "t"},
            "extension": [{ "url": birthplace, "valueAddress": {"city": "X"} }]
        });
        let found = warnings(&wrong);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].severity, Severity::Warning);
        assert_eq!(found[0].path, "Observation.extension.0");

        // Unknown url: silent, wherever it sits.
        let unknown = json!({
            "resourceType": "Observation", "status": "final", "code": {"text": "t"},
            "extension": [{ "url": "http://example.org/mystery", "valueString": "v" }]
        });
        assert!(warnings(&unknown).is_empty());
    }

    #[test]
    fn partial_match_semantics() {
        assert!(is_partial_match(
            &json!({"use": "home", "city": "X"}),
            &json!({"use": "home"})
        ));
        assert!(!is_partial_match(
            &json!({"use": "work"}),
            &json!({"use": "home"})
        ));
        assert!(!is_partial_match(&json!("home"), &json!({"use": "home"})));
        assert!(is_partial_match(
            &json!({"a": {"b": 1, "c": 2}}),
            &json!({"a": {"b": 1}})
        ));
        assert!(is_partial_match(&json!([1, 2, 3]), &json!([1, 2])));
        assert!(is_partial_match(&json!([2, 1]), &json!([1])));
        assert!(is_partial_match(&json!(5), &json!(5)));
    }

    #[test]
    fn slice_match_reaches_into_repeating_elements() {
        let pattern = json!({"coding": {"system": "s", "code": "vital-signs"}});
        let item = json!({"coding": [
            {"system": "x", "code": "local"},
            {"system": "s", "code": "vital-signs"}
        ]});
        assert!(is_slice_match(&item, &pattern));
        // Sibling discriminators must hold on the same coding.
        let split = json!({"coding": [
            {"system": "s", "code": "local"},
            {"system": "x", "code": "vital-signs"}
        ]});
        assert!(!is_slice_match(&split, &pattern));
        // A known array can hold an element whose shape was not known.
        assert!(is_slice_match(
            &json!({"coding": [{"extension": [{"url": "u"}]}]}),
            &json!({"coding": [{"extension": {"url": "u"}}]}),
        ));
        // The general pattern keyword keeps strict shapes.
        assert!(!is_partial_match(&item, &pattern));
    }

    fn kinds_of(resource: &serde_json::Value) -> Vec<ErrorKind> {
        use crate::engine::Validator;
        Validator::new(crate::packs::core_registry(helios_fhir::FhirVersion::R4))
            .validate_sync(resource, &crate::ValidationOptions::default())
            .errors
            .into_iter()
            .map(|error| error.kind)
            .collect()
    }

    /// A primitive with `min: 1` is present when only its `_element` sidecar
    /// exists. FHIR JSON puts a data-absent-reason there and omits the value.
    #[test]
    fn a_primitive_extension_without_a_value_satisfies_required() {
        let absent = json!({
            "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
            "valueCode": "unknown"
        });
        let with_sidecar = json!({
            "resourceType": "Observation",
            "code": {"text": "x"},
            "_status": {"extension": [absent]}
        });
        assert!(
            !kinds_of(&with_sidecar).contains(&ErrorKind::Required),
            "{:?}",
            kinds_of(&with_sidecar)
        );

        let missing = json!({"resourceType": "Observation", "code": {"text": "x"}});
        assert!(kinds_of(&missing).contains(&ErrorKind::Required));

        // `code` is a CodeableConcept. `_code` is not how its extensions are
        // carried, and it does not stand in for the required element.
        let complex = json!({
            "resourceType": "Observation",
            "status": "final",
            "_code": {"extension": [absent]}
        });
        let found = kinds_of(&complex);
        assert!(found.contains(&ErrorKind::Required), "{found:?}");
        assert!(found.contains(&ErrorKind::UnknownElement), "{found:?}");
    }

    /// A required choice is satisfied by a primitive branch that exists only
    /// as its sidecar, and an array primitive's `min`/`max` count the
    /// sidecar's non-null items when the value array is absent.
    #[test]
    fn a_sidecar_satisfies_a_choice_and_array_cardinality() {
        use crate::engine::Validator;
        use crate::resolver::SchemaRegistry;
        use crate::schema::FhirSchema;
        use std::sync::Arc;

        let primitive = json!({"kind": "primitive-type"});
        let schema: FhirSchema = serde_json::from_value(json!({
            "kind": "resource",
            "type": "Rec",
            "elements": {
                "resourceType": { "type": "string" },
                "value": { "choices": ["valueString", "valueQuantity"] },
                "valueString": { "type": "string", "choiceOf": "value" },
                "valueQuantity": {
                    "type": "Quantity",
                    "choiceOf": "value",
                    "elements": { "value": { "type": "decimal" } }
                },
                "given": { "type": "string", "array": true, "min": 2, "max": 3 }
            },
            "required": ["value", "given"]
        }))
        .unwrap();
        let mut registry = SchemaRegistry::new();
        registry.insert_named("Rec", schema);
        registry.insert_named("string", serde_json::from_value(primitive.clone()).unwrap());
        registry.insert_named("decimal", serde_json::from_value(primitive).unwrap());
        let validator = Validator::new(Arc::new(registry));
        let absent = json!({"extension": [{"url": "http://example.org/absent"}]});

        let ok = json!({
            "resourceType": "Rec",
            "_valueString": absent,
            "_given": [absent, null, absent]
        });
        let ok_errors = validator.validate_sync(&ok, &crate::ValidationOptions::default());
        assert!(ok_errors.errors.is_empty(), "{:?}", ok_errors.errors);

        let too_few = json!({
            "resourceType": "Rec",
            "_valueString": absent,
            "_given": [absent]
        });
        let few = validator.validate_sync(&too_few, &crate::ValidationOptions::default());
        assert!(
            few.errors
                .iter()
                .any(|e| e.kind == ErrorKind::Min && e.path.ends_with("given")),
            "{:?}",
            few.errors
        );
        assert!(!few.errors.iter().any(|e| e.kind == ErrorKind::Required));

        // A complex branch has no sidecar. `_valueQuantity` leaves `value` missing.
        let complex_branch = json!({
            "resourceType": "Rec",
            "_valueQuantity": absent,
            "given": ["a", "b"]
        });
        let complex =
            validator.validate_sync(&complex_branch, &crate::ValidationOptions::default());
        assert!(
            complex.errors.iter().any(|e| e.kind == ErrorKind::Required),
            "{:?}",
            complex.errors
        );
    }
}
