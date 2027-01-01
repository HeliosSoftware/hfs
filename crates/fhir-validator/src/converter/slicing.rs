//! Discriminator → slice-match translation.
//!
//! Discriminator paths are the FHIR "restricted FHIRPath" subset: dotted
//! element selections, `$this`, `extension('url')`, `ofType(Type)`, and
//! `resolve()`. The converter never performs I/O.
//!
//! `resolve()` and required-binding discriminators need data that is not in the
//! resource: the referenced resource, a ValueSet expansion. Each is translated
//! only when its [`super::ConvertOptions`] flag is on. `resolve()` (flag
//! `resolve_matchers`) compiles to `resolve-ref`, evaluated against the
//! instance graph (`contained`, Bundle entries) plus any
//! `ValidationOptions::resolution_resources` the caller prefetched. A
//! required-binding `value`/`pattern` (flag `binding_matchers`) compiles to a
//! `binding` matcher, expanded through the options' terminology source. With
//! the flag off the slice gets no matcher and no `min`, with a warning.
//!
//! A `value`/`pattern` discriminator at path `P` becomes a partial-match
//! pattern built from the `fixed[x]`/`pattern[x]` constant found at `P`
//! inside the slice's subtree (`$this` meaning the item root). Paths that
//! traverse `extension('url')` compile to a dedicated `extension` matcher
//! instead (array containment is not expressible as a plain pattern).
//! Discriminator paths that overlap (`type` next to `type.coding.code`,
//! `system` next to `system.value`) merge into one pattern when the
//! constants agree, in either declaration order. A primitive's `value`
//! child is the JSON primitive itself. Constants that contradict still
//! leave the slice with no match and no minimum, with a warning (#3748).
//!
//! `exists` discriminators compile to an `exists` matcher: expected
//! presence/absence per path, read from the slice differential (`min >= 1`
//! ⇒ must exist, `max = 0` ⇒ must be absent).
//!
//! A `value`/`pattern` discriminator whose target has no fixed/pattern
//! constant but a `required` ValueSet binding compiles to a `binding` matcher
//! (the item's code must be in the ValueSet). That is how R5 and R6 define
//! `value`/`pattern` ("fixed value, pattern, or required binding"). A constant,
//! when present, wins over the binding. Extensible and weaker bindings do not
//! discriminate. R5/R6 `position` discriminators (index in the repeating list)
//! are not translated.
//!
//! `type` and `profile` discriminators become typed [`Match`]
//! values evaluated at runtime by the engine. Mixed-kind sets (and more than
//! one typed discriminator) AND together as `type: "all"`. A typed
//! discriminator, and a `value` / `pattern` discriminator distinguished only
//! by a required binding, may go through `extension('url')`
//! (`extension('u').value`): the matcher value carries the step as the key
//! `extension('u')`, and the engine tests the extensions with that url (any
//! one will do). The binding rule is the one R5 and R6 state for `value`
//! (and for the deprecated `pattern`): fixed value, pattern, or required
//! binding. It is not gated on a FHIR version, so an R4 profile that is
//! written that way is judged by the same matcher. A constant still wins
//! over the binding. An extensible or weaker binding does not discriminate.
//!
//! `$this` and `resolve()` discriminators read the type the slice ED declares
//! for the slice root. With `resolve()` the item is the resolved resource, so a
//! `type` match uses the core resources the Reference is restricted to
//! (`Reference(Patient)` gives `Patient`), and a `profile` match uses its
//! `targetProfile`s. Several candidates (`Reference(Patient | Group)`, a type
//! with several profiles) compile to an array the engine reads as any-of. A
//! `type` match on a data type the engine cannot infer from
//! JSON (`Identifier`, `Period`, `BackboneElement`, ...) is not translated,
//! unless the path ends on a choice branch, whose key names the type
//! (`valuePeriod`).
//!
//! A slice only keeps its `min` when the engine can actually put an item in
//! it. Otherwise the count stays at 0 and every instance fails the minimum,
//! with no way to fix the resource. The converter mirrors the engine's rules
//! (`slice_matches_with_reslice`):
//!
//! - a plain slice matches through its own matcher;
//! - a `sliceIsConstraining` slice with no matcher of its own matches nothing
//!   (it does not inherit one);
//! - a `parent/child` reslice matches only when its parent slice matches, so
//!   it can match only if the parent can.

use super::EdDiscriminator;
use super::tree::{FinalizeCx, Node, SliceNode, capitalize, finalize};
use crate::schema::{Match, Slice, Slicing};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// A slice after its own matcher has been built, before `min` is decided.
struct PendingSlice {
    node: Node,
    min: Option<u64>,
    max: Option<u64>,
    match_: Option<Match>,
    reslice: Option<String>,
    slice_is_constraining: Option<bool>,
}

/// Can the engine ever put an item in `name`? Follows reslice parents; a
/// parent missing from the slicing, or a cycle, cannot match.
fn can_match(name: &str, slices: &IndexMap<String, PendingSlice>) -> bool {
    let mut seen: Vec<&str> = Vec::new();
    let mut current = name;
    loop {
        let Some(slice) = slices.get(current) else {
            return false;
        };
        let Some(parent) = slice.reslice.as_deref() else {
            // A constraining slice with no matcher of its own matches nothing,
            // the same as having no matcher at all.
            return slice.match_.is_some();
        };
        if seen.contains(&current) {
            return false;
        }
        seen.push(current);
        current = parent;
    }
}

