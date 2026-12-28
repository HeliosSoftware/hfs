//! SNOMED CT Expression Constraint Language (ECL) support.
//!
//! This module provides parsing and SQLite-backed evaluation of ECL expressions
//! as defined by SNOMED International:
//! <https://confluence.ihtsdotools.org/display/DOCECL>
//!
//! ## Usage
//!
//! ```rust,ignore
//! use helios_hts::ecl;
//!
//! let results = ecl::parse_and_evaluate(&conn, &system_id, "<< 404684003")?;
//! for concept in results {
//!     println!("{}: {}", concept.code, concept.display.unwrap_or_default());
//! }
//! ```
//!
//! ## Integration with `$expand`
//!
//! ECL is evaluated during `ValueSet/$expand` when a ValueSet compose include
//! contains a filter of the form:
//!
//! ```json
//! {
//!   "filter": [{
//!     "property": "constraint",
//!     "op": "=",
//!     "value": "<< 404684003 |Clinical finding|"
//!   }]
//! }
//! ```
//!
//! The simpler `concept is-a` filter is also supported:
//!
//! ```json
//! {
//!   "filter": [{
//!     "property": "concept",
//!     "op": "is-a",
//!     "value": "404684003"
//!   }]
//! }
//! ```

// Parser is dialect-independent (pure syntax → AST) and stays available
// to every backend. The evaluator currently translates the AST into
// rusqlite queries, so it is gated on the `sqlite` feature; a future
// Postgres-backed evaluator (Phase 2 hierarchy/closure port) will reuse
// the same parser AST.
#[cfg(feature = "sqlite")]
pub mod evaluator;
pub mod parser;

#[cfg(feature = "sqlite")]
pub use evaluator::ResolvedConcept;
pub use parser::{ConceptOperator, EclExpr, FocusConcept};

#[cfg(feature = "sqlite")]
use std::collections::HashSet;

#[cfg(feature = "sqlite")]
use rusqlite::Connection;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
use crate::error::HtsError;

/// Parse an ECL string and evaluate it against the given code system.
///
/// Returns a sorted `Vec<ResolvedConcept>` (sorted by code).
///
/// # Errors
///
/// - Returns `HtsError::InvalidRequest` if the ECL expression cannot be parsed.
/// - Returns `HtsError::StorageError` if a database query fails.
#[cfg(feature = "sqlite")]
pub fn parse_and_evaluate(
    conn: &Connection,
    system_id: &str,
    ecl: &str,
) -> Result<Vec<ResolvedConcept>, HtsError> {
    let expr = parser::parse(ecl)
        .map_err(|e| HtsError::InvalidRequest(format!("Invalid ECL expression: {e}")))?;
    evaluator::evaluate(conn, system_id, &expr)
}

/// Evaluate a single hierarchy operator (`<`, `<<`, `>`, `>>`) applied to one
/// concept code, without going through the ECL parser.
///
/// The `concept is-a` / `descendent-of` / `generalizes` / `is-not-a` compose
/// filters carry a bare code that may come from any code system. Codes such
/// as ICD-10-CM `E11.6` are not valid ECL concept ids, so building an ECL
/// string from them fails to tokenize; building the AST directly evaluates the
/// same closure query for any code (#2114).
///
/// Returns a sorted `Vec<ResolvedConcept>` (sorted by code).
///
/// # Errors
///
/// Returns `HtsError::StorageError` if a database query fails.
#[cfg(feature = "sqlite")]
pub fn evaluate_hierarchy(
    conn: &Connection,
    system_id: &str,
    op: ConceptOperator,
    code: &str,
) -> Result<Vec<ResolvedConcept>, HtsError> {
    let expr = EclExpr::Focus {
        op: Some(op),
        concept: FocusConcept::Id(code.to_owned()),
    };
    evaluator::evaluate(conn, system_id, &expr)
}

/// The code of an expression that is just `<< code` or `< code`, and whether it
/// includes the code itself. `None` for any other expression, valid or not.
#[cfg(feature = "sqlite")]
pub fn as_subtree(ecl: &str) -> Option<(String, bool)> {
    match parser::parse(ecl).ok()? {
        EclExpr::Focus {
            op: Some(op @ (ConceptOperator::DescendantOrSelf | ConceptOperator::DescendantOf)),
            concept: FocusConcept::Id(code),
        } => Some((code, op == ConceptOperator::DescendantOrSelf)),
        _ => None,
    }
}

/// The most hierarchy terms the filters of one `compose` may carry in total.
///
/// [`parser::MAX_FOCUS_CONCEPTS`] bounds one expression; a compose can carry
/// any number of filters across its `include` and `exclude` clauses, so the
/// same number bounds their sum.
pub const MAX_COMPOSE_FOCUS_CONCEPTS: usize = parser::MAX_FOCUS_CONCEPTS;

