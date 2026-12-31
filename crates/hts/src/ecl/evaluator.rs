//! SQLite-backed ECL evaluator.
//!
//! Translates a parsed [`EclExpr`] into one or more SQL queries against the
//! `concepts` and `concept_hierarchy` tables and returns the matching set of
//! `(code, display)` pairs.
//!
//! Gated on `feature = "sqlite"` because every helper uses `rusqlite`
//! types directly. A future Postgres-backed evaluator will live alongside
//! this module and consume the same `EclExpr` AST from `super::parser`.
//! (The module is declared `#[cfg(feature = "sqlite")]` in `mod.rs`, so no
//! redundant inner `#![cfg]` is needed here.)
//!
//! # Strategy
//!
//! Each operator maps to a recursive CTE:
//!
//! | Operator | SQL pattern |
//! |----------|-------------|
//! | `< id` | Walk `concept_hierarchy` from `parent_code = id` downward |
//! | `<< id` | Same but seed with `id` itself |
//! | `> id` | Walk `concept_hierarchy` from `child_code = id` upward |
//! | `>> id` | Same but seed with `id` itself |
//! | `id` (exact) | Single row lookup in `concepts` |
//! | `*` | All rows in `concepts` for this system |
//!
//! `AND` / `OR` / `MINUS` are evaluated by collecting both sides into
//! `HashSet<String>` (code-keyed) and performing set operations in Rust.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension};

use crate::backends::expansion_budget::MAX_EXPANSION_WORK;
use crate::error::HtsError;

use super::parser::{ConceptOperator, EclExpr, FocusConcept};

/// A resolved concept from the database.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedConcept {
    pub code: String,
    pub display: Option<String>,
}

/// Most concepts the terms of one expression may read in total. Every term
/// reads its whole result into memory before the operators combine them, so
/// this is what bounds the memory of one evaluation. The same number bounds
/// the codes one compose gathers.
pub const MAX_ECL_CONCEPTS_READ: usize = MAX_EXPANSION_WORK;

/// The concepts the terms of one expression may still read.
struct ReadBudget {
    limit: usize,
    left: Cell<usize>,
}

impl ReadBudget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            left: Cell::new(limit),
        }
    }

    /// Counts one concept read by a term.
    fn charge(&self) -> Result<(), HtsError> {
        match self.left.get().checked_sub(1) {
            Some(left) => {
                self.left.set(left);
                Ok(())
            }
            None => Err(HtsError::ExpansionTooCostly(format!(
                "the ECL expression reads more than the maximum of {} concepts over all its \
                 terms",
                self.limit
            ))),
        }
    }
}

/// Evaluate an [`EclExpr`] against the given code system and return the
/// matching concepts ordered by code.
///
/// `system_id` is the opaque `code_systems.id` value (UUID string) for the
/// target code system (typically SNOMED CT).
///
/// # Errors
///
/// `HtsError::ExpansionTooCostly` when the terms read more than
/// [`MAX_ECL_CONCEPTS_READ`] concepts in total.
pub fn evaluate(
    conn: &Connection,
    system_id: &str,
    expr: &EclExpr,
) -> Result<Vec<ResolvedConcept>, HtsError> {
    evaluate_within(conn, system_id, expr, MAX_ECL_CONCEPTS_READ)
}

fn evaluate_within(
    conn: &Connection,
    system_id: &str,
    expr: &EclExpr,
    max_concepts_read: usize,
) -> Result<Vec<ResolvedConcept>, HtsError> {
    let budget = ReadBudget::new(max_concepts_read);
    let map = eval_to_map(conn, system_id, expr, &budget)?;
    let mut result: Vec<ResolvedConcept> = map.into_values().collect();
    result.sort_by(|a, b| a.code.cmp(&b.code));
    Ok(result)
}

// ── Core recursive evaluator ──────────────────────────────────────────────────