/// Turn a node's slices into its slicing definition.
///
/// This frame is on the stack once per slice segment of an element id, between
/// two [`finalize`] frames, so [`super::tree::MAX_ID_SEGMENTS`] bounds the stack
/// only while it is small. It keeps just the recursion into [`finalize`]; the
/// matcher building, the warning text and each [`Slice`] are made in the
/// out-of-line helpers below, whose locals are off the stack again before the
/// next level begins.
pub(super) fn build_slicing(
    slices: IndexMap<String, SliceNode>,
    discriminators: &[EdDiscriminator],
    rules: Option<String>,
    ordered: Option<bool>,
    cx: &mut FinalizeCx<'_>,
) -> Option<Slicing> {
    let pending = pending_slices(slices, discriminators, ordered == Some(true), cx.options);
    let mut out: IndexMap<String, Slice> = IndexMap::new();
    for (node, head) in pending {
        warn_if_unmatchable(&head, discriminators, cx.warnings);
        let schema = finalize(node, cx);
        insert_slice(&mut out, head, schema);
    }

    if out.is_empty() {
        return None;
    }
    Some(Slicing {
        slices: out,
        rules,
        ordered,
    })
}

/// Everything [`build_slicing`] decides about a slice besides its schema.
/// Boxed so that a pointer, not these fields, moves through its frame.
struct SliceHead {
    name: String,
    min: Option<u64>,
    max: Option<u64>,
    match_: Option<Match>,
    order: Option<u64>,
    reslice: Option<String>,
    slice_is_constraining: Option<bool>,
    /// Whether the engine can ever put an item in this slice.
    matchable: bool,
}

/// Build each slice's matcher and decide whether it can match, returning the
/// slice nodes still to finalize, in order.
#[inline(never)]
fn pending_slices(
    slices: IndexMap<String, SliceNode>,
    discriminators: &[EdDiscriminator],
    is_ordered: bool,
    options: super::ConvertOptions,
) -> Vec<(Node, Box<SliceHead>)> {
    // Pass 1: each slice's own matcher. Whether a slice can match may depend
    // on its reslice parent, so `min` is decided only once all are built.
    let mut pending: IndexMap<String, PendingSlice> = IndexMap::new();
    for (name, slice_node) in slices {
        let SliceNode {
            node,
            min,
            max,
            // Extension-sugar slices are lifted into `extensions` by the parent
            // before slicing is built, so none reaches matcher building.
            extension_profile: _,
            reslice,
            slice_is_constraining,
        } = slice_node;
        let match_ = build_match(&node, discriminators, options);
        pending.insert(
            name,
            PendingSlice {
                node,
                min,
                max,
                match_,
                reslice,
                slice_is_constraining,
            },
        );
    }

    // Pass 2: a slice the engine can never put an item in must not enforce a
    // minimum, or every instance fails it.
    let matchable: Vec<bool> = pending
        .keys()
        .map(|name| can_match(name, &pending))
        .collect();

    pending
        .into_iter()
        .zip(matchable)
        .enumerate()
        .map(|(position, ((name, slice), matchable))| {
            let PendingSlice {
                node,
                min,
                max,
                match_,
                reslice,
                slice_is_constraining,
            } = slice;
            let head = SliceHead {
                name,
                min,
                max,
                match_,
                order: is_ordered.then_some(position as u64),
                reslice,
                slice_is_constraining,
                matchable,
            };
            (node, Box::new(head))
        })
        .collect()
}

/// Warn about a slice that keeps no `min` because nothing can match it.
#[inline(never)]
fn warn_if_unmatchable(
    head: &SliceHead,
    discriminators: &[EdDiscriminator],
    warnings: &mut Vec<String>,
) {
    if head.matchable {
        return;
    }
    let name = &head.name;
    warnings.push(match &head.reslice {
        Some(parent) => format!(
            "slice '{name}': reslice of '{parent}', which has no match to build on; \
             slice kept without min"
        ),
        None => format!(
            "slice '{name}': discriminator(s) [{}] not translatable to a match; \
             slice kept without match or min",
            discriminator_summary(discriminators)
        ),
    });
}

/// The discriminators as `"type@path", ...`, cut once it is past
/// [`MAX_MESSAGE_CHARS`](super::MAX_MESSAGE_CHARS) characters: the warning it
/// goes into is cut to that length, and is written once per slice.
fn discriminator_summary(discriminators: &[EdDiscriminator]) -> String {
    let limit = super::MAX_MESSAGE_CHARS;
    let mut summary = String::new();
    let mut chars = 0;
    for discriminator in discriminators {
        if chars > limit {
            break;
        }
        let separator = if summary.is_empty() { "\"" } else { ", \"" };
        for c in separator
            .chars()
            .chain(discriminator.type_.chars())
            .chain(std::iter::once('@'))
            .chain(discriminator.path.chars())
            .chain(std::iter::once('"'))
            .take(limit + 1 - chars.min(limit))
        {
            summary.push(c);
            chars += 1;
        }
    }
    summary
}

