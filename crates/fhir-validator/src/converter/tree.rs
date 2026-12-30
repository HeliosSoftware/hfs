//! ElementDefinition-id → nested tree reconstruction.
//!
//! Each ElementDefinition is applied by navigating its `id` absolutely from
//! the root, segment by segment (`name` or `name:sliceName`), creating empty
//! intermediate nodes as needed — which is what makes sparse differentials
//! work without snapshot generation. Choice (`foo[x]`) expansion also lives
//! here: the `[x]` element becomes a `choices` declarer plus one `choiceOf`
//! branch element per type.

use super::{Ed, EdConstraint, EdDiscriminator};
use crate::resolver::strip_canonical_version as strip_version;
use crate::schema::{Binding, Constraint, FhirSchema};
use indexmap::IndexMap;
use serde_json::Value;
use std::sync::Arc;

/// One `id` step: an element name plus an optional slice name.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Segment {
    pub name: String,
    pub slice: Option<String>,
}

/// Most segments an ElementDefinition id may have below its root. The tree
/// built from the ids, and every walk over it (finalizing it, validating
/// against the schema, dropping it), is as deep as the longest id, and one
/// id string is not bounded by JSON's nesting limit. The deepest element
/// paths in the core specification have about a dozen segments.
pub(super) const MAX_ID_SEGMENTS: usize = 64;

/// Parse an ElementDefinition id into segments, dropping the root segment.
/// `"Patient.identifier:mrn.system"` → `[identifier:mrn, system]`.
pub(super) fn parse_segments(id: &str) -> Result<Vec<Segment>, String> {
    let mut parts = id.split('.');
    let root = parts.next().ok_or("empty id")?;
    if root.is_empty() {
        return Err("empty root segment".to_string());
    }
    let mut segments = Vec::new();
    for part in parts {
        if segments.len() == MAX_ID_SEGMENTS {
            return Err(format!("more than {MAX_ID_SEGMENTS} segments"));
        }
        if part.is_empty() {
            return Err("empty segment".to_string());
        }
        match part.split_once(':') {
            Some((name, slice)) if !name.is_empty() && !slice.is_empty() => {
                segments.push(Segment {
                    name: name.to_string(),
                    slice: Some(slice.to_string()),
                });
            }
            Some(_) => {
                let shown: String = part.chars().take(200).collect();
                return Err(format!("malformed slice segment '{shown}'"));
            }
            None => segments.push(Segment {
                name: part.to_string(),
                slice: None,
            }),
        }
    }
    Ok(segments)
}

/// A node of the element tree under construction.
#[derive(Debug, Default)]
pub(super) struct Node {
    /// The element name this node sits under (used for extension-sugar
    /// detection on `extension`/`modifierExtension`).
    pub element_name: String,
    /// Accumulated element-level keywords. Boxed so that [`finalize`], which
    /// recurses once per id segment and twice per slice segment, moves a
    /// pointer through each frame and not the schema itself.
    pub schema: Box<FhirSchema>,
    pub children: IndexMap<String, Node>,
    pub slices: IndexMap<String, SliceNode>,
    /// `type[].profile` URLs from the ElementDefinition. Used when emitting
    /// `profile` slice matchers; not part of the finalized schema.
    pub type_profiles: Vec<String>,
    /// What a slice ED declares for the slice root. Boxed for the same reason
    /// as `schema`: [`finalize`] moves a `Node` through every recursion frame,
    /// and the half-stack depth test pins how large a frame may be.
    pub declared: Option<Box<DeclaredType>>,
    /// Slicing declaration from the sliced element's own ED.
    pub discriminators: Vec<EdDiscriminator>,
    pub slicing_rules: Option<String>,
    pub slicing_ordered: Option<bool>,
    /// `max: "0"` — the element is prohibited; recorded on the parent's
    /// `excluded` and the subtree is dropped.
    pub dead: bool,
    /// A `value` child typed `http://hl7.org/fhirpath/System.*`: the snapshot
    /// expanded this element as a primitive, whatever its own type says.
    pub system_value: bool,
}

