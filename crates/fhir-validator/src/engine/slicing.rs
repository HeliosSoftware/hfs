//! Array slicing: the mark/sweep pass.
//!
//! For every slicing-bearing schema in the element's set:
//! - **mark**: match each array item against each slice's pattern
//!   (`_.isMatch`-style partial deep equality), counting matches per slice;
//! - items matched by at least one slice **with a schema** are validated
//!   once, cooperatively, against the element set extended with *all* their
//!   matched slice schemas (the reference validator validates once per
//!   matched slice against `elset ∪ that slice`, and then re-validates every
//!   item in the plain pass — duplicating base-set errors; we consume
//!   matched items instead, which is indistinguishable on the conformance
//!   suite and saner on real resources);
//! - an item that matches more than one independent slice of one slicing is
//!   reported at the item's path. A reslice and its parent are one match.
//!   That slicing's schemas are not applied to the item, so it is not judged
//!   against both slices' `fixed` values. A `profile` match counts toward
//!   that report only when conformance is shown: structure, required
//!   bindings the terminology can judge, and invariants when an evaluator
//!   is set. A fit the terminology or the invariants cannot judge is
//!   counted in the slice, so `max` still applies, and is not evidence of
//!   ambiguity. A slice whose membership stayed unknown is not held to its
//!   `min` (#3404);
//! - **sweep**: `rules: closed` (with `@default` absorption) and
//!   `rules: openAtEnd` violations, `ordered` violations, then per-slice
//!   `min`/`max` cardinality in slice declaration order.
//!
//! Divergences from the reference validator (which implements only pattern
//! matching + cardinality): `closed`/`openAtEnd`/`ordered`/`@default` are
//! enforced (pinned by `tests/fixtures/extended/slicing_rules.json`), and a
//! `max: 0` prohibited slice is enforced (the reference skips falsy bounds).
//!
//! Match types: `pattern` (partial deep equality), `type` (the type a choice
//! key names, `valueQuantity`, else a type inferred from the JSON shape),
//! `profile` (meta.profile claim, compared without `|version`, or a value of
//! the profile's type that conforms to the profile: structure, required
//! bindings, and invariants. A binding or invariant that cannot be judged
//! leaves the match inferred and the slice undecided. A profile the
//! resolver does not know leaves the slice undecided, as below; one it
//! resolves at another version is applied and reported once per walk),
//! `binding` (coded value
//! equals the match payload when it is an inline code; a ValueSet canonical
//! is expanded against `slice_terminology`, the embedded core pack when
//! `slice_binding_version` is set, or answers gathered from
//! `slice_terminology_provider`; a value set that source cannot
//! judge leaves the slice undecided: its `min` and the `closed` /
//! `openAtEnd` rules are not enforced for the items concerned),
//! `exists` (presence/absence of each `{path, exists}` entry, with
//! `{extension: url}` path steps and choice-key prefixes), `extension`
//! (a `{url, pattern | extension}` chain matched against extension arrays
//! by containment), and `all` (AND of nested matchers). `resolve-ref` follows
//! a Reference against the instance (`contained`, Bundle `entry.resource`)
//! plus any prefetched `resolution_resources`. The engine does not hit storage.
//! A slice with no `match` matches nothing unless the slice schema itself
//! carries `pattern`/`fixed`. While a slicing has such a slice, an item no
//! slice matched may belong to it, so the `closed` and `openAtEnd` rules
//! report the item as a warning rather than an error, and `@default` does
//! not absorb it (#3724).

use super::errors::{self, ErrorKind, Severity};
use super::walk::{
    Conformance, SchemaSet, WalkCtx, add_schemas_to_set, conforms_to, is_slice_match, validate_node,
};
use crate::resolver::strip_canonical_version;
use crate::schema::{FhirSchema, Match, Slice, Slicing, kind};
use indexmap::IndexMap;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

/// The reserved slice name that absorbs unmatched items in closed slicing.
const DEFAULT_SLICE: &str = "@default";

struct LayerMark {
    slicing: Slicing,
    /// Matched-item count per slice, in declaration order.
    counters: IndexMap<String, u64>,
    /// For each array item, the slice names it matched (declaration order).
    item_matches: Vec<Vec<String>>,
    /// The subset of `item_matches` the matcher decided. Left out are the
    /// `profile` matches whose conformance could not be judged and, when the
    /// item matched several slices, those on a claim the item does not live
    /// up to. Such an item is not known to belong to the slice, so the match
    /// is no evidence that the item is in two slices (#3404).
    decided_matches: Vec<Vec<String>>,
    /// Slices some item could be neither put in nor kept out of: a `binding`
    /// matcher whose value set the terminology source cannot judge, or a
    /// `profile` match whose bindings or invariants could not be judged.
    /// Their `min` is not enforced.
    undecided_slices: HashSet<String>,
    /// Items left out of a slice only because it was undecided. The
    /// `closed` and `openAtEnd` rules do not report them.
    undecided_items: Vec<bool>,
    /// Slices the engine can never put an item in (see [`can_never_match`]).
    /// While there is one, an item no slice matched may belong to it: the
    /// `closed` and `openAtEnd` rules report such an item as a warning,
    /// and `@default` does not absorb it (#3724).
    matchless: Vec<String>,
}

/// A slice the engine can never put an item in: no matcher, and no
/// `pattern`/`fixed` on its schema to fall back on (a constraining slice
/// gets no such fallback). The converter leaves a slice like this when it
/// cannot translate the discriminator. A reslice is not one: its items also
/// belong to its parent.
fn can_never_match(name: &str, slice: &Slice) -> bool {
    if name == DEFAULT_SLICE || slice.match_.is_some() || slice.reslice.is_some() {
        return false;
    }
    slice.slice_is_constraining == Some(true)
        || slice
            .schema
            .as_ref()
            .is_none_or(|schema| schema.pattern.is_none() && schema.fixed.is_none())
}

/// Report an item a `closed` or `openAtEnd` rule leaves outside every slice:
/// an error, or a warning when a slice nothing can match may hold it.
fn report_unmatched(ctx: &mut WalkCtx<'_>, index: usize, rule: &str, mark: &LayerMark) {
    ctx.path.push_index(index);
    if mark.matchless.is_empty() {
        let message = match rule {
            "closed" => errors::msg_slice_closed_unmatched(),
            _ => errors::msg_slice_open_at_end(),
        };
        ctx.error(ErrorKind::SliceUnmatched, message);
    } else {
        let matchless: Vec<&str> = mark.matchless.iter().map(String::as_str).collect();
        let message = errors::msg_slice_unmatched_unjudged(rule, &matchless);
        ctx.error_with_severity(ErrorKind::SliceUnmatched, message, Severity::Warning);
    }
    ctx.path.pop();
}