/// Add a finalized slice to the slicing being built.
#[inline(never)]
fn insert_slice(
    out: &mut IndexMap<String, Slice>,
    head: Box<SliceHead>,
    schema: Option<Box<crate::schema::FhirSchema>>,
) {
    let SliceHead {
        name,
        min,
        max,
        match_,
        order,
        reslice,
        slice_is_constraining,
        matchable,
    } = *head;
    out.insert(
        name,
        Slice {
            min: if matchable { min } else { None },
            max,
            match_,
            order,
            reslice,
            slice_is_constraining,
            schema: schema.map(Arc::from),
        },
    );
}

// ---------------------------------------------------------------------------
// Restricted-FHIRPath discriminator paths
// ---------------------------------------------------------------------------

/// One parsed segment of a restricted discriminator path.
#[derive(Debug, Clone, PartialEq)]
enum DSeg {
    /// Plain element selection (`code`, `component`).
    Key(String),
    /// `extension('url')` — select a particular extension by url.
    Extension(String),
    /// `ofType(Type)` — pick one branch of a choice element.
    OfType(String),
    /// `resolve()` — follow a Reference against the instance graph (and any
    /// prefetched store resources the engine was given).
    Resolve,
}

/// A resolved segment of the runtime match path: choice elements and
/// `ofType()` collapse into the concrete JSON key.
#[derive(Debug, Clone, PartialEq)]
enum RSeg {
    Key(String),
    Extension(String),
}

/// Parse a discriminator path. `$this` (alone or as a leading segment)
/// contributes no segments. Returns `None` on anything outside the
/// restricted grammar.
fn parse_disc_path(path: &str) -> Option<Vec<DSeg>> {
    let mut out = Vec::new();
    for raw in split_top_level(path) {
        let raw = raw.trim();
        if raw == "$this" {
            continue;
        }
        if raw == "resolve()" {
            out.push(DSeg::Resolve);
            continue;
        }
        if let Some(url) = function_arg(raw, "extension") {
            out.push(DSeg::Extension(url));
            continue;
        }
        if let Some(ty) = function_arg(raw, "ofType") {
            out.push(DSeg::OfType(ty));
            continue;
        }
        if raw.is_empty() || raw.contains('(') || raw.contains(')') {
            return None;
        }
        out.push(DSeg::Key(raw.to_string()));
    }
    Some(out)
}

/// Split on top-level `.` only — extension urls contain dots inside `(...)`.
fn split_top_level(path: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in path.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '.' if depth == 0 => {
                out.push(&path[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&path[start..]);
    out
}

/// `function_arg("extension('http://x')", "extension")` → `Some("http://x")`.
fn function_arg(segment: &str, name: &str) -> Option<String> {
    let inner = segment
        .strip_prefix(name)?
        .strip_prefix('(')?
        .strip_suffix(')')?;
    let arg = inner.trim().trim_matches(|c| c == '\'' || c == '"');
    if arg.is_empty() {
        return None;
    }
    Some(arg.to_string())
}

/// Navigate parsed segments through the slice subtree, resolving choice
/// elements and `ofType()` to concrete JSON keys and `extension('url')` to
/// the matching extension sub-slice.
fn resolve_path<'a>(
    node: &'a super::tree::Node,
    segs: &[DSeg],
) -> Option<(&'a super::tree::Node, Vec<RSeg>)> {
    let mut current = node;
    let mut out = Vec::new();
    let mut i = 0;
    while i < segs.len() {
        match &segs[i] {
            DSeg::Resolve => {
                i += 1;
            }
            // `ofType()` is consumed with the key it follows; a leading one
            // has nothing to type-select.
            DSeg::OfType(_) => return None,
            DSeg::Extension(url) => {
                let ext = current.children.get("extension")?;
                let slice = find_extension_slice(ext, url)?;
                current = &slice.node;
                out.push(RSeg::Extension(url.clone()));
                i += 1;
            }
            DSeg::Key(name) => {
                let key = match segs.get(i + 1) {
                    Some(DSeg::OfType(ty)) => {
                        i += 1;
                        format!("{name}{}", capitalize(ty))
                    }
                    _ => name.clone(),
                };
                let (child, resolved) = child_resolving_choice(current, &key)?;
                current = child;
                out.push(RSeg::Key(resolved));
                i += 1;
            }
        }
    }
    Some((current, out))
}

/// Child lookup that sees through choice elements: a declarer with a single
/// branch (`value` → `valueQuantity`) resolves to that branch, and a bare
/// branch (`valueQuantity` present without its declarer) is found via
/// `choiceOf` when it is unambiguous.
fn child_resolving_choice<'a>(
    node: &'a super::tree::Node,
    name: &str,
) -> Option<(&'a super::tree::Node, String)> {
    if let Some(child) = node.children.get(name) {
        if let Some(choices) = &child.schema.choices
            && choices.len() == 1
            && let Some(branch) = node.children.get(&choices[0])
        {
            return Some((branch, choices[0].clone()));
        }
        return Some((child, name.to_string()));
    }
    let mut branches = node
        .children
        .iter()
        .filter(|(_, c)| c.schema.choice_of.as_deref() == Some(name));
    match (branches.next(), branches.next()) {
        (Some((key, child)), None) => Some((child, key.clone())),
        _ => None,
    }
}

