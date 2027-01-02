//! Deferred effects: validations collected during the pure synchronous walk
//! and executed afterwards.
//!
//! The structural walk ([`crate::engine`]) never performs I/O and never
//! evaluates FHIRPath. When it encounters a `constraints` or `binding`
//! keyword it records a [`Deferred`] entry; [`execute`] runs them through
//! pluggable handlers — a synchronous [`ConstraintEvaluator`] (the
//! FHIRPath-backed implementation lives behind the `fhirpath` feature) and
//! an async [`TerminologyProvider`] (HTTP `$validate-code`, in-process hts,
//! or a test stub).
//!
//! Execution semantics:
//! - constraints: deduplicated by `(path, id)` across cooperative layers;
//!   `severity: error` failures emit error issues, `warning` failures emit
//!   warning issues, `guideline` entries are skipped, ids on the suppress
//!   list are skipped. An expression that raises an error on the resource's
//!   data is reported at the constraint's own severity, like a failure; one
//!   that can never be evaluated (it does not parse, uses a function the
//!   engine lacks, or is one the core specification publishes with a
//!   defective expression) surfaces as a warning issue (never silent), so a profile
//!   the engine cannot run does not refuse every resource. An **empty**
//!   FHIRPath result counts as a pass, per
//!   FHIR invariant semantics (the reference validator treats empty as a
//!   failure — a known bug there). Constraints an evaluator did not reach
//!   or did not finish within its time budget are one error issue for the
//!   resource.
//! - bindings: only `strength: required` is enforced. The coded shape is
//!   the element's declared type when known, else inferred from the value
//!   (`code` string / Coding / CodeableConcept, mirroring the reference).
//!   Provider errors surface as warning issues by default (fail-open) or
//!   error issues when `terminology_fail_closed` is set.
//!
//! Issue order: all constraint issues (deferred order), then all binding
//! issues (deferred order) — always after the structural errors.

use crate::engine::{ErrorKind, Severity, ValidationError};
use crate::schema::Binding;
use async_trait::async_trait;
use helios_fhir::FhirVersion;
use serde_json::Value;
use std::collections::HashSet;

// Message templates live with the rest of the contract in engine::errors;
// re-exported crate-internally via these thin wrappers.
use crate::engine::messages;

/// A validation obligation collected during the sync walk.
#[derive(Debug, Clone, PartialEq)]
pub enum Deferred {
    /// A FHIRPath invariant to evaluate with the node at `path` as focus.
    Constraint {
        /// Dotted conformance path of the node the constraint attaches to.
        path: String,
        /// Constraint id (e.g. `pat-1`).
        id: String,
        /// FHIRPath expression.
        expression: String,
        /// Human-readable description (used in the emitted message).
        human: Option<String>,
        /// `error` | `warning` | `guideline`.
        severity: Option<String>,
    },
    /// A terminology binding to check (filtered to `required` strength at
    /// execution time).
    Binding {
        /// Dotted conformance path of the coded node.
        path: String,
        /// The binding (ValueSet canonical + strength).
        binding: Binding,
        /// The coded value as found in the data.
        value: Value,
        /// The element's declared type, when the schema stated one.
        type_hint: Option<String>,
    },
}

/// A coded value in one of FHIR's three coded shapes.
#[derive(Debug, Clone, PartialEq)]
pub enum CodedValue {
    /// A bare `code` string (system to be inferred from the ValueSet).
    Code(String),
    /// A Coding object.
    Coding(Value),
    /// A CodeableConcept object.
    CodeableConcept(Value),
}

/// Checks coded-value membership in a ValueSet (`$validate-code`).
#[async_trait]
pub trait TerminologyProvider: Send + Sync {
    /// `Ok(true)` = the coded value is in the ValueSet.
    async fn validate_code(
        &self,
        value_set: &str,
        coded: &CodedValue,
    ) -> Result<bool, TerminologyError>;

    /// The same check, keeping "cannot tell" apart from "not in the set".
    /// Slice matching needs the difference: a code it cannot place is not
    /// known to be outside the slice. The default reads a failure as
    /// unknown and trusts `result`.
    async fn membership(&self, value_set: &str, coded: &CodedValue) -> Membership {
        match self.validate_code(value_set, coded).await {
            Ok(true) => Membership::InSet,
            Ok(false) => Membership::NotInSet,
            Err(e) => Membership::Unknown(e.0),
        }
    }
}

/// A terminology answer about one coded value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Membership {
    /// The coded value is in the ValueSet.
    InSet,
    /// The coded value is not in the ValueSet.
    NotInSet,
    /// The source cannot tell: it does not hold the ValueSet or a
    /// CodeSystem the ValueSet draws on, or it could not be reached. The
    /// reason is fit to show.
    Unknown(String),
}

