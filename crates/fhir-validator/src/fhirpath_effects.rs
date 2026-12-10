//! FHIRPath-backed [`ConstraintEvaluator`] (feature `fhirpath`).
//!
//! Per resource: the raw JSON is parsed **once** into the typed
//! `helios_fhir` model (the `crates/sof` pattern) — helios-fhirpath
//! evaluates against typed resources, not raw JSON. Each constraint is then
//! evaluated in two phases: for a constraint attached below the root, the
//! validator path is resolved against the resource to obtain the focused
//! nodes (see `resolve_focus`: a walk by reference where the path allows
//! it, so the cost of a constraint does not depend on the size of the
//! arrays above its node); the invariant is then evaluated once per node
//! (as `$this`) and each result is coerced on its own:
//!
//! ```text
//! path Patient.contact.0, expr "name.exists() or telecom.exists()"
//!   → focus contact[0], then evaluate the invariant on each focused node
//! ```
//!
//! Outcomes aggregate as: any node failed → failed; else any node raised
//! an evaluation error → evaluation failed; else any node not evaluable →
//! not evaluable; else passed. An absent node (no focused
//! nodes) passes. Root-attached constraints evaluate as-is, so root and
//! nested constraints share one coercion rule. (Splicing the invariant into
//! `path.all(expr)` does not: `all()` counts a per-node empty result as
//! `false`, which made R4 `ref-1` fail every display-only Reference —
//! #2171.)
//!
//! Result coercion (FHIRPath 5.1.1 / FHIR invariant semantics): empty →
//! pass; a single boolean → itself; several results → evaluation failed
//! (how many there are is up to the data); a single non-boolean → not
//! evaluable (surfaced as a warning issue by the effects layer). An error
//! the evaluator raises is an evaluation failure, reported by the effects
//! layer at the constraint's severity, unless it is one no resource could
//! avoid (see `evaluation_error`) or the invariant is one the core
//! specification publishes with a defective expression (see
//! `DEFECTIVE_AS_PUBLISHED`). Note the JS
//! reference validator fails on empty — a known bug there, upstream
//! fixtures don't pin it.
//!
//! Parsed expression ASTs are memoized per evaluator instance — core
//! invariants repeat across every resource of a type. The memo is a
//! least-recently-used cache bounded by entry count and by total expression
//! bytes; expressions are parsed outside its lock.
//!
//! An evaluator may carry a time budget for one resource's constraints
//! ([`FhirPathConstraintEvaluator::with_time_budget`]); constraints it does
//! not reach, and the one it was evaluating when the budget ran out, are
//! reported as not evaluated, never as passed or failed.
//!
//! Known limitation (documented in the plan): helios-fhirpath resolves
//! `%resource`/`%rootResource` to the root resource, so constraints that
//! depend on nested-resource `%resource` semantics may misfire; and
//! `%context` resolves to the root rather than the focused node.

use crate::effects::{ConstraintEvaluator, ConstraintOutcome, DeferredConstraint};
use helios_fhir::{FhirResource, FhirVersion};
use helios_fhirpath::{EvaluationContext, EvaluationError, EvaluationResult};
use serde_json::Value;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

type Ast = Arc<helios_fhirpath::parser::Expression>;

/// Evaluates invariants with helios-fhirpath. Cheap to construct; hold one
/// per service for the lifetime of the process to benefit from the AST
/// cache.
#[derive(Default)]
pub struct FhirPathConstraintEvaluator {
    /// Parse cache of invariant expressions, keyed by their text. Focus
    /// paths are not cached: they carry the array indices of the resource
    /// being validated (`contact[3]`), so every caller could add entries.
    asts: Mutex<AstCache>,
    /// See [`FhirPathConstraintEvaluator::with_time_budget`].
    time_budget: Option<Duration>,
}

/// The most invariant ASTs the cache keeps. Past it the least recently used
/// entry makes room for a new one, so stored tenant profiles with ever more
/// distinct invariants can neither grow the cache without bound nor keep the
/// core invariants out of it.
const MAX_CACHED_ASTS: usize = 4096;

/// The longest expression, in bytes, whose AST is cached. A longer one is
/// parsed for each evaluation. The longest invariant in the core packs is
/// about 1 KiB.
const MAX_CACHED_EXPRESSION_BYTES: usize = 8 * 1024;

/// The most expression text, in bytes, the cache keeps across all entries.
/// The core packs of all four FHIR versions together carry under 64 KiB.
const MAX_CACHED_TOTAL_BYTES: usize = 1024 * 1024;

/// Least-recently-used cache of parsed invariants, bounded by entry count
/// ([`MAX_CACHED_ASTS`]) and by the summed length of its keys
/// ([`MAX_CACHED_TOTAL_BYTES`]).
struct AstCache {
    entries: lru::LruCache<String, Ast>,
    /// Summed byte length of the keys in `entries`.
    bytes: usize,
}

impl Default for AstCache {
    fn default() -> Self {
        Self {
            entries: lru::LruCache::new(
                NonZeroUsize::new(MAX_CACHED_ASTS).expect("MAX_CACHED_ASTS is not zero"),
            ),
            bytes: 0,
        }
    }
}

impl AstCache {
    /// The cached AST for `expression`, marking it most recently used.
    fn get(&mut self, expression: &str) -> Option<Ast> {
        self.entries.get(expression).cloned()
    }

    /// Keep `ast` for `expression`, evicting least recently used entries
    /// until both bounds hold. An expression longer than
    /// [`MAX_CACHED_EXPRESSION_BYTES`] is not kept.
    fn insert(&mut self, expression: &str, ast: Ast) {
        if expression.len() > MAX_CACHED_EXPRESSION_BYTES {
            return;
        }
        self.bytes += expression.len();
        if let Some((displaced, _)) = self.entries.push(expression.to_string(), ast) {
            self.bytes -= displaced.len();
        }
        while self.bytes > MAX_CACHED_TOTAL_BYTES {
            match self.entries.pop_lru() {
                Some((evicted, _)) => self.bytes -= evicted.len(),
                None => break,
            }
        }
    }
}

