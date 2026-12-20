//! Editor projection: what a *user* may do at a point inside a resource.
//!
//! The engine answers "is this document legal?". An editor has to answer a
//! different question — *"here is a cursor; what am I allowed to put here?"* —
//! and that one has no document to check. It is a query against the schema
//! itself, and the engine's machinery for it ([`SchemaSet`](crate::engine)) is
//! private, so this module builds the answer from the public IR.
//!
//! It lives in this crate rather than in the web UI on purpose: the projection
//! is FHIR knowledge, not presentation, and the SearchParameter and Compartment
//! editors want the same thing.
//!
//! Three traps are handled here so no caller has to know about them:
//!
//! - **Choice groups occupy three keys.** `value[x]` appears in `elements` as a
//!   declarer (`value`, carrying `choices`) *plus* one concrete branch per type
//!   (`valueString`, each carrying `choice_of`). Offering the bare declarer as a
//!   field produces a document the engine rejects as an unknown element, so the
//!   declarer is offered as a **type pick** and the branches are suppressed.
//! - **Cardinality already spent is not tracked anywhere.** Nothing in the IR or
//!   the engine says "this element is 0..1 and already has a value". We diff the
//!   document against the schema to work it out.
//! - **Some pack schemas carry a literal `value[x]` element key** — a converter
//!   artifact. A caller enumerating keys would render a phantom field.
//!
//! Paths use the same dotted form the engine reports errors on
//! (`Patient.name.0.given`), so a [`ValidationError`](crate::ValidationError)
//! anchors onto an editor node by string equality — no FHIRPath parsing, and
//! none of the fuzzy path-matching that other editors resort to.

use std::collections::HashSet;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::resolver::SchemaResolver;
use crate::schema::{Binding, FhirSchema, kind};

/// One hop into a resource: a field name, or an index into a repeating element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Field(String),
    Index(usize),
}

/// A path from the root of a resource to a node.
pub type Path = Vec<Step>;