/// Evaluate `expr` to a `HashMap<code, ResolvedConcept>` for set operations.
fn eval_to_map(
    conn: &Connection,
    system_id: &str,
    expr: &EclExpr,
    budget: &ReadBudget,
) -> Result<HashMap<String, ResolvedConcept>, HtsError> {
    match expr {
        EclExpr::Focus { op, concept } => eval_focus(conn, system_id, op.as_ref(), concept, budget),

        EclExpr::And(left, right) => {
            let l = eval_to_map(conn, system_id, left, budget)?;
            let r = eval_to_map(conn, system_id, right, budget)?;
            // Intersection: keep codes present in both sides.
            let result = l
                .into_iter()
                .filter(|(code, _)| r.contains_key(code.as_str()))
                .collect();
            Ok(result)
        }

        EclExpr::Or(left, right) => {
            let mut l = eval_to_map(conn, system_id, left, budget)?;
            let r = eval_to_map(conn, system_id, right, budget)?;
            // Union: right side fills gaps (left takes precedence for display).
            for (code, concept) in r {
                l.entry(code).or_insert(concept);
            }
            Ok(l)
        }

        EclExpr::Minus(left, right) => {
            let l = eval_to_map(conn, system_id, left, budget)?;
            let r_keys: HashSet<String> = eval_to_map(conn, system_id, right, budget)?
                .into_keys()
                .collect();
            // Difference: remove codes present in the right side.
            let result = l
                .into_iter()
                .filter(|(code, _)| !r_keys.contains(code.as_str()))
                .collect();
            Ok(result)
        }
    }
}

/// Evaluate a focus concept with its optional unary operator.
fn eval_focus(
    conn: &Connection,
    system_id: &str,
    op: Option<&ConceptOperator>,
    concept: &FocusConcept,
    budget: &ReadBudget,
) -> Result<HashMap<String, ResolvedConcept>, HtsError> {
    match (op, concept) {
        // Wildcard — return all concepts in the system.
        (_, FocusConcept::Wildcard) => fetch_all(conn, system_id, budget),

        // No operator — exact concept lookup.
        (None, FocusConcept::Id(id)) => fetch_exact(conn, system_id, id, budget),

        // < id — strict descendants.
        (Some(ConceptOperator::DescendantOf), FocusConcept::Id(id)) => {
            fetch_descendants(conn, system_id, id, false, budget)
        }

        // << id — self + descendants.
        (Some(ConceptOperator::DescendantOrSelf), FocusConcept::Id(id)) => {
            fetch_descendants(conn, system_id, id, true, budget)
        }

        // > id — strict ancestors.
        (Some(ConceptOperator::AncestorOf), FocusConcept::Id(id)) => {
            fetch_ancestors(conn, system_id, id, false, budget)
        }

        // >> id — self + ancestors.
        (Some(ConceptOperator::AncestorOrSelf), FocusConcept::Id(id)) => {
            fetch_ancestors(conn, system_id, id, true, budget)
        }
    }
}

// ── SQL helpers ───────────────────────────────────────────────────────────────