/// Find the extension sub-slice discriminated by `url` — either sliced by
/// type profile (sugar) or by a fixed/pattern `url` child.
fn find_extension_slice<'a>(ext: &'a super::tree::Node, url: &str) -> Option<&'a SliceNode> {
    ext.slices.values().find(|s| {
        s.extension_profile.as_deref() == Some(url)
            || s.node
                .children
                .get("url")
                .and_then(|u| u.schema.fixed.as_ref().or(u.schema.pattern.as_ref()))
                .and_then(Value::as_str)
                == Some(url)
    })
}

// ---------------------------------------------------------------------------
// Match building
// ---------------------------------------------------------------------------

/// Build a match from discriminators, reading constants / type / binding /
/// profile / cardinality metadata out of the slice subtree.
///
/// A discriminator that needs data the engine cannot see in the resource
/// yields no match unless `options` allows it ([`super::ConvertOptions`]): a
/// `resolve()` target needs `resolve_matchers`, a ValueSet expansion needs
/// `binding_matchers`. The slice then stays dormant instead of failing every
/// instance on `min`.
fn build_match(
    node: &super::tree::Node,
    discriminators: &[EdDiscriminator],
    options: super::ConvertOptions,
) -> Option<Match> {
    if discriminators.is_empty() {
        return None;
    }

    let mut parsed: Vec<(&EdDiscriminator, Vec<DSeg>)> = Vec::with_capacity(discriminators.len());
    for disc in discriminators {
        let segs = parse_disc_path(&disc.path)?;
        if !options.resolve_matchers && segs.iter().any(|s| matches!(s, DSeg::Resolve)) {
            return None;
        }
        parsed.push((disc, segs));
    }

    // Each discriminator becomes one part and the parts AND together (FHIR: the
    // item belongs to the slice iff every discriminator matches). A lone
    // discriminator, or several of one kind, yields a single part unchanged.
    let mut pattern_group: Vec<(&EdDiscriminator, Vec<DSeg>)> = Vec::new();
    let mut binding_group: Vec<(&EdDiscriminator, Vec<DSeg>)> = Vec::new();
    let mut exists_group: Vec<(&EdDiscriminator, Vec<DSeg>)> = Vec::new();
    let mut typed: Vec<(&EdDiscriminator, Vec<DSeg>)> = Vec::new();
    for (disc, segs) in parsed {
        match disc.type_.as_str() {
            "value" | "pattern"
                if options.binding_matchers && is_distinguished_by_binding(node, &segs) =>
            {
                binding_group.push((disc, segs))
            }
            "value" | "pattern" => pattern_group.push((disc, segs)),
            "exists" => exists_group.push((disc, segs)),
            _ => typed.push((disc, segs)),
        }
    }

    let mut parts: Vec<Match> = Vec::new();
    if !pattern_group.is_empty() {
        let mut m = build_pattern_match(node, &pattern_group)?;
        if pattern_group
            .iter()
            .any(|(_, segs)| segs.iter().any(|s| matches!(s, DSeg::Resolve)))
        {
            m.resolve_ref = Some(true);
        }
        parts.push(m);
    }
    for (_, segs) in &binding_group {
        let this_resolve = segs.iter().any(|s| matches!(s, DSeg::Resolve));
        parts.push(build_binding_match(node, segs, this_resolve)?);
    }
    if !exists_group.is_empty() {
        parts.push(build_exists_match(node, &exists_group)?);
    }
    for (disc, segs) in &typed {
        let this_resolve = segs.iter().any(|s| matches!(s, DSeg::Resolve));
        parts.push(build_typed_match(node, disc, segs, this_resolve)?);
    }
    and_matches(parts)
}

/// A `value`/`pattern` discriminator whose slices are told apart by a required
/// ValueSet binding rather than a fixed or pattern constant. R5 and R6 define
/// `value` (and the deprecated `pattern`) as "determined by the applicable fixed
/// value, pattern, or required ValueSet binding"; there is no separate binding
/// discriminator type. A constant, when there is one, wins.
fn is_distinguished_by_binding(node: &Node, segs: &[DSeg]) -> bool {
    resolve_path(node, segs).is_some_and(|(target, _)| {
        constant_of(target).is_none()
            && target
                .schema
                .binding
                .as_ref()
                .is_some_and(|b| b.strength.as_deref() == Some("required"))
    })
}

fn build_binding_match(node: &Node, segs: &[DSeg], resolve_ref: bool) -> Option<Match> {
    let (target, rsegs) = resolve_path(node, segs)?;
    let value_set = target.schema.binding.as_ref()?.value_set.clone();
    Some(Match {
        type_: Some("binding".to_string()),
        value: Some(match_value_from_rsegs(&rsegs, Value::String(value_set))),
        resolve_ref: resolve_ref.then_some(true),
    })
}