/// The type a slice ED declares for the slice root (`Observation.hasMember:x`
/// carrying `type: Reference(Patient)`). A slice ED's shape is consumed as
/// slice bounds, so this never reaches `schema.type_` / `schema.refers`; slice
/// matchers still need it for `$this` and `resolve()` discriminators. It is not
/// part of the emitted schema.
#[derive(Debug)]
pub(super) struct DeclaredType {
    pub type_code: String,
    pub target_profiles: Vec<String>,
}

impl Node {
    pub(super) fn new(element_name: String) -> Self {
        Self {
            element_name,
            ..Default::default()
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct SliceNode {
    pub node: Node,
    pub min: Option<u64>,
    pub max: Option<u64>,
    /// `type[0] == Extension` with a profile: compiles to the parent-level
    /// `extensions` sugar instead of raw slicing.
    pub extension_profile: Option<String>,
    /// Parent slice name when `sliceName` uses the `parent/child` reslice form.
    pub reslice: Option<String>,
    /// Further constrains a same-named slice from a parent schema.
    pub slice_is_constraining: Option<bool>,
}

/// Apply one ElementDefinition at its navigated position.
pub(super) fn apply(root: &mut Node, segments: &[Segment], ed: &Ed, warnings: &mut Vec<String>) {
    // Navigate to the parent of the final segment.
    let mut node: &mut Node = root;
    for seg in &segments[..segments.len() - 1] {
        if node.dead {
            return;
        }
        node = descend(node, seg);
    }
    if node.dead {
        return;
    }
    let last = &segments[segments.len() - 1];

    // Explicit choice-branch constraint: `value[x]:valueQuantity`.
    if let (true, Some(slice)) = (last.name.ends_with("[x]"), &last.slice) {
        let branch = node
            .children
            .entry(slice.clone())
            .or_insert_with(|| Node::new(slice.clone()));
        apply_element_content(branch, ed, warnings);
        return;
    }

    // Slice definition: `identifier:mrn` or reslice `identifier:mrn/secondary`.
    if let Some(slice_name) = &last.slice {
        let element = node
            .children
            .entry(last.name.clone())
            .or_insert_with(|| Node::new(last.name.clone()));
        let (store_name, reslice_of) = match slice_name.rsplit_once('/') {
            Some((parent, child)) if !parent.is_empty() && !child.is_empty() => {
                (slice_name.clone(), Some(parent.to_string()))
            }
            _ => (slice_name.clone(), None),
        };
        let slice = element.slices.entry(store_name).or_default();
        slice.min = ed.min;
        slice.max = parse_numeric_max(ed.max.as_deref());
        slice.reslice = reslice_of;
        slice.slice_is_constraining = ed.slice_is_constraining;
        if matches!(
            element.element_name.as_str(),
            "extension" | "modifierExtension"
        ) && let Some(first) = ed.types.first()
            && first.code == "Extension"
            && let Some(profile) = first.profile.first()
        {
            // Matched against instance `extension.url`, which never carries
            // the `|version` a pinned profile adds.
            slice.extension_profile = Some(strip_version(profile).to_string());
        }
        // The slice ED's declared type feeds `$this` / `resolve()` matchers.
        // It is kept off the slice schema so the emitted slice is unchanged.
        if let Some(first) = ed.types.first() {
            slice.node.declared = Some(Box::new(DeclaredType {
                type_code: ed
                    .value_type_override()
                    .map(str::to_string)
                    .unwrap_or_else(|| first.effective_code()),
                target_profiles: first.target_profile.clone(),
            }));
            slice.node.type_profiles = first.profile.clone();
        }
        // Value-level keywords on the slice ED itself apply to the slice
        // schema (shape/cardinality were consumed above as slice bounds).
        apply_value_keywords(&mut slice.node.schema, ed, warnings, None);
        return;
    }

    // Choice element: `deceased[x]` — declarer + one branch per type.
    if let Some(base_name) = last.name.strip_suffix("[x]") {
        apply_choice(node, base_name, ed, warnings);
        return;
    }

    // Plain element.
    let name = last.name.clone();
    if name == "value"
        && ed
            .types
            .first()
            .is_some_and(|t| t.code.starts_with(SYSTEM_TYPE_PREFIX))
    {
        node.system_value = true;
    }
    if ed.max.as_deref() == Some("0") {
        push_unique(&mut node.schema.excluded, &name);
        let element = node
            .children
            .entry(name.clone())
            .or_insert_with(|| Node::new(name.clone()));
        element.dead = true;
        return;
    }
    if ed.min.unwrap_or(0) >= 1 {
        push_unique(&mut node.schema.required, &name);
    }
    let element = node
        .children
        .entry(name.clone())
        .or_insert_with(|| Node::new(name));
    if let Some(slicing) = &ed.slicing {
        element.discriminators = slicing.discriminator.clone();
        element.slicing_rules = slicing.rules.clone();
        element.slicing_ordered = slicing.ordered;
    }
    apply_shape(element, ed);
    apply_informational(element, ed);
    apply_element_content(element, ed, warnings);
}

/// The informational mirrors (never enforced): `mustSupport`, `isModifier`,
/// `isSummary`, and the `short` human label.
fn apply_informational(element: &mut Node, ed: &Ed) {
    if ed.must_support == Some(true) {
        element.schema.must_support = Some(true);
    }
    if ed.is_modifier == Some(true) {
        element.schema.modifier = Some(true);
    }
    if ed.is_summary == Some(true) {
        element.schema.summary = Some(true);
    }
    if element.schema.short.is_none() {
        element.schema.short = ed.short.clone();
    }
}

fn descend<'a>(node: &'a mut Node, seg: &Segment) -> &'a mut Node {
    // `code[x]:codeCodeableConcept` names a choice branch, not a slice, so it
    // descends into the branch element the same way `apply` handles it as a
    // final segment. Treating it as slicing would strand the subtree under a
    // `code[x]` node that no instance data can ever match.
    if seg.name.ends_with("[x]")
        && let Some(branch) = &seg.slice
    {
        return node
            .children
            .entry(branch.clone())
            .or_insert_with(|| Node::new(branch.clone()));
    }
    let child = node
        .children
        .entry(seg.name.clone())
        .or_insert_with(|| Node::new(seg.name.clone()));
    match &seg.slice {
        Some(slice) => &mut child.slices.entry(slice.clone()).or_default().node,
        None => child,
    }
}

/// Array-ness comes from `base.max` when present (profiles constrain the
/// count, not the shape), else the ED's own `max`/`min`.
fn apply_shape(element: &mut Node, ed: &Ed) {
    let shape_max = ed
        .base
        .as_ref()
        .and_then(|b| b.max.as_deref())
        .or(ed.max.as_deref());
    let is_array = match shape_max {
        Some("*") => true,
        Some(n) => n.parse::<u64>().map(|n| n > 1).unwrap_or(false),
        None => ed.min.unwrap_or(0) > 1,
    };
    if is_array {
        element.schema.array = Some(true);
        if let Some(min) = ed.min
            && min > 0
        {
            element.schema.min = Some(min);
        }
        if let Some(max) = parse_numeric_max(ed.max.as_deref()) {
            element.schema.max = Some(max);
        }
    }
}

/// Type reference, contentReference, and the value-level keywords.
fn apply_element_content(element: &mut Node, ed: &Ed, warnings: &mut Vec<String>) {
    match ed.types.len() {
        0 => {
            if let Some(reference) = &ed.content_reference {
                match parse_content_reference(reference) {
                    Some(segments) => element.schema.element_reference = Some(segments),
                    None => warnings.push(format!(
                        "{}: unparseable contentReference '{reference}'",
                        ed.path
                    )),
                }
            }
        }
        1 => {
            let t = &ed.types[0];
            // `Element.id`-derived elements are `string`, not the `id` the
            // (inconsistent) fhir-type extension may claim (#424).
            element.schema.type_ = Some(
                ed.value_type_override()
                    .map(str::to_string)
                    .unwrap_or_else(|| t.effective_code()),
            );
            if !t.profile.is_empty() {
                element.type_profiles = t.profile.clone();
            }
            if !t.target_profile.is_empty() {
                element.schema.refers = Some(t.target_profile.clone());
            }
        }
        _ => {
            // Multiple types without `[x]` should not occur; take the first.
            warnings.push(format!(
                "{}: multiple types without [x]; using the first",
                ed.path
            ));
            element.schema.type_ = Some(
                ed.value_type_override()
                    .map(str::to_string)
                    .unwrap_or_else(|| ed.types[0].effective_code()),
            );
            if !ed.types[0].profile.is_empty() {
                element.type_profiles = ed.types[0].profile.clone();
            }
        }
    }
    apply_value_keywords(&mut element.schema, ed, warnings, None);
}

/// Binding, constraints, fixed/pattern, maxLength and minValue/maxValue — the
/// keywords that apply to a value wherever the ED lands (plain element, choice
/// branch, or slice schema).
///
/// `choice_branch` is `Some((type, branch name))` when the ED is a multi-type
/// `foo[x]` being copied onto one branch. A `minValue[x]` / `maxValue[x]` then
/// lands only on the branch whose type matches the keyword suffix; the engine
/// compares JSON kinds, so a date bound on a string branch would reject a
/// string that looks like a date (#3926).
fn apply_value_keywords(
    schema: &mut FhirSchema,
    ed: &Ed,
    warnings: &mut Vec<String>,
    choice_branch: Option<(&str, &str)>,
) {
    if let Some(binding) = &ed.binding
        && let Some(value_set) = &binding.value_set
    {
        schema.binding = Some(Binding {
            value_set: value_set.clone(),
            strength: binding.strength.clone(),
        });
    }
    apply_constraints(schema, &ed.constraint, false);
    for (key, value) in &ed.rest {
        // A `maxLength` that is not a non-negative integer is ignored rather
        // than failing the whole conversion.
        if key == "maxLength" {
            if let Some(max_length) = value.as_u64() {
                schema.max_length = Some(max_length);
            }
        } else if let Some(rest) = key.strip_prefix("fixed")
            && !rest.is_empty()
            && !key.starts_with('_')
        {
            schema.fixed = Some(value.clone());
        } else if let Some(rest) = key.strip_prefix("pattern")
            && !rest.is_empty()
            && !key.starts_with('_')
        {
            schema.pattern = Some(value.clone());
        } else if let Some(rest) = key.strip_prefix("minValue")
            && !rest.is_empty()
            && !key.starts_with('_')
            && bound_applies_to_choice_branch(rest, choice_branch, key, ed, warnings)
        {
            warn_if_duration_relative(rest, choice_branch, key, ed, value, warnings);
            schema.min_value = Some(value.clone());
        } else if let Some(rest) = key.strip_prefix("maxValue")
            && !rest.is_empty()
            && !key.starts_with('_')
            && bound_applies_to_choice_branch(rest, choice_branch, key, ed, warnings)
        {
            warn_if_duration_relative(rest, choice_branch, key, ed, value, warnings);
            schema.max_value = Some(value.clone());
        }
    }
}

/// Whether a `minValue[x]` / `maxValue[x]` keyword belongs on this schema.
/// Plain elements and explicit choice-branch slices (`value[x]:valueDateTime`)
/// take every bound, and so does a choice that lists one type. A multi-type
/// choice copies the bound only onto the branch whose type matches the
/// suffix (`DateTime` → `dateTime`; `Quantity` → `Quantity`, `Age`,
/// `Duration` and the other Quantity-derived types).
fn bound_applies_to_choice_branch(
    suffix: &str,
    choice_branch: Option<(&str, &str)>,
    key: &str,
    ed: &Ed,
    warnings: &mut Vec<String>,
) -> bool {
    let Some((type_code, branch_name)) = choice_branch else {
        return true;
    };
    if keyword_type_matches(suffix, type_code) {
        return true;
    }
    warnings.push(format!(
        "{}: {key} dropped from {branch_name} (type {type_code})",
        ed.path
    ));
    false
}

/// A `minValueQuantity` / `maxValueQuantity` on a `date` / `dateTime` /
/// `instant` is a Duration relative to now (R4 ElementDefinition comment).
/// Definite UCUM units (`ms`/`s`/`min`/`h`/`d`/`wk`) are evaluated at
/// validation time; calendar units and anything else we cannot convert are
/// not checked — say so rather than fail silently (#3927).
fn warn_if_duration_relative(
    suffix: &str,
    choice_branch: Option<(&str, &str)>,
    key: &str,
    ed: &Ed,
    value: &Value,
    warnings: &mut Vec<String>,
) {
    if suffix != "Quantity" {
        return;
    }
    let temporal = |code: &str| matches!(code, "date" | "dateTime" | "instant");
    let is_temporal = match choice_branch {
        Some((code, _)) => temporal(code),
        None => ed.types.iter().any(|t| temporal(&t.effective_code())),
    };
    if is_temporal
        && crate::duration::looks_like_relative_duration(value)
        && crate::duration::duration_to_millis(value).is_none()
    {
        warnings.push(format!(
            "{}: {key} is a Duration relative to the current time and is not checked",
            ed.path
        ));
    }
}

/// Carry FHIRPath constraints. On non-root elements the ubiquitous inherited
/// invariants (`ele-1` on every element, `ext-1` on every extension) are
/// dropped — they are enforced once via the `Element`/`Extension` type
/// schemas that join every relevant cooperative set, and carrying them
/// per-element would bloat packs and the deferred-effects list enormously.
pub(super) fn apply_constraints(schema: &mut FhirSchema, constraints: &[EdConstraint], root: bool) {
    for c in constraints {
        if !root && matches!(c.key.as_str(), "ele-1" | "ext-1") {
            continue;
        }
        let Some(expression) = &c.expression else {
            continue; // xpath-only constraint
        };
        schema
            .constraints
            .get_or_insert_with(IndexMap::new)
            .entry(c.key.clone())
            .or_insert_with(|| Constraint {
                expression: expression.clone(),
                severity: c.severity.clone(),
                human: c.human.clone(),
            });
    }
}

/// Expand `foo[x]`: parent gets a `choices` declarer plus one branch element
/// per type. Binding, constraints and maxLength are copied to every branch;
/// `minValue[x]` / `maxValue[x]` land only on the matching type.
/// A `fixed[x]` / `pattern[x]` on a multi-type choice keeps only the branches
/// of its own type ([`types_left_by_a_fixed_value`]).
/// An ED without `type` (the types are inherited) narrows nothing: its
/// keywords land on the declarer and apply to the branch that is present.
fn apply_choice(parent: &mut Node, base_name: &str, ed: &Ed, warnings: &mut Vec<String>) {
    if ed.max.as_deref() == Some("0") {
        push_unique(&mut parent.schema.excluded, base_name);
        return;
    }
    if ed.min.unwrap_or(0) >= 1 {
        push_unique(&mut parent.schema.required, base_name);
    }

    // No `type` on the ED: a differential that constrains the choice without
    // restating the types it inherits. The branches are unknown here, so the
    // value-level keywords go on the declarer, which the engine joins to
    // whichever branch the data carries. No `choices` list is written: an
    // empty one would exclude every branch (#4007).
    if ed.types.is_empty() {
        let declarer = parent
            .children
            .entry(base_name.to_string())
            .or_insert_with(|| Node::new(base_name.to_string()));
        apply_value_keywords(&mut declarer.schema, ed, warnings, None);
        return;
    }

    let mut branch_names = Vec::new();
    for t in types_left_by_a_fixed_value(base_name, ed, warnings) {
        let code = t.effective_code();
        let branch_name = format!("{base_name}{}", capitalize(&code));
        branch_names.push(branch_name.clone());

        let branch = parent
            .children
            .entry(branch_name.clone())
            .or_insert_with(|| Node::new(branch_name.clone()));
        branch.schema.type_ = Some(code.clone());
        branch.schema.choice_of = Some(base_name.to_string());
        // A profile discriminator reads `type.profile` off the branch. A
        // choice element (`value[x]`) is the usual place an extension value
        // is constrained, and that profile never reaches a non-choice element.
        if !t.profile.is_empty() {
            branch.type_profiles = t.profile.clone();
        }
        if !t.target_profile.is_empty() {
            branch.schema.refers = Some(t.target_profile.clone());
        }
        // A choice that lists one type has no other branch a bound could
        // misjudge, so it keeps every bound, as a plain element does.
        let choice_branch = (ed.types.len() > 1).then_some((code.as_str(), branch_name.as_str()));
        apply_value_keywords(&mut branch.schema, ed, warnings, choice_branch);
    }

    let declarer = parent
        .children
        .entry(base_name.to_string())
        .or_insert_with(|| Node::new(base_name.to_string()));
    match &mut declarer.schema.choices {
        Some(existing) => {
            for name in branch_names {
                if !existing.contains(&name) {
                    existing.push(name);
                }
            }
        }
        None => declarer.schema.choices = Some(branch_names),
    }
}

/// The types of a `foo[x]` ED that its `fixed[x]` / `pattern[x]` leaves open.
///
/// A fixed or pattern value has a type of its own, so on a choice that lists
/// several types it also fixes the type: a value of another type can never
/// satisfy it. Those branches are left out of the choice, which reports them
/// as an excluded choice instead of as a pattern mismatch against a value of
/// another type (#4008). When no listed type matches the keyword, every
/// branch is kept and judged by the keyword as before.
fn types_left_by_a_fixed_value<'a>(
    base_name: &str,
    ed: &'a Ed,
    warnings: &mut Vec<String>,
) -> Vec<&'a super::EdType> {
    let all: Vec<&super::EdType> = ed.types.iter().collect();
    if all.len() < 2 {
        return all;
    }
    let Some((key, suffix)) = ed.rest.keys().find_map(|key| {
        if key.starts_with('_') {
            return None;
        }
        key.strip_prefix("fixed")
            .or_else(|| key.strip_prefix("pattern"))
            .filter(|suffix| !suffix.is_empty())
            .map(|suffix| (key, suffix))
    }) else {
        return all;
    };
    let (kept, left_out): (Vec<_>, Vec<_>) = all
        .iter()
        .copied()
        .partition(|t| keyword_type_matches(suffix, &t.effective_code()));
    if kept.is_empty() {
        return all;
    }
    for t in left_out {
        let code = t.effective_code();
        warnings.push(format!(
            "{}: {key} leaves {base_name}{} (type {code}) out of the choice",
            ed.path,
            capitalize(&code)
        ));
    }
    kept
}