/// Fetch a single concept by code.
fn fetch_exact(
    conn: &Connection,
    system_id: &str,
    code: &str,
    budget: &ReadBudget,
) -> Result<HashMap<String, ResolvedConcept>, HtsError> {
    let result: Option<Option<String>> = conn
        .query_row(
            "SELECT display FROM concepts WHERE system_id = ?1 AND code = ?2",
            rusqlite::params![system_id, code],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    let mut map = HashMap::new();
    if let Some(display) = result {
        budget.charge()?;
        map.insert(
            code.to_string(),
            ResolvedConcept {
                code: code.to_string(),
                display,
            },
        );
    }
    Ok(map)
}

/// Fetch all concepts in the system.
fn fetch_all(
    conn: &Connection,
    system_id: &str,
    budget: &ReadBudget,
) -> Result<HashMap<String, ResolvedConcept>, HtsError> {
    let mut stmt = conn
        .prepare("SELECT code, display FROM concepts WHERE system_id = ?1")
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    let rows = stmt
        .query_map(rusqlite::params![system_id], |row| {
            Ok(ResolvedConcept {
                code: row.get(0)?,
                display: row.get(1)?,
            })
        })
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    read_within(rows, budget)
}

/// The strict descendants of `?2` in system `?1`, with their displays.
///
/// The CTE seeds with the immediate children of the root and walks down.
/// `CROSS JOIN` fixes the join order: the recursion row stays on the outside
/// and each step is one lookup by parent code, and each walked code is then
/// one lookup in `concepts`. Left to the planner, the recursive step reads
/// every hierarchy row of the system for each row walked, which makes the
/// walk quadratic in its result.
const DESCENDANTS_SQL: &str = "
    WITH RECURSIVE desc_cte(code) AS (
        SELECT child_code
        FROM   concept_hierarchy
        WHERE  system_id = ?1 AND parent_code = ?2
        UNION
        SELECT h.child_code
        FROM   desc_cte d
        CROSS JOIN concept_hierarchy h
        WHERE  h.system_id = ?1 AND h.parent_code = d.code
    )
    SELECT c.code, c.display
    FROM   desc_cte d
    CROSS JOIN concepts c
    WHERE  c.system_id = ?1 AND c.code = d.code
";

/// The strict ancestors of `?2` in system `?1`, with their displays.
///
/// The mirror of [`DESCENDANTS_SQL`]: `CROSS JOIN` keeps the recursion row on
/// the outside and `INDEXED BY` makes each step a lookup by child code.
const ANCESTORS_SQL: &str = "
    WITH RECURSIVE anc_cte(code) AS (
        SELECT parent_code
        FROM   concept_hierarchy INDEXED BY idx_hierarchy_child
        WHERE  system_id = ?1 AND child_code = ?2
        UNION
        SELECT h.parent_code
        FROM   anc_cte a
        CROSS JOIN concept_hierarchy h INDEXED BY idx_hierarchy_child
        WHERE  h.system_id = ?1 AND h.child_code = a.code
    )
    SELECT c.code, c.display
    FROM   anc_cte a
    CROSS JOIN concepts c
    WHERE  c.system_id = ?1 AND c.code = a.code
";

/// Fetch descendants of `root_code` using a recursive CTE.
///
/// When `include_self` is `true` (`<< operator`), the root concept is also
/// included in the result.
fn fetch_descendants(
    conn: &Connection,
    system_id: &str,
    root_code: &str,
    include_self: bool,
    budget: &ReadBudget,
) -> Result<HashMap<String, ResolvedConcept>, HtsError> {
    let mut map = collect_query(conn, DESCENDANTS_SQL, system_id, root_code, budget)?;

    if include_self {
        // Also add the root concept itself.
        let self_row: Option<Option<String>> = conn
            .query_row(
                "SELECT display FROM concepts WHERE system_id = ?1 AND code = ?2",
                rusqlite::params![system_id, root_code],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e: rusqlite::Error| HtsError::StorageError(e.to_string()))?;

        if let Some(display) = self_row {
            budget.charge()?;
            map.entry(root_code.to_string()).or_insert(ResolvedConcept {
                code: root_code.to_string(),
                display,
            });
        }
    } else {
        // Reached again only through a cycle: a concept is not one of its
        // own strict descendants, as the closure-table reads have it.
        map.remove(root_code);
    }

    Ok(map)
}

/// Fetch ancestors of `start_code` using a recursive CTE.
///
/// When `include_self` is `true` (`>> operator`), the start concept is also
/// included in the result.
fn fetch_ancestors(
    conn: &Connection,
    system_id: &str,
    start_code: &str,
    include_self: bool,
    budget: &ReadBudget,
) -> Result<HashMap<String, ResolvedConcept>, HtsError> {
    let mut map = collect_query(conn, ANCESTORS_SQL, system_id, start_code, budget)?;

    if include_self {
        let self_row: Option<Option<String>> = conn
            .query_row(
                "SELECT display FROM concepts WHERE system_id = ?1 AND code = ?2",
                rusqlite::params![system_id, start_code],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e: rusqlite::Error| HtsError::StorageError(e.to_string()))?;

        if let Some(display) = self_row {
            budget.charge()?;
            map.entry(start_code.to_string())
                .or_insert(ResolvedConcept {
                    code: start_code.to_string(),
                    display,
                });
        }
    } else {
        // Reached again only through a cycle, see `fetch_descendants`.
        map.remove(start_code);
    }

    Ok(map)
}

/// Execute a two-parameter `(system_id, code)` query and collect results into
/// a `HashMap<code, ResolvedConcept>`.
fn collect_query(
    conn: &Connection,
    sql: &str,
    system_id: &str,
    code: &str,
    budget: &ReadBudget,
) -> Result<HashMap<String, ResolvedConcept>, HtsError> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    let rows = stmt
        .query_map(rusqlite::params![system_id, code], |row| {
            Ok(ResolvedConcept {
                code: row.get(0)?,
                display: row.get(1)?,
            })
        })
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    read_within(rows, budget)
}