fn and_matches(parts: Vec<Match>) -> Option<Match> {
    match parts.len() {
        0 => None,
        1 => parts.into_iter().next(),
        _ => Some(Match {
            type_: Some("all".to_string()),
            value: Some(Value::Array(
                parts
                    .into_iter()
                    .map(|m| serde_json::to_value(m).expect("Match is JSON"))
                    .collect(),
            )),
            resolve_ref: None,
        }),
    }
}

fn build_typed_match(
    node: &super::tree::Node,
    disc: &EdDiscriminator,
    segs: &[DSeg],
    resolve_ref: bool,
) -> Option<Match> {
    match disc.type_.as_str() {
        "type" => {
            let (target, rsegs) = resolve_path(node, segs)?;
            // With `resolve()` the item is the resolved resource, so its type is
            // the Reference's target, not `Reference` itself.
            let type_codes = if resolve_ref {
                resolved_resource_types(target)?
            } else {
                vec![declared_type(target)?.to_string()]
            };
            // A type the engine cannot recognise from JSON would leave the slice
            // empty while it still enforces `min`; keep it dormant instead.
            // A choice branch is the exception: its key names the type
            // (`valueRange`), and the engine reads it from there (#3724).
            let named_by_key =
                !resolve_ref && !rsegs.is_empty() && target.schema.choice_of.is_some();
            if !named_by_key && !type_codes.iter().all(|t| engine_can_infer(t)) {
                return None;
            }
            Some(Match {
                type_: Some("type".to_string()),
                value: Some(match_value_from_rsegs(&rsegs, any_of(type_codes))),
                resolve_ref: resolve_ref.then_some(true),
            })
        }
        "profile" => {
            let (target, rsegs) = resolve_path(node, segs)?;
            let profiles: Vec<String> = if resolve_ref {
                // The resolved resource is matched against the profiles the
                // Reference is restricted to, not a profile of the Reference.
                declared_targets(target).to_vec()
            } else if !target.type_profiles.is_empty() {
                target.type_profiles.clone()
            } else if let Some(url) = &target.schema.url {
                vec![url.clone()]
            } else {
                declared_targets(target).to_vec()
            };
            if profiles.is_empty() {
                return None;
            }
            Some(Match {
                type_: Some("profile".to_string()),
                value: Some(match_value_from_rsegs(&rsegs, any_of(profiles))),
                resolve_ref: resolve_ref.then_some(true),
            })
        }
        _ => None,
    }
}

/// The type a node declares: its own, or, for a slice root, the one its slice
/// ED declared.
fn declared_type(node: &Node) -> Option<&str> {
    node.schema
        .type_
        .as_deref()
        .or(node.declared.as_deref().map(|d| d.type_code.as_str()))
}

/// The `targetProfile`s a node's Reference is restricted to: its own, or, for a
/// slice root, the ones its slice ED declared.
fn declared_targets(node: &Node) -> &[String] {
    match node.schema.refers.as_deref() {
        Some(refers) if !refers.is_empty() => refers,
        _ => node
            .declared
            .as_deref()
            .map_or(&[], |d| d.target_profiles.as_slice()),
    }
}

const CORE_STRUCTURE_DEFINITION_PREFIX: &str = "http://hl7.org/fhir/StructureDefinition/";

/// Abstract resource types: no instance carries one as its `resourceType`.
const ABSTRACT_RESOURCE_TYPES: &[&str] = &[
    "Resource",
    "DomainResource",
    "CanonicalResource",
    "MetadataResource",
];

/// The resource types a `resolve()` discriminator can leave the item as: the
/// core resources the Reference is restricted to (`Reference(Patient | Group)`
/// gives `Patient` and `Group`). `None` unless every `targetProfile` is a core
/// resource: a profile URL does not name the resource type it constrains, and
/// with no target nothing is known.
fn resolved_resource_types(node: &Node) -> Option<Vec<String>> {
    let mut types: Vec<String> = Vec::new();
    for target in declared_targets(node) {
        let name = target
            .split('|')
            .next()
            .and_then(|url| url.strip_prefix(CORE_STRUCTURE_DEFINITION_PREFIX))?;
        let is_resource_name = name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && name.chars().all(|c| c.is_ascii_alphanumeric());
        if !is_resource_name || ABSTRACT_RESOURCE_TYPES.contains(&name) {
            return None;
        }
        if !types.iter().any(|t| t == name) {
            types.push(name.to_string());
        }
    }
    (!types.is_empty()).then_some(types)
}

/// A matcher payload for one candidate (a string) or several (an array the
/// engine reads as any-of).
fn any_of(mut candidates: Vec<String>) -> Value {
    if candidates.len() == 1 {
        return Value::String(candidates.remove(0));
    }
    Value::Array(candidates.into_iter().map(Value::String).collect())
}