/// Run the slicing pass over an array element. Returns the indices of items
/// that were already fully validated (consumed) here.
///
/// `sidecar` is the parallel `_name` array when the element is a primitive:
/// in JSON a primitive item's `id` and `extension` live there, at the same
/// index, so the `extension` and `exists` matchers read them from it (#3974).
pub(super) fn validate_slices(
    ctx: &mut WalkCtx<'_>,
    elset: &SchemaSet,
    items: &[Value],
    sidecar: Option<&[Value]>,
) -> HashSet<usize> {
    let slicings: Vec<Slicing> = elset.schemas().filter_map(|s| s.slicing.clone()).collect();
    if slicings.is_empty() {
        return HashSet::new();
    }

    // ---- mark ----
    let mut marks: Vec<LayerMark> = Vec::with_capacity(slicings.len());
    for slicing in slicings {
        let mut counters: IndexMap<String, u64> =
            slicing.slices.keys().map(|k| (k.clone(), 0)).collect();
        let mut item_matches: Vec<Vec<String>> = vec![Vec::new(); items.len()];
        let mut decided_matches: Vec<Vec<String>> = vec![Vec::new(); items.len()];
        let mut undecided_slices: HashSet<String> = HashSet::new();
        let mut undecided_items: Vec<bool> = vec![false; items.len()];
        for (index, item) in items.iter().enumerate() {
            let item = SliceItem {
                value: item,
                element: sidecar.and_then(|side| side.get(index)),
            };
            for (name, slice) in &slicing.slices {
                if name == DEFAULT_SLICE {
                    continue;
                }
                ctx.slice_undecided.set(false);
                ctx.slice_inferred.set(false);
                if slice_matches_with_reslice(ctx, &slicing, slice, item) {
                    *counters.get_mut(name).expect("counter exists") += 1;
                    item_matches[index].push(name.clone());
                    if !ctx.slice_inferred.get() {
                        decided_matches[index].push(name.clone());
                    }
                    if ctx.slice_undecided.get() {
                        // Counted, since nothing rules it out, but its
                        // slice's `min` cannot be held against the item.
                        undecided_slices.insert(name.clone());
                    }
                } else if ctx.slice_undecided.get() {
                    undecided_slices.insert(name.clone());
                    undecided_items[index] = true;
                }
            }
            // Before two matches are called ambiguous, check the claims
            // behind them: a false or unconfirmed claim is not evidence
            // the item is in two slices.
            let decided = &mut decided_matches[index];
            if decided.len() > 1 {
                ctx.verify_claims.set(true);
                decided.retain(|name| {
                    ctx.slice_inferred.set(false);
                    slice_matches_with_reslice(ctx, &slicing, &slicing.slices[name], item)
                        && !ctx.slice_inferred.get()
                });
                ctx.verify_claims.set(false);
            }
        }
        let matchless: Vec<String> = slicing
            .slices
            .iter()
            .filter(|(name, slice)| can_never_match(name, slice))
            .map(|(name, _)| name.clone())
            .collect();
        // `@default` (closed slicing only) absorbs items no other slice
        // matched; count them so its own min/max can apply. With a slice
        // nothing can match, an unmatched item may be that slice's, so the
        // count is unknown and `@default`'s `min` is not enforced.
        if slicing.slices.contains_key(DEFAULT_SLICE) && slicing.rules.as_deref() == Some("closed")
        {
            if matchless.is_empty() {
                let absorbed = item_matches
                    .iter()
                    .zip(&undecided_items)
                    .filter(|(m, undecided)| m.is_empty() && !**undecided)
                    .count() as u64;
                *counters.get_mut(DEFAULT_SLICE).expect("counter exists") = absorbed;
            } else {
                undecided_slices.insert(DEFAULT_SLICE.to_string());
            }
        }
        marks.push(LayerMark {
            slicing,
            counters,
            item_matches,
            decided_matches,
            undecided_slices,
            undecided_items,
            matchless,
        });
    }

    // ---- validate matched items (item order), consuming them ----
    let mut consumed: HashSet<usize> = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        let mut slice_schemas: Vec<(String, Arc<crate::schema::FhirSchema>)> = Vec::new();
        let mut reported = false;
        for mark in &marks {
            let independent = independent_matches(&mark.slicing, &mark.decided_matches[index]);
            if independent.len() > 1 {
                if !reported {
                    ctx.path.push_index(index);
                    reported = true;
                }
                ctx.error(
                    ErrorKind::SliceAmbiguous,
                    errors::msg_slice_ambiguous(&independent),
                );
                // Do not apply this slicing's schemas: the item cannot
                // belong to both, and applying both reports each slice's
                // fixed values against the other.
                continue;
            }
            for name in &mark.item_matches[index] {
                if let Some(schema) = &mark.slicing.slices[name].schema {
                    slice_schemas.push((name.clone(), Arc::clone(schema)));
                }
            }
        }
        if reported {
            ctx.path.pop();
        }
        if slice_schemas.is_empty() {
            continue;
        }
        let mut extended = elset.clone();
        for (name, schema) in &slice_schemas {
            add_schemas_to_set(ctx, &mut extended, Arc::clone(schema), name);
        }
        ctx.path.push_index(index);
        validate_node(ctx, &extended, item);
        ctx.path.pop();
        consumed.insert(index);
    }

    // ---- sweep: rules, order, cardinality (per layer, elset order) ----
    for mark in &marks {
        let rules = mark.slicing.rules.as_deref().unwrap_or("open");

        if rules == "closed" {
            let default_slice = mark.slicing.slices.get(DEFAULT_SLICE);
            for (index, item) in items.iter().enumerate() {
                if !mark.item_matches[index].is_empty() || mark.undecided_items[index] {
                    continue;
                }
                match default_slice {
                    // An item that may belong to a slice nothing can match is
                    // not known to be `@default`'s, so its schema is not
                    // applied; the item is reported instead.
                    Some(Slice {
                        schema: Some(schema),
                        ..
                    }) if mark.matchless.is_empty() => {
                        let mut extended = elset.clone();
                        add_schemas_to_set(ctx, &mut extended, Arc::clone(schema), DEFAULT_SLICE);
                        ctx.path.push_index(index);
                        validate_node(ctx, &extended, item);
                        ctx.path.pop();
                        consumed.insert(index);
                    }
                    Some(_) if mark.matchless.is_empty() => {
                        // @default without a schema: absorbed, nothing extra
                        // to check; the plain pass still validates the item.
                    }
                    _ => report_unmatched(ctx, index, rules, mark),
                }
            }
        } else if rules == "openAtEnd"
            && let Some(last_matched) = mark.item_matches.iter().rposition(|m| !m.is_empty())
        {
            for (index, matches) in mark.item_matches.iter().enumerate().take(last_matched) {
                if matches.is_empty() && !mark.undecided_items[index] {
                    report_unmatched(ctx, index, rules, mark);
                }
            }
        }

        if mark.slicing.ordered == Some(true) {
            let mut max_order_seen: Option<u64> = None;
            for (index, matches) in mark.item_matches.iter().enumerate() {
                let Some(first) = matches.first() else {
                    continue;
                };
                let Some(order) = mark.slicing.slices[first].order else {
                    continue;
                };
                if let Some(seen) = max_order_seen
                    && order < seen
                {
                    ctx.path.push_index(index);
                    ctx.error(ErrorKind::SliceOrder, errors::msg_slice_order(first));
                    ctx.path.pop();
                }
                max_order_seen = Some(max_order_seen.unwrap_or(0).max(order));
            }
        }

        for (name, slice) in &mark.slicing.slices {
            let found = mark.counters[name];
            if let Some(min) = slice.min
                && min > 0
                && found < min
                && !mark.undecided_slices.contains(name)
            {
                ctx.error(
                    ErrorKind::SliceCardinality,
                    errors::msg_slice_min(min, found),
                );
            }
            // Unlike the reference validator (which skips falsy bounds),
            // `max: 0` — a prohibited slice, a real FHIR pattern — is
            // enforced.
            if let Some(max) = slice.max
                && found > max
            {
                ctx.error(
                    ErrorKind::SliceCardinality,
                    errors::msg_slice_max(max, found),
                );
            }
        }
    }

    consumed
}