/// Renders a path in the engine's dotted form — `name.0.given` — which is also
/// what [`ValidationError::path`](crate::ValidationError) uses, so the two are
/// directly comparable.
pub fn path_to_string(path: &[Step]) -> String {
    path.iter()
        .map(|step| match step {
            Step::Field(name) => name.clone(),
            Step::Index(i) => i.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Parses the dotted form back. All-digit segments are indices; everything else
/// is a field name (FHIR element names never start with a digit).
pub fn path_from_string(text: &str) -> Path {
    text.split('.')
        .filter(|segment| !segment.is_empty())
        .map(|segment| match segment.parse::<usize>() {
            Ok(index) => Step::Index(index),
            Err(_) => Step::Field(segment.to_string()),
        })
        .collect()
}

/// What kind of affordance an addable element gets.
#[derive(Debug, Clone, PartialEq)]
pub enum AddableKind {
    /// Not present yet — offer it.
    Add,
    /// Present and repeating — offer another.
    AddAnother,
    /// A `value[x]`: the user picks a type first. Carries the concrete branch
    /// names (`valueString`, `valueAddress`, …).
    Choice(Vec<String>),
}

/// An element the user may add at a cursor.
#[derive(Debug, Clone)]
pub struct Addable {
    /// Element name, as it appears in the JSON.
    pub name: String,
    pub kind: AddableKind,
    /// The element's type (`HumanName`, `string`, `Extension`, …).
    pub type_: Option<String>,
    /// Whether the type is a primitive — decides leaf input vs. nested node.
    pub is_primitive: bool,
    /// Declared required on the parent.
    pub required: bool,
    /// Terminology binding, if the element is coded.
    pub binding: Option<Binding>,
    /// Allowed reference targets, for scoping a reference picker.
    pub refers: Option<Vec<String>>,
    /// `modifierExtension` — an unrecognised one means *do not process this
    /// resource*. It is a safety-relevant element and no editor surveyed
    /// surfaces it differently. This one will.
    pub is_modifier: bool,
    /// `ElementDefinition.mustSupport` — profiles mark the elements a
    /// consumer is expected to handle; editors emphasise them.
    pub must_support: bool,
    /// The `short` human label, when the pack carries one.
    pub short: Option<String>,
    /// When set, this option adds an item into the named slice of the
    /// element's array, seeded with the slice's pattern so it matches.
    pub slice: Option<String>,
}

/// An element that is *present* in the document at a cursor, paired with the
/// schema that governs it. Rendering walks these.
#[derive(Debug, Clone)]
pub struct Present {
    pub name: String,
    /// The element schema, if the schema knows this key. `None` means the
    /// document carries a key the schema does not describe — we still render it
    /// (never silently drop the user's data) and mark it unknown.
    pub schema: Option<Arc<FhirSchema>>,
    pub is_primitive: bool,
    pub is_array: bool,
    /// A primitive's sibling `_name` object (extensions on a primitive). Carried
    /// so it is never lost on round-trip.
    pub has_primitive_extension: bool,
}

// ---------------------------------------------------------------------------
// Schema navigation
// ---------------------------------------------------------------------------

/// Every element visible on a node: the base chain, the element's own inline
/// children (BackboneElements carry them), and the named type's children.
///
/// The core pack is snapshot-derived and therefore already flat, so this
/// usually returns on the first layer. It matters for tenant profiles, which
/// are differential and sparse.
///
/// A chain of layers longer than
/// [`MAX_SCHEMA_CHAIN_DEPTH`](crate::engine::MAX_SCHEMA_CHAIN_DEPTH) is not
/// followed further, as in validation.
fn merged_elements(
    resolver: &dyn SchemaResolver,
    schema: &FhirSchema,
    seen: &mut HashSet<String>,
) -> IndexMap<String, Arc<FhirSchema>> {
    merged_elements_at(resolver, schema, seen, 0)
}

fn merged_elements_at(
    resolver: &dyn SchemaResolver,
    schema: &FhirSchema,
    seen: &mut HashSet<String>,
    depth: usize,
) -> IndexMap<String, Arc<FhirSchema>> {
    let mut out = IndexMap::new();
    if depth > crate::engine::MAX_SCHEMA_CHAIN_DEPTH {
        return out;
    }

    // Guard against a schema whose `type_` names itself (Patient.type_ ==
    // "Patient"), which would otherwise recurse forever.
    let identity = schema
        .url
        .clone()
        .or_else(|| schema.name.clone())
        .unwrap_or_default();
    if !identity.is_empty() && !seen.insert(identity) {
        return out;
    }

    if let Some(base) = &schema.base
        && let Some(base_schema) = resolver.resolve(base)
    {
        out.extend(merged_elements_at(resolver, &base_schema, seen, depth + 1));
    }

    // A named type (`name: { type: HumanName }`) contributes that type's
    // elements. Primitives contribute nothing structural.
    if let Some(type_name) = &schema.type_
        && let Some(type_schema) = resolver.resolve(type_name)
        && !type_schema.is_primitive()
    {
        out.extend(merged_elements_at(resolver, &type_schema, seen, depth + 1));
    }

    // A recursive element (`Questionnaire.item.item`, ViewDefinition's nested
    // `select`) takes the elements of the element it references.
    if let Some(target) = referenced_element(resolver, schema, seen) {
        out.extend(merged_elements_at(resolver, &target, seen, depth + 1));
    }

    if let Some(elements) = &schema.elements {
        for (name, element) in elements {
            // A profile that constrains a choice group without restating its
            // types has a declarer with no `choices`; the branch list stays
            // the inherited one.
            let inherited_choices = match out.get(name) {
                Some(inherited) if element.choices.is_none() => inherited.choices.clone(),
                _ => None,
            };
            let element = match inherited_choices {
                Some(choices) => {
                    let mut merged = (**element).clone();
                    merged.choices = Some(choices);
                    Arc::new(merged)
                }
                None => Arc::clone(element),
            };
            out.insert(name.clone(), element);
        }
    }

    out
}

/// The element schema an `elementReference` points at, if it resolves and
/// has not been visited on this walk (a reference cycle stops here).
fn referenced_element(
    resolver: &dyn SchemaResolver,
    schema: &FhirSchema,
    seen: &mut HashSet<String>,
) -> Option<Arc<FhirSchema>> {
    let segments = schema.element_reference.as_deref()?;
    if !seen.insert(segments.join(".")) {
        return None;
    }
    crate::engine::resolve_element_reference(resolver, segments)
}

/// The names required on this node, gathered across the same layers.
fn merged_required(
    resolver: &dyn SchemaResolver,
    schema: &FhirSchema,
    seen: &mut HashSet<String>,
) -> HashSet<String> {
    merged_required_at(resolver, schema, seen, 0)
}

fn merged_required_at(
    resolver: &dyn SchemaResolver,
    schema: &FhirSchema,
    seen: &mut HashSet<String>,
    depth: usize,
) -> HashSet<String> {
    let mut out = HashSet::new();
    if depth > crate::engine::MAX_SCHEMA_CHAIN_DEPTH {
        return out;
    }

    let identity = schema
        .url
        .clone()
        .or_else(|| schema.name.clone())
        .unwrap_or_default();
    if !identity.is_empty() && !seen.insert(identity) {
        return out;
    }

    if let Some(base) = &schema.base
        && let Some(base_schema) = resolver.resolve(base)
    {
        out.extend(merged_required_at(resolver, &base_schema, seen, depth + 1));
    }
    if let Some(type_name) = &schema.type_
        && let Some(type_schema) = resolver.resolve(type_name)
        && !type_schema.is_primitive()
    {
        out.extend(merged_required_at(resolver, &type_schema, seen, depth + 1));
    }
    if let Some(target) = referenced_element(resolver, schema, seen) {
        out.extend(merged_required_at(resolver, &target, seen, depth + 1));
    }
    if let Some(required) = &schema.required {
        out.extend(required.iter().cloned());
    }
    out
}

/// The schema governing the node at `path`, by element names alone.
///
/// Indices do not change the schema — an item of a repeating element is
/// governed by the element itself. Prefer [`schema_at_in`] when the document
/// is in hand: a profiled extension is only recognizable from the instance.
pub fn schema_at(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    path: &[Step],
) -> Option<Arc<FhirSchema>> {
    schema_at_in(resolver, root_type, None, path)
}

/// The schema governing the node at `path`, following the document (#606).
///
/// Name-only resolution treats every `extension` item as the base
/// `Extension`. With the document in hand, an item whose `url` is a canonical
/// the resolver knows continues from that profile's schema — so a profiled
/// extension's constrained `value[x]`, sub-extension slices, bindings, and
/// `short` texts all reach the editor. A sub-extension of a complex profile
/// (a relative `url` like `"code"`) resolves through the slice it matches.
/// Anything unrecognized falls back to the base shape.
pub fn schema_at_in(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: Option<&Value>,
    path: &[Step],
) -> Option<Arc<FhirSchema>> {
    let mut current = resolver.resolve(root_type)?;
    let mut node = document;
    let mut in_extension = false;

    for step in path {
        match step {
            Step::Field(name) => {
                let elements = merged_elements(resolver, &current, &mut HashSet::new());
                current = Arc::clone(elements.get(name)?);
                in_extension = name == "extension" || name == "modifierExtension";
                node = node.and_then(|value| value.get(name));
            }
            Step::Index(index) => {
                node = node.and_then(|value| value.get(*index));
                if !in_extension {
                    continue;
                }
                let Some(item) = node else { continue };
                // An absolute url naming a known profile governs the item; a
                // relative one (a complex extension's sub-extension) resolves
                // through the slice it matches. The `://` guard keeps names
                // like "code" from colliding with type schemas.
                let by_url = item
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|url| url.contains("://"))
                    .and_then(|url| resolver.resolve(url));
                if let Some(profile) = by_url {
                    current = profile;
                } else if let Some(slicing) = &current.slicing
                    && let Some(slice_schema) = slicing
                        .slices
                        .iter()
                        .find(|(name, slice)| {
                            name.as_str() != "@default"
                                && crate::engine::slicing::slice_matches(slice, item)
                        })
                        .and_then(|(_, slice)| slice.schema.as_deref())
                {
                    current = Arc::new(slice_schema.clone());
                }
            }
        }
    }
    Some(current)
}

/// Whether an element schema denotes a primitive value.
fn is_primitive(resolver: &dyn SchemaResolver, element: &FhirSchema) -> bool {
    if element.is_primitive() {
        return true;
    }
    match &element.type_ {
        Some(type_name) => resolver
            .resolve(type_name)
            .map(|schema| schema.is_primitive())
            .unwrap_or(false),
        // No type and no children: nothing to descend into.
        None => element.elements.is_none() && element.choices.is_none(),
    }
}

// ---------------------------------------------------------------------------
// Model-only element lookup (#821): what a FHIRPath completion endpoint
// needs, with no document and no cardinality-spent tracking — just "what can
// legally sit under this type, at this path".
// ---------------------------------------------------------------------------

/// One element visible immediately under a schema node, as reported by
/// [`element_children`].
///
/// Deliberately thinner than [`Addable`]/[`Present`]: there is no document to
/// diff cardinality against, and a choice group (`value[x]`) is collapsed
/// into one entry carrying every arm's type instead of being split by JSON
/// key — a FHIRPath completion candidate is offered by its FHIRPath member
/// name (`value`), never by the JSON key of one concrete choice arm
/// (`valueString`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementChild {
    /// The FHIRPath member name (also the JSON key, for a non-choice
    /// element).
    pub name: String,
    /// The element's FHIR type(s) — one entry for an ordinary element, and
    /// one per arm (in the schema's own declared order) for a choice group.
    /// Empty for an anonymous inline element the pack does not name a type
    /// for.
    pub types: Vec<String>,
    /// Whether the element repeats (`array: true` on any layer).
    pub is_collection: bool,
    /// Whether the element's value is a FHIR primitive — always `false` for
    /// a choice group, since its arms may mix primitive and complex types.
    pub is_primitive: bool,
    /// The `short` human label, when the pack carries one.
    pub short: Option<String>,
}

/// The elements visible immediately under the schema node at `path` — element
/// names only, no document, no array indices (an array's items are governed
/// by the element itself, not by position; see [`schema_at`]).
///
/// `path` walks from `root_type` exactly as [`schema_at`] does, so an
/// intermediate complex type (`HumanName` under `Patient.name`) resolves to
/// its own schema and contributes its own children, and inherited elements
/// (`id`, `extension`, `meta`, `modifierExtension`, ...) and a
/// `BackboneElement`'s inline children are included — [`merged_elements`]
/// backs both this and [`addable`]/[`present_children`].
///
/// Returns `None` when `root_type` itself, or any step of `path`, does not
/// resolve — a typo'd `resource` or a path segment the schema doesn't
/// recognize, never an error to propagate. Returns `Some(vec![])` when the
/// path resolves but the node has no children of its own — a primitive leaf
/// (`Patient.name.given`) is the common case: it resolves to `string`, whose
/// schema is a `primitive-type` with nothing to expand into.
///
/// # Examples
///
/// ```
/// use helios_fhir_validator::{editor::element_children, packs::core_registry};
/// use helios_fhir::FhirVersion;
///
/// let registry = core_registry(FhirVersion::R4);
/// let children = element_children(registry.as_ref(), "Patient", &[]).unwrap();
/// assert!(children.iter().any(|c| c.name == "name"));
///
/// // A leaf primitive has no children of its own.
/// let leaf = element_children(registry.as_ref(), "Patient", &["name", "given"]).unwrap();
/// assert!(leaf.is_empty());
///
/// // An unresolvable root type reports "I don't know", not "nothing here".
/// assert!(element_children(registry.as_ref(), "NotAType", &[]).is_none());
/// ```
pub fn element_children(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    path: &[&str],
) -> Option<Vec<ElementChild>> {
    let steps: Vec<Step> = path
        .iter()
        .map(|name| Step::Field((*name).to_string()))
        .collect();
    let schema = schema_at_in(resolver, root_type, None, &steps)?;
    let elements = merged_elements(resolver, &schema, &mut HashSet::new());

    let mut out = Vec::new();
    for (name, element) in &elements {
        // A concrete choice branch (`valueString`) is reached through its
        // declarer (`value`), never offered on its own; the declarer's own
        // literal `value[x]` key is a converter artifact no document ever
        // carries (see `addable`'s identical guard).
        if name.contains("[x]") || element.choice_of.is_some() {
            continue;
        }
        // The document's identity, not one of its elements — completion at
        // the resource root never offers it as a FHIRPath member.
        if name == "resourceType" && path.is_empty() {
            continue;
        }

        if let Some(choices) = &element.choices {
            let types = choices
                .iter()
                .filter_map(|arm| elements.get(arm))
                .filter_map(|arm_schema| arm_schema.type_.clone())
                .collect();
            out.push(ElementChild {
                name: name.clone(),
                types,
                is_collection: element.array.unwrap_or(false),
                is_primitive: false,
                short: element.short.clone(),
            });
            continue;
        }

        out.push(ElementChild {
            name: name.clone(),
            types: element.type_.iter().cloned().collect(),
            is_collection: element.array.unwrap_or(false),
            is_primitive: is_primitive(resolver, element),
            short: element.short.clone(),
        });
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Document navigation
// ---------------------------------------------------------------------------

/// The value at `path`, if the document has one.
pub fn node_at<'a>(document: &'a Value, path: &[Step]) -> Option<&'a Value> {
    let mut current = document;
    for step in path {
        current = match step {
            Step::Field(name) => current.get(name)?,
            Step::Index(index) => current.get(*index)?,
        };
    }
    Some(current)
}

fn node_at_mut<'a>(document: &'a mut Value, path: &[Step]) -> Option<&'a mut Value> {
    let mut current = document;
    for step in path {
        current = match step {
            Step::Field(name) => current.get_mut(name)?,
            Step::Index(index) => current.get_mut(*index)?,
        };
    }
    Some(current)
}

