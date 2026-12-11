//! Building a `$closure` ConceptMap group from each input code's ancestors,
//! shared by every backend.
//!
//! Backends differ only in how they load a code's ancestors; once each
//! distinct input code's ancestors are in hand, pairing them is pure and lives
//! here, so a request costs one ancestor walk per distinct code on every
//! backend rather than one per ordered pair.
//!
//! A pair is kept as two positions into the group's input codes, four bytes
//! each, and the answer is serialized from those positions (#3506).

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use crate::error::HtsError;
use crate::types::ClosureGroup;

/// Most `target` entries one `$closure` answer may hold, summed over every
/// code system of the request. Related input codes pair off quadratically, so
/// the answer is bounded by its own size rather than by the number of codes.
pub(crate) const MAX_CLOSURE_TARGETS: usize = 50_000;

/// Running count of the `target` entries a `$closure` request has earned so
/// far, checked as each input code's ancestors are loaded so that an answer
/// past [`MAX_CLOSURE_TARGETS`] is refused before it is built.
#[derive(Debug, Default)]
pub(crate) struct TargetBudget {
    used: usize,
}

impl TargetBudget {
    /// Counts `targets` more entries of the answer, as returned by
    /// [`GroupPairs::record`].
    ///
    /// Returns [`HtsError::TooCostly`] once the request's total passes
    /// [`MAX_CLOSURE_TARGETS`].
    pub(crate) fn charge(&mut self, targets: usize) -> Result<(), HtsError> {
        self.used = self.used.saturating_add(targets);
        if self.used > MAX_CLOSURE_TARGETS {
            return Err(HtsError::TooCostly(format!(
                "$closure answer would hold more than {MAX_CLOSURE_TARGETS} targets; \
                 send fewer related concepts per request"
            )));
        }
        Ok(())
    }
}

/// The distinct input codes of one code system, in first-seen order, and the
/// position of each.
pub(crate) struct InputCodes<'a> {
    codes: Vec<&'a str>,
    positions: HashMap<&'a str, u32>,
}

impl<'a> InputCodes<'a> {
    /// Indexes `codes`, keeping the first occurrence of a repeated code.
    pub(crate) fn new(codes: &[&'a str]) -> Self {
        let mut distinct = Vec::with_capacity(codes.len());
        let mut positions = HashMap::with_capacity(codes.len());
        for &code in codes {
            if let Entry::Vacant(slot) = positions.entry(code) {
                slot.insert(distinct.len() as u32);
                distinct.push(code);
            }
        }
        Self {
            codes: distinct,
            positions,
        }
    }

    /// The distinct codes, in first-seen order.
    pub(crate) fn codes(&self) -> &[&'a str] {
        &self.codes
    }

    /// Where `code` is among the distinct codes, if it is one of them.
    pub(crate) fn position(&self, code: &str) -> Option<u32> {
        self.positions.get(code).copied()
    }
}

/// The ancestor/descendant pairs of one `$closure` group, collected as each
/// input code's ancestors are loaded.
pub(crate) struct GroupPairs {
    descendants: Vec<Vec<u32>>,
}

impl GroupPairs {
    /// No pairs yet over the codes of `input`.
    pub(crate) fn new(input: &InputCodes<'_>) -> Self {
        Self {
            descendants: vec![Vec::new(); input.codes().len()],
        }
    }

    /// Records the code at position `descendant` under each of `ancestors`,
    /// which are positions of input codes without repeats, and returns how
    /// many targets that added to the answer.
    ///
    /// A code listed among its own ancestors (a hierarchy cycle) is never
    /// paired with itself. Record the codes in input order: each ancestor
    /// lists its descendants in the order they were recorded.
    pub(crate) fn record(&mut self, descendant: u32, ancestors: &[u32]) -> usize {
        let mut added = 0;
        for &ancestor in ancestors {
            if ancestor == descendant {
                continue;
            }
            if let Some(below) = self.descendants.get_mut(ancestor as usize) {
                below.push(descendant);
                added += 1;
            }
        }
        added
    }