/// Matched slices that are not merely the parent of another match.
///
/// A reslice also matches its parent, so `mrn` and `mrn/primary` are one
/// membership. Two siblings, or two children of one parent, are not.
fn independent_matches<'a>(slicing: &Slicing, matched: &'a [String]) -> Vec<&'a str> {
    matched
        .iter()
        .map(String::as_str)
        .filter(|name| {
            !matched
                .iter()
                .any(|other| is_reslice_of(slicing, other, name))
        })
        .collect()
}

/// Is `descendant` a reslice of `ancestor`, directly or through further
/// reslices?
fn is_reslice_of(slicing: &Slicing, descendant: &str, ancestor: &str) -> bool {
    let mut current = descendant;
    for _ in 0..slicing.slices.len() {
        let Some(parent) = slicing
            .slices
            .get(current)
            .and_then(|slice| slice.reslice.as_deref())
        else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        if parent == current {
            return false;
        }
        current = parent;
    }
    false
}

/// Reslice-aware match: a child slice `parent/child` only matches when the
/// parent slice also matches the item. A constraining slice with no matcher of
/// its own matches nothing; it does not inherit one. The converter relies on
/// this and drops `min` from any slice that can never match.
fn slice_matches_with_reslice(
    ctx: &WalkCtx<'_>,
    slicing: &Slicing,
    slice: &Slice,
    item: SliceItem<'_>,
) -> bool {
    if let Some(parent) = &slice.reslice {
        let Some(parent_slice) = slicing.slices.get(parent) else {
            return false;
        };
        if !slice_matches_ctx(ctx, parent_slice, item) {
            return false;
        }
        // Child may add its own matcher on top of the parent.
        if slice.match_.is_some() {
            return slice_matches_ctx(ctx, slice, item);
        }
        return true;
    }
    if slice.match_.is_none() && slice.slice_is_constraining == Some(true) {
        // No inheritance from a same-named slice on a parent schema.
        return false;
    }
    slice_matches_ctx(ctx, slice, item)
}

/// Editor and tests: match without a walk context (no profile-schema lookup,
/// no `resolve-ref`).
pub(crate) fn slice_matches(slice: &Slice, item: &Value) -> bool {
    slice_matches_opt(
        None,
        slice,
        SliceItem {
            value: item,
            element: None,
        },
    )
}

fn slice_matches_ctx(ctx: &WalkCtx<'_>, slice: &Slice, item: SliceItem<'_>) -> bool {
    slice_matches_opt(Some(ctx), slice, item)
}

/// One item of a sliced array, with the `_name` sidecar entry at its index
/// when the element is a primitive.
#[derive(Clone, Copy)]
struct SliceItem<'a> {
    value: &'a Value,
    element: Option<&'a Value>,
}

impl<'a> SliceItem<'a> {
    /// Where the item's Element part (`id`, `extension`) lives: the item
    /// itself when it is an object, else its sidecar entry. A primitive
    /// with no sidecar entry has none (`null`).
    fn element_part(self) -> &'a Value {
        if self.value.is_object() {
            self.value
        } else {
            self.element.unwrap_or(&Value::Null)
        }
    }
}

/// Does an item belong to a slice?
///
/// A missing `match` (constraining slice) matches nothing unless the slice
/// schema carries `pattern`/`fixed`. A `match` with no `value` matches
/// everything (lodash `_.isMatch` semantics for an empty source). `type_`
/// defaults to `pattern` when absent.
fn slice_matches_opt(ctx: Option<&WalkCtx<'_>>, slice: &Slice, slice_item: SliceItem<'_>) -> bool {
    let item = slice_item.value;
    if let Some(match_) = &slice.match_ {
        let resolve_ref = match_.resolve_ref == Some(true);
        let Some(value) = match_.value.as_ref() else {
            return true;
        };
        return match match_.type_.as_deref().unwrap_or("pattern") {
            // value and pattern discriminators both compile to this matcher.
            // is_slice_match, not is_partial_match: a path through a repeating
            // element matches when one array item does (#3402).
            "pattern" => is_slice_match(item, value),
            "type" => typed_match(
                ctx,
                slice_item,
                value,
                resolve_ref,
                type_leaf,
                Reached::Direct,
            ),
            "profile" => typed_match(
                ctx,
                slice_item,
                value,
                resolve_ref,
                profile_leaf,
                Reached::Direct,
            ),
            "binding" => typed_match(
                ctx,
                slice_item,
                value,
                resolve_ref,
                binding_leaf,
                Reached::Direct,
            ),
            "exists" => exists_matches(slice_item, value),
            "extension" => extension_matches(slice_item.element_part(), value),
            "all" => all_matches(ctx, value, slice_item),
            _ => false,
        };
    }
    if let Some(schema) = &slice.schema {
        if let Some(pattern) = &schema.pattern {
            return is_slice_match(item, pattern);
        }
        if let Some(fixed) = &schema.fixed {
            return is_slice_match(item, fixed);
        }
    }
    false
}

/// How a typed matcher reached the value it is testing.
#[derive(Clone, Copy)]
enum Reached<'a> {
    /// The sliced item itself, or a resolved reference target.
    Direct,
    /// Under the key the matcher names.
    Key(&'a str),
    /// Under a choice key the matcher names by its stem (`value` reaching
    /// `valueQuantity`): the suffix (`Quantity`).
    ChoiceSuffix(&'a str),
}

type Leaf = fn(Option<&WalkCtx<'_>>, &Value, &str, Reached<'_>) -> bool;

/// A choice key names its type, so that decides where it is available:
/// `valueQuantity` is a Quantity whatever properties it carries. Elsewhere
/// the type is inferred from the JSON shape.
fn type_leaf(
    _ctx: Option<&WalkCtx<'_>>,
    item: &Value,
    expected: &str,
    reached: Reached<'_>,
) -> bool {
    match reached {
        Reached::ChoiceSuffix(suffix) => return is_capitalized(suffix, expected),
        Reached::Key(key) => {
            if let Some(stem_len) = key.len().checked_sub(expected.len())
                && stem_len > 0
                && key.is_char_boundary(stem_len)
                && is_capitalized(&key[stem_len..], expected)
                && key[..stem_len]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_lowercase() || c.is_ascii_digit())
            {
                return true;
            }
        }
        Reached::Direct => {}
    }
    json_fhir_types(item).iter().any(|t| t == expected)
}