// ---------------------------------------------------------------------------
// The question the editor rests on
// ---------------------------------------------------------------------------

/// What may be added at `path`, in spec order.
///
/// Excludes what the document has already spent: a non-repeating element that
/// is set is not offered again, and a `value[x]` whose sibling arm is taken is
/// not offered again either.
pub fn addable(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: &Value,
    path: &[Step],
) -> Vec<Addable> {
    let Some(schema) = schema_at_in(resolver, root_type, Some(document), path) else {
        return Vec::new();
    };
    let elements = merged_elements(resolver, &schema, &mut HashSet::new());
    let required = merged_required(resolver, &schema, &mut HashSet::new());
    let excluded: HashSet<&str> = schema
        .excluded
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();

    let node = node_at(document, path);
    let present = |name: &str| {
        node.and_then(|value| value.get(name))
            .map(|value| !value.is_null())
            .unwrap_or(false)
    };

    let mut out = Vec::new();
    for (name, element) in &elements {
        // Converter artifact: a literal `value[x]` key that no document ever
        // carries. Rendering it would invent a field that cannot exist.
        if name.contains("[x]") || excluded.contains(name.as_str()) {
            continue;
        }
        // `resourceType` is the document's identity, not an element of it.
        // Offering it would let a user turn a Patient into an Observation by
        // typing.
        if name == "resourceType" && path.is_empty() {
            continue;
        }
        // A concrete choice branch is reached through its declarer, never on
        // its own.
        if element.choice_of.is_some() {
            continue;
        }

        if let Some(choices) = &element.choices {
            // One arm at most: if any is taken, the group is spent.
            if choices.iter().any(|arm| present(arm)) {
                continue;
            }
            out.push(Addable {
                name: name.clone(),
                kind: AddableKind::Choice(choices.clone()),
                type_: None,
                is_primitive: false,
                required: required.contains(name),
                binding: element.binding.clone(),
                refers: element.refers.clone(),
                is_modifier: false,
                must_support: element.must_support.unwrap_or(false),
                short: element.short.clone(),
                slice: None,
            });
            continue;
        }

        let repeats = element.array.unwrap_or(false);
        let taken = present(name);
        if taken && !repeats {
            continue;
        }

        out.push(Addable {
            name: name.clone(),
            kind: if taken {
                AddableKind::AddAnother
            } else {
                AddableKind::Add
            },
            type_: element.type_.clone(),
            is_primitive: is_primitive(resolver, element),
            required: required.contains(name),
            binding: element.binding.clone(),
            refers: element.refers.clone(),
            is_modifier: name == "modifierExtension" || element.modifier.unwrap_or(false),
            must_support: element.must_support.unwrap_or(false),
            short: element.short.clone(),
            slice: None,
        });

        // Sliced arrays additionally offer one named add-choice per slice
        // (#365), respecting per-slice cardinality against the document.
        if let Some(slicing) = &element.slicing {
            let items: Vec<Value> = node
                .and_then(|value| value.get(name))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for (slice_name, slice) in &slicing.slices {
                if slice_name == "@default" {
                    continue;
                }
                if slice.max == Some(0) {
                    continue;
                }
                let matched = items
                    .iter()
                    .filter(|item| crate::engine::slicing::slice_matches(slice, item))
                    .count() as u64;
                if let Some(max) = slice.max
                    && matched >= max
                {
                    continue;
                }
                let slice_schema = slice.schema.as_deref();
                out.push(Addable {
                    name: name.clone(),
                    kind: if matched > 0 {
                        AddableKind::AddAnother
                    } else {
                        AddableKind::Add
                    },
                    type_: slice_schema
                        .and_then(|s| s.type_.clone())
                        .or_else(|| element.type_.clone()),
                    is_primitive: false,
                    required: slice.min.unwrap_or(0) > matched,
                    binding: slice_schema
                        .and_then(|s| s.binding.clone())
                        .or_else(|| element.binding.clone()),
                    refers: None,
                    is_modifier: false,
                    must_support: slice_schema
                        .and_then(|s| s.must_support)
                        .or(element.must_support)
                        .unwrap_or(false),
                    short: slice_schema
                        .and_then(|s| s.short.clone())
                        .or_else(|| element.short.clone()),
                    slice: Some(slice_name.clone()),
                });
            }
        }
    }
    out
}