/// Data types the engine cannot recognise from an instance's JSON shape.
/// `type` matching infers a type from the value (`system` + `code` is a Coding,
/// `resourceType` names a resource, ...), so a `type` match on one of these
/// could never hold. Anything not listed, including every resource, is left to
/// the engine as before.
const TYPES_NOT_INFERABLE_FROM_JSON: &[&str] = &[
    // Abstract and structural types.
    "Element",
    "BackboneElement",
    "BackboneType",
    "DataType",
    "Base",
    "Resource",
    "DomainResource",
    "CanonicalResource",
    "MetadataResource",
    // Complex data types with no distinguishing property of their own.
    "Address",
    "Age",
    "Annotation",
    "Attachment",
    "Availability",
    "ContactDetail",
    "ContactPoint",
    "Contributor",
    "Count",
    "DataRequirement",
    "Distance",
    "Dosage",
    "Duration",
    "ElementDefinition",
    "Expression",
    "ExtendedContactDetail",
    "HumanName",
    "Identifier",
    "Meta",
    "Money",
    "MonetaryComponent",
    "Narrative",
    "ParameterDefinition",
    "Period",
    "Range",
    "Ratio",
    "RatioRange",
    "RelatedArtifact",
    "SampledData",
    "Signature",
    "Timing",
    "TriggerDefinition",
    "UsageContext",
    "VirtualServiceDetail",
    // Quantity specialisations are indistinguishable from a Quantity.
    "SimpleQuantity",
    "MoneyQuantity",
    // A reference to a concept or a resource, not a Reference or a Coding.
    "CodeableReference",
];

/// Can the engine tell `type_code` from an instance's JSON?
fn engine_can_infer(type_code: &str) -> bool {
    !TYPES_NOT_INFERABLE_FROM_JSON.contains(&type_code)
}

fn build_pattern_match(
    node: &super::tree::Node,
    discs: &[(&EdDiscriminator, Vec<DSeg>)],
) -> Option<Match> {
    // A path traversing extension('url') is not expressible as a plain
    // partial-match pattern (patterns match arrays prefix-wise, extensions
    // need containment); it compiles to a dedicated `extension` matcher,
    // only supported as the sole discriminator.
    if discs
        .iter()
        .any(|(_, segs)| segs.iter().any(|s| matches!(s, DSeg::Extension(_))))
    {
        if discs.len() != 1 {
            return None;
        }
        return build_extension_match(node, &discs[0].1);
    }

    let mut this_constant: Option<Value> = None;
    let mut pattern = Map::new();

    for (_, segs) in discs {
        let (target, rsegs) = resolve_path(node, segs)?;
        let constant = constant_of(target)?;
        if segs.is_empty() {
            if discs.len() > 1 {
                return None; // $this plus siblings — ambiguous
            }
            this_constant = Some(constant);
        } else {
            let keys = json_keys(target, &rsegs);
            if keys.is_empty() {
                this_constant = Some(match this_constant {
                    Some(existing) => merge_values(&existing, &constant)?,
                    None => constant,
                });
            } else {
                let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                // `node` is the sliced element; resolved keys (not the raw
                // discriminator path) decide which segments repeat.
                insert_nested(node, &mut pattern, &keys, constant)?;
            }
        }
    }

    let value = match this_constant {
        Some(v) => v,
        None if !pattern.is_empty() => Value::Object(pattern),
        None => return None,
    };
    Some(Match {
        type_: Some("pattern".to_string()),
        value: Some(value),
        resolve_ref: None,
    })
}

/// `extension('u1')[.extension('u2')…][.key…]` — compiled to a nested
/// `extension` matcher: `{url, extension: {…}}` for each chained url, with
/// the trailing keys becoming a partial-match `pattern` on the innermost
/// extension element.
fn build_extension_match(node: &super::tree::Node, segs: &[DSeg]) -> Option<Match> {
    let mut urls: Vec<String> = Vec::new();
    let mut idx = 0;
    while let Some(DSeg::Extension(url)) = segs.get(idx) {
        urls.push(url.clone());
        idx += 1;
    }
    // Keys before the first extension(), or extension() again after keys,
    // are not expressible in this matcher shape.
    if urls.is_empty()
        || segs[idx..]
            .iter()
            .any(|s| !matches!(s, DSeg::Key(_) | DSeg::OfType(_)))
    {
        return None;
    }

    let (target, rsegs) = resolve_path(node, segs)?;
    let constant = constant_of(target)?;

    let tail = json_keys(target, &rsegs[urls.len()..]);
    let pattern = if tail.is_empty() {
        constant
    } else {
        let mut map = Map::new();
        let start = extension_pattern_root(node, segs).unwrap_or(node);
        let keys: Vec<&str> = tail.iter().map(String::as_str).collect();
        insert_nested(start, &mut map, &keys, constant)?;
        Value::Object(map)
    };

    let mut matcher = json!({ "url": urls.pop()?, "pattern": pattern });
    while let Some(url) = urls.pop() {
        matcher = json!({ "url": url, "extension": matcher });
    }
    Some(Match {
        type_: Some("extension".to_string()),
        value: Some(matcher),
        resolve_ref: None,
    })
}