/// Is `suffix` the type code `type_code` as a choice key spells it
/// (`String` for `string`, `Quantity` for `Quantity`)?
fn is_capitalized(suffix: &str, type_code: &str) -> bool {
    let mut suffix_chars = suffix.chars();
    let mut code_chars = type_code.chars();
    match (suffix_chars.next(), code_chars.next()) {
        (Some(s), Some(c)) => {
            s.is_uppercase()
                && s.to_lowercase().eq(c.to_lowercase())
                && suffix_chars.as_str() == code_chars.as_str()
        }
        _ => false,
    }
}

fn profile_leaf(
    ctx: Option<&WalkCtx<'_>>,
    item: &Value,
    expected: &str,
    reached: Reached<'_>,
) -> bool {
    profile_matches(ctx, item, expected, reached)
}

fn binding_leaf(ctx: Option<&WalkCtx<'_>>, item: &Value, expected: &str, _: Reached<'_>) -> bool {
    binding_matches(ctx, item, expected)
}

fn all_matches(ctx: Option<&WalkCtx<'_>>, spec: &Value, item: SliceItem<'_>) -> bool {
    let Some(parts) = spec.as_array() else {
        return false;
    };
    if parts.is_empty() {
        return false;
    }
    parts.iter().all(|part| {
        let Ok(nested) = serde_json::from_value::<Match>(part.clone()) else {
            return false;
        };
        slice_matches_opt(
            ctx,
            &Slice {
                match_: Some(nested),
                min: None,
                max: None,
                order: None,
                reslice: None,
                slice_is_constraining: None,
                schema: None,
            },
            item,
        )
    })
}

/// Walk a converter-nested expected value (`{resource: "Patient"}`) or a
/// `$this` scalar. `resolve-ref` runs at the focused leaf against the instance
/// graph plus any prefetched `resolution_resources`.
///
/// `item` carries the `_name` sidecar entry of a primitive along the walk, so
/// an `extension('url')` step reads a primitive's extensions from where JSON
/// keeps them: the sliced item's own (`given` / `_given`), or those of a
/// primitive the path went through (`family.extension('url')`, read from
/// `_family`).
fn typed_match(
    ctx: Option<&WalkCtx<'_>>,
    item: SliceItem<'_>,
    expected: &Value,
    resolve_ref: bool,
    leaf: Leaf,
    reached: Reached<'_>,
) -> bool {
    match expected {
        // Several candidates (`Reference(Patient | Group)`): any one will do.
        Value::Array(options) => options
            .iter()
            .any(|option| typed_match(ctx, item, option, resolve_ref, leaf, reached)),
        Value::String(want) => {
            if resolve_ref {
                let Some(ctx) = ctx else {
                    return false;
                };
                return local_resolve(ctx.root, ctx.resolution_resources, item.value)
                    .is_some_and(|resolved| leaf(Some(ctx), resolved, want, Reached::Direct));
            }
            leaf(ctx, item.value, want, reached)
        }
        Value::Object(map) => map.iter().all(|(key, nested)| {
            // `extension('url')`: the converter's spelling of an extension
            // step. Any extension with that url satisfying the rest will do.
            if let Some(url) = extension_step(key) {
                return item
                    .element_part()
                    .get("extension")
                    .and_then(Value::as_array)
                    .is_some_and(|exts| {
                        exts.iter()
                            .filter(|e| e.get("url").and_then(Value::as_str) == Some(url))
                            .any(|e| {
                                let e = SliceItem {
                                    value: e,
                                    element: None,
                                };
                                typed_match(ctx, e, nested, resolve_ref, leaf, Reached::Direct)
                            })
                    });
            }
            let Some(child) = focus_child(item.value, key) else {
                return false;
            };
            let reached = child.reached;
            let step = |value: &Value, element: Option<&Value>| {
                typed_match(
                    ctx,
                    SliceItem { value, element },
                    nested,
                    resolve_ref,
                    leaf,
                    reached,
                )
            };
            match (child.value, child.sidecar) {
                // A type/profile/binding path through a repeating element: one
                // item satisfying the nested expectation is enough, same as a
                // pattern discriminator (#3402). A primitive array's sidecar
                // is parallel to it, index for index.
                (Some(Value::Array(items)), sidecar) => items
                    .iter()
                    .enumerate()
                    .any(|(index, el)| step(el, sidecar.and_then(|side| side.get(index)))),
                (Some(value), sidecar) => step(value, sidecar),
                // A primitive with no value, only its Element part
                // (`_family` without `family`). There is nothing for a leaf to
                // judge, but a further step can still read its extensions.
                (None, Some(sidecar)) if nested.is_object() => match sidecar {
                    Value::Array(sides) => sides.iter().any(|side| step(&Value::Null, Some(side))),
                    side => step(&Value::Null, Some(side)),
                },
                (None, _) => false,
            }
        }),
        _ => false,
    }
}

/// `extension('http://x')` → `Some("http://x")`. No element is named like
/// this, so it cannot collide with a plain key.
fn extension_step(key: &str) -> Option<&str> {
    key.strip_prefix("extension('")?.strip_suffix("')")
}

/// What a typed matcher finds under one key of its path.
struct Focus<'a> {
    /// The value under the key, absent for a primitive that has only its
    /// Element part.
    value: Option<&'a Value>,
    /// The `_key` sibling: a primitive's Element part (`id`, `extension`),
    /// or the parallel array of them when the element repeats.
    sidecar: Option<&'a Value>,
    reached: Reached<'a>,
}

/// The child of `item` a matcher key names: the key itself, or a choice key
/// it is the stem of (`value` reaching `valueQuantity`), each with its `_key`
/// sidecar. A primitive present only as its sidecar is found too.
fn focus_child<'a>(item: &'a Value, key: &'a str) -> Option<Focus<'a>> {
    let map = item.as_object()?;
    let value = map.get(key);
    let sidecar = map.get(&format!("_{key}"));
    if value.is_some() || sidecar.is_some() {
        return Some(Focus {
            value,
            sidecar,
            reached: Reached::Key(key),
        });
    }
    let choice_suffix = |name: &'a str| {
        let suffix = name.strip_prefix(key)?;
        suffix
            .chars()
            .next()
            .is_some_and(char::is_uppercase)
            .then_some(suffix)
    };
    map.iter()
        .find_map(|(k, v)| {
            let suffix = choice_suffix(k)?;
            Some(Focus {
                value: Some(v),
                sidecar: map.get(&format!("_{k}")),
                reached: Reached::ChoiceSuffix(suffix),
            })
        })
        .or_else(|| {
            map.iter().find_map(|(k, v)| {
                let suffix = choice_suffix(k.strip_prefix('_')?)?;
                Some(Focus {
                    value: None,
                    sidecar: Some(v),
                    reached: Reached::ChoiceSuffix(suffix),
                })
            })
        })
}