impl FhirPathConstraintEvaluator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bound the time one resource's constraints may take (`None`, the
    /// default, is no bound). The clock starts when the resource is handed
    /// over and is read before each constraint: once it is past `budget`
    /// the remaining constraints are not evaluated and come back as
    /// [`ConstraintOutcome::BudgetExhausted`]. The end of the budget is also
    /// the deadline of each FHIRPath evaluation
    /// (`helios_fhirpath::with_evaluation_deadline`), so a constraint that
    /// is running when the budget ends is stopped (#3764) and comes back the
    /// same way. The evaluator reads the clock as it charges steps: one long
    /// step, and loading the resource, can run past the budget.
    pub fn with_time_budget(mut self, budget: Option<Duration>) -> Self {
        self.time_budget = budget;
        self
    }
}

impl ConstraintEvaluator for FhirPathConstraintEvaluator {
    fn evaluate_all(
        &self,
        resource: &Value,
        version: FhirVersion,
        constraints: &[DeferredConstraint<'_>],
    ) -> Vec<ConstraintOutcome> {
        let started = Instant::now();
        let typed = match parse_typed(resource, version) {
            Ok(t) => t,
            Err(e) => {
                // No constraint can run. The structural walk usually has
                // an error for whatever the typed model refused, but that is
                // not relied on: the effects layer reports this as an error
                // of its own.
                let detail = format!("resource does not parse into the typed model: {e}");
                return constraints
                    .iter()
                    .map(|_| ConstraintOutcome::ResourceNotLoaded(detail.clone()))
                    .collect();
            }
        };
        let context = EvaluationContext::new(vec![typed]);

        // An overflowing deadline is no deadline: the budget is still read
        // between constraints.
        let deadline = self
            .time_budget
            .and_then(|budget| started.checked_add(budget));
        let mut outcomes = Vec::with_capacity(constraints.len());
        let mut cut_off = None;
        helios_fhirpath::with_evaluation_deadline(deadline, || {
            for c in constraints {
                if let Some(budget) = self.time_budget
                    && started.elapsed() >= budget
                {
                    cut_off = Some(String::new());
                    break;
                }
                match self.evaluate_one(c.path, c.expression, &context) {
                    ConstraintOutcome::BudgetExhausted(detail) => {
                        cut_off = Some(detail);
                        break;
                    }
                    outcome => outcomes.push(outcome),
                }
            }
        });
        if let Some(evaluator_detail) = cut_off {
            // Without a budget of its own the evaluator was stopped by a
            // deadline its caller set.
            let detail = match self.time_budget {
                Some(budget) => format!(
                    "the time budget for one resource's constraints ({} ms) ran out",
                    budget.as_millis()
                ),
                None => evaluator_detail,
            };
            outcomes.resize(
                constraints.len(),
                ConstraintOutcome::BudgetExhausted(detail),
            );
        }
        outcomes
    }
}

impl FhirPathConstraintEvaluator {
    fn evaluate_one(
        &self,
        path: &str,
        expression: &str,
        context: &EvaluationContext,
    ) -> ConstraintOutcome {
        match self.evaluate_as_written(path, expression, context) {
            // The error comes from the published expression, not from what
            // the author of the resource chose: see the list.
            ConstraintOutcome::EvaluationFailed(detail)
                if DEFECTIVE_AS_PUBLISHED.contains(&expression) =>
            {
                ConstraintOutcome::NotEvaluable(format!(
                    "{detail} (the expression is defective as published)"
                ))
            }
            outcome => outcome,
        }
    }

    fn evaluate_as_written(
        &self,
        path: &str,
        expression: &str,
        context: &EvaluationContext,
    ) -> ConstraintOutcome {
        let invariant = match self.parse(expression) {
            Ok(ast) => ast,
            Err(outcome) => return outcome,
        };
        let Some(relative) = relative_path(path) else {
            return match helios_fhirpath::evaluator::evaluate(&invariant, context, None) {
                Ok(result) => coerce(result),
                Err(e) => evaluation_error(&e),
            };
        };

        // Phase 1: the focused nodes. Phase 2: the invariant per node.
        let focus = match resolve_focus(path, &relative, context) {
            Ok(focus) => focus,
            Err(outcome) => return outcome,
        };
        let nodes = focus.nodes();

        let mut outcome = ConstraintOutcome::Passed;
        for node in nodes {
            let node_outcome =
                match helios_fhirpath::evaluator::evaluate(&invariant, context, Some(node)) {
                    Ok(result) => coerce(result),
                    Err(e) => evaluation_error(&e),
                };
            match node_outcome {
                ConstraintOutcome::Failed => return ConstraintOutcome::Failed,
                // Past the deadline no further node can be evaluated.
                ConstraintOutcome::BudgetExhausted(detail) => {
                    return ConstraintOutcome::BudgetExhausted(detail);
                }
                ConstraintOutcome::Passed => {}
                ConstraintOutcome::EvaluationFailed(detail) => {
                    if !matches!(outcome, ConstraintOutcome::EvaluationFailed(_)) {
                        outcome = ConstraintOutcome::EvaluationFailed(detail);
                    }
                }
                // Neither `coerce` nor `evaluation_error` produces the last one.
                ConstraintOutcome::NotEvaluable(detail)
                | ConstraintOutcome::ResourceNotLoaded(detail) => {
                    if outcome == ConstraintOutcome::Passed {
                        outcome = ConstraintOutcome::NotEvaluable(detail);
                    }
                }
            }
        }
        outcome
    }