/// Whether a value keyword suffix (`String` in `patternString`, `Quantity` in
/// `minValueQuantity`) names the type `code`. The Quantity-derived types have no keyword of
/// their own and take a `Quantity` value.
fn keyword_type_matches(suffix: &str, code: &str) -> bool {
    suffix == capitalize(code)
        || (suffix == "Quantity"
            && matches!(
                code,
                "Age" | "Count" | "Distance" | "Duration" | "SimpleQuantity" | "MoneyQuantity"
            ))
}

/// What [`finalize`] carries down the tree: the warning sink and the
/// conversion options that reach matcher building. One pointer-sized argument,
/// so the stack-depth bound below is unaffected.
pub(super) struct FinalizeCx<'a> {
    pub warnings: &'a mut Vec<String>,
    pub options: super::ConvertOptions,
}

/// Recursively turn a tree node into a schema, pruning empty nodes.
///
/// The schema stays on the heap from the node to the returned box: a frame
/// of this function is on the stack once per id segment and twice per slice
/// segment, so [`MAX_ID_SEGMENTS`] bounds the stack only while a frame is
/// small. It keeps just the recursion; the work between the recursive calls
/// is done by out-of-line helpers, whose locals are off the stack again before
/// the next level begins. Debug builds give every local its own slot, so the
/// test that converts the deepest id on half a worker stack fails on Windows
/// first when this frame grows.
pub(super) fn finalize(node: Node, cx: &mut FinalizeCx<'_>) -> Option<Box<FhirSchema>> {
    let Node {
        element_name: _,
        mut schema,
        type_profiles: _,
        declared: _,
        children,
        slices,
        discriminators,
        slicing_rules,
        slicing_ordered,
        dead,
        system_value,
    } = node;

    if dead {
        return None;
    }

    // Slices on this node (non-sugar) become a slicing definition.
    if !slices.is_empty() {
        debug_assert_no_sugar(&slices);
        if let Some(slicing) = super::slicing::build_slicing(
            slices,
            &discriminators,
            slicing_rules,
            slicing_ordered,
            cx,
        ) {
            schema.slicing = Some(slicing);
        }
    }

    // Children: lift extension-sugar slices into our `extensions` map, then
    // finalize the rest into `elements`.
    let mut elements: IndexMap<String, Arc<FhirSchema>> = IndexMap::new();
    for (name, mut child) in children {
        // Extension sugar: slices on an extension child with a type profile
        // become entries in *this* schema's `extensions` map.
        for (node, sugar) in take_extension_sugar(&mut child) {
            let entry = finalize(node, cx);
            insert_extension(&mut schema, sugar, entry);
        }
        if let Some(child_schema) = finalize(child, cx) {
            insert_element(&mut elements, name, child_schema);
        }
    }
    finish(schema, elements, system_value)
}