/// A terminology-service failure (network, unknown ValueSet, ...).
#[derive(Debug, Clone)]
pub struct TerminologyError(pub String);

impl std::fmt::Display for TerminologyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for TerminologyError {}

/// The outcome of evaluating one constraint.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstraintOutcome {
    Passed,
    Failed,
    /// The expression cannot be evaluated whatever the resource holds (parse
    /// error, a function the engine lacks, a single non-boolean result);
    /// surfaced as a warning issue.
    NotEvaluable(String),
    /// The expression raised an error on this resource's data (a function
    /// that needs a singleton over a repeated element, arithmetic past its
    /// range, more than one result). Surfaced at the constraint's own
    /// severity: an `error` invariant must not be passed by data it fails
    /// to evaluate on.
    EvaluationFailed(String),
    /// The resource itself could not be loaded for evaluation, so no
    /// constraint ran. Surfaced once, as an error: a resource whose
    /// invariants were never checked must not pass as valid.
    ResourceNotLoaded(String),
    /// The evaluator stopped before reaching this constraint, or while
    /// evaluating it: its time budget for the resource ran out. All such
    /// constraints are reported together as one error, for the same reason
    /// as `ResourceNotLoaded`.
    BudgetExhausted(String),
}

/// Evaluates FHIRPath invariants against a resource. Implementations parse
/// the resource once per call and evaluate every constraint against it.
pub trait ConstraintEvaluator: Send + Sync {
    /// Outcomes aligned index-for-index with `constraints`.
    fn evaluate_all(
        &self,
        resource: &Value,
        version: FhirVersion,
        constraints: &[DeferredConstraint<'_>],
    ) -> Vec<ConstraintOutcome>;
}

/// A borrowed view of one deferred constraint, handed to evaluators.
#[derive(Debug, Clone, Copy)]
pub struct DeferredConstraint<'a> {
    /// Dotted conformance path of the node the constraint attaches to
    /// (rooted at the resource type, numeric indices).
    pub path: &'a str,
    pub id: &'a str,
    pub expression: &'a str,
}

/// The handlers for one validation run.
#[derive(Default)]
pub struct EffectHandlers<'a> {
    pub terminology: Option<&'a dyn TerminologyProvider>,
    pub constraints: Option<&'a dyn ConstraintEvaluator>,
    /// Constraint ids to skip entirely (e.g. `dom-6`).
    pub suppress_constraints: &'a [String],
    /// Treat terminology-service failures as errors instead of warnings.
    pub terminology_fail_closed: bool,
}

/// Execute the deferred obligations, appending issues to `errors`.
pub async fn execute(
    resource: &Value,
    version: FhirVersion,
    deferred: &[Deferred],
    handlers: &EffectHandlers<'_>,
    errors: &mut Vec<ValidationError>,
) {
    execute_constraints(resource, version, deferred, handlers, errors);
    execute_bindings(deferred, handlers, errors).await;
}