    /// The AST cache. A poisoned lock is recovered: the cache is only ever
    /// touched through [`AstCache`]'s methods, which do not leave it half
    /// updated.
    fn cache(&self) -> MutexGuard<'_, AstCache> {
        self.asts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Parse (or reuse) the AST for `expression`. The lock is held for the
    /// lookup and for the insert, never while parsing, so cache misses on
    /// different threads parse concurrently.
    fn parse(&self, expression: &str) -> Result<Ast, ConstraintOutcome> {
        if let Some(ast) = self.cache().get(expression) {
            return Ok(ast);
        }
        match helios_fhirpath::parse_expression(expression) {
            Ok(ast) => {
                let ast = Arc::new(ast);
                self.cache().insert(expression, Arc::clone(&ast));
                Ok(ast)
            }
            Err(e) => Err(ConstraintOutcome::NotEvaluable(format!("parse error: {e}"))),
        }
    }
}

/// The result of resolving a constraint's focus path: borrowed from the
/// converted resource when the path could be walked directly, owned when it
/// had to be evaluated as FHIRPath.
enum Focus<'a> {
    Borrowed(&'a EvaluationResult),
    Owned(EvaluationResult),
}

impl Focus<'_> {
    /// The focused nodes: the items of a collection, nothing for an empty
    /// result, else the single value.
    fn nodes(&self) -> &[EvaluationResult] {
        let result = match self {
            Focus::Borrowed(result) => *result,
            Focus::Owned(result) => result,
        };
        match result {
            EvaluationResult::Collection { items, .. } => items,
            EvaluationResult::Empty => &[],
            single => std::slice::from_ref(single),
        }
    }
}

/// Resolve the focus of a constraint attached at the dotted validator `path`
/// (`relative` is the same path rendered as FHIRPath, see [`relative_path`]).
///
/// The path is walked through the already converted resource
/// (`context.this`) by reference: a name step reads a key of an object, an
/// index step an item of a collection. That is what evaluating the path as
/// FHIRPath does for those two shapes, minus the copies: the evaluator
/// returns every member access by value, so `contact[17].telecom` evaluated
/// from the root copied the whole `contact` array to read one item of it, and
/// a resource with N constrained array items paid for N copies of the array
/// (#3207).
///
/// A step that is not one of those two shapes (a choice element addressed by
/// its base name, a name applied across a collection, an index into a single
/// value, a name FHIRPath would read as the resource's type) stops the walk,
/// and the rest of the path is evaluated as FHIRPath from the node reached so
/// far, so such paths keep their semantics and cost what the subtree under
/// that node costs, not what the resource costs.
fn resolve_focus<'a>(
    path: &str,
    relative: &str,
    context: &'a EvaluationContext,
) -> Result<Focus<'a>, ConstraintOutcome> {
    let Some(root) = context.this.as_deref() else {
        return evaluate_focus(relative, context, None);
    };

    let mut node = root;
    for (position, segment) in path.split('.').skip(1).enumerate() {
        let next = match (segment_index(segment), node) {
            (Some(index), EvaluationResult::Collection { items, .. }) => match items.get(index) {
                Some(item) => Some(item),
                // Past the end: FHIRPath indexing is empty, and so is
                // anything navigated from it.
                None => return Ok(Focus::Owned(EvaluationResult::Empty)),
            },
            (None, EvaluationResult::Object { map, .. })
                if position > 0 || !reads_as_type_name(segment, map) =>
            {
                map.get(segment)
            }
            _ => None,
        };
        match next {
            Some(next) => node = next,
            None if position == 0 => return evaluate_focus(relative, context, None),
            None => {
                let rest = remaining_path(path, position);
                return evaluate_focus(&rest, context, Some(node));
            }
        }
    }
    Ok(Focus::Borrowed(node))
}

/// Evaluate a focus path as FHIRPath, from `from` (`$this`) or from the
/// resource root.
fn evaluate_focus<'a>(
    expression: &str,
    context: &EvaluationContext,
    from: Option<&EvaluationResult>,
) -> Result<Focus<'a>, ConstraintOutcome> {
    let ast = helios_fhirpath::parse_expression(expression)
        .map_err(|e| ConstraintOutcome::NotEvaluable(format!("parse error: {e}")))?;
    helios_fhirpath::evaluator::evaluate(&ast, context, from)
        .map(Focus::Owned)
        .map_err(|e| {
            if e.is_deadline_exceeded() {
                ConstraintOutcome::BudgetExhausted(e.to_string())
            } else {
                ConstraintOutcome::NotEvaluable(format!("evaluation error: {e}"))
            }
        })
}

/// Whether FHIRPath would read `name`, as the first step of a path on the
/// resource `map`, as the resource's type (`Patient`, `Resource`) and not as
/// one of its elements. No FHIR element is named after its resource or
/// starts with a capital, so this only keeps the direct walk from disagreeing
/// with the evaluator on input the typed model would not produce.
fn reads_as_type_name(name: &str, map: &HashMap<String, EvaluationResult>) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        || matches!(
            map.get("resourceType"),
            Some(EvaluationResult::String(resource_type, ..))
                if name.eq_ignore_ascii_case(resource_type)
        )
}

/// A path segment that is an array index.
fn segment_index(segment: &str) -> Option<usize> {
    if segment.is_empty() || !segment.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // An index too large for `usize` is past the end of any collection.
    Some(segment.parse().unwrap_or(usize::MAX))
}

/// The segments of the dotted validator `path` from `position` on (counted
/// after the resource type), rendered as FHIRPath relative to the node the
/// walk reached: `$this[3].x` when the first of them is an index, since a
/// FHIRPath expression cannot start with an indexer.
fn remaining_path(path: &str, position: usize) -> String {
    let mut rest = String::new();
    for segment in path.split('.').skip(1 + position) {
        if segment_index(segment).is_some() {
            if rest.is_empty() {
                rest.push_str("$this");
            }
            rest.push('[');
            rest.push_str(segment);
            rest.push(']');
        } else {
            if !rest.is_empty() {
                rest.push('.');
            }
            rest.push_str(segment);
        }
    }
    rest
}

/// Render a dotted validator path as a FHIRPath relative to the resource
/// (`Patient.contact.0` → `contact[0]`); `None` for the root.
fn relative_path(path: &str) -> Option<String> {
    let mut relative = String::new();
    for segment in path.split('.').skip(1) {
        if segment.chars().all(|c| c.is_ascii_digit()) && !segment.is_empty() {
            relative.push('[');
            relative.push_str(segment);
            relative.push(']');
        } else {
            if !relative.is_empty() {
                relative.push('.');
            }
            relative.push_str(segment);
        }
    }
    (!relative.is_empty()).then_some(relative)
}