/// Extension-sugar slices are lifted by the parent, so none may reach
/// [`super::slicing::build_slicing`].
#[inline(never)]
fn debug_assert_no_sugar(slices: &IndexMap<String, SliceNode>) {
    debug_assert!(
        slices.values().all(|s| s.extension_profile.is_none()),
        "extension-sugar slices are lifted by the parent"
    );
}

/// An extension-sugar slice's entry fields, boxed so that a pointer moves
/// through [`finalize`]'s frame.
struct Sugar {
    slice_name: String,
    profile: String,
    min: Option<u64>,
    max: Option<u64>,
}

/// Take the extension-sugar slices (those with a type profile) off an
/// `extension`/`modifierExtension` child, leaving its other slices in place.
#[inline(never)]
fn take_extension_sugar(child: &mut Node) -> Vec<(Node, Box<Sugar>)> {
    if !matches!(
        child.element_name.as_str(),
        "extension" | "modifierExtension"
    ) {
        return Vec::new();
    }
    let mut sugar = Vec::new();
    let mut remaining: IndexMap<String, SliceNode> = IndexMap::new();
    for (slice_name, slice) in std::mem::take(&mut child.slices) {
        match slice.extension_profile {
            Some(profile) => sugar.push((
                slice.node,
                Box::new(Sugar {
                    slice_name,
                    profile,
                    min: slice.min,
                    max: slice.max,
                }),
            )),
            None => {
                remaining.insert(slice_name, slice);
            }
        }
    }
    child.slices = remaining;
    sugar
}

