//! Bounds on the work one `ValueSet.compose` expansion may do, shared by both
//! backends.
//!
//! A small compose can ask for a large amount of work: each `include` that
//! names the same CodeSystem or ValueSet yields all its codes again, and
//! nested `valueSet[]` references multiply level by level. [`RefMemo`]
//! expands a reference repeated within one compose once. What cannot be
//! shared, because the answer itself repeats the codes or because the same
//! ValueSet is reached along different paths, counts against an
//! [`ExpansionBudget`].
//!
//! Codes are counted where they are read from the store. The first clause that
//! uses a reference adds nothing to that; every further clause counts the
//! codes of the reference again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;

use crate::error::HtsError;
use crate::types::ExpansionContains;

/// Most work one compose expansion may do, nested references included, unless
/// the backend sets another limit. One unit is one code gathered from a
/// CodeSystem or ValueSet.
///
/// About eight complete SNOMED CT editions. The entries gathered are held in
/// memory, so this is also what bounds the memory of one expansion.
pub(crate) const MAX_EXPANSION_WORK: usize = 3_000_000;

/// Work counted for resolving one `valueSet[]` reference, whatever it holds.
const REFERENCE_WORK: usize = 100;

/// Bytes of compose JSON parsed, or of warnings repeated, per unit of work.
const BYTES_PER_WORK_UNIT: usize = 100;

/// The work done so far for one request's compose.
#[derive(Debug)]
pub(crate) struct ExpansionBudget {
    spent: usize,
    limit: usize,
}

impl Default for ExpansionBudget {
    fn default() -> Self {
        Self::with_limit(MAX_EXPANSION_WORK)
    }
}

impl ExpansionBudget {
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self { spent: 0, limit }
    }

    /// `LIMIT` for a query whose rows are counted: one more than fits, so that
    /// [`Self::charge_codes`] sees the excess without the rest being read.
    #[cfg(feature = "postgres")]
    pub(crate) fn row_limit(&self) -> i64 {
        i64::try_from(self.limit.saturating_sub(self.spent))
            .unwrap_or(i64::MAX)
            .saturating_add(1)
    }

    /// Counts `codes` gathered codes.
    ///
    /// # Errors
    ///
    /// `HtsError::ExpansionTooCostly` once the total passes the limit.
    pub(crate) fn charge_codes(&mut self, codes: usize) -> Result<(), HtsError> {
        self.spent = self.spent.saturating_add(codes);
        if self.spent > self.limit {
            return Err(HtsError::ExpansionTooCostly(format!(
                "the ValueSet compose gathers more than the maximum of {} codes \
                 over all its include, exclude and valueSet entries",
                self.limit
            )));
        }
        Ok(())
    }

    /// Counts the resolution of one `valueSet[]` reference.
    pub(crate) fn charge_reference(&mut self) -> Result<(), HtsError> {
        self.charge_codes(REFERENCE_WORK)
    }

    /// Counts `bytes` of compose JSON parsed or of warnings repeated.
    pub(crate) fn charge_bytes(&mut self, bytes: usize) -> Result<(), HtsError> {
        self.charge_codes(bytes / BYTES_PER_WORK_UNIT)
    }
}

/// What one `valueSet[]` reference expanded to.
#[derive(Debug, Default)]
pub(crate) struct RefExpansion {
    pub(crate) codes: Arc<Vec<ExpansionContains>>,
    /// Warnings raised while expanding it, repeated for every use.
    pub(crate) warnings: Vec<String>,
}

impl RefExpansion {
    pub(crate) fn warning_bytes(&self) -> usize {
        self.warnings.iter().map(String::len).sum()
    }
}