/// Invariants of the core specification whose expression, as published,
/// raises an evaluation error on valid resources. They stay not evaluable (a
/// warning), as they were before evaluation errors took the constraint's
/// severity: reported as errors they refuse valid writes in enforce mode.
///
/// Matched on the whole expression, so a profile's own invariant is never
/// exempt, and the corrected expression of a later FHIR version is not
/// either. `tests/constraint_corpus.rs` runs the invariants over the
/// specification's examples and fails when an entry here is no longer
/// needed, or when another invariant needs one. Making these evaluate is
/// #3163.
const DEFECTIVE_AS_PUBLISHED: &[&str] = &[
    // R4 dom-3: `as()` over every descendant of the resource. `as()` takes a
    // single item; R5 publishes the invariant with `ofType()`.
    "contained.where((('#'+id in (%resource.descendants().reference | %resource.descendants().as(canonical) | %resource.descendants().as(uri) | %resource.descendants().as(url))) or descendants().where(reference = '#').exists() or descendants().where(as(canonical) = '#').exists() or descendants().where(as(canonical) = '#').exists()).not()).trace('unmatched', id).empty()",
    // R4B dom-3: the same use of `as()`.
    "contained.where(((id.exists() and ('#'+id in (%resource.descendants().reference | %resource.descendants().as(canonical) | %resource.descendants().as(uri) | %resource.descendants().as(url)))) or descendants().where(reference = '#').exists() or descendants().where(as(canonical) = '#').exists() or descendants().where(as(uri) = '#').exists()).not()).trace('unmatched', id).empty()",
    // R4B sdf-24: `$this.length()` where `$this` is an ElementDefinition, not
    // a string; R5 publishes it as `$this.path.length()`.
    "element.where(type.code='Reference' and id.endsWith('.reference') and type.targetProfile.exists() and id.substring(0,$this.length()-10) in %context.element.where(type.code='CodeableReference').id).exists().not()",
];

/// The outcome for an error the evaluator raised on an invariant.
///
/// An unimplemented function, an undefined variable, a wrong argument count
/// and a failed terminology operation do not depend on the resource: the
/// expression is not evaluable. Every other error is one the resource's data
/// can cause (a function that needs a singleton over a repeated element,
/// arithmetic past its range, a division by zero) and is an evaluation
/// failure. An evaluation stopped at its deadline says nothing about the
/// constraint: the budget ran out.
fn evaluation_error(error: &EvaluationError) -> ConstraintOutcome {
    if error.is_deadline_exceeded() {
        return ConstraintOutcome::BudgetExhausted(error.to_string());
    }
    let detail = format!("evaluation error: {error}");
    let independent_of_data = matches!(
        error,
        EvaluationError::UnsupportedFunction(_)
            | EvaluationError::UndefinedVariable(_)
            | EvaluationError::InvalidArity(_)
    ) || error.is_terminology_error();
    if independent_of_data {
        ConstraintOutcome::NotEvaluable(detail)
    } else {
        ConstraintOutcome::EvaluationFailed(detail)
    }
}

/// FHIRPath 5.1.1 boolean coercion with FHIR invariant semantics.
fn coerce(result: EvaluationResult) -> ConstraintOutcome {
    match result {
        EvaluationResult::Empty => ConstraintOutcome::Passed,
        EvaluationResult::Boolean(b, ..) => {
            if b {
                ConstraintOutcome::Passed
            } else {
                ConstraintOutcome::Failed
            }
        }
        EvaluationResult::Collection { items, .. } => match items.as_slice() {
            [] => ConstraintOutcome::Passed,
            [EvaluationResult::Boolean(b, ..)] => {
                if *b {
                    ConstraintOutcome::Passed
                } else {
                    ConstraintOutcome::Failed
                }
            }
            [_] => ConstraintOutcome::NotEvaluable("single non-boolean result".to_string()),
            _ => ConstraintOutcome::EvaluationFailed("multiple results".to_string()),
        },
        _ => ConstraintOutcome::NotEvaluable("single non-boolean result".to_string()),
    }
}

