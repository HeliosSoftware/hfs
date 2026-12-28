//! Reading `concept_closure` when it does not hold the whole hierarchy.
//!
//! A deferred (chunked) import keeps the closure it finds and marks it as
//! stale, and a plain one drops it until its concepts are committed. A reader
//! that needs every ancestor or descendant checks [`covered_sql`] first. If the
//! closure does not cover the code, it runs the same query behind
//! [`walk_sql`], which puts the rows it needs in the place of the table.

/// Which rows of the closure a query reads.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Walk {
    /// Those with the code as the ancestor.
    Descendants,
    /// Those with the code as the descendant.
    Ancestors,
}

/// A condition: the closure holds every ancestor and descendant of a code. The
/// arguments are the placeholders of the system and the code.
///
/// False for a code that does not exist, for which a walk finds nothing either.
pub(crate) fn covered_sql(system: &str, code: &str) -> String {
    // A closure links every concept to itself.
    format!(
        "(EXISTS(SELECT 1 FROM concept_closure
                 WHERE system_id = {system} AND ancestor_code = {code}
                   AND descendant_code = {code})
          AND NOT EXISTS(SELECT 1 FROM concept_closure_stale WHERE system_id = {system}))"
    )
}

/// The start of a query that makes `concept_closure` mean, in the rest of it,
/// the rows for one code read from `concept_hierarchy`. The arguments are the
/// placeholders of the system and the code.
pub(crate) fn walk_sql(walk: Walk, system: &str, code: &str) -> String {
    let (ancestor, descendant, from, to) = match walk {
        Walk::Descendants => ("w.ancestor_code", "c.code", "parent_code", "child_code"),
        Walk::Ancestors => ("c.code", "w.descendant_code", "child_code", "parent_code"),
    };
    let reached = match walk {
        Walk::Descendants => "w.descendant_code",
        Walk::Ancestors => "w.ancestor_code",
    };
    // `CROSS JOIN` keeps SQLite from reading the whole hierarchy at each step.
    // Like the closure, the walk goes through existing concepts only.
    format!(
        "WITH RECURSIVE concept_closure(system_id, ancestor_code, descendant_code) AS (
             SELECT system_id, code, code FROM concepts
             WHERE  system_id = {system} AND code = {code}
             UNION
             SELECT w.system_id, {ancestor}, {descendant}
             FROM   concept_closure w
             CROSS JOIN concept_hierarchy h
             CROSS JOIN concepts c
             WHERE  h.system_id = {system} AND h.{from} = {reached}
               AND  c.system_id = {system} AND c.code = h.{to}
         )
         "
    )
}