/// Record a finalized extension-sugar slice in `schema.extensions`.
#[inline(never)]
#[expect(
    clippy::boxed_local,
    reason = "boxed so that finalize's frame holds a pointer, not the fields"
)]
fn insert_extension(schema: &mut FhirSchema, sugar: Box<Sugar>, entry: Option<Box<FhirSchema>>) {
    let Sugar {
        slice_name,
        profile,
        min,
        max,
    } = *sugar;
    let mut entry = entry.unwrap_or_default();
    entry.url = Some(profile);
    entry.min = min;
    entry.max = max;
    schema
        .extensions
        .get_or_insert_with(IndexMap::new)
        .insert(slice_name, Arc::from(entry));
}

#[inline(never)]
fn insert_element(
    elements: &mut IndexMap<String, Arc<FhirSchema>>,
    name: String,
    schema: Box<FhirSchema>,
) {
    elements.insert(name, Arc::from(schema));
}

/// Attach the finalized children, then prune the schema if nothing was
/// recorded on it. A primitive's children go to its Element part first
/// ([`split_element_part`]).
#[inline(never)]
fn finish(
    mut schema: Box<FhirSchema>,
    mut elements: IndexMap<String, Arc<FhirSchema>>,
    system_value: bool,
) -> Option<Box<FhirSchema>> {
    if system_value || schema.type_.as_deref().is_some_and(is_primitive_code) {
        split_element_part(&mut schema, &mut elements);
    }
    if !elements.is_empty() {
        schema.elements = Some(elements);
    }
    if is_empty(&schema) {
        None
    } else {
        Some(schema)
    }
}