/// Refuse a `compose` whose filters ask for more than
/// [`MAX_COMPOSE_FOCUS_CONCEPTS`] hierarchy terms in total.
///
/// Every focus concept of a `constraint =` filter counts as one term, and so
/// does each `is-a`, `descendent-of`, `generalizes` or `is-not-a` filter on
/// the concept code. A `constraint` value that does not parse counts as
/// nothing here; evaluating it reports the parse error.
///
/// # Errors
///
/// Returns `HtsError::ExpansionTooCostly` when the total passes the limit.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub fn check_compose_focus_budget(compose: &serde_json::Value) -> Result<(), HtsError> {
    let mut total = 0usize;
    for key in ["include", "exclude"] {
        let Some(clauses) = compose[key].as_array() else {
            continue;
        };
        for clause in clauses {
            let Some(filters) = clause["filter"].as_array() else {
                continue;
            };
            for filter in filters {
                total = total.saturating_add(filter_focus_concepts(filter));
                if total > MAX_COMPOSE_FOCUS_CONCEPTS {
                    return Err(HtsError::ExpansionTooCostly(format!(
                        "the ValueSet compose filters carry more than the maximum of \
                         {MAX_COMPOSE_FOCUS_CONCEPTS} hierarchy terms in total"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// The hierarchy terms one compose filter asks for.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn filter_focus_concepts(filter: &serde_json::Value) -> usize {
    let property = filter["property"].as_str().unwrap_or("");
    let op = filter["op"].as_str().unwrap_or("");
    match (property, op) {
        ("constraint", "=") => filter["value"]
            .as_str()
            .and_then(|ecl| parser::parse(ecl).ok())
            .map_or(0, |expr| expr.focus_concept_count()),
        ("concept" | "code", "is-a" | "descendent-of" | "generalizes" | "is-not-a") => 1,
        _ => 0,
    }
}

/// Return the subset of `candidates` that are members of the ECL constraint.
///
/// Evaluates `ecl` against `system_id` and intersects the resulting concept
/// codes with `candidates`, so only the codes that satisfy the constraint are
/// returned. An empty `candidates` slice short-circuits to an empty set without
/// evaluating the expression.
///
/// # Errors
///
/// - Returns `HtsError::InvalidRequest` if the ECL expression cannot be parsed.
/// - Returns `HtsError::StorageError` if a database query fails.
#[cfg(feature = "sqlite")]
pub fn filter_candidates(
    conn: &Connection,
    system_id: &str,
    ecl: &str,
    candidates: &[String],
) -> Result<HashSet<String>, HtsError> {
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }
    let members = parse_and_evaluate(conn, system_id, ecl)?;
    let member_codes: HashSet<&str> = members.iter().map(|c| c.code.as_str()).collect();
    Ok(candidates
        .iter()
        .filter(|c| member_codes.contains(c.as_str()))
        .cloned()
        .collect())
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn chain(terms: usize) -> String {
        vec!["<< 1"; terms].join(" OR ")
    }

    fn constraint(ecl: &str) -> Value {
        json!({"property": "constraint", "op": "=", "value": ecl})
    }

    fn is_too_costly(compose: &Value) -> bool {
        match check_compose_focus_budget(compose) {
            Ok(()) => false,
            Err(HtsError::ExpansionTooCostly(_)) => true,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn a_compose_without_filters_is_within_budget() {
        assert!(!is_too_costly(&json!({})));
        assert!(!is_too_costly(&Value::Null));
        assert!(!is_too_costly(&json!({"include": [{"system": "s"}]})));
    }

    #[test]
    fn one_expression_at_the_limit_is_within_budget() {
        let compose = json!({"include": [{
            "system": "s",
            "filter": [constraint(&chain(MAX_COMPOSE_FOCUS_CONCEPTS))]
        }]});
        assert!(!is_too_costly(&compose));
    }

    #[test]
    fn filters_of_one_include_are_summed() {
        let half = constraint(&chain(MAX_COMPOSE_FOCUS_CONCEPTS / 2));
        let within = json!({"include": [{"system": "s", "filter": [half.clone(), half.clone()]}]});
        assert!(!is_too_costly(&within));

        let over = json!({"include": [{
            "system": "s",
            "filter": [half.clone(), half, constraint("<< 1")]
        }]});
        assert!(is_too_costly(&over));
    }

    #[test]
    fn includes_and_excludes_are_summed() {
        let half = json!({
            "system": "s",
            "filter": [constraint(&chain(MAX_COMPOSE_FOCUS_CONCEPTS / 2))]
        });
        let one = json!({"system": "s", "filter": [constraint("1")]});
        let compose = json!({"include": [half.clone(), one], "exclude": [half]});
        assert!(is_too_costly(&compose));
    }

    #[test]
    fn each_hierarchy_filter_is_one_term() {
        let filters = |n: usize| -> Vec<Value> {
            ["is-a", "descendent-of", "generalizes", "is-not-a"]
                .iter()
                .cycle()
                .take(n)
                .enumerate()
                .map(|(i, op)| {
                    let property = if i % 2 == 0 { "concept" } else { "code" };
                    json!({"property": property, "op": op, "value": "1"})
                })
                .collect()
        };
        let within =
            json!({"include": [{"system": "s", "filter": filters(MAX_COMPOSE_FOCUS_CONCEPTS)}]});
        assert!(!is_too_costly(&within));
        let over = json!({"include": [{
            "system": "s",
            "filter": filters(MAX_COMPOSE_FOCUS_CONCEPTS + 1)
        }]});
        assert!(is_too_costly(&over));
    }

    #[test]
    fn other_filters_and_unparseable_constraints_cost_nothing() {
        let mut filters: Vec<Value> = (0..MAX_COMPOSE_FOCUS_CONCEPTS * 2)
            .map(|_| json!({"property": "status", "op": "=", "value": "active"}))
            .collect();
        filters.push(constraint("<<< broken %%%"));
        filters.push(constraint(&chain(MAX_COMPOSE_FOCUS_CONCEPTS)));
        let compose = json!({"include": [{"system": "s", "filter": filters}]});
        assert!(!is_too_costly(&compose));
    }
}