fn execute_constraints(
    resource: &Value,
    version: FhirVersion,
    deferred: &[Deferred],
    handlers: &EffectHandlers<'_>,
    errors: &mut Vec<ValidationError>,
) {
    let Some(evaluator) = handlers.constraints else {
        return;
    };

    // Select, filter, and dedup — preserving deferred order.
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut selected: Vec<(&str, &str, &str, Option<&str>, Severity)> = Vec::new();
    for d in deferred {
        let Deferred::Constraint {
            path,
            id,
            expression,
            human,
            severity,
        } = d
        else {
            continue;
        };
        let issue_severity = match severity.as_deref() {
            None | Some("error") => Severity::Error,
            Some("warning") => Severity::Warning,
            _ => continue, // guideline and unknown severities: not evaluated
        };
        if handlers.suppress_constraints.iter().any(|s| s == id) {
            continue;
        }
        if !seen.insert((path.clone(), id.clone())) {
            continue; // same constraint from several cooperative layers
        }
        selected.push((path, id, expression, human.as_deref(), issue_severity));
    }
    if selected.is_empty() {
        return;
    }

    let refs: Vec<DeferredConstraint<'_>> = selected
        .iter()
        .map(|(path, id, expression, _, _)| DeferredConstraint {
            path,
            id,
            expression,
        })
        .collect();
    let outcomes = evaluator.evaluate_all(resource, version, &refs);
    debug_assert_eq!(outcomes.len(), refs.len(), "evaluator must align outcomes");

    // The resource could not be loaded: one error for the resource in place
    // of a warning per constraint. Failing closed here does not depend on the
    // structural walk having reported whatever the evaluator tripped over.
    if let Some(detail) = outcomes.iter().find_map(|o| match o {
        ConstraintOutcome::ResourceNotLoaded(detail) => Some(detail),
        _ => None,
    }) {
        let root = selected[0].0.split('.').next().unwrap_or_default();
        errors.push(ValidationError::new(
            ErrorKind::FhirpathConstraint,
            root.to_string(),
            messages::constraints_not_run(detail),
        ));
        return;
    }

    // Constraints the evaluator did not reach: one error for the resource
    // after the issues of those it did, in place of an issue per constraint
    // (a resource large enough to run out the budget has a lot of them).
    let total = outcomes.len();
    let mut not_reached: Option<(usize, String)> = None;

    for ((path, id, _, human, severity), outcome) in selected.iter().zip(outcomes) {
        match outcome {
            ConstraintOutcome::ResourceNotLoaded(_) => {}
            ConstraintOutcome::BudgetExhausted(detail) => match &mut not_reached {
                Some((count, _)) => *count += 1,
                None => not_reached = Some((1, detail)),
            },
            ConstraintOutcome::Passed => {}
            ConstraintOutcome::Failed => {
                errors.push(
                    ValidationError::new(
                        ErrorKind::FhirpathConstraint,
                        path.to_string(),
                        messages::fhirpath_constraint(id, *human),
                    )
                    .with_severity(*severity)
                    .with_extra("constraint", Value::String(id.to_string())),
                );
            }
            ConstraintOutcome::EvaluationFailed(detail) => {
                errors.push(
                    ValidationError::new(
                        ErrorKind::FhirpathConstraint,
                        path.to_string(),
                        messages::constraint_not_evaluable(id, &detail),
                    )
                    .with_severity(*severity)
                    .with_extra("constraint", Value::String(id.to_string())),
                );
            }
            ConstraintOutcome::NotEvaluable(detail) => {
                errors.push(
                    ValidationError::new(
                        ErrorKind::FhirpathConstraint,
                        path.to_string(),
                        messages::constraint_not_evaluable(id, &detail),
                    )
                    .with_severity(Severity::Warning)
                    .with_extra("constraint", Value::String(id.to_string())),
                );
            }
        }
    }

    if let Some((count, detail)) = not_reached {
        let root = selected[0].0.split('.').next().unwrap_or_default();
        errors.push(ValidationError::new(
            ErrorKind::FhirpathConstraint,
            root.to_string(),
            messages::constraints_not_reached(count, total, &detail),
        ));
    }
}

async fn execute_bindings(
    deferred: &[Deferred],
    handlers: &EffectHandlers<'_>,
    errors: &mut Vec<ValidationError>,
) {
    let Some(provider) = handlers.terminology else {
        return;
    };

    for d in deferred {
        let Deferred::Binding {
            path,
            binding,
            value,
            type_hint,
        } = d
        else {
            continue;
        };
        if binding.strength.as_deref() != Some("required") {
            continue;
        }
        let Some(coded) = coded_value(value, type_hint.as_deref()) else {
            continue; // shape not coded (e.g. null gap) — structural checks own it
        };
        match provider.validate_code(&binding.value_set, &coded).await {
            Ok(true) => {}
            Ok(false) => {
                errors.push(
                    ValidationError::new(
                        ErrorKind::TerminologyBinding,
                        path.clone(),
                        messages::terminology_binding(value, &binding.value_set),
                    )
                    .with_extra(
                        "binding",
                        serde_json::to_value(binding).expect("binding serializes"),
                    ),
                );
            }
            Err(e) => {
                let severity = if handlers.terminology_fail_closed {
                    Severity::Error
                } else {
                    Severity::Warning
                };
                errors.push(
                    ValidationError::new(
                        ErrorKind::TerminologyBinding,
                        path.clone(),
                        messages::terminology_unavailable(&binding.value_set, &e.0),
                    )
                    .with_severity(severity),
                );
            }
        }
    }
}

/// Determine the coded shape: the element's declared type wins, inference
/// from the value is the fallback (mirroring the reference validator).
pub(crate) fn coded_value(value: &Value, type_hint: Option<&str>) -> Option<CodedValue> {
    match type_hint {
        Some("code") | Some("string") | Some("uri") | Some("canonical") => {
            value.as_str().map(|s| CodedValue::Code(s.to_string()))
        }
        Some("Coding") => value.is_object().then(|| CodedValue::Coding(value.clone())),
        Some("CodeableConcept") => value
            .is_object()
            .then(|| CodedValue::CodeableConcept(value.clone())),
        Some("Quantity") => {
            // Quantity binds via its system+code pair — treated as a Coding.
            value.is_object().then(|| CodedValue::Coding(value.clone()))
        }
        _ => match value {
            Value::String(s) => Some(CodedValue::Code(s.clone())),
            Value::Object(o) if o.contains_key("coding") || o.contains_key("text") => {
                Some(CodedValue::CodeableConcept(value.clone()))
            }
            Value::Object(_) => Some(CodedValue::Coding(value.clone())),
            _ => None,
        },
    }
}