/// The elements *present* on the node at `path`, in spec order, with any keys
/// the schema does not know appended.
///
/// Unknown keys are rendered rather than dropped. An editor that silently eats
/// what it cannot model is a data-loss bug, and every tool surveyed for #264
/// has one.
pub fn present_children(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: &Value,
    path: &[Step],
) -> Vec<Present> {
    let Some(node) = node_at(document, path) else {
        return Vec::new();
    };
    let Some(object) = node.as_object() else {
        return Vec::new();
    };

    let elements = schema_at_in(resolver, root_type, Some(document), path)
        .map(|schema| merged_elements(resolver, &schema, &mut HashSet::new()))
        .unwrap_or_default();

    let mut out = Vec::new();
    let mut rendered: HashSet<&str> = HashSet::new();

    // Spec order first.
    for (name, element) in &elements {
        if name.contains("[x]") || element.choices.is_some() {
            continue;
        }
        // The document's identity, not one of its elements.
        if name == "resourceType" && path.is_empty() {
            continue;
        }
        if !object.contains_key(name) {
            continue;
        }
        rendered.insert(name.as_str());
        out.push(Present {
            name: name.clone(),
            is_primitive: is_primitive(resolver, element),
            is_array: object[name].is_array(),
            has_primitive_extension: object.contains_key(&format!("_{name}")),
            schema: Some(Arc::clone(element)),
        });
    }

    // Anything the schema did not describe. `_name` siblings are carried by
    // their primitive, not rendered on their own.
    for (name, value) in object {
        if rendered.contains(name.as_str())
            || name == "resourceType"
            || name.starts_with('_')
            || elements.contains_key(name)
        {
            continue;
        }
        out.push(Present {
            name: name.clone(),
            schema: None,
            is_primitive: !value.is_object() && !value.is_array(),
            is_array: value.is_array(),
            has_primitive_extension: false,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Mutation
// ---------------------------------------------------------------------------

/// An empty value of the right JSON shape for an element: an object for a
/// complex type, an empty string for a primitive, and an array wrapper when the
/// element repeats.
pub fn seed_value(resolver: &dyn SchemaResolver, element: &FhirSchema) -> Value {
    if is_primitive(resolver, element) {
        // `fixed` and `pattern` are free correctness: prefill them rather than
        // asking a human to type `http://loinc.org`.
        if let Some(fixed) = &element.fixed {
            return fixed.clone();
        }
        if let Some(pattern) = &element.pattern {
            return pattern.clone();
        }
        return Value::String(String::new());
    }
    if let Some(pattern) = &element.pattern {
        return pattern.clone();
    }
    Value::Object(Map::new())
}

/// Adds `name` under `path`. Repeating elements append; scalar elements are
/// created. Returns the path of the node that was created, so the caller can
/// focus it.
pub fn add_element(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: &mut Value,
    path: &[Step],
    name: &str,
) -> Option<Path> {
    let schema = schema_at_in(resolver, root_type, Some(&*document), path)?;
    let elements = merged_elements(resolver, &schema, &mut HashSet::new());
    let element = elements.get(name)?;
    let repeats = element.array.unwrap_or(false);
    let seed = seed_value(resolver, element);

    let node = node_at_mut(document, path)?;
    let object = node.as_object_mut()?;

    let mut created = path.to_vec();
    created.push(Step::Field(name.to_string()));

    if repeats {
        let array = object
            .entry(name.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let items = array.as_array_mut()?;
        items.push(seed);
        created.push(Step::Index(items.len() - 1));
    } else {
        object.insert(name.to_string(), seed);
    }
    Some(created)
}

/// Removes the node at `path`. Removing an array item collapses the array when
/// it empties, so the document never carries `"name": []`, which is invalid
/// FHIR.
pub fn remove_at(document: &mut Value, path: &[Step]) -> bool {
    let Some((last, parent_path)) = path.split_last() else {
        return false;
    };
    let Some(parent) = node_at_mut(document, parent_path) else {
        return false;
    };

    match last {
        Step::Field(name) => {
            let Some(object) = parent.as_object_mut() else {
                return false;
            };
            // A primitive's extension sibling goes with it.
            object.remove(&format!("_{name}"));
            object.remove(name).is_some()
        }
        Step::Index(index) => {
            let Some(array) = parent.as_array_mut() else {
                return false;
            };
            if *index >= array.len() {
                return false;
            }
            array.remove(*index);
            if array.is_empty() {
                // Drop the now-empty array from its parent.
                if let Some((name, grandparent_path)) = parent_path.split_last()
                    && let Step::Field(name) = name
                    && let Some(grandparent) = node_at_mut(document, grandparent_path)
                    && let Some(object) = grandparent.as_object_mut()
                {
                    object.remove(name);
                }
            }
            true
        }
    }
}

/// Sets a primitive value at `path`. An empty string removes the element rather
/// than storing `""`, which is not a valid FHIR primitive.
pub fn set_value(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: &mut Value,
    path: &[Step],
    raw: &str,
) -> bool {
    if raw.is_empty() {
        return remove_at(document, path);
    }
    let declared =
        schema_at_in(resolver, root_type, Some(&*document), path).and_then(|s| s.type_.clone());
    let Some(node) = node_at_mut(document, path) else {
        return false;
    };
    *node = coerce_primitive(declared.as_deref(), raw);
    true
}

/// The JSON type the declared FHIR primitive demands. Only booleans and the
/// numeric primitives leave string-land; a date of `1974`, an id of `123`, or
/// an identifier value of `12345` merely *looks* numeric and must stay a
/// string — guessing from the shape of the text turned all of them into JSON
/// numbers the validator then rejected. (`integer64` stays a string too: FHIR
/// serializes it that way.) An element the schema does not know keeps the old
/// shape-based guess, so unknown keys still round-trip their JSON types.
fn coerce_primitive(declared: Option<&str>, raw: &str) -> Value {
    match declared {
        Some("boolean") => match raw {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::String(raw.to_string()),
        },
        Some("integer") | Some("positiveInt") | Some("unsignedInt") => raw
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(raw.to_string())),
        Some("decimal") => match raw.parse::<f64>() {
            Ok(number) if number.is_finite() => serde_json::Number::from_f64(number)
                .map(Value::Number)
                .unwrap_or_else(|| Value::String(raw.to_string())),
            _ => Value::String(raw.to_string()),
        },
        Some(_) => Value::String(raw.to_string()),
        None => match raw {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => match raw.parse::<i64>() {
                Ok(number) if !raw.starts_with('0') || raw == "0" => Value::from(number),
                _ => Value::String(raw.to_string()),
            },
        },
    }
}

/// Picks a concrete arm of a `value[x]`: creates `valueString` and drops any
/// sibling arm that was set.
pub fn choose_type(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: &mut Value,
    path: &[Step],
    declarer: &str,
    arm: &str,
) -> Option<Path> {
    let schema = schema_at_in(resolver, root_type, Some(&*document), path)?;
    let elements = merged_elements(resolver, &schema, &mut HashSet::new());
    let choices = elements.get(declarer)?.choices.clone()?;
    if !choices.contains(&arm.to_string()) {
        return None;
    }

    if let Some(node) = node_at_mut(document, path)
        && let Some(object) = node.as_object_mut()
    {
        for other in &choices {
            object.remove(other);
        }
    }
    add_element(resolver, root_type, document, path, arm)
}

/// The `Extension` element schema, for the ad-hoc extension path: every node
/// that accepts an extension accepts *any* extension, and the base `Extension`
/// type carries `url`, the recursive `extension`, and every `value[x]` arm.
/// This is what lets us offer extension editing on resources that carry no
/// profile at all — the thing the surveyed editors cannot do.
pub fn extension_value_arms(resolver: &dyn SchemaResolver) -> Vec<String> {
    let Some(extension) = resolver.resolve("Extension") else {
        return Vec::new();
    };
    extension
        .elements
        .iter()
        .flatten()
        .find(|(_, element)| element.choices.is_some())
        .and_then(|(_, element)| element.choices.clone())
        .unwrap_or_default()
}

/// Adds an extension with the given URL at `path`, returning the path of the
/// new extension node.
pub fn add_extension(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: &mut Value,
    path: &[Step],
    url: &str,
    modifier: bool,
) -> Option<Path> {
    let name = if modifier {
        "modifierExtension"
    } else {
        "extension"
    };
    let created = add_element(resolver, root_type, document, path, name)?;
    if let Some(node) = node_at_mut(document, &created)
        && let Some(object) = node.as_object_mut()
    {
        object.insert("url".to_string(), Value::String(url.to_string()));
    }
    // A profile that allows exactly one value type seeds that arm on add
    // (#606): the constraint becomes self-evident and a pick disappears. Now
    // that the url is in the instance, resolution at `created` is the
    // profile's schema, so `choose_type` sees the constrained choice group.
    if url.contains("://")
        && let Some(profile) = resolver.resolve(url)
    {
        let elements = merged_elements(resolver, &profile, &mut HashSet::new());
        if let Some((declarer, arms)) = elements
            .iter()
            .find_map(|(name, e)| e.choices.clone().map(|c| (name.clone(), c)))
            && arms.len() == 1
        {
            let _ = choose_type(resolver, root_type, document, &created, &declarer, &arms[0]);
        }
    }
    Some(created)
}

/// Whether a schema is a resource (as opposed to a datatype) — the editor only
/// opens resources.
pub fn is_resource(schema: &FhirSchema) -> bool {
    schema.kind.as_deref() == Some(kind::RESOURCE)
}

/// The slice an existing array item matches, for labeling rows (#365).
pub fn slice_label(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: &Value,
    path: &[Step],
    item: &Value,
) -> Option<String> {
    let parent = schema_at_in(resolver, root_type, Some(document), path)?;
    let slicing = parent.slicing.as_ref()?;
    slicing
        .slices
        .iter()
        .find(|(name, slice)| {
            name.as_str() != "@default" && crate::engine::slicing::slice_matches(slice, item)
        })
        .map(|(name, _)| name.clone())
}

/// Adds an array item seeded so it matches the named slice: the slice's
/// pattern/value match is merged into the seed. Falls back to `add_element`
/// semantics when the slice has no concrete pattern.
pub fn add_slice_element(
    resolver: &dyn SchemaResolver,
    root_type: &str,
    document: &mut Value,
    path: &[Step],
    name: &str,
    slice_name: &str,
) -> Option<Path> {
    let added = add_element(resolver, root_type, document, path, name)?;
    let parent_schema = schema_at_in(resolver, root_type, Some(&*document), path);
    // Look the sliced element up through the same base/type merge that
    // `schema_at` and `addable` use: a differential profile may inherit the
    // sliced element rather than restating it, and the un-merged element map
    // would miss it — offering the slice in `addable` but seeding nothing.
    let element = parent_schema.as_ref().and_then(|schema| {
        merged_elements(resolver, schema, &mut HashSet::new())
            .get(name)
            .cloned()
    });
    let seed = element
        .as_ref()
        .and_then(|element| element.slicing.as_ref())
        .and_then(|slicing| slicing.slices.get(slice_name))
        .and_then(|slice| {
            // The converter carries the discriminating shape as the slice
            // schema's pattern/fixed keyword; explicit Match values are the
            // alternate encoding.
            slice
                .schema
                .as_ref()
                .and_then(|schema| schema.pattern.clone().or_else(|| schema.fixed.clone()))
                .or_else(|| slice.match_.as_ref().and_then(|m| m.value.clone()))
        });
    if let Some(Value::Object(pattern)) = seed {
        // The freshly added item is the last in the array at `path.name`.
        let mut item_path: Vec<Step> = path.to_vec();
        item_path.push(Step::Field(name.to_string()));
        if let Some(Value::Array(items)) = node_at_mut(document, &item_path)
            && let Some(last) = items.last_mut()
        {
            if last.is_null() {
                *last = Value::Object(serde_json::Map::new());
            }
            if let Some(target) = last.as_object_mut() {
                for (key, value) in pattern {
                    target.entry(key).or_insert(value);
                }
            }
        }
    }
    Some(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packs::core_registry;
    use helios_fhir::FhirVersion;
    use serde_json::json;

    fn registry() -> Arc<crate::SchemaRegistry> {
        core_registry(FhirVersion::R4)
    }

    #[test]
    fn vital_signs_slice_add_seeds_repeating_coding() {
        let registry = registry();
        let mut document = json!({ "resourceType": "Observation" });
        add_slice_element(
            registry.as_ref(),
            "http://hl7.org/fhir/StructureDefinition/vitalsigns",
            &mut document,
            &[],
            "category",
            "VSCat",
        )
        .expect("added VSCat slice");
        assert_eq!(
            document["category"][0]["coding"],
            json!([{
                "code": "vital-signs",
                "system": "http://terminology.hl7.org/CodeSystem/observation-category"
            }])
        );
    }

    /// #606: an extension item whose url names a known profile is governed by
    /// that profile — the value[x] choice narrows to what it allows.
    #[test]
    fn a_profiled_extension_constrains_the_value_choice() {
        let registry = registry();
        let document = json!({
            "resourceType": "Patient",
            "extension": [{ "url": "http://hl7.org/fhir/StructureDefinition/patient-birthPlace" }]
        });
        let path = path_from_string("extension.0");

        let schema =
            schema_at_in(&*registry, "Patient", Some(&document), &path).expect("profile resolves");
        assert_eq!(
            schema.url.as_deref(),
            Some("http://hl7.org/fhir/StructureDefinition/patient-birthPlace")
        );

        let arms: Vec<Vec<String>> = addable(&*registry, "Patient", &document, &path)
            .into_iter()
            .filter_map(|a| match a.kind {
                AddableKind::Choice(arms) => Some(arms),
                _ => None,
            })
            .collect();
        assert_eq!(arms, vec![vec!["valueAddress".to_string()]]);
    }

    /// #606: an unknown url degrades to the base Extension shape — the full
    /// arm set, exactly as before.
    #[test]
    fn an_unknown_extension_url_keeps_the_base_shape() {
        let registry = registry();
        let document = json!({
            "resourceType": "Patient",
            "extension": [{ "url": "http://example.org/nobody-knows-this" }]
        });
        let path = path_from_string("extension.0");
        let arms = addable(&*registry, "Patient", &document, &path)
            .into_iter()
            .find_map(|a| match a.kind {
                AddableKind::Choice(arms) => Some(arms),
                _ => None,
            })
            .expect("base value[x] offered");
        assert!(arms.len() > 10, "base Extension offers the full arm set");
    }

    /// #606: adding a profiled extension whose profile allows exactly one
    /// value type seeds that arm immediately.
    #[test]
    fn adding_a_single_arm_extension_seeds_the_arm() {
        let registry = registry();
        let mut document = json!({ "resourceType": "Patient" });
        let created = add_extension(
            &*registry,
            "Patient",
            &mut document,
            &[],
            "http://hl7.org/fhir/StructureDefinition/patient-birthPlace",
            false,
        )
        .expect("extension added");
        let node = node_at(&document, &created).expect("node exists");
        assert!(
            node.get("valueAddress").is_some(),
            "the single allowed arm is seeded: {node}"
        );
    }

    fn donald() -> Value {
        json!({
            "resourceType": "Patient",
            "id": "donald-duck",
            "name": [{
                "family": "Duck",
                "given": ["Donald"],
                "extension": [{
                    "url": "http://hl7.org/fhir/StructureDefinition/humanname-own-name",
                    "valueString": "Donald"
                }]
            }],
            "gender": "male",
            "extension": [{
                "url": "http://hl7.org/fhir/StructureDefinition/patient-birthPlace",
                "valueAddress": { "city": "Duckburg" }
            }]
        })
    }

    fn names(addables: &[Addable]) -> Vec<&str> {
        addables.iter().map(|a| a.name.as_str()).collect()
    }

    #[test]
    fn offers_the_elements_of_a_patient_in_spec_order() {
        let registry = registry();
        let list = addable(registry.as_ref(), "Patient", &donald(), &[]);

        assert!(names(&list).contains(&"identifier"));
        assert!(names(&list).contains(&"birthDate"));
        // Inherited from DomainResource / Resource, and present without any
        // base-chain walking because the core pack is snapshot-derived.
        assert!(names(&list).contains(&"meta"));
        assert!(names(&list).contains(&"text"));
    }

    #[test]
    fn cardinality_already_spent_is_not_offered_again() {
        let registry = registry();
        let list = addable(registry.as_ref(), "Patient", &donald(), &[]);

        // gender is set and does not repeat.
        assert!(!names(&list).contains(&"gender"));
        // name is set but repeats — offered as "add another".
        let name = list
            .iter()
            .find(|a| a.name == "name")
            .expect("name offered");
        assert_eq!(name.kind, AddableKind::AddAnother);
    }

    #[test]
    fn a_choice_group_is_offered_as_a_type_pick_and_its_branches_are_hidden() {
        let registry = registry();
        let list = addable(registry.as_ref(), "Patient", &donald(), &[]);

        let deceased = list
            .iter()
            .find(|a| a.name == "deceased")
            .expect("the value[x] declarer is offered");
        match &deceased.kind {
            AddableKind::Choice(arms) => {
                assert!(arms.contains(&"deceasedBoolean".to_string()));
                assert!(arms.contains(&"deceasedDateTime".to_string()));
            }
            other => panic!("expected a choice, got {other:?}"),
        }
        // The concrete branches are never offered as fields of their own.
        assert!(!names(&list).contains(&"deceasedBoolean"));
    }

    #[test]
    fn taking_one_arm_spends_the_whole_choice_group() {
        let registry = registry();
        let mut patient = donald();
        patient["deceasedBoolean"] = json!(false);

        let list = addable(registry.as_ref(), "Patient", &patient, &[]);
        assert!(!names(&list).contains(&"deceased"));
    }

    /// The case Steve called out as the hard one: an extension hanging off a
    /// name. It needs no special support — `extension` is an ordinary element
    /// of `HumanName`.
    #[test]
    fn an_extension_can_be_added_to_a_name() {
        let registry = registry();
        let path = path_from_string("name.0");
        let list = addable(registry.as_ref(), "Patient", &donald(), &path);

        assert!(names(&list).contains(&"extension"));
        assert!(names(&list).contains(&"prefix"));
        assert!(names(&list).contains(&"period"));
    }

    /// Extensions nest through the base `Extension` shape — but a *simple*
    /// profiled extension prohibits sub-extensions, and with resolution now
    /// following the document (#606) the editor honors that: donald's
    /// birthPlace stops offering `extension`, while an unprofiled one keeps
    /// the recursive shape.
    #[test]
    fn extensions_nest() {
        let registry = registry();
        let path = path_from_string("extension.0");
        let list = addable(registry.as_ref(), "Patient", &donald(), &path);

        // birthPlace is a simple extension: nested extension is 0..0.
        assert!(!names(&list).contains(&"extension"));
        // url is set and does not repeat.
        assert!(!names(&list).contains(&"url"));
        // The value[x] is spent by valueAddress.
        assert!(!names(&list).contains(&"value"));

        // An extension the resolver does not know keeps the recursive base
        // shape, nested extension included.
        let unknown = json!({
            "resourceType": "Patient",
            "extension": [{ "url": "http://example.org/unknown" }]
        });
        let list = addable(registry.as_ref(), "Patient", &unknown, &path);
        assert!(names(&list).contains(&"extension"));
    }

    #[test]
    fn a_fresh_extension_offers_every_value_type() {
        let registry = registry();
        let mut patient = donald();
        let path = add_extension(
            registry.as_ref(),
            "Patient",
            &mut patient,
            &[],
            "http://example.org/my-extension",
            false,
        )
        .expect("extension added");

        let list = addable(registry.as_ref(), "Patient", &patient, &path);
        let value = list
            .iter()
            .find(|a| a.name == "value")
            .expect("value[x] offered");
        match &value.kind {
            AddableKind::Choice(arms) => {
                assert!(arms.len() > 40, "every value[x] arm, got {}", arms.len());
                assert!(arms.contains(&"valueAddress".to_string()));
            }
            other => panic!("expected a choice, got {other:?}"),
        }
        // The url we asked for is already on it.
        assert_eq!(
            node_at(&patient, &path).and_then(|node| node.get("url")),
            Some(&json!("http://example.org/my-extension"))
        );
    }

    #[test]
    fn adding_a_repeating_element_appends_and_returns_its_path() {
        let registry = registry();
        let mut patient = donald();
        let path = add_element(registry.as_ref(), "Patient", &mut patient, &[], "name")
            .expect("name added");

        assert_eq!(path_to_string(&path), "name.1");
        assert_eq!(patient["name"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn choosing_a_type_drops_the_sibling_arm() {
        let registry = registry();
        let mut patient = donald();
        patient["deceasedBoolean"] = json!(true);

        choose_type(
            registry.as_ref(),
            "Patient",
            &mut patient,
            &[],
            "deceased",
            "deceasedDateTime",
        )
        .expect("type chosen");

        assert!(patient.get("deceasedBoolean").is_none());
        assert!(patient.get("deceasedDateTime").is_some());
    }

    #[test]
    fn removing_the_last_item_drops_the_empty_array() {
        let mut patient = donald();
        assert!(remove_at(&mut patient, &path_from_string("name.0")));
        // Not `"name": []`, which is invalid FHIR.
        assert!(patient.get("name").is_none());
    }

    /// The resource type is the document's identity, not an element of it —
    /// offering it as a field would let a user turn a Patient into an
    /// Observation by typing over it.
    #[test]
    fn resource_type_is_not_an_editable_element() {
        let registry = registry();
        let list = addable(registry.as_ref(), "Patient", &donald(), &[]);
        assert!(!names(&list).contains(&"resourceType"));

        let children = present_children(registry.as_ref(), "Patient", &donald(), &[]);
        assert!(!children.iter().any(|child| child.name == "resourceType"));
    }

    #[test]
    fn a_key_the_schema_does_not_know_is_still_rendered() {
        let registry = registry();
        let mut patient = donald();
        patient["somethingWeird"] = json!("keep me");

        let children = present_children(registry.as_ref(), "Patient", &patient, &[]);
        let weird = children
            .iter()
            .find(|c| c.name == "somethingWeird")
            .expect("unknown keys are rendered, never dropped");
        assert!(weird.schema.is_none());
    }

    /// The data-loss bug every surveyed editor has: an extended primitive lives
    /// in two keys (`birthDate` + `_birthDate`). We must notice.
    #[test]
    fn a_primitive_extension_sibling_is_noticed_and_travels_with_its_primitive() {
        let registry = registry();
        let mut patient = donald();
        patient["birthDate"] = json!("1934-06-09");
        patient["_birthDate"] = json!({
            "extension": [{ "url": "http://example.org/precision", "valueCode": "day" }]
        });

        let children = present_children(registry.as_ref(), "Patient", &patient, &[]);
        let birth_date = children
            .iter()
            .find(|c| c.name == "birthDate")
            .expect("birthDate present");
        assert!(birth_date.has_primitive_extension);
        // And it is not rendered as a field in its own right.
        assert!(!children.iter().any(|c| c.name == "_birthDate"));

        // Removing the primitive takes its extension sibling with it, rather
        // than leaving an orphan.
        remove_at(&mut patient, &path_from_string("birthDate"));
        assert!(patient.get("_birthDate").is_none());
    }

    #[test]
    fn modifier_extensions_are_flagged_as_such() {
        let registry = registry();
        let list = addable(registry.as_ref(), "Patient", &donald(), &[]);
        let modifier = list
            .iter()
            .find(|a| a.name == "modifierExtension")
            .expect("offered");
        assert!(
            modifier.is_modifier,
            "an unrecognised modifierExtension means 'do not process this \
             resource' — the editor has to say so"
        );
    }

    #[test]
    fn bindings_and_reference_targets_reach_the_caller() {
        let registry = registry();
        let mut patient = donald();
        patient.as_object_mut().unwrap().remove("gender");

        let list = addable(registry.as_ref(), "Patient", &patient, &[]);
        let gender = list.iter().find(|a| a.name == "gender").expect("offered");
        let binding = gender.binding.as_ref().expect("gender is coded");
        assert!(binding.value_set.contains("administrative-gender"));
        assert_eq!(binding.strength.as_deref(), Some("required"));

        let org = list
            .iter()
            .find(|a| a.name == "managingOrganization")
            .expect("offered");
        assert!(
            org.refers
                .as_ref()
                .expect("a Reference declares its targets")
                .iter()
                .any(|target| target.contains("Organization"))
        );
    }

    #[test]
    fn paths_round_trip_and_match_the_engines_error_format() {
        let path = path_from_string("name.0.given.1");
        assert_eq!(
            path,
            vec![
                Step::Field("name".into()),
                Step::Index(0),
                Step::Field("given".into()),
                Step::Index(1),
            ]
        );
        assert_eq!(path_to_string(&path), "name.0.given.1");
    }

    #[test]
    fn setting_a_value_keeps_json_types_honest() {
        let registry = registry();
        let resolver = registry.as_ref();
        let mut patient = donald();
        add_element(resolver, "Patient", &mut patient, &[], "active").unwrap();

        set_value(
            resolver,
            "Patient",
            &mut patient,
            &path_from_string("active"),
            "true",
        );
        assert_eq!(patient["active"], json!(true));

        // Clearing a field removes it rather than storing "".
        set_value(
            resolver,
            "Patient",
            &mut patient,
            &path_from_string("active"),
            "",
        );
        assert!(patient.get("active").is_none());
    }

    #[test]
    fn coercion_follows_the_declared_type_not_the_shape_of_the_text() {
        let registry = registry();
        let resolver = registry.as_ref();
        let mut patient = donald();

        // A year-precision date is legal FHIR and must stay a string, even
        // though it parses as an integer.
        add_element(resolver, "Patient", &mut patient, &[], "birthDate").unwrap();
        set_value(
            resolver,
            "Patient",
            &mut patient,
            &path_from_string("birthDate"),
            "1974",
        );
        assert_eq!(patient["birthDate"], json!("1974"));

        // Same for string-typed elements whose content merely looks numeric.
        add_element(resolver, "Patient", &mut patient, &[], "identifier").unwrap();
        add_element(
            resolver,
            "Patient",
            &mut patient,
            &path_from_string("identifier.0"),
            "value",
        )
        .unwrap();
        set_value(
            resolver,
            "Patient",
            &mut patient,
            &path_from_string("identifier.0.value"),
            "12345",
        );
        assert_eq!(patient["identifier"][0]["value"], json!("12345"));

        // A key the schema does not know keeps the old shape-based guess.
        patient["unknownField"] = json!(0);
        set_value(
            resolver,
            "Patient",
            &mut patient,
            &path_from_string("unknownField"),
            "7",
        );
        assert_eq!(patient["unknownField"], json!(7));
    }

    // -----------------------------------------------------------------
    // element_children (#821)
    // -----------------------------------------------------------------

    fn child_names(children: &[ElementChild]) -> Vec<&str> {
        children.iter().map(|c| c.name.as_str()).collect()
    }

    #[test]
    fn element_children_of_patient_root_include_own_and_inherited_elements() {
        let registry = registry();
        let children = element_children(registry.as_ref(), "Patient", &[]).expect("resolves");
        let names = child_names(&children);
        assert!(names.contains(&"name"), "{names:?}");
        assert!(names.contains(&"birthDate"), "{names:?}");
        // Inherited from Element/DomainResource, not declared on Patient
        // itself — proof `merged_elements`'s base-chain walk backs this too.
        assert!(names.contains(&"id"), "{names:?}");
        assert!(names.contains(&"extension"), "{names:?}");
    }

    #[test]
    fn recursive_elements_offer_the_elements_they_reference() {
        let registry = registry();
        // ViewDefinition's nested `select` and `unionAll` reference
        // `ViewDefinition.select` by canonical URL; Questionnaire's nested
        // `item` references `Questionnaire.item` by `#` path.
        for (root, path) in [
            ("ViewDefinition", &["select", "select"][..]),
            ("ViewDefinition", &["select", "unionAll"][..]),
            (
                "ViewDefinition",
                &["select", "select", "unionAll", "select"][..],
            ),
        ] {
            let children = element_children(registry.as_ref(), root, path).expect("resolves");
            let names = child_names(&children);
            for name in [
                "column",
                "forEach",
                "forEachOrNull",
                "repeat",
                "select",
                "unionAll",
            ] {
                assert!(names.contains(&name), "{root}.{path:?}: {names:?}");
            }
        }
        let children =
            element_children(registry.as_ref(), "Questionnaire", &["item", "item"]).unwrap();
        let names = child_names(&children);
        assert!(names.contains(&"linkId"), "{names:?}");
    }

    #[test]
    fn element_children_of_patient_name_are_human_name_elements() {
        let registry = registry();
        let children = element_children(registry.as_ref(), "Patient", &["name"]).expect("resolves");
        let given = children
            .iter()
            .find(|c| c.name == "given")
            .expect("given is offered");
        assert_eq!(given.types, vec!["string".to_string()]);
        assert!(given.is_collection, "HumanName.given repeats");
        assert!(given.is_primitive);
        let names = child_names(&children);
        assert!(names.contains(&"family"), "{names:?}");
        assert!(names.contains(&"use"), "{names:?}");
        assert!(names.contains(&"period"), "{names:?}");
    }

    /// A choice group (`value[x]`) collapses into one `value` entry carrying
    /// every arm's type, never split by JSON key (`valueQuantity`, ...).
    #[test]
    fn element_children_collapse_a_choice_group_into_one_entry() {
        let registry = registry();
        let children = element_children(registry.as_ref(), "Observation", &[]).expect("resolves");
        let value_entries: Vec<&ElementChild> =
            children.iter().filter(|c| c.name == "value").collect();
        assert_eq!(
            value_entries.len(),
            1,
            "exactly one `value` entry, not one per arm: {children:?}"
        );
        assert!(
            value_entries[0].types.len() > 1,
            "Observation.value[x] has several arms: {:?}",
            value_entries[0].types
        );
        assert!(!value_entries[0].is_primitive);
        // No stray `valueQuantity`/`valueString`/... arm keys leaked through.
        assert!(
            !child_names(&children)
                .iter()
                .any(|name| name.starts_with("value") && *name != "value"),
            "{children:?}"
        );
    }

    /// A primitive leaf has nothing under it — `Some(vec![])`, distinct from
    /// `None` (which means the path itself did not resolve).
    #[test]
    fn element_children_of_a_primitive_leaf_is_empty() {
        let registry = registry();
        let children = element_children(registry.as_ref(), "Patient", &["name", "given"])
            .expect("the path itself resolves");
        assert_eq!(children, vec![]);
    }

    #[test]
    fn element_children_of_an_unknown_root_type_is_none() {
        let registry = registry();
        assert!(element_children(registry.as_ref(), "NotAType", &[]).is_none());
    }

    #[test]
    fn element_children_of_an_unknown_path_segment_is_none() {
        let registry = registry();
        assert!(element_children(registry.as_ref(), "Patient", &["nope"]).is_none());
    }
}

#[cfg(test)]
mod slice_tests {
    use super::*;
    use crate::converter::convert;
    use serde_json::json;

    fn sliced_registry() -> Arc<crate::SchemaRegistry> {
        let sd = json!({
            "resourceType": "StructureDefinition",
            "url": "http://example.org/StructureDefinition/Sliced",
            "name": "Sliced",
            "kind": "resource",
            "derivation": "specialization",
            "type": "Sliced",
            "snapshot": { "element": [
                { "path": "Sliced", "min": 0, "max": "*" },
                {
                    "path": "Sliced.identifier",
                    "min": 0, "max": "*",
                    "type": [{ "code": "Identifier" }],
                    "slicing": {
                        "discriminator": [{ "type": "pattern", "path": "system" }],
                        "rules": "open"
                    }
                },
                {
                    "path": "Sliced.identifier",
                    "sliceName": "mrn",
                    "min": 1, "max": "1",
                    "type": [{ "code": "Identifier" }],
                    "patternIdentifier": { "system": "http://example.org/mrn" }
                }
            ]}
        });
        let conversion = convert(&sd).expect("conversion");
        let mut registry = crate::SchemaRegistry::new();
        registry.insert(conversion.schema);
        Arc::new(registry)
    }

    #[test]
    fn sliced_arrays_offer_named_add_choices_with_cardinality() {
        let registry = sliced_registry();
        let doc = json!({ "resourceType": "Sliced" });
        let options = addable(registry.as_ref(), "Sliced", &doc, &[]);
        let mrn: Vec<_> = options
            .iter()
            .filter(|option| option.slice.as_deref() == Some("mrn"))
            .collect();
        assert_eq!(mrn.len(), 1, "one add-choice per slice: {options:?}");

        // With a matching item present, the max-1 slice is spent.
        let filled = json!({
            "resourceType": "Sliced",
            "identifier": [{ "system": "http://example.org/mrn", "value": "42" }]
        });
        let options = addable(registry.as_ref(), "Sliced", &filled, &[]);
        assert!(
            !options.iter().any(|o| o.slice.as_deref() == Some("mrn")),
            "spent slice not offered: {options:?}"
        );
    }

    #[test]
    fn slice_add_seeds_the_pattern_and_items_are_labeled() {
        let registry = sliced_registry();
        let mut doc = json!({ "resourceType": "Sliced" });
        add_slice_element(
            registry.as_ref(),
            "Sliced",
            &mut doc,
            &[],
            "identifier",
            "mrn",
        )
        .expect("added");
        assert_eq!(
            doc["identifier"][0]["system"],
            json!("http://example.org/mrn"),
            "seeded so it matches: {doc}"
        );

        let label = slice_label(
            registry.as_ref(),
            "Sliced",
            &doc,
            &[],
            &doc["identifier"][0],
        );
        assert_eq!(label, None, "slice_label reads the parent of the ITEM path");
        let label = slice_label(
            registry.as_ref(),
            "Sliced",
            &doc,
            &[Step::Field("identifier".to_string())],
            &doc["identifier"][0],
        );
        assert_eq!(label.as_deref(), Some("mrn"));
    }

    /// A sparse derived profile inherits the sliced element from its base
    /// instead of restating it. The slice lookup must go through the same
    /// base-chain merge as `addable`, or the add-choice is offered but the
    /// added item is seeded blank.
    #[test]
    fn slice_add_seeds_through_an_inherited_element() {
        let base = json!({
            "resourceType": "StructureDefinition",
            "url": "http://example.org/StructureDefinition/Sliced",
            "name": "Sliced",
            "kind": "resource",
            "derivation": "specialization",
            "type": "Sliced",
            "snapshot": { "element": [
                { "path": "Sliced", "min": 0, "max": "*" },
                {
                    "path": "Sliced.identifier",
                    "min": 0, "max": "*",
                    "type": [{ "code": "Identifier" }],
                    "slicing": {
                        "discriminator": [{ "type": "pattern", "path": "system" }],
                        "rules": "open"
                    }
                },
                {
                    "path": "Sliced.identifier",
                    "sliceName": "mrn",
                    "min": 1, "max": "1",
                    "type": [{ "code": "Identifier" }],
                    "patternIdentifier": { "system": "http://example.org/mrn" }
                }
            ]}
        });
        let derived = json!({
            "resourceType": "StructureDefinition",
            "url": "http://example.org/StructureDefinition/SlicedProfile",
            "name": "SlicedProfile",
            "kind": "resource",
            "derivation": "constraint",
            "type": "Sliced",
            "baseDefinition": "http://example.org/StructureDefinition/Sliced",
            "snapshot": { "element": [
                { "path": "Sliced", "min": 0, "max": "*" }
            ]}
        });
        let mut registry = crate::SchemaRegistry::new();
        registry.insert(convert(&base).expect("base conversion").schema);
        registry.insert(convert(&derived).expect("derived conversion").schema);
        let registry = Arc::new(registry);

        let mut doc = json!({ "resourceType": "SlicedProfile" });
        add_slice_element(
            registry.as_ref(),
            "SlicedProfile",
            &mut doc,
            &[],
            "identifier",
            "mrn",
        )
        .expect("added");
        assert_eq!(
            doc["identifier"][0]["system"],
            json!("http://example.org/mrn"),
            "the inherited slice must still seed its pattern: {doc}"
        );
    }

    /// A hand-written FHIR Schema (not converter output) can carry the
    /// discriminator as an explicit `match` and prohibit a slice with max 0.
    fn handwritten_registry() -> Arc<crate::SchemaRegistry> {
        let schema: crate::FhirSchema = serde_json::from_value(json!({
            "name": "Handmade",
            "url": "http://example.org/StructureDefinition/Handmade",
            "kind": "resource",
            "elements": {
                "identifier": {
                    "array": true,
                    "type": "Identifier",
                    "slicing": {
                        "slices": {
                            "mrn": {
                                "min": 0, "max": 1,
                                "match": {
                                    "type": "pattern",
                                    "value": { "system": "http://example.org/mrn" }
                                }
                            },
                            "forbidden": {
                                "max": 0,
                                "match": {
                                    "type": "pattern",
                                    "value": { "system": "http://example.org/none" }
                                }
                            },
                            "repeatable": {
                                "min": 0, "max": 2,
                                "match": {
                                    "type": "pattern",
                                    "value": { "system": "http://example.org/rep" }
                                }
                            },
                            "@default": {}
                        },
                        "rules": "open"
                    }
                }
            }
        }))
        .expect("schema");
        let mut registry = crate::SchemaRegistry::new();
        registry.insert(schema);
        Arc::new(registry)
    }

    #[test]
    fn a_prohibited_slice_is_never_offered() {
        let registry = handwritten_registry();
        let doc = json!({ "resourceType": "Handmade" });
        let options = addable(registry.as_ref(), "Handmade", &doc, &[]);
        assert!(
            options.iter().any(|o| o.slice.as_deref() == Some("mrn")),
            "the open slice is offered: {options:?}"
        );
        assert!(
            !options
                .iter()
                .any(|o| o.slice.as_deref() == Some("forbidden")),
            "a max-0 slice is not: {options:?}"
        );
        assert!(
            !options
                .iter()
                .any(|o| o.slice.as_deref() == Some("@default")),
            "the catch-all pseudo-slice is not an add-choice: {options:?}"
        );
    }

    #[test]
    fn a_partly_filled_slice_is_offered_as_add_another() {
        let registry = handwritten_registry();
        let doc = json!({
            "resourceType": "Handmade",
            "identifier": [{ "system": "http://example.org/rep", "value": "1" }]
        });
        let options = addable(registry.as_ref(), "Handmade", &doc, &[]);
        let rep = options
            .iter()
            .find(|o| o.slice.as_deref() == Some("repeatable"))
            .expect("one matched of max 2 stays offered");
        assert_eq!(rep.kind, AddableKind::AddAnother);
    }

    #[test]
    fn slice_add_seeds_from_an_explicit_match_value() {
        let registry = handwritten_registry();
        let mut doc = json!({ "resourceType": "Handmade" });
        add_slice_element(
            registry.as_ref(),
            "Handmade",
            &mut doc,
            &[],
            "identifier",
            "mrn",
        )
        .expect("added");
        assert_eq!(
            doc["identifier"][0]["system"],
            json!("http://example.org/mrn"),
            "the explicit match value seeds the item: {doc}"
        );
    }
}