/// Parse raw JSON into the version's typed model (`crates/sof` pattern).
fn parse_typed(resource: &Value, version: FhirVersion) -> Result<FhirResource, String> {
    match version {
        #[cfg(feature = "R4")]
        FhirVersion::R4 => serde_json::from_value::<helios_fhir::r4::Resource>(resource.clone())
            .map(|r| FhirResource::R4(Box::new(r)))
            .map_err(|e| e.to_string()),
        #[cfg(feature = "R4B")]
        FhirVersion::R4B => serde_json::from_value::<helios_fhir::r4b::Resource>(resource.clone())
            .map(|r| FhirResource::R4B(Box::new(r)))
            .map_err(|e| e.to_string()),
        #[cfg(feature = "R5")]
        FhirVersion::R5 => serde_json::from_value::<helios_fhir::r5::Resource>(resource.clone())
            .map(|r| FhirResource::R5(Box::new(r)))
            .map_err(|e| e.to_string()),
        #[cfg(feature = "R6")]
        FhirVersion::R6 => serde_json::from_value::<helios_fhir::r6::Resource>(resource.clone())
            .map(|r| FhirResource::R6(Box::new(r)))
            .map_err(|e| e.to_string()),
        #[allow(unreachable_patterns)]
        other => Err(format!(
            "FHIR version {other:?} not enabled in helios-fhir-validator"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::relative_path;

    #[cfg(feature = "R4")]
    #[test]
    fn focus_paths_do_not_grow_the_ast_cache_and_invariants_are_capped() {
        use super::{FhirPathConstraintEvaluator, MAX_CACHED_ASTS, parse_typed};
        use helios_fhir::FhirVersion;

        let contacts: Vec<_> = (0..50)
            .map(|i| serde_json::json!({"name": {"family": format!("c{i}")}}))
            .collect();
        let patient = serde_json::json!({"resourceType": "Patient", "contact": contacts});
        let typed = parse_typed(&patient, FhirVersion::R4).unwrap();
        let context = helios_fhirpath::EvaluationContext::new(vec![typed]);
        let evaluator = FhirPathConstraintEvaluator::new();

        for i in 0..50 {
            let outcome =
                evaluator.evaluate_one(&format!("Patient.contact.{i}"), "name.exists()", &context);
            assert_eq!(outcome, super::ConstraintOutcome::Passed, "contact {i}");
        }
        assert_eq!(
            evaluator.cache().entries.len(),
            1,
            "only the invariant is cached, not 50 focus paths"
        );

        for i in 0..MAX_CACHED_ASTS + 10 {
            let _ = evaluator.evaluate_one("Patient", &format!("{i} = {i}"), &context);
        }
        assert_eq!(evaluator.cache().entries.len(), MAX_CACHED_ASTS);
    }

    fn cached(evaluator: &super::FhirPathConstraintEvaluator, expression: &str) -> bool {
        evaluator.cache().entries.contains(expression)
    }

    fn key_bytes(evaluator: &super::FhirPathConstraintEvaluator) -> usize {
        let cache = evaluator.cache();
        let summed: usize = cache.entries.iter().map(|(key, _)| key.len()).sum();
        assert_eq!(cache.bytes, summed, "the byte count tracks the keys");
        summed
    }

    #[test]
    fn a_full_cache_evicts_the_least_recently_used_invariant() {
        use super::{AstCache, MAX_CACHED_ASTS};

        let ast = std::sync::Arc::new(helios_fhirpath::parse_expression("true").unwrap());
        let mut cache = AstCache::default();
        cache.insert("name.exists()", std::sync::Arc::clone(&ast));
        cache.insert("gender.exists()", std::sync::Arc::clone(&ast));
        for i in 0..MAX_CACHED_ASTS - 2 {
            cache.insert(&format!("{i} = {i}"), std::sync::Arc::clone(&ast));
        }
        assert_eq!(cache.entries.len(), MAX_CACHED_ASTS);

        assert!(cache.get("name.exists()").is_some());
        cache.insert("'new' = 'new'", ast);

        assert_eq!(cache.entries.len(), MAX_CACHED_ASTS);
        assert!(
            cache.entries.contains("'new' = 'new'"),
            "a full cache admits"
        );
        assert!(
            cache.entries.contains("name.exists()"),
            "recently used stays"
        );
        assert!(
            !cache.entries.contains("gender.exists()"),
            "the oldest goes"
        );
        let summed: usize = cache.entries.iter().map(|(key, _)| key.len()).sum();
        assert_eq!(cache.bytes, summed);
    }

    #[test]
    fn a_flood_of_invariants_does_not_keep_later_ones_out() {
        use super::{FhirPathConstraintEvaluator, MAX_CACHED_ASTS};

        let evaluator = FhirPathConstraintEvaluator::new();
        for i in 0..MAX_CACHED_ASTS + 10 {
            evaluator.parse(&format!("{i} = {i}")).unwrap();
        }
        let first = evaluator.parse("name.exists()").unwrap();
        let second = evaluator.parse("name.exists()").unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "an invariant first seen after the cache filled is reused"
        );
    }

    #[test]
    fn an_oversized_invariant_is_parsed_but_not_cached() {
        use super::{FhirPathConstraintEvaluator, MAX_CACHED_EXPRESSION_BYTES};

        let evaluator = FhirPathConstraintEvaluator::new();
        let filler = "a".repeat(MAX_CACHED_EXPRESSION_BYTES);
        let oversized = format!("'{filler}' = '{filler}'");
        evaluator.parse(&oversized).unwrap();
        assert!(!cached(&evaluator, &oversized));
        assert_eq!(key_bytes(&evaluator), 0);

        let at_limit = format!("'{}'", "a".repeat(MAX_CACHED_EXPRESSION_BYTES - 2));
        assert_eq!(at_limit.len(), MAX_CACHED_EXPRESSION_BYTES);
        evaluator.parse(&at_limit).unwrap();
        assert!(cached(&evaluator, &at_limit));
        assert_eq!(key_bytes(&evaluator), MAX_CACHED_EXPRESSION_BYTES);
    }

    #[test]
    fn cached_expression_text_stays_under_the_byte_bound() {
        use super::{AstCache, MAX_CACHED_ASTS, MAX_CACHED_TOTAL_BYTES};

        let ast = std::sync::Arc::new(helios_fhirpath::parse_expression("true").unwrap());
        let mut cache = AstCache::default();
        let filler = "a".repeat(4000);
        let expression = |i: usize| format!("'{filler}' = '{i}'");
        let count = MAX_CACHED_TOTAL_BYTES / 4000 + 20;
        assert!(count < MAX_CACHED_ASTS, "the byte bound is the one reached");
        for i in 0..count {
            cache.insert(&expression(i), std::sync::Arc::clone(&ast));
        }

        let summed: usize = cache.entries.iter().map(|(key, _)| key.len()).sum();
        assert_eq!(cache.bytes, summed);
        assert!(summed <= MAX_CACHED_TOTAL_BYTES);
        assert!(summed > MAX_CACHED_TOTAL_BYTES - 2 * expression(0).len());
        assert!(cache.entries.contains(&expression(count - 1)));
        assert!(!cache.entries.contains(&expression(0)));
    }

    #[test]
    fn caching_the_same_invariant_twice_counts_its_bytes_once() {
        use super::AstCache;

        let ast = std::sync::Arc::new(helios_fhirpath::parse_expression("true").unwrap());
        let mut cache = AstCache::default();
        cache.insert("true", std::sync::Arc::clone(&ast));
        cache.insert("true", ast);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.bytes, "true".len());
    }

    #[test]
    fn a_poisoned_cache_lock_does_not_stop_validation() {
        use super::FhirPathConstraintEvaluator;

        let evaluator = FhirPathConstraintEvaluator::new();
        evaluator.parse("true").unwrap();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = evaluator.asts.lock().unwrap();
            panic!("poison the ast cache lock");
        }));
        assert!(poisoned.is_err());
        assert!(evaluator.asts.is_poisoned());

        evaluator.parse("true").unwrap();
        evaluator.parse("false").unwrap();
        assert!(cached(&evaluator, "false"));
    }

    #[test]
    fn concurrent_misses_on_one_invariant_leave_one_entry() {
        use super::FhirPathConstraintEvaluator;

        let evaluator = FhirPathConstraintEvaluator::new();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for i in 0..50 {
                        evaluator.parse(&format!("{i} = {i}")).unwrap();
                    }
                });
            }
        });
        assert_eq!(evaluator.cache().entries.len(), 50);
        key_bytes(&evaluator);
    }

    /// Every dotted path the validator can render for `resource`: each
    /// object key and each array index, plus a few the walk cannot take
    /// directly.
    #[cfg(feature = "R4")]
    fn paths_of(resource: &serde_json::Value) -> Vec<String> {
        fn visit(value: &serde_json::Value, path: String, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, child) in map {
                        visit(child, format!("{path}.{key}"), out);
                    }
                }
                serde_json::Value::Array(items) => {
                    for (i, child) in items.iter().enumerate() {
                        visit(child, format!("{path}.{i}"), out);
                    }
                    // Past the end, and navigation from there.
                    out.push(format!("{path}.{}", items.len()));
                    out.push(format!("{path}.{}.id", items.len()));
                }
                _ => {
                    // An index into a single value, and a member of it.
                    out.push(format!("{path}.0"));
                    out.push(format!("{path}.0.id"));
                    out.push(format!("{path}.id"));
                }
            }
            out.push(path);
        }
        let root = resource["resourceType"].as_str().unwrap().to_string();
        let mut out = Vec::new();
        visit(resource, root.clone(), &mut out);
        out.retain(|p| p != &root);
        out
    }

    /// The focus of every path is what evaluating the path as FHIRPath from
    /// the resource root gives (how the focus was resolved before #3207).
    #[cfg(feature = "R4")]
    #[test]
    fn focus_agrees_with_evaluating_the_path_from_the_root() {
        use super::{parse_typed, resolve_focus};
        use helios_fhir::FhirVersion;
        use helios_fhirpath::EvaluationResult;

        let resources = [
            serde_json::json!({
                "resourceType": "Patient",
                "id": "p1",
                "meta": {"profile": ["http://example.org/p"]},
                "extension": [{"url": "http://example.org/e", "valueString": "x"}],
                "birthDate": "1970-01-01",
                "_birthDate": {"extension": [{
                    "url": "http://hl7.org/fhir/StructureDefinition/patient-birthTime",
                    "valueDateTime": "1970-01-01T01:02:03Z"
                }]},
                "gender": "male",
                "name": [
                    {"family": "A", "given": ["a", "b"], "_given": [null, {"id": "g2"}]},
                    {"family": "B"}
                ],
                "deceasedBoolean": false,
                "contact": [
                    {"name": {"family": "c0", "given": ["a"]},
                     "telecom": [{"system": "phone", "value": "555"}],
                     "address": {"line": ["1 Main St"], "city": "X"},
                     "period": {"start": "2020-01-01"}},
                    {"gender": "female"}
                ],
                "contained": [{
                    "resourceType": "Organization", "id": "o1", "name": "Org",
                    "telecom": [{"system": "email", "value": "o@example.org"}]
                }],
                "managingOrganization": {"reference": "#o1"}
            }),
            serde_json::json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "1"}], "text": "t"},
                "valueQuantity": {"value": 1.5, "unit": "mg"},
                "component": [
                    {"code": {"text": "a"}, "valueString": "s"},
                    {"code": {"text": "b"}, "valueQuantity": {"value": 2, "unit": "kg"}}
                ]
            }),
        ];
        for resource in resources {
            let typed = parse_typed(&resource, FhirVersion::R4).unwrap();
            let context = helios_fhirpath::EvaluationContext::new(vec![typed]);
            let mut paths = paths_of(&resource);
            let root = resource["resourceType"].as_str().unwrap();
            for extra in [
                // A choice element by its base name, a name applied across
                // a collection, names FHIRPath reads as the resource type,
                // and a name that is not there.
                "value",
                "value.unit",
                "component.value",
                "name.given",
                "contact.telecom.value",
                "contact.name.given.0",
                "Patient",
                "patient.name",
                "Resource.id",
                "nothing.0.at",
            ] {
                paths.push(format!("{root}.{extra}"));
            }

            for path in paths {
                let relative = relative_path(&path).unwrap();
                let expected = helios_fhirpath::parse_expression(&relative)
                    .map_err(|e| e.to_string())
                    .and_then(|ast| {
                        helios_fhirpath::evaluator::evaluate(&ast, &context, None)
                            .map_err(|e| e.to_string())
                    })
                    .map(|result| match result {
                        EvaluationResult::Collection { items, .. } => items,
                        EvaluationResult::Empty => Vec::new(),
                        single => vec![single],
                    });
                let actual = resolve_focus(&path, &relative, &context)
                    .map(|focus| focus.nodes().to_vec())
                    .map_err(|outcome| format!("{outcome:?}"));
                match (expected, actual) {
                    (Ok(expected), Ok(actual)) => assert_eq!(actual, expected, "{path}"),
                    (Err(_), Err(_)) => {}
                    (expected, actual) => {
                        panic!("{path}: expected {expected:?}, got {actual:?}")
                    }
                }
            }
        }
    }

    /// The point of #3207: reaching one item of an array hands back the
    /// item inside the converted resource, not a copy made by evaluating
    /// the array.
    #[cfg(feature = "R4")]
    #[test]
    fn an_array_item_is_focused_without_copying_the_array() {
        use super::{Focus, parse_typed, resolve_focus};
        use helios_fhir::FhirVersion;
        use helios_fhirpath::EvaluationResult;

        let patient = serde_json::json!({
            "resourceType": "Patient",
            "contact": [
                {"name": {"family": "c0"}},
                {"name": {"family": "c1"}, "telecom": [{"system": "phone", "value": "555"}]}
            ]
        });
        let typed = parse_typed(&patient, FhirVersion::R4).unwrap();
        let context = helios_fhirpath::EvaluationContext::new(vec![typed]);

        let Some(EvaluationResult::Object { map, .. }) = context.this.as_deref() else {
            panic!("the resource converts to an object");
        };
        let Some(EvaluationResult::Collection { items, .. }) = map.get("contact") else {
            panic!("contact converts to a collection");
        };
        let Some(EvaluationResult::Object { map: contact, .. }) = items.get(1) else {
            panic!("a contact converts to an object");
        };
        let Some(EvaluationResult::Collection { items: telecom, .. }) = contact.get("telecom")
        else {
            panic!("telecom converts to a collection");
        };

        for (path, expected) in [
            ("Patient.contact.1", &items[1]),
            ("Patient.contact.1.telecom.0", &telecom[0]),
        ] {
            let relative = relative_path(path).unwrap();
            match resolve_focus(path, &relative, &context) {
                Ok(Focus::Borrowed(node)) => assert!(std::ptr::eq(node, expected), "{path}"),
                _ => panic!("{path} was not resolved by reference"),
            }
        }
    }

    #[test]
    fn renders_the_rest_of_a_path_from_the_node_reached() {
        use super::remaining_path;

        assert_eq!(remaining_path("Patient.contact.0.name", 1), "$this[0].name");
        assert_eq!(remaining_path("Patient.contact.0.name", 2), "name");
        assert_eq!(
            remaining_path("Observation.component.1.value.unit", 2),
            "value.unit"
        );
    }

    #[test]
    fn renders_relative_focus_paths() {
        assert_eq!(relative_path("Patient"), None);
        assert_eq!(
            relative_path("Patient.contact.0").as_deref(),
            Some("contact[0]")
        );
        assert_eq!(
            relative_path("Patient.name.2.given").as_deref(),
            Some("name[2].given")
        );
    }
}

