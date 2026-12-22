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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;

use crate::error::HtsError;
use crate::types::ExpansionContains;

/// Most work one compose expansion may do, nested references included. One
/// unit is one code gathered from a CodeSystem or ValueSet.
///
/// About eight complete SNOMED CT editions. The entries gathered are held in
/// memory, so this is also what bounds the memory of one expansion.
pub(crate) const MAX_EXPANSION_WORK: usize = 3_000_000;

/// Work counted for resolving one `valueSet[]` reference, whatever it holds.
const REFERENCE_WORK: usize = 100;

/// Bytes of compose JSON parsed, or of warnings repeated, per unit of work.
const BYTES_PER_WORK_UNIT: usize = 100;

/// The work done so far for one request's compose.
#[derive(Debug, Default)]
pub(crate) struct ExpansionBudget {
    spent: usize,
}

impl ExpansionBudget {
    /// Counts `codes` gathered codes.
    ///
    /// # Errors
    ///
    /// `HtsError::TooCostly` once the total passes [`MAX_EXPANSION_WORK`].
    pub(crate) fn charge_codes(&mut self, codes: usize) -> Result<(), HtsError> {
        self.spent = self.spent.saturating_add(codes);
        if self.spent > MAX_EXPANSION_WORK {
            return Err(HtsError::TooCostly(format!(
                "the ValueSet compose gathers more than the maximum of {MAX_EXPANSION_WORK} \
                 codes over all its include, exclude and valueSet entries"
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
    pub(crate) codes: Vec<ExpansionContains>,
    /// Warnings raised while expanding it, repeated for every use.
    pub(crate) warnings: Vec<String>,
}

impl RefExpansion {
    pub(crate) fn warning_bytes(&self) -> usize {
        self.warnings.iter().map(String::len).sum()
    }
}

/// The expansions of the references that the clauses of one `include[]` or
/// `exclude[]` array name more than once.
///
/// Scoped to one array of one compose: the ValueSets already being expanded
/// above it, and so the outcome of the cycle check, are then the same for
/// every use of a reference.
pub(crate) struct RefMemo<'a> {
    repeated: HashSet<&'a str>,
    done: HashMap<&'a str, Arc<RefExpansion>>,
}

impl<'a> RefMemo<'a> {
    pub(crate) fn new(clauses: &'a [Value]) -> Self {
        let mut seen = HashSet::new();
        let repeated = clauses
            .iter()
            .filter_map(|clause| clause["valueSet"].as_array())
            .flatten()
            .filter_map(Value::as_str)
            .filter(|reference| !seen.insert(*reference))
            .collect();
        Self {
            repeated,
            done: HashMap::new(),
        }
    }

    pub(crate) fn get(&self, reference: &str) -> Option<Arc<RefExpansion>> {
        self.done.get(reference).cloned()
    }

    /// Hands `expansion` back, keeping it when `reference` is used again.
    pub(crate) fn store(
        &mut self,
        reference: &'a str,
        expansion: RefExpansion,
    ) -> Arc<RefExpansion> {
        let expansion = Arc::new(expansion);
        if self.repeated.contains(reference) {
            self.done.insert(reference, Arc::clone(&expansion));
        }
        expansion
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
            Err(HtsError::TooCostly(_))
        ));
        assert!(matches!(
            ExpansionBudget::default().charge_codes(usize::MAX),
            Err(HtsError::TooCostly(_))
        ));
    }

    #[test]
    fn only_repeated_references_are_kept() {
        let clauses = [
            json!({"valueSet": ["a", "b"]}),
            json!({"system": "s"}),
            json!({"valueSet": ["a"]}),
        ];
        let mut memo = RefMemo::new(&clauses);
        memo.store("a", RefExpansion::default());
        memo.store("b", RefExpansion::default());
        assert!(memo.get("a").is_some());
        assert!(memo.get("b").is_none());
    }
}