/// Collects the concepts of one term, counting each against `budget` as it
/// is read.
fn read_within(
    rows: impl Iterator<Item = rusqlite::Result<ResolvedConcept>>,
    budget: &ReadBudget,
) -> Result<HashMap<String, ResolvedConcept>, HtsError> {
    let mut map = HashMap::new();
    for row in rows {
        let concept = row.map_err(|e| HtsError::StorageError(e.to_string()))?;
        budget.charge()?;
        map.insert(concept.code.clone(), concept);
    }
    Ok(map)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::backends::SqliteTerminologyBackend;
    use crate::ecl::parser;

    /// Minimal hierarchy for tests:
    ///
    /// ```text
    /// ROOT (000)
    /// └── Disease (100)
    ///     ├── Infectious (101)
    ///     │   ├── Bacterial (102)
    ///     │   └── Viral (103)
    ///     └── Chronic (104)
    ///         └── Diabetes (105)
    /// ```
    fn setup_db() -> (SqliteTerminologyBackend, String) {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let pool = backend.pool();
        let conn = pool.get().unwrap();

        let now = "2024-01-01T00:00:00Z";
        let sys_id = "test-system-id";

        conn.execute(
            "INSERT INTO code_systems (id, url, version, name, status, content, created_at, updated_at)
             VALUES (?1, 'http://snomed.info/sct', '20240101', 'SNOMED CT', 'active', 'complete', ?2, ?2)",
            rusqlite::params![sys_id, now],
        ).unwrap();

        let concepts = [
            ("000", "Root"),
            ("100", "Disease"),
            ("101", "Infectious Disease"),
            ("102", "Bacterial Disease"),
            ("103", "Viral Disease"),
            ("104", "Chronic Disease"),
            ("105", "Diabetes"),
        ];

        for (code, display) in concepts {
            conn.execute(
                "INSERT INTO concepts (system_id, code, display) VALUES (?1, ?2, ?3)",
                rusqlite::params![sys_id, code, display],
            )
            .unwrap();
        }

        let edges = [
            ("000", "100"),
            ("100", "101"),
            ("100", "104"),
            ("101", "102"),
            ("101", "103"),
            ("104", "105"),
        ];

        for (parent, child) in edges {
            conn.execute(
                "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![sys_id, parent, child],
            )
            .unwrap();
        }

        drop(conn);
        (backend, sys_id.to_string())
    }

    fn eval(backend: &SqliteTerminologyBackend, system_id: &str, ecl: &str) -> Vec<String> {
        let expr = parser::parse(ecl).expect("parse failed");
        let conn = backend.pool().get().unwrap();
        let mut codes: Vec<String> = evaluate(&conn, system_id, &expr)
            .expect("eval failed")
            .into_iter()
            .map(|c| c.code)
            .collect();
        codes.sort();
        codes
    }

    // ── Exact concept ─────────────────────────────────────────────────────────

    #[test]
    fn exact_concept_returns_single() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "100");
        assert_eq!(codes, vec!["100"]);
    }

    #[test]
    fn exact_concept_not_found_returns_empty() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "999");
        assert!(codes.is_empty());
    }

    // ── Wildcard ──────────────────────────────────────────────────────────────

    #[test]
    fn wildcard_returns_all_concepts() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "*");
        assert_eq!(codes.len(), 7);
    }

    // ── Descendant of (<) ────────────────────────────────────────────────────

    #[test]
    fn descendant_of_disease_does_not_include_self() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "< 100");
        assert!(!codes.contains(&"100".to_string()), "self must be excluded");
        assert!(codes.contains(&"101".to_string()));
        assert!(codes.contains(&"102".to_string()));
        assert!(codes.contains(&"103".to_string()));
        assert!(codes.contains(&"104".to_string()));
        assert!(codes.contains(&"105".to_string()));
        assert_eq!(codes.len(), 5);
    }

    #[test]
    fn descendant_of_leaf_returns_empty() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "< 105");
        assert!(codes.is_empty());
    }

    #[test]
    fn descendant_of_infectious_returns_direct_and_indirect() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "< 101");
        assert_eq!(codes, vec!["102", "103"]);
    }

    // ── Descendant or self (<<) ───────────────────────────────────────────────

    #[test]
    fn descendant_or_self_includes_root() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "<< 100");
        assert!(codes.contains(&"100".to_string()), "self must be included");
        assert_eq!(codes.len(), 6);
    }

    #[test]
    fn descendant_or_self_leaf_returns_only_self() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "<< 105");
        assert_eq!(codes, vec!["105"]);
    }

    // ── Ancestor of (>) ───────────────────────────────────────────────────────

    #[test]
    fn ancestor_of_does_not_include_self() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "> 105");
        assert!(!codes.contains(&"105".to_string()), "self must be excluded");
        assert!(codes.contains(&"104".to_string()));
        assert!(codes.contains(&"100".to_string()));
        assert!(codes.contains(&"000".to_string()));
        assert_eq!(codes.len(), 3);
    }

    #[test]
    fn ancestor_of_root_returns_empty() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "> 000");
        assert!(codes.is_empty());
    }

    // ── Ancestor or self (>>) ─────────────────────────────────────────────────

    #[test]
    fn ancestor_or_self_includes_self() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, ">> 105");
        assert!(codes.contains(&"105".to_string()), "self must be included");
        assert_eq!(codes.len(), 4);
    }

    // ── AND (intersection) ────────────────────────────────────────────────────

    #[test]
    fn and_intersection_overlapping() {
        let (backend, sys_id) = setup_db();
        // descendants of 100 ∩ descendants of 101 = descendants of 101
        let codes = eval(&backend, &sys_id, "< 100 AND < 101");
        assert_eq!(codes, vec!["102", "103"]);
    }

    #[test]
    fn and_intersection_disjoint_returns_empty() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "<< 101 AND << 104");
        assert!(codes.is_empty());
    }

    // ── OR (union) ────────────────────────────────────────────────────────────

    #[test]
    fn or_union_combines_sets() {
        let (backend, sys_id) = setup_db();
        let codes = eval(&backend, &sys_id, "<< 102 OR << 105");
        assert_eq!(codes, vec!["102", "105"]);
    }

    #[test]
    fn or_union_no_duplicates() {
        let (backend, sys_id) = setup_db();
        // Both sides include 100; result must deduplicate.
        let codes = eval(&backend, &sys_id, "<< 100 OR << 100");
        let unique: HashSet<_> = codes.iter().cloned().collect();
        assert_eq!(codes.len(), unique.len(), "duplicates found: {codes:?}");
    }

    // ── MINUS (exclusion) ─────────────────────────────────────────────────────

    #[test]
    fn minus_removes_subtree() {
        let (backend, sys_id) = setup_db();
        // All of 100's descendants minus infectious subtree
        let codes = eval(&backend, &sys_id, "< 100 MINUS << 101");
        // Remaining: 104, 105 (infectious subtree 101/102/103 removed)
        assert!(!codes.contains(&"101".to_string()));
        assert!(!codes.contains(&"102".to_string()));
        assert!(!codes.contains(&"103".to_string()));
        assert!(codes.contains(&"104".to_string()));
        assert!(codes.contains(&"105".to_string()));
    }

    #[test]
    fn minus_removes_nothing_if_disjoint() {
        let (backend, sys_id) = setup_db();
        let left = eval(&backend, &sys_id, "<< 101");
        let codes = eval(&backend, &sys_id, "<< 101 MINUS << 104");
        assert_eq!(codes, left);
    }

    // ── Compound / grouped ────────────────────────────────────────────────────

    #[test]
    fn compound_grouped_expression() {
        let (backend, sys_id) = setup_db();
        // (infectious OR chronic) AND leaf of chronic = diabetes
        let codes = eval(&backend, &sys_id, "(<< 101 OR << 104) AND << 105");
        assert_eq!(codes, vec!["105"]);
    }

    // ── Query plans ───────────────────────────────────────────────────────────

    fn query_plan(backend: &SqliteTerminologyBackend, sql: &str) -> Vec<String> {
        let conn = backend.pool().get().unwrap();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(rusqlite::params!["test-system-id", "000"], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    /// Every table access of the walk must be a lookup that binds the code
    /// column; a step that binds only `system_id` reads the whole system for
    /// each row walked.
    fn assert_walk_is_keyed(plan: &[String], hierarchy_key: &str) {
        let searches: Vec<&String> = plan.iter().filter(|l| l.starts_with("SEARCH")).collect();
        assert_eq!(searches.len(), 3, "plan: {plan:#?}");
        let hierarchy = format!("(system_id=? AND {hierarchy_key}=?)");
        assert!(searches[0].contains(hierarchy.as_str()), "plan: {plan:#?}");
        assert!(searches[1].contains(hierarchy.as_str()), "plan: {plan:#?}");
        assert!(
            searches[2].contains("(system_id=? AND code=?)"),
            "plan: {plan:#?}"
        );
        assert!(
            !plan.iter().any(|l| l.contains("AUTOMATIC")),
            "plan: {plan:#?}"
        );
    }

    #[test]
    fn descendant_walk_looks_up_each_step_by_parent_code() {
        let (backend, _) = setup_db();
        assert_walk_is_keyed(&query_plan(&backend, DESCENDANTS_SQL), "parent_code");
    }

    #[test]
    fn ancestor_walk_looks_up_each_step_by_child_code() {
        let (backend, _) = setup_db();
        assert_walk_is_keyed(&query_plan(&backend, ANCESTORS_SQL), "child_code");
    }

    /// 40,000 children under one root. A walk that reads the hierarchy once
    /// per child needs minutes for this; keyed lookups need well under a
    /// second, so the bound is loose enough for a slow machine.
    #[test]
    fn descendants_of_a_wide_root_are_fetched_in_linear_time() {
        const CHILDREN: usize = 40_000;
        let (backend, sys_id) = setup_db();
        {
            let mut conn = backend.pool().get().unwrap();
            let tx = conn.transaction().unwrap();
            {
                let mut concept = tx
                    .prepare("INSERT INTO concepts (system_id, code, display) VALUES (?1, ?2, ?2)")
                    .unwrap();
                let mut edge = tx
                    .prepare(
                        "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                         VALUES (?1, '105', ?2)",
                    )
                    .unwrap();
                for i in 0..CHILDREN {
                    let code = format!("w{i}");
                    concept.execute(rusqlite::params![sys_id, code]).unwrap();
                    edge.execute(rusqlite::params![sys_id, code]).unwrap();
                }
            }
            tx.commit().unwrap();
        }

        let started = std::time::Instant::now();
        let down = eval(&backend, &sys_id, "<< 105");
        let up = eval(&backend, &sys_id, ">> w7");
        let elapsed = started.elapsed();

        assert_eq!(down.len(), CHILDREN + 1);
        assert_eq!(up, vec!["000", "100", "104", "105", "w7"]);
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "took {elapsed:?}"
        );
    }

    #[test]
    fn a_hierarchy_cycle_does_not_loop() {
        let (backend, sys_id) = setup_db();
        backend
            .pool()
            .get()
            .unwrap()
            .execute(
                "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES (?1, '105', '100')",
                rusqlite::params![sys_id],
            )
            .unwrap();
        // 104 is on the cycle, so the walk comes back to it; `<` and `>`
        // leave the focus concept out all the same, as they are defined to.
        assert_eq!(
            eval(&backend, &sys_id, "< 104"),
            vec!["100", "101", "102", "103", "105"]
        );
        assert_eq!(
            eval(&backend, &sys_id, "<< 104"),
            vec!["100", "101", "102", "103", "104", "105"]
        );
        assert_eq!(eval(&backend, &sys_id, "> 104"), vec!["000", "100", "105"]);
    }

    #[test]
    fn a_hierarchy_edge_to_an_unknown_code_is_not_returned() {
        let (backend, sys_id) = setup_db();
        backend
            .pool()
            .get()
            .unwrap()
            .execute(
                "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES (?1, '105', 'ghost')",
                rusqlite::params![sys_id],
            )
            .unwrap();
        assert_eq!(eval(&backend, &sys_id, "<< 105"), vec!["105"]);
    }

    // ── Display values ────────────────────────────────────────────────────────

    #[test]
    fn resolved_concepts_carry_display() {
        let (backend, sys_id) = setup_db();
        let expr = parser::parse("<< 105").unwrap();
        let conn = backend.pool().get().unwrap();
        let results = evaluate(&conn, &sys_id, &expr).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].display.as_deref(), Some("Diabetes"));
    }

    // ── Read budget ───────────────────────────────────────────────────────────

    fn eval_within(ecl: &str, max_concepts_read: usize) -> Result<usize, HtsError> {
        let (backend, sys_id) = setup_db();
        let conn = backend.pool().get().unwrap();
        let expr = parser::parse(ecl).unwrap();
        evaluate_within(&conn, &sys_id, &expr, max_concepts_read).map(|found| found.len())
    }

    #[test]
    fn terms_within_the_read_budget_are_evaluated() {
        assert_eq!(eval_within("*", 7).unwrap(), 7);
        assert_eq!(eval_within("<< 100", 6).unwrap(), 6);
        assert_eq!(eval_within("* MINUS << 100", 13).unwrap(), 1);
    }

    #[test]
    fn terms_reading_past_the_budget_are_refused() {
        for (ecl, budget) in [
            ("*", 6),
            ("<< 100", 5),
            (">> 105", 3),
            ("* OR *", 13),
            ("* MINUS << 100", 12),
            ("(* OR *) AND (* OR *)", 27),
        ] {
            let err = eval_within(ecl, budget).unwrap_err();
            assert!(
                matches!(err, HtsError::ExpansionTooCostly(_)),
                "{ecl}: {err}"
            );
            let outcome = serde_json::to_string(&err.to_outcome()).unwrap();
            assert!(outcome.contains("VALUESET_TOO_COSTLY"), "{ecl}: {outcome}");
            assert!(
                err.to_string()
                    .contains(&format!("more than the maximum of {budget} concepts")),
                "{ecl}: {err}"
            );
        }
    }
}