#[cfg(all(test, feature = "R4"))]
mod evaluation_tests {
    use super::FhirPathConstraintEvaluator;
    use crate::effects::{ConstraintEvaluator, ConstraintOutcome, DeferredConstraint};
    use helios_fhir::FhirVersion;
    use serde_json::json;

    fn outcome(resource: serde_json::Value, path: &str, expression: &str) -> ConstraintOutcome {
        let constraint = DeferredConstraint {
            path,
            id: "test-1",
            expression,
        };
        FhirPathConstraintEvaluator::new()
            .evaluate_all(&resource, FhirVersion::R4, &[constraint])
            .remove(0)
    }

    fn patient() -> serde_json::Value {
        json!({
            "resourceType": "Patient",
            "contact": [{ "gender": "male" }],
            "name": [{ "given": ["a", "b"] }]
        })
    }

    #[test]
    fn nested_empty_result_passes() {
        // `name` is absent on the contact: the invariant is empty, not false.
        let result = outcome(patient(), "Patient.contact.0", "name.family = 'x'");
        assert_eq!(result, ConstraintOutcome::Passed);
    }

    #[test]
    fn nested_false_result_fails() {
        let result = outcome(patient(), "Patient.contact.0", "name.exists()");
        assert_eq!(result, ConstraintOutcome::Failed);
    }