/// Move a primitive's `id` and `extension` children, and the extensions
/// declared on it, to its [`FhirSchema::element_part`], and drop its `value`
/// child. A snapshot expands a primitive into these children whenever it
/// slices the primitive's extensions; they describe the `_name` sidecar and
/// the JSON value, and left in `elements` they would make the primitive an
/// object (#3723).
fn split_element_part(schema: &mut FhirSchema, elements: &mut IndexMap<String, Arc<FhirSchema>>) {
    elements.shift_remove("value");
    let mut part = FhirSchema {
        extensions: schema.extensions.take(),
        ..Default::default()
    };
    let mut part_elements = IndexMap::new();
    for name in ["id", "extension"] {
        if let Some(element) = elements.shift_remove(name) {
            part_elements.insert(name.to_string(), element);
        }
    }
    if !part_elements.is_empty() {
        part.elements = Some(part_elements);
    }
    move_element_part_names(&mut schema.required, &mut part.required);
    move_element_part_names(&mut schema.excluded, &mut part.excluded);
    if !is_empty(&part) {
        schema.element_part = Some(Arc::new(part));
    }
}

/// Move `id` / `extension` from a primitive's `required` or `excluded` list to
/// the same list on its Element part, and drop `value`.
fn move_element_part_names(from: &mut Option<Vec<String>>, to: &mut Option<Vec<String>>) {
    let Some(names) = from.take() else {
        return;
    };
    let (moved, kept): (Vec<String>, Vec<String>) = names
        .into_iter()
        .filter(|name| name != "value")
        .partition(|name| name == "id" || name == "extension");
    if !moved.is_empty() {
        *to = Some(moved);
    }
    if !kept.is_empty() {
        *from = Some(kept);
    }
}