/// `exists` discriminators: one `{path, exists}` entry per discriminator.
/// Expected presence is read from the slice differential; a path whose
/// presence the differential doesn't pin is untranslatable.
fn build_exists_match(
    node: &super::tree::Node,
    discs: &[(&EdDiscriminator, Vec<DSeg>)],
) -> Option<Match> {
    let mut entries: Vec<Value> = Vec::new();
    for (_, segs) in discs {
        let (last, init) = segs.split_last()?;
        let DSeg::Key(name) = last else {
            return None;
        };
        let (parent, rsegs) = resolve_path(node, init)?;
        let expected = expected_existence(parent, name)?;
        let mut path: Vec<Value> = rsegs
            .iter()
            .map(|r| match r {
                RSeg::Key(k) => Value::String(k.clone()),
                RSeg::Extension(u) => json!({ "extension": u }),
            })
            .collect();
        path.push(Value::String(name.clone()));
        entries.push(json!({ "path": path, "exists": expected }));
    }
    Some(Match {
        type_: Some("exists".to_string()),
        value: Some(Value::Array(entries)),
        resolve_ref: None,
    })
}

/// Did the slice differential pin `name` as present (`min >= 1`) or absent
/// (`max = 0`) under `parent`?
fn expected_existence(parent: &super::tree::Node, name: &str) -> Option<bool> {
    let listed =
        |list: &Option<Vec<String>>| list.as_ref().is_some_and(|l| l.iter().any(|v| v == name));
    if listed(&parent.schema.required) {
        return Some(true);
    }
    if listed(&parent.schema.excluded) {
        return Some(false);
    }
    let child = parent.children.get(name)?;
    if child.dead {
        return Some(false);
    }
    if child.schema.min.is_some_and(|m| m >= 1) {
        return Some(true);
    }
    if child.schema.max == Some(0) {
        return Some(false);
    }
    None
}

/// The fixed/pattern constant carried by a resolved node.
fn constant_of(node: &super::tree::Node) -> Option<Value> {
    node.schema
        .fixed
        .clone()
        .or_else(|| node.schema.pattern.clone())
}

/// Nest a type/profile/binding leaf under the resolved JSON keys so the
/// engine walks the same path at mark time (`$this` stays a scalar). An
/// `extension('url')` step becomes the key `extension('url')`, which no element
/// name can equal; the engine reads it as "the extensions with this url".
fn match_value_from_rsegs(rsegs: &[RSeg], leaf: Value) -> Value {
    let keys: Vec<String> = rsegs
        .iter()
        .map(|r| match r {
            RSeg::Key(k) => k.clone(),
            RSeg::Extension(url) => format!("extension('{url}')"),
        })
        .collect();
    if keys.is_empty() {
        return leaf;
    }
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut map = Map::new();
    // Typed matchers walk objects; they fan out over an instance array
    // themselves, so this nesting stays an object even when a segment repeats.
    nest_object(&mut map, &keys, leaf);
    Value::Object(map)
}

/// `{a: {b: v}}`, merging siblings. No array wrapping.
fn nest_object(map: &mut Map<String, Value>, keys: &[&str], value: Value) {
    let (last, init) = keys.split_last().expect("non-empty key path");
    let mut current = map;
    for key in init {
        current = current
            .entry((*key).to_string())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .expect("nested pattern segment is an object");
    }
    current.insert((*last).to_string(), value);
}

/// The node tail keys of an `extension()` discriminator are relative to:
/// the extension slice selected by the leading `extension('url')` chain.
fn extension_pattern_root<'a>(
    node: &'a super::tree::Node,
    segs: &[DSeg],
) -> Option<&'a super::tree::Node> {
    let mut current = node;
    for seg in segs {
        match seg {
            DSeg::Extension(url) => {
                let ext = current.children.get("extension")?;
                current = &find_extension_slice(ext, url)?.node;
            }
            _ => break,
        }
    }
    Some(current)
}

/// JSON keys for a pattern matcher. A primitive's `value` child
/// (`http://hl7.org/fhirpath/System.*`) is the JSON primitive itself, not a
/// nested `{value: …}` object the instance never carries (#3748).
fn json_keys(target: &super::tree::Node, rsegs: &[RSeg]) -> Vec<String> {
    let mut keys: Vec<String> = rsegs
        .iter()
        .map(|r| match r {
            RSeg::Key(k) => k.clone(),
            RSeg::Extension(url) => format!("extension('{url}')"),
        })
        .collect();
    if target.system_value && keys.last().map(String::as_str) == Some("value") {
        keys.pop();
    }
    keys
}