    /// The group for code system `system`, or `None` when no input code is an
    /// ancestor of another.
    pub(crate) fn into_group(self, system: &str, input: &InputCodes<'_>) -> Option<ClosureGroup> {
        if self.descendants.iter().all(Vec::is_empty) {
            return None;
        }
        let codes = input.codes().iter().map(|code| code.to_string()).collect();
        Some(ClosureGroup::new(
            system.to_string(),
            codes,
            self.descendants,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The group over `codes` in which `ancestors[i]` are the ancestors of
    /// `codes[i]`; ancestors outside `codes` are dropped as a backend does.
    fn group(codes: &[&str], ancestors: &[&[&str]]) -> Option<ClosureGroup> {
        let input = InputCodes::new(codes);
        let mut pairs = GroupPairs::new(&input);
        for (code, above) in input.codes().iter().zip(ancestors) {
            let above: Vec<u32> = above
                .iter()
                .filter_map(|ancestor| input.position(ancestor))
                .collect();
            pairs.record(input.position(code).unwrap(), &above);
        }
        pairs.into_group("http://example.org/cs", &input)
    }

    #[test]
    fn distinct_codes_keep_their_first_position() {
        let input = InputCodes::new(&["b", "a", "b", "c", "a"]);
        assert_eq!(input.codes(), ["b", "a", "c"]);
        assert_eq!(input.position("b"), Some(0));
        assert_eq!(input.position("a"), Some(1));
        assert_eq!(input.position("c"), Some(2));
        assert_eq!(input.position("d"), None);
    }

    #[test]
    fn each_ancestor_lists_its_input_descendants_in_input_order() {
        let group = group(
            &["leaf", "root", "mid"],
            &[&["mid", "root"], &[], &["root", "outside"]],
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&group).unwrap(),
            json!({
                "source": "http://example.org/cs",
                "target": "http://example.org/cs",
                "element": [
                    {"code": "root", "target": [
                        {"code": "leaf", "equivalence": "subsumes"},
                        {"code": "mid", "equivalence": "subsumes"}
                    ]},
                    {"code": "mid", "target": [
                        {"code": "leaf", "equivalence": "subsumes"}
                    ]}
                ]
            })
        );
        assert_eq!(group.target_count(), 3);
    }

    #[test]
    fn unrelated_codes_make_no_group() {
        assert!(group(&["a", "b"], &[&[], &["outside"]]).is_none());
    }

    #[test]
    fn recording_returns_one_target_per_input_ancestor() {
        let input = InputCodes::new(&["leaf", "root", "mid"]);
        let mut pairs = GroupPairs::new(&input);
        assert_eq!(pairs.record(0, &[2, 1]), 2);
        assert_eq!(pairs.record(1, &[]), 0);
        assert_eq!(pairs.record(2, &[1]), 1);
    }

    #[test]
    fn recording_does_not_count_a_code_against_itself() {
        let input = InputCodes::new(&["a", "b"]);
        let mut pairs = GroupPairs::new(&input);
        assert_eq!(pairs.record(0, &[0, 1]), 1);
        assert_eq!(pairs.record(1, &[0, 1]), 1);
    }

    #[test]
    fn the_budget_adds_up_what_is_charged() {
        let mut budget = TargetBudget::default();
        budget.charge(2).unwrap();
        budget.charge(0).unwrap();
        budget.charge(1).unwrap();
        assert_eq!(budget.used, 3);
    }

    #[test]
    fn the_budget_is_spent_exactly_at_the_limit_and_refuses_one_more() {
        let mut budget = TargetBudget::default();
        budget.charge(MAX_CLOSURE_TARGETS).unwrap();
        budget.charge(0).unwrap();
        let err = budget.charge(1).unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
    }

    #[test]
    fn the_budget_adds_up_across_code_systems() {
        let half = MAX_CLOSURE_TARGETS / 2 + 1;
        let mut budget = TargetBudget::default();
        budget.charge(half).unwrap();
        let err = budget.charge(half).unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
    }

    #[test]
    fn a_code_in_a_cycle_is_not_its_own_target() {
        let group = group(&["a", "b"], &[&["a", "b"], &["a", "b"]]).unwrap();
        assert_eq!(
            serde_json::to_value(&group).unwrap()["element"],
            json!([
                {"code": "a", "target": [{"code": "b", "equivalence": "subsumes"}]},
                {"code": "b", "target": [{"code": "a", "equivalence": "subsumes"}]},
            ])
        );
    }
}