/// Resolve a Reference (or reference string) against `root` plus `extra`:
/// `contained` resources, Bundle `entry.resource` (plus their contained),
/// and any caller-prefetched store resources. No I/O.
fn local_resolve<'a>(root: &'a Value, extra: &'a [Value], node: &Value) -> Option<&'a Value> {
    let reference = node
        .as_str()
        .or_else(|| node.get("reference").and_then(Value::as_str))?;
    in_scope_resources(root, extra)
        .into_iter()
        .find(|c| reference_hits(reference, c))
}

fn in_scope_resources<'a>(root: &'a Value, extra: &'a [Value]) -> Vec<&'a Value> {
    let mut out = Vec::new();
    push_resource_tree(&mut out, root);
    if root.get("resourceType").and_then(Value::as_str) == Some("Bundle")
        && let Some(entries) = root.get("entry").and_then(Value::as_array)
    {
        for entry in entries {
            if let Some(resource) = entry.get("resource") {
                push_resource_tree(&mut out, resource);
            }
        }
    }
    for resource in extra {
        push_resource_tree(&mut out, resource);
    }
    out
}

fn push_resource_tree<'a>(out: &mut Vec<&'a Value>, resource: &'a Value) {
    if resource.get("resourceType").is_some() {
        out.push(resource);
    }
    if let Some(contained) = resource.get("contained").and_then(Value::as_array) {
        for child in contained {
            if child.get("resourceType").is_some() {
                out.push(child);
            }
        }
    }
}

fn reference_hits(reference: &str, candidate: &Value) -> bool {
    let rt = candidate.get("resourceType").and_then(Value::as_str);
    let id = candidate.get("id").and_then(Value::as_str);
    if let Some(frag) = reference.strip_prefix('#') {
        return id == Some(frag);
    }
    if !reference.contains('/') {
        return id == Some(reference);
    }
    let tail = reference.rsplit('/').next().unwrap_or(reference);
    let type_id = reference
        .rsplit('/')
        .nth(1)
        .map(|t| (t, tail))
        .filter(|(t, _)| !t.is_empty() && t.chars().next().is_some_and(char::is_uppercase));
    if let Some((ty, id_part)) = type_id {
        return rt == Some(ty) && id == Some(id_part);
    }
    false
}

/// `exists` matcher: every `{path, exists}` entry must hold on the item.
/// An empty path tests the item itself; any other path starts at its
/// Element part, which for a primitive is the sidecar entry.
fn exists_matches(item: SliceItem<'_>, spec: &Value) -> bool {
    let Some(entries) = spec.as_array() else {
        return false;
    };
    entries.iter().all(|entry| {
        let expected = entry.get("exists").and_then(Value::as_bool).unwrap_or(true);
        entry
            .get("path")
            .and_then(Value::as_array)
            .is_some_and(|path| {
                let start = if path.is_empty() {
                    item.value
                } else {
                    item.element_part()
                };
                path_exists(start, path) == expected
            })
    })
}

/// Walk one exists-path over instance JSON. Steps are element keys (with a
/// choice-prefix fallback: `value` also reaches `valueQuantity`) or
/// `{extension: url}` selections; arrays fan out existentially.
fn path_exists(current: &Value, segs: &[Value]) -> bool {
    let Some(seg) = segs.first() else {
        return !current.is_null();
    };
    let rest = &segs[1..];
    match current {
        Value::Array(items) => items.iter().any(|item| path_exists(item, segs)),
        Value::Object(map) => {
            if let Some(key) = seg.as_str() {
                if map.get(key).is_some_and(|v| path_exists(v, rest)) {
                    return true;
                }
                map.iter().any(|(k, v)| {
                    k.strip_prefix(key)
                        .and_then(|s| s.chars().next())
                        .is_some_and(char::is_uppercase)
                        && path_exists(v, rest)
                })
            } else if let Some(url) = seg.get("extension").and_then(Value::as_str) {
                map.get("extension")
                    .and_then(Value::as_array)
                    .is_some_and(|exts| {
                        exts.iter().any(|e| {
                            e.get("url").and_then(Value::as_str) == Some(url)
                                && path_exists(e, rest)
                        })
                    })
            } else {
                false
            }
        }
        _ => false,
    }
}

/// `extension` matcher: some element of the item's `extension` array has the
/// matcher's `url` and satisfies its `pattern` (partial match) or its nested
/// `extension` matcher (chained complex extensions).
fn extension_matches(item: &Value, matcher: &Value) -> bool {
    let Some(url) = matcher.get("url").and_then(Value::as_str) else {
        return false;
    };
    let Some(exts) = item.get("extension").and_then(Value::as_array) else {
        return false;
    };
    exts.iter().any(|e| {
        if e.get("url").and_then(Value::as_str) != Some(url) {
            return false;
        }
        if let Some(nested) = matcher.get("extension") {
            return extension_matches(e, nested);
        }
        match matcher.get("pattern") {
            Some(pattern) => is_slice_match(e, pattern),
            None => true,
        }
    })
}

/// Infer FHIR type codes from a JSON value (resourceType, primitives, Coding).
///
/// For an object this is a guess from the properties present, used only
/// where no choice key names the type. `id` and `extension` say nothing: any
/// element may carry them.
fn json_fhir_types(item: &Value) -> Vec<String> {
    match item {
        Value::String(_) => vec![
            "string".into(),
            "uri".into(),
            "url".into(),
            "canonical".into(),
            "code".into(),
            "id".into(),
            "markdown".into(),
            "oid".into(),
            "uuid".into(),
            "base64Binary".into(),
            "date".into(),
            "dateTime".into(),
            "instant".into(),
            "time".into(),
        ],
        Value::Bool(_) => vec!["boolean".into()],
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                vec![
                    "integer".into(),
                    "positiveInt".into(),
                    "unsignedInt".into(),
                    "decimal".into(),
                ]
            } else {
                vec!["decimal".into()]
            }
        }
        Value::Object(map) => {
            if let Some(rt) = map.get("resourceType").and_then(Value::as_str) {
                return vec![rt.to_string()];
            }
            let only = |allowed: &[&str]| {
                map.keys()
                    .all(|k| k == "id" || k == "extension" || allowed.contains(&k.as_str()))
            };
            // A Quantity's `value` is a number; a UCUM-coded one also carries
            // `system` and `code`, so this comes before Coding. (An
            // Identifier's `value` is a string.)
            if map.get("value").is_some_and(Value::is_number)
                || map.contains_key("unit")
                || map.contains_key("comparator")
            {
                return vec!["Quantity".into()];
            }
            if map.contains_key("coding") || (map.contains_key("text") && only(&["text"])) {
                return vec!["CodeableConcept".into()];
            }
            if map.contains_key("reference") || map.contains_key("identifier") {
                return vec!["Reference".into()];
            }
            if (map.contains_key("system") || map.contains_key("code"))
                && only(&["system", "version", "code", "display", "userSelected"])
            {
                return vec!["Coding".into()];
            }
            if map.contains_key("url") {
                return vec!["Extension".into()];
            }
            Vec::new()
        }
        Value::Array(_) | Value::Null => Vec::new(),
    }
}