    #[test]
    fn nested_non_boolean_result_is_not_evaluable() {
        let result = outcome(patient(), "Patient.contact.0", "gender");
        assert!(
            matches!(result, ConstraintOutcome::NotEvaluable(_)),
            "got {result:?}"
        );
    }

    fn two_names() -> serde_json::Value {
        json!({
            "resourceType": "Patient",
            "name": [{ "family": "No" }, { "family": "No" }],
            "contact": [
                { "telecom": [{ "value": "a" }] },
                { "telecom": [{ "value": "a" }, { "value": "b" }] }
            ]
        })
    }

    #[test]
    fn an_error_raised_on_the_data_is_an_evaluation_failure() {
        let expression = "name.family.length() > 3";
        let one_name = json!({ "resourceType": "Patient", "name": [{ "family": "No" }] });
        assert_eq!(
            outcome(one_name, "Patient", expression),
            ConstraintOutcome::Failed
        );

        let result = outcome(two_names(), "Patient", expression);
        assert!(
            matches!(&result, ConstraintOutcome::EvaluationFailed(detail) if detail.starts_with("evaluation error: ")),
            "got {result:?}"
        );
    }

    #[test]
    fn an_error_raised_on_a_focused_node_is_an_evaluation_failure() {
        let expression = "telecom.value.length() > 0";
        assert_eq!(
            outcome(two_names(), "Patient.contact.0", expression),
            ConstraintOutcome::Passed
        );
        let result = outcome(two_names(), "Patient.contact.1", expression);
        assert!(
            matches!(result, ConstraintOutcome::EvaluationFailed(_)),
            "got {result:?}"
        );
    }

    #[test]
    fn several_results_are_an_evaluation_failure() {
        let expression = "name.select(family.exists())";
        let one_name = json!({ "resourceType": "Patient", "name": [{ "family": "No" }] });
        assert_eq!(
            outcome(one_name, "Patient", expression),
            ConstraintOutcome::Passed
        );
        assert_eq!(
            outcome(two_names(), "Patient", expression),
            ConstraintOutcome::EvaluationFailed("multiple results".to_string())
        );
    }

    #[test]
    fn an_expression_no_resource_can_evaluate_is_not_evaluable() {
        for expression in ["name.exists(", "name.noSuchFunction()", "%noSuchVariable"] {
            let result = outcome(two_names(), "Patient", expression);
            assert!(
                matches!(result, ConstraintOutcome::NotEvaluable(_)),
                "{expression}: got {result:?}"
            );
        }
    }