/// FHIRPath system types, which a primitive's `value` child is typed with.
const SYSTEM_TYPE_PREFIX: &str = "http://hl7.org/fhirpath/System.";

/// Whether a type code names a FHIR primitive (`string`, `date`, `code`).
/// Complex types are capitalized; a logical model's type URL is neither.
fn is_primitive_code(code: &str) -> bool {
    code.starts_with(|c: char| c.is_ascii_lowercase()) && !code.contains([':', '/'])
}

/// Whether nothing was recorded on `schema`. Kept out of line so the default
/// schema it compares against is not part of [`finalize`]'s frame.
#[inline(never)]
fn is_empty(schema: &FhirSchema) -> bool {
    *schema == FhirSchema::default()
}

fn parse_numeric_max(max: Option<&str>) -> Option<u64> {
    match max {
        Some("*") | None => None,
        Some(n) => n.parse().ok(),
    }
}

fn parse_content_reference(reference: &str) -> Option<Vec<String>> {
    // `#A.b` names an element of the base type `A`; `<canonical>#A.b` (as the
    // SQL on FHIR ViewDefinition uses) names one of that canonical's schema.
    let (canonical, path) = reference.split_once('#')?;
    let mut parts = path.split('.');
    let root = parts.next()?;
    if root.is_empty() {
        return None;
    }
    let root = if canonical.is_empty() {
        root
    } else {
        canonical
    };
    let mut segments = vec![root.to_string()];
    for part in parts {
        if part.is_empty() {
            return None;
        }
        segments.push("elements".to_string());
        segments.push(part.to_string());
    }
    if segments.len() == 1 {
        return None; // reference to a whole root — not an element reference
    }
    Some(segments)
}

fn push_unique(list: &mut Option<Vec<String>>, value: &str) {
    let list = list.get_or_insert_with(Vec::new);
    if !list.iter().any(|v| v == value) {
        list.push(value.to_string());
    }
}

pub(super) fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}