fn profile_matches(
    ctx: Option<&WalkCtx<'_>>,
    item: &Value,
    profile: &str,
    reached: Reached<'_>,
) -> bool {
    // Claims and urls are compared without their `|version`, the way the
    // resolver looks canonicals up.
    let bare = strip_canonical_version(profile);
    if let Some(profiles) = item
        .get("meta")
        .and_then(|m| m.get("profile"))
        .and_then(Value::as_array)
        && profiles
            .iter()
            .filter_map(Value::as_str)
            .any(|p| strip_canonical_version(p) == bare)
    {
        if let Some(ctx) = ctx
            && ctx.verify_claims.get()
            && !ctx.resolver.resolve(profile).is_some_and(|schema| {
                conforms_to(ctx, schema, profile, item) == Conformance::Conforms
            })
        {
            // The claim is false or cannot be confirmed, or its profile is
            // not loaded to tell.
            ctx.slice_inferred.set(true);
        }
        return true;
    }
    // Extension slices: match by url when the profile canonical is the
    // extension URL (common IG pattern).
    if let Some(url) = item.get("url").and_then(Value::as_str)
        && strip_canonical_version(url) == bare
    {
        return true;
    }
    // Resolvable profile: the item has to be of the profile's type, and, when
    // the profile constrains that type, validate against it with no error.
    // Two profiles of one resource type are told apart that way; the type
    // alone would put every Observation in every Observation slice.
    let Some(ctx) = ctx else {
        return false;
    };
    let Some(schema) = ctx.resolver.resolve(profile) else {
        // A profile that is not loaded says nothing about the item: it is
        // neither in the slice nor known to be outside it.
        ctx.slice_undecided.set(true);
        return false;
    };
    ctx.note_version(profile, &schema);
    if !profile_type_fits(&schema, item, reached) {
        return false;
    }
    if schema.derivation.as_deref() != Some("constraint") {
        return true;
    }
    match conforms_to(ctx, schema, profile, item) {
        Conformance::Conforms => true,
        Conformance::DoesNot => false,
        Conformance::Unknown => {
            // Nothing checked rules the profile out, but its bindings or
            // invariants were not judged, and those can be all that tells
            // two profiles of one type apart. The item is not ruled out of
            // the slice, and not known to be in it either.
            ctx.slice_undecided.set(true);
            ctx.slice_inferred.set(true);
            true
        }
    }
}

/// Is `item` of the type the profile `schema` constrains?
///
/// A resource names its type in `resourceType`. A data type value reached
/// through a choice key (`valueQuantity`) has the type the key names. Any
/// other data type value sits in an element with one declared type, which is
/// where the converter took the profile from (`type.profile`), so a data type
/// profile is of its type there. Guessing the type from the JSON shape would
/// read a Quantity with only `system` and `code` as a Coding (#3978); the
/// guess is left for schemas whose kind is unknown.
fn profile_type_fits(schema: &FhirSchema, item: &Value, reached: Reached<'_>) -> bool {
    if let Some(resource_type) = item.get("resourceType").and_then(Value::as_str) {
        return schema.type_.as_deref() == Some(resource_type)
            || schema.name.as_deref() == Some(resource_type);
    }
    let Some(ty) = schema.type_.as_deref() else {
        return false;
    };
    if let Reached::ChoiceSuffix(suffix) = reached {
        return is_capitalized(suffix, ty);
    }
    match schema.kind.as_deref() {
        Some(kind::COMPLEX_TYPE | kind::PRIMITIVE_TYPE) => true,
        _ => json_fhir_types(item).iter().any(|t| t == ty),
    }
}

/// A ValueSet canonical (`http://…`, `https://…`, `urn:oid:…`) as opposed to an
/// inline code. A code may itself contain `/` (`mg/dL`), so that is no test.
fn is_canonical(needle: &str) -> bool {
    needle.starts_with("http://") || needle.starts_with("https://") || needle.starts_with("urn:")
}

/// Binding discriminator: an inline code matches Coding / code / CodeableConcept
/// as before. A ValueSet canonical expands against the walk's offline
/// terminology; otherwise only a literal URL on the instance matches
/// (extended-fixture contract).
fn binding_matches(ctx: Option<&WalkCtx<'_>>, item: &Value, needle: &str) -> bool {
    if is_canonical(needle) {
        // `None`: the source has no opinion on this value set (one an IG
        // defines, or one that needs a terminology server). The item is then
        // neither in the slice nor known to be outside it.
        let mut unjudged = false;
        if let Some(ctx) = ctx
            && ctx.has_terminology()
            && let Some(coded) = crate::effects::coded_value(item, None)
            && carries_a_code(&coded)
        {
            match ctx.member(needle, &coded) {
                Some(true) => return true,
                Some(false) => {}
                None => unjudged = true,
            }
        }
        if item.as_str() == Some(needle)
            || item.get("system").and_then(Value::as_str) == Some(needle)
        {
            return true;
        }
        if let Some(coding) = item.get("coding").and_then(Value::as_array)
            && coding
                .iter()
                .any(|c| c.get("system").and_then(Value::as_str) == Some(needle))
        {
            return true;
        }
        if unjudged && let Some(ctx) = ctx {
            ctx.slice_undecided.set(true);
        }
        return false;
    }
    match item {
        Value::String(s) => s == needle,
        Value::Object(map) => {
            if map.get("code").and_then(Value::as_str) == Some(needle) {
                return true;
            }
            if let Some(coding) = map.get("coding").and_then(Value::as_array) {
                return coding
                    .iter()
                    .any(|c| c.get("code").and_then(Value::as_str) == Some(needle));
            }
            false
        }
        _ => false,
    }
}

/// Does the coded value name a code at all? One that does not (a
/// CodeableConcept with only `text`) is in no value set, whichever it is.
pub(super) fn carries_a_code(coded: &crate::effects::CodedValue) -> bool {
    use crate::effects::CodedValue;
    let has_code = |coding: &Value| coding.get("code").and_then(Value::as_str).is_some();
    match coded {
        CodedValue::Code(_) => true,
        CodedValue::Coding(coding) => has_code(coding),
        CodedValue::CodeableConcept(concept) => concept
            .get("coding")
            .and_then(Value::as_array)
            .is_some_and(|codings| codings.iter().any(has_code)),
    }
}

#[cfg(test)]
mod slice_match_tests {
    use super::*;
    use serde_json::json;

    fn slice(v: serde_json::Value) -> Slice {
        serde_json::from_value(v).expect("slice")
    }

    #[test]
    fn an_explicit_match_value_is_a_partial_match() {
        let s = slice(json!({ "match": { "type": "pattern", "value": { "system": "http://x" } } }));
        assert!(slice_matches(
            &s,
            &json!({ "system": "http://x", "value": "1" })
        ));
        assert!(!slice_matches(&s, &json!({ "system": "http://y" })));
    }