/// The references of one clause of a compose, repeats included.
fn references(clause: &Value) -> impl Iterator<Item = &str> {
    clause["valueSet"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

struct MemoEntry {
    expansion: Arc<RefExpansion>,
    used: bool,
}

/// The expansions of the references in one `include[]` or `exclude[]` array.
/// For each clause, the backend expands the [`missing`](Self::missing)
/// references, [stores](Self::store) them and reads them all back with
/// [`use_clause`](Self::use_clause).
///
/// Scoped to one array of one compose: the ValueSets already being expanded
/// above it, and so the outcome of the cycle check, are then the same for
/// every use of a reference.
pub(crate) struct RefMemo<'a> {
    /// Uses of each reference still to come; an expansion is dropped at zero.
    pending: HashMap<&'a str, usize>,
    done: HashMap<&'a str, MemoEntry>,
}

impl<'a> RefMemo<'a> {
    pub(crate) fn new(clauses: &'a [Value]) -> Self {
        let mut pending = HashMap::new();
        for reference in clauses.iter().flat_map(references) {
            *pending.entry(reference).or_insert(0) += 1;
        }
        Self {
            pending,
            done: HashMap::new(),
        }
    }

    /// The references of `clause` not expanded yet, each one once, in order.
    pub(crate) fn missing(&self, clause: &'a Value) -> Vec<&'a str> {
        let mut seen = HashSet::new();
        references(clause)
            .filter(|r| !self.done.contains_key(r) && seen.insert(*r))
            .collect()
    }

    pub(crate) fn store(&mut self, reference: &'a str, expansion: RefExpansion) {
        self.done.insert(
            reference,
            MemoEntry {
                expansion: Arc::new(expansion),
                used: false,
            },
        );
    }

    /// The expansions of the different references of `clause`, in order. A
    /// repeat within the clause adds none, since intersecting with the same
    /// set again changes nothing, but its warnings are repeated.
    ///
    /// # Errors
    ///
    /// `HtsError::ExpansionTooCostly` when reusing expansions passes the budget.
    pub(crate) fn use_clause(
        &mut self,
        clause: &'a Value,
        budget: &mut ExpansionBudget,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<Arc<RefExpansion>>, HtsError> {
        let mut seen = HashSet::new();
        let mut expansions = Vec::new();
        for reference in references(clause) {
            let Some(entry) = self.done.get_mut(reference) else {
                continue;
            };
            let expansion = Arc::clone(&entry.expansion);
            let reused = std::mem::replace(&mut entry.used, true);
            if reused {
                budget.charge_bytes(expansion.warning_bytes())?;
            }
            warnings.extend_from_slice(&expansion.warnings);
            if seen.insert(reference) {
                if reused {
                    budget.charge_codes(expansion.codes.len())?;
                }
                expansions.push(expansion);
            }
            if let Some(pending) = self.pending.get_mut(reference) {
                *pending -= 1;
                if *pending == 0 {
                    self.done.remove(reference);
                }
            }
        }
        Ok(expansions)
    }
}

/// The ValueSets of a `contained[]` array, with their ids, in order.
pub(crate) fn contained_value_sets(contained: &[Value]) -> impl Iterator<Item = (&str, &Value)> {
    contained
        .iter()
        .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some("ValueSet"))
        .filter_map(|r| Some((r.get("id")?.as_str()?, r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_budget_refuses_work_past_the_limit() {
        let mut budget = ExpansionBudget::default();
        budget.charge_codes(MAX_EXPANSION_WORK).unwrap();
        assert!(matches!(
            budget.charge_codes(1),
            Err(HtsError::ExpansionTooCostly(_))
        ));
        assert!(matches!(
            ExpansionBudget::default().charge_codes(usize::MAX),
            Err(HtsError::ExpansionTooCostly(_))
        ));
    }

    fn expansion(codes: usize, warning: &str) -> RefExpansion {
        RefExpansion {
            codes: Arc::new(vec![ExpansionContains::for_test("s", "c"); codes]),
            warnings: vec![warning.to_string()],
        }
    }

    #[test]
    fn only_a_repeated_use_of_a_reference_is_charged() {
        let clauses = [
            json!({"valueSet": ["a", "b", "a"]}),
            json!({"system": "s"}),
            json!({"valueSet": ["b"]}),
        ];
        let mut memo = RefMemo::new(&clauses);
        let mut budget = ExpansionBudget::default();
        let mut warnings = Vec::new();

        assert_eq!(memo.missing(&clauses[0]), ["a", "b"]);
        memo.store("a", expansion(3, "wa"));
        memo.store("b", expansion(5, "wb"));
        let used = memo
            .use_clause(&clauses[0], &mut budget, &mut warnings)
            .unwrap();
        assert_eq!(used.iter().map(|e| e.codes.len()).sum::<usize>(), 8);
        assert_eq!(warnings, ["wa", "wb", "wa"]);
        assert_eq!(budget.spent, 0);
        // `a` has no use left, `b` has one.
        assert!(!memo.done.contains_key("a"));

        assert!(memo.missing(&clauses[2]).is_empty());
        memo.use_clause(&clauses[2], &mut budget, &mut warnings)
            .unwrap();
        assert_eq!(budget.spent, 5);
        assert_eq!(warnings.len(), 4);
        assert!(memo.done.is_empty());
    }
}