    #[test]
    fn an_invariant_published_with_a_defective_expression_stays_not_evaluable() {
        // R4 dom-3 applies `as()` to every descendant of the resource.
        let resource = json!({
            "resourceType": "Patient",
            "contained": [{ "resourceType": "Organization", "id": "org", "name": "Org" }],
            "managingOrganization": { "reference": "#org" },
            "generalPractitioner": [{ "reference": "#org" }]
        });
        let published = super::DEFECTIVE_AS_PUBLISHED[0];
        let result = outcome(resource.clone(), "Patient", published);
        assert!(
            matches!(&result, ConstraintOutcome::NotEvaluable(detail) if detail.contains("defective as published")),
            "got {result:?}"
        );

        // Only the published text is exempt: the same mistake in another
        // expression is an evaluation failure.
        let result = outcome(
            resource,
            "Patient",
            "%resource.descendants().as(uri).exists()",
        );
        assert!(
            matches!(result, ConstraintOutcome::EvaluationFailed(_)),
            "got {result:?}"
        );
    }

    #[test]
    fn evaluator_errors_are_sorted_by_whether_the_data_can_cause_them() {
        use super::evaluation_error;
        use helios_fhirpath::EvaluationError;

        for error in [
            EvaluationError::UnsupportedFunction("f".to_string()),
            EvaluationError::UndefinedVariable("%v".to_string()),
            EvaluationError::InvalidArity("f".to_string()),
            EvaluationError::TerminologyError("no server".to_string()),
            EvaluationError::TerminologyCallLimit("limit".to_string()),
        ] {
            let result = evaluation_error(&error);
            assert!(
                matches!(result, ConstraintOutcome::NotEvaluable(_)),
                "{error}: got {result:?}"
            );
        }
        for error in [
            EvaluationError::SingletonEvaluationError("s".to_string()),
            EvaluationError::ArithmeticOverflow,
            EvaluationError::DivisionByZero,
            EvaluationError::TypeError("t".to_string()),
            EvaluationError::InvalidOperation("o".to_string()),
        ] {
            let result = evaluation_error(&error);
            assert!(
                matches!(result, ConstraintOutcome::EvaluationFailed(_)),
                "{error}: got {result:?}"
            );
        }
    }

    #[test]
    fn absent_focus_passes() {
        let result = outcome(patient(), "Patient.contact.3", "name.exists()");
        assert_eq!(result, ConstraintOutcome::Passed);
    }

    #[test]
    fn constraints_past_the_time_budget_are_not_evaluated() {
        let constraints: Vec<_> = ["name.exists()", "gender.exists()", "true"]
            .into_iter()
            .map(|expression| DeferredConstraint {
                path: "Patient.contact.0",
                id: "test-1",
                expression,
            })
            .collect();
        let evaluate = |budget| {
            FhirPathConstraintEvaluator::new()
                .with_time_budget(budget)
                .evaluate_all(&patient(), FhirVersion::R4, &constraints)
        };

        let ran = vec![
            ConstraintOutcome::Failed,
            ConstraintOutcome::Passed,
            ConstraintOutcome::Passed,
        ];
        assert_eq!(evaluate(None), ran);
        assert_eq!(evaluate(Some(std::time::Duration::from_secs(3600))), ran);

        let outcomes = evaluate(Some(std::time::Duration::ZERO));
        assert_eq!(outcomes.len(), 3);
        for outcome in outcomes {
            assert!(
                matches!(&outcome, ConstraintOutcome::BudgetExhausted(detail) if detail.contains("0 ms")),
                "got {outcome:?}"
            );
        }
    }

    /// About 99 * 99 * 99 inner iterations on any resource: seconds of work.
    const LONG_RUNNING: &str = "1.repeat(iif($this < 100, $this + 1, {})).select(\
        1.repeat(iif($this < 100, $this + 1, {})).select(\
        1.repeat(iif($this < 100, $this + 1, {})).count()).count()).count() > 0";

    /// The budget ends an evaluation that is running (#3764): the constraint
    /// is reported like the ones never started, not as failed.
    #[test]
    fn a_constraint_that_outlasts_the_time_budget_is_not_evaluated() {
        use std::time::{Duration, Instant};

        for path in ["Patient", "Patient.contact.0"] {
            let constraints = [
                DeferredConstraint {
                    path,
                    id: "test-1",
                    expression: LONG_RUNNING,
                },
                DeferredConstraint {
                    path,
                    id: "test-2",
                    expression: "true",
                },
            ];
            let started = Instant::now();
            let outcomes = FhirPathConstraintEvaluator::new()
                .with_time_budget(Some(Duration::from_millis(20)))
                .evaluate_all(&patient(), FhirVersion::R4, &constraints);
            let took = started.elapsed();

            assert_eq!(outcomes.len(), 2, "{path}");
            for outcome in outcomes {
                assert!(
                    matches!(&outcome, ConstraintOutcome::BudgetExhausted(detail) if detail.contains("(20 ms) ran out")),
                    "{path}: got {outcome:?}"
                );
            }
            assert!(
                took < Duration::from_secs(30),
                "{path}: ended after {took:?}"
            );
        }
    }

    /// A deadline the caller set stops an evaluator that has no budget of
    /// its own, and is gone when the evaluator is called outside it.
    #[test]
    fn a_deadline_set_by_the_caller_stops_the_constraints() {
        let constraint = DeferredConstraint {
            path: "Patient",
            id: "test-1",
            expression: "true",
        };
        let evaluate = || {
            FhirPathConstraintEvaluator::new()
                .evaluate_all(&patient(), FhirVersion::R4, &[constraint])
                .remove(0)
        };

        let stopped =
            helios_fhirpath::with_evaluation_deadline(Some(std::time::Instant::now()), &evaluate);
        assert!(
            matches!(&stopped, ConstraintOutcome::BudgetExhausted(detail) if detail.contains("deadline")),
            "got {stopped:?}"
        );
        assert_eq!(evaluate(), ConstraintOutcome::Passed);
    }

    #[test]
    fn every_focused_node_must_pass() {
        assert_eq!(
            outcome(patient(), "Patient.name.0.given", "length() < 2"),
            ConstraintOutcome::Passed
        );
        assert_eq!(
            outcome(patient(), "Patient.name.0.given", "$this = 'a'"),
            ConstraintOutcome::Failed
        );
    }
}