    fn data_type_profile(ty: &str) -> FhirSchema {
        FhirSchema {
            kind: Some(kind::COMPLEX_TYPE.to_string()),
            type_: Some(ty.to_string()),
            ..Default::default()
        }
    }

    /// #3978: a Quantity with only `system` and `code` looks like a Coding.
    /// In an element declared Quantity it is a Quantity all the same.
    #[test]
    fn a_data_type_profile_takes_its_declared_type_not_the_json_shape() {
        let quantity = data_type_profile("Quantity");
        let ucum_only = json!({ "system": "http://unitsofmeasure.org", "code": "mg" });
        assert!(profile_type_fits(&quantity, &ucum_only, Reached::Direct));
        assert!(profile_type_fits(
            &quantity,
            &ucum_only,
            Reached::Key("low")
        ));
        assert!(profile_type_fits(
            &quantity,
            &ucum_only,
            Reached::ChoiceSuffix("Quantity")
        ));
    }

    #[test]
    fn a_choice_key_decides_the_type_of_a_data_type_value() {
        let quantity = data_type_profile("Quantity");
        // `valueCoding` is a Coding even when it could pass for a Quantity.
        assert!(!profile_type_fits(
            &quantity,
            &json!({ "system": "http://unitsofmeasure.org", "code": "mg" }),
            Reached::ChoiceSuffix("Coding")
        ));
        assert!(!profile_type_fits(
            &quantity,
            &json!("5 mg"),
            Reached::ChoiceSuffix("String")
        ));
    }

    #[test]
    fn a_resource_profile_needs_the_resource_type() {
        let patient = FhirSchema {
            kind: Some(kind::RESOURCE.to_string()),
            type_: Some("Patient".to_string()),
            ..Default::default()
        };
        assert!(profile_type_fits(
            &patient,
            &json!({ "resourceType": "Patient" }),
            Reached::Direct
        ));
        assert!(!profile_type_fits(
            &patient,
            &json!({ "resourceType": "Group" }),
            Reached::Direct
        ));
        assert!(!profile_type_fits(
            &patient,
            &json!({ "reference": "Patient/1" }),
            Reached::Key("subject")
        ));
        // A data type profile does not take a resource either.
        assert!(!profile_type_fits(
            &data_type_profile("Quantity"),
            &json!({ "resourceType": "Patient" }),
            Reached::Direct
        ));
    }

    #[test]
    fn a_match_without_a_value_matches_everything() {
        let s = slice(json!({ "match": { "type": "pattern" } }));
        assert!(slice_matches(&s, &json!({ "anything": true })));
    }

    #[test]
    fn a_schema_pattern_stands_in_for_the_match() {
        let s = slice(json!({ "schema": { "pattern": { "system": "http://x" } } }));
        assert!(slice_matches(&s, &json!({ "system": "http://x" })));
        assert!(!slice_matches(&s, &json!({ "system": "http://y" })));
    }

    #[test]
    fn a_schema_fixed_stands_in_for_the_match() {
        let s = slice(json!({ "schema": { "fixed": { "system": "http://x" } } }));
        assert!(slice_matches(&s, &json!({ "system": "http://x" })));
    }

    #[test]
    fn no_discriminator_at_all_matches_nothing() {
        let s = slice(json!({ "min": 1 }));
        assert!(!slice_matches(&s, &json!({ "system": "http://x" })));
    }

    #[test]
    fn a_schema_with_neither_pattern_nor_fixed_matches_nothing() {
        let s = slice(json!({ "schema": { "type": "Identifier" } }));
        assert!(!slice_matches(&s, &json!({ "system": "http://x" })));
    }

    #[test]
    fn type_matcher_walks_a_nested_discriminator_path() {
        let s = slice(json!({
            "match": { "type": "type", "value": { "valueQuantity": "Quantity" } }
        }));
        assert!(slice_matches(
            &s,
            &json!({ "valueQuantity": { "value": 1.0, "unit": "mg" } })
        ));
        assert!(!slice_matches(
            &s,
            &json!({ "valueCodeableConcept": { "text": "x" } })
        ));
    }

    #[test]
    fn a_typed_matcher_selects_extensions_by_url() {
        let s = slice(json!({
            "match": { "type": "type", "value": { "extension('http://x/e')": {
                "valueString": "string"
            } } }
        }));
        let item = |ext: serde_json::Value| json!({ "extension": [ext] });
        assert!(slice_matches(
            &s,
            &item(json!({ "url": "http://x/e", "valueString": "a" }))
        ));
        assert!(!slice_matches(
            &s,
            &item(json!({ "url": "http://x/f", "valueString": "a" }))
        ));
        assert!(!slice_matches(
            &s,
            &item(json!({ "url": "http://x/e", "valueBoolean": true }))
        ));
        // Not read as the item's own `valueString`.
        assert!(!slice_matches(&s, &json!({ "valueString": "a" })));
    }

    #[test]
    fn a_typed_matcher_reads_a_primitive_childs_extensions_from_its_sidecar() {
        let s = slice(json!({
            "match": { "type": "type", "value": { "given": { "extension('http://x/e')": {
                "valueString": "string"
            } } } }
        }));
        let ext = json!({ "extension": [{ "url": "http://x/e", "valueString": "a" }] });
        // A repeating primitive: the sidecar is parallel, index for index.
        assert!(slice_matches(
            &s,
            &json!({ "given": ["Al", "Bo"], "_given": [null, ext.clone()] })
        ));
        // Only the Element part, no value.
        assert!(slice_matches(&s, &json!({ "_given": [ext] })));
        assert!(!slice_matches(&s, &json!({ "given": ["Al", "Bo"] })));
        assert!(!slice_matches(
            &s,
            &json!({ "given": ["Al"], "_given": [{ "id": "g" }] })
        ));
    }

    #[test]
    fn exists_matcher_requires_the_nominated_path() {
        let s = slice(json!({
            "match": { "type": "exists", "value": [{ "path": ["value"], "exists": true }] }
        }));
        assert!(slice_matches(&s, &json!({ "value": 1 })));
        assert!(!slice_matches(&s, &json!({ "code": "x" })));
    }

    #[test]
    fn local_resolve_hits_contained_and_skips_the_store() {
        let root = json!({
            "resourceType": "Observation",
            "contained": [{ "resourceType": "Patient", "id": "p1" }]
        });
        let resolved = local_resolve(&root, &[], &json!({ "reference": "#p1" }));
        assert_eq!(resolved.unwrap()["resourceType"], "Patient");
        assert!(local_resolve(&root, &[], &json!({ "reference": "Patient/missing" })).is_none());
    }

    #[test]
    fn local_resolve_hits_prefetched_store_resources() {
        let root = json!({
            "resourceType": "Observation",
            "subject": { "reference": "Patient/p1" }
        });
        let extra = json!({ "resourceType": "Patient", "id": "p1", "name": [{"family": "A"}] });
        let resolved = local_resolve(
            &root,
            std::slice::from_ref(&extra),
            &json!({ "reference": "Patient/p1" }),
        );
        assert_eq!(resolved.unwrap()["name"][0]["family"], "A");
        assert!(local_resolve(&root, &[], &json!({ "reference": "Patient/p1" })).is_none());
    }