/// Nest `value` under `keys`, merging sibling discriminators into one object.
/// A segment the slice subtree marks `array` is wrapped in an array, and
/// later siblings join that same item, so `coding.code` + `coding.system` on
/// a repeating `coding` compiles to `{coding: [{code, system}]}` rather than
/// an object an instance array can never match (#3402). A segment whose
/// shape the differential does not mark stays an object; slice matching then
/// treats one array item as enough.
///
/// When a later discriminator's path overlaps one already placed, objects
/// (and the first items of one-item arrays) are deep-merged. Two leaves that
/// differ, or a descent into a scalar that is not this primitive's own
/// value, still return `None` (#3748).
fn insert_nested(
    node: &super::tree::Node,
    map: &mut Map<String, Value>,
    keys: &[&str],
    value: Value,
) -> Option<()> {
    let (last, init) = keys.split_last().expect("non-empty key path");
    let mut current_node = Some(node);
    let mut current = map;
    for (i, key) in init.iter().enumerate() {
        current_node = current_node.and_then(|n| n.children.get(*key));
        let repeats = current_node.is_some_and(|n| n.schema.array == Some(true));
        let nested = current.entry((*key).to_string()).or_insert_with(|| {
            let object = Value::Object(Map::new());
            if repeats {
                Value::Array(vec![object])
            } else {
                object
            }
        });
        let slot = if repeats {
            nested.as_array_mut().and_then(|items| items.first_mut())
        } else {
            Some(nested)
        }?;
        if let Value::Object(obj) = slot {
            current = obj;
            continue;
        }
        // A primitive already placed at this segment: a remaining `.value`
        // child that repeats the same constant is the same JSON value.
        let remaining_is_value = init[i + 1..].is_empty() && *last == "value";
        if remaining_is_value {
            let merged = merge_values(slot, &value)?;
            *slot = merged;
            return Some(());
        }
        return None;
    }
    let leaf = current_node.and_then(|n| n.children.get(*last));
    let repeats = leaf.is_some_and(|n| n.schema.array == Some(true));
    let value = if repeats && !value.is_array() {
        Value::Array(vec![value])
    } else {
        value
    };
    if let Some(existing) = current.get(*last) {
        let merged = merge_values(existing, &value)?;
        current.insert((*last).to_string(), merged);
        return Some(());
    }
    current.insert((*last).to_string(), value);
    Some(())
}

/// `{ "value": X }` is a snapshot's name for a primitive's System.value
/// child; JSON on the wire is just `X`.
fn as_json_primitive(v: &Value) -> Option<&Value> {
    match v {
        Value::Object(map) if map.len() == 1 => map.get("value").filter(|inner| {
            matches!(
                inner,
                Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
            )
        }),
        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => Some(v),
        _ => None,
    }
}

/// Combine two constants at the same JSON location. Objects merge key-wise;
/// one-item arrays merge their first items. `None` where two leaves differ.
fn merge_values(a: &Value, b: &Value) -> Option<Value> {
    if a == b {
        return Some(a.clone());
    }
    if let (Some(pa), Some(pb)) = (as_json_primitive(a), as_json_primitive(b)) {
        return (pa == pb).then(|| pa.clone());
    }
    match (a, b) {
        (Value::Object(ma), Value::Object(mb)) => {
            let mut out = ma.clone();
            for (key, vb) in mb {
                if let Some(va) = out.get(key) {
                    out.insert(key.clone(), merge_values(va, vb)?);
                } else {
                    out.insert(key.clone(), vb.clone());
                }
            }
            Some(Value::Object(out))
        }
        (Value::Array(aa), Value::Array(ab)) if aa.len() == 1 && ab.len() == 1 => {
            Some(Value::Array(vec![merge_values(&aa[0], &ab[0])?]))
        }
        (Value::Array(aa), other) if aa.len() == 1 && !other.is_array() => {
            Some(Value::Array(vec![merge_values(&aa[0], other)?]))
        }
        (other, Value::Array(ab)) if ab.len() == 1 && !other.is_array() => {
            Some(Value::Array(vec![merge_values(other, &ab[0])?]))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discriminator(type_: &str, path: &str) -> EdDiscriminator {
        EdDiscriminator {
            type_: type_.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn discriminator_summary_lists_type_and_path() {
        let summary = discriminator_summary(&[
            discriminator("value", "system"),
            discriminator("exists", "use"),
        ]);
        assert_eq!(summary, r#""value@system", "exists@use""#);
    }

    #[test]
    fn discriminator_summary_is_cut_whatever_the_discriminators_hold() {
        let limit = crate::converter::MAX_MESSAGE_CHARS;
        let long_path = discriminator_summary(&[discriminator("value", &"é(".repeat(500_000))]);
        assert_eq!(long_path.chars().count(), limit + 1);
        assert!(long_path.starts_with("\"value@é("), "{long_path}");

        let many: Vec<EdDiscriminator> = (0..100_000)
            .map(|n| discriminator("value", &format!("p{n}")))
            .collect();
        assert_eq!(discriminator_summary(&many).chars().count(), limit + 1);
    }

    #[test]
    fn merge_values_combines_objects_and_one_item_arrays() {
        assert_eq!(
            merge_values(
                &json!({ "coding": [{ "code": "MR" }] }),
                &json!({ "coding": [{ "system": "http://s" }] })
            ),
            Some(json!({ "coding": [{ "code": "MR", "system": "http://s" }] }))
        );
        assert_eq!(
            merge_values(&json!("X"), &json!({ "value": "X" })),
            Some(json!("X"))
        );
        assert_eq!(
            merge_values(&json!({ "value": "X" }), &json!("X")),
            Some(json!("X"))
        );
        assert_eq!(merge_values(&json!("X"), &json!("Y")), None);
        assert_eq!(
            merge_values(&json!({ "code": "SS" }), &json!({ "code": "MR" })),
            None
        );
    }
}