    #[test]
    fn resolve_ref_without_context_matches_nothing() {
        let s = slice(json!({
            "match": {
                "type": "type",
                "value": "Patient",
                "resolve-ref": true
            }
        }));
        assert!(!slice_matches(&s, &json!({ "reference": "#p1" })));
    }

    #[test]
    fn all_matcher_ands_nested_discriminators() {
        let s = slice(json!({
            "match": {
                "type": "all",
                "value": [
                    { "type": "type", "value": "Coding" },
                    { "type": "pattern", "value": { "system": "http://x" } }
                ]
            }
        }));
        assert!(slice_matches(
            &s,
            &json!({ "system": "http://x", "code": "a" })
        ));
        assert!(!slice_matches(
            &s,
            &json!({ "system": "http://y", "code": "a" })
        ));
        assert!(!slice_matches(&s, &json!({ "reference": "Patient/1" })));
    }

    #[test]
    fn a_type_or_profile_array_matches_when_any_candidate_does() {
        let by_type = slice(json!({
            "match": { "type": "type", "value": ["Patient", "Group"] }
        }));
        assert!(slice_matches(&by_type, &json!({ "resourceType": "Group" })));
        assert!(!slice_matches(
            &by_type,
            &json!({ "resourceType": "Device" })
        ));

        let by_profile = slice(json!({
            "match": { "type": "profile", "value": ["http://a", "http://b"] }
        }));
        assert!(slice_matches(
            &by_profile,
            &json!({ "meta": { "profile": ["http://b"] } })
        ));
        assert!(!slice_matches(
            &by_profile,
            &json!({ "meta": { "profile": ["http://c"] } })
        ));

        // Nested under a path, the array still reads as any-of at the leaf.
        let nested = slice(json!({
            "match": { "type": "type", "value": { "resource": ["Patient", "Group"] } }
        }));
        assert!(slice_matches(
            &nested,
            &json!({ "resource": { "resourceType": "Group" } })
        ));
        assert!(!slice_matches(&nested, &json!({ "resource": {} })));
    }

    #[test]
    fn a_binding_code_containing_a_slash_is_still_a_code() {
        // `mg/dL` is a code, not a ValueSet canonical.
        let s = slice(json!({ "match": { "type": "binding", "value": "mg/dL" } }));
        assert!(slice_matches(&s, &json!({ "code": "mg/dL" })));
        assert!(!slice_matches(&s, &json!({ "code": "mg" })));
    }

    #[test]
    fn a_urn_value_set_is_a_canonical_not_a_code() {
        let s = slice(json!({
            "match": { "type": "binding", "value": "urn:oid:2.16.840.1.113883.1.11.1" }
        }));
        // Read as a canonical, so the literal-URL contract applies: an instance
        // carrying it matches. Read as an inline code, it never could.
        assert!(slice_matches(
            &s,
            &json!({ "system": "urn:oid:2.16.840.1.113883.1.11.1", "code": "x" })
        ));
        assert!(!slice_matches(&s, &json!({ "code": "x" })));
    }

    #[test]
    fn binding_canonical_expands_when_version_is_set() {
        use crate::engine::{ErrorKind, ValidationOptions, Validator};
        use crate::resolver::SchemaRegistry;
        use crate::schema::FhirSchema;
        use helios_fhir::FhirVersion;
        use std::sync::Arc;

        let primitive = json!({ "kind": "primitive-type" });
        let schema: FhirSchema = serde_json::from_value(json!({
            "kind": "resource",
            "type": "Obs",
            "elements": {
                "resourceType": { "type": "string" },
                "category": {
                    "array": true,
                    "elements": {
                        "system": { "type": "uri" },
                        "code": { "type": "code" }
                    },
                    "slicing": {
                        "slices": {
                            "fromVs": {
                                "match": {
                                    "type": "binding",
                                    "value": "http://hl7.org/fhir/ValueSet/observation-category"
                                },
                                "min": 1
                            }
                        }
                    }
                }
            }
        }))
        .unwrap();
        let mut registry = SchemaRegistry::new();
        registry.insert_named("Obs", schema);
        registry.insert_named("string", serde_json::from_value(primitive.clone()).unwrap());
        registry.insert_named("uri", serde_json::from_value(primitive.clone()).unwrap());
        registry.insert_named("code", serde_json::from_value(primitive).unwrap());
        let validator = Validator::new(Arc::new(registry));
        let resource = json!({
            "resourceType": "Obs",
            "category": [{
                "system": "http://terminology.hl7.org/CodeSystem/observation-category",
                "code": "laboratory"
            }]
        });
        let without = validator.validate_sync(&resource, &ValidationOptions::default());
        assert!(
            without
                .errors
                .iter()
                .any(|e| e.kind == ErrorKind::SliceCardinality),
            "no expansion → slice inactive: {:?}",
            without.errors
        );
        let with = validator.validate_sync(
            &resource,
            &ValidationOptions {
                slice_binding_version: Some(FhirVersion::R4),
                ..Default::default()
            },
        );
        assert!(
            with.errors.is_empty(),
            "core terminology must match laboratory: {:?}",
            with.errors
        );
    }

    #[test]
    fn resolve_ref_slice_matches_prefetched_store_target() {
        use crate::engine::{ErrorKind, ValidationOptions, Validator};
        use crate::resolver::SchemaRegistry;
        use crate::schema::FhirSchema;
        use std::sync::Arc;

        let primitive = json!({ "kind": "primitive-type" });
        let schema: FhirSchema = serde_json::from_value(json!({
            "kind": "resource",
            "type": "Obs",
            "elements": {
                "resourceType": { "type": "string" },
                "focus": {
                    "array": true,
                    "elements": {
                        "reference": { "type": "string" }
                    },
                    "slicing": {
                        "slices": {
                            "patient": {
                                "match": {
                                    "type": "type",
                                    "value": "Patient",
                                    "resolve-ref": true
                                },
                                "min": 1
                            }
                        }
                    }
                }
            }
        }))
        .unwrap();
        let mut registry = SchemaRegistry::new();
        registry.insert_named("Obs", schema);
        registry.insert_named("string", serde_json::from_value(primitive).unwrap());
        let validator = Validator::new(Arc::new(registry));
        let resource = json!({
            "resourceType": "Obs",
            "focus": [{ "reference": "Patient/p1" }]
        });
        let without = validator.validate_sync(&resource, &ValidationOptions::default());
        assert!(
            without
                .errors
                .iter()
                .any(|e| e.kind == ErrorKind::SliceCardinality),
            "unresolved Patient/p1 must not match the slice: {:?}",
            without.errors
        );
        let with = validator.validate_sync(
            &resource,
            &ValidationOptions {
                resolution_resources: vec![json!({
                    "resourceType": "Patient",
                    "id": "p1"
                })],
                ..Default::default()
            },
        );
        assert!(
            with.errors.is_empty(),
            "prefetched Patient/p1 must match resolve-ref: {:?}",
            with.errors
        );
    }
}
