//! Building a `$closure` ConceptMap group from each input code's ancestors,
//! shared by every backend.
//!
//! Backends differ only in how they load a code's ancestors; once each
//! distinct input code's ancestors are in hand, pairing them is pure and lives
//! here, so a request costs one ancestor walk per distinct code on every
//! backend rather than one per ordered pair.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::error::HtsError;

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
    /// Counts the targets `code` adds to the answer: one under each of its
    /// `ancestors`, which must already be limited to the input codes. A code
    /// listed among its own ancestors is not counted against itself.
    ///
    /// Returns [`HtsError::TooCostly`] once the request's total passes
    /// [`MAX_CLOSURE_TARGETS`].
    pub(crate) fn charge(
        &mut self,
        code: &str,
        ancestors: &HashSet<String>,
    ) -> Result<(), HtsError> {
        let own = usize::from(ancestors.contains(code));
        self.used = self.used.saturating_add(ancestors.len() - own);
        if self.used > MAX_CLOSURE_TARGETS {
            return Err(HtsError::TooCostly(format!(
                "$closure answer would hold more than {MAX_CLOSURE_TARGETS} targets; \
                 send fewer related concepts per request"
            )));
        }
        Ok(())
    }
}

/// The distinct codes of `codes`, in first-seen order.
pub(crate) fn distinct_codes(codes: &[String]) -> Vec<&str> {
    let mut seen = HashSet::new();
    codes
        .iter()
        .map(String::as_str)
        .filter(|code| seen.insert(*code))
        .collect()
}

/// The `element` entries of a `$closure` group over `codes`, which must be
/// distinct: one per code that is an ancestor of another input code, listing
/// those codes as `subsumes` targets, both in input order.
///
/// `ancestors[i]` holds the ancestors of `codes[i]`; codes outside `codes`
/// are ignored, and a code listed among its own ancestors (a hierarchy cycle)
/// is never paired with itself.
pub(crate) fn closure_elements(codes: &[&str], ancestors: &[HashSet<String>]) -> Vec<Value> {
    codes
        .iter()
        .filter_map(|ancestor| {
            let targets: Vec<Value> = codes
                .iter()
                .zip(ancestors)
                .filter(|(descendant, above)| *descendant != ancestor && above.contains(*ancestor))
                .map(|(descendant, _)| json!({"code": descendant, "equivalence": "subsumes"}))
                .collect();
            (!targets.is_empty()).then(|| json!({"code": ancestor, "target": targets}))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(codes: &[&str]) -> HashSet<String> {
        codes.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn distinct_codes_keep_their_first_position() {
        let codes = ["b", "a", "b", "c", "a"].map(String::from);
        assert_eq!(distinct_codes(&codes), ["b", "a", "c"]);
    }

    #[test]
    fn each_ancestor_lists_its_input_descendants_in_input_order() {
        let codes = ["leaf", "root", "mid"];
        let ancestors = [set(&["mid", "root"]), set(&[]), set(&["root", "outside"])];
        assert_eq!(
            closure_elements(&codes, &ancestors),
            [
                json!({"code": "root", "target": [
                    {"code": "leaf", "equivalence": "subsumes"},
                    {"code": "mid", "equivalence": "subsumes"}
                ]}),
                json!({"code": "mid", "target": [
                    {"code": "leaf", "equivalence": "subsumes"}
                ]}),
            ]
        );
    }

    #[test]
    fn the_budget_counts_one_target_per_input_ancestor() {
        let mut budget = TargetBudget::default();
        budget.charge("leaf", &set(&["mid", "root"])).unwrap();
        budget.charge("root", &set(&[])).unwrap();
        budget.charge("mid", &set(&["root"])).unwrap();
        assert_eq!(budget.used, 3);
    }

    #[test]
    fn the_budget_does_not_count_a_code_against_itself() {
        let mut budget = TargetBudget::default();
        budget.charge("a", &set(&["a", "b"])).unwrap();
        budget.charge("b", &set(&["a", "b"])).unwrap();
        assert_eq!(budget.used, 2);
    }

    #[test]
    fn the_budget_is_spent_exactly_at_the_limit_and_refuses_one_more() {
        let wide: HashSet<String> = (0..MAX_CLOSURE_TARGETS).map(|i| format!("a{i}")).collect();
        let mut budget = TargetBudget::default();
        budget.charge("leaf", &wide).unwrap();
        budget.charge("unrelated", &set(&[])).unwrap();
        let err = budget.charge("other", &set(&["a0"])).unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
    }

    #[test]
    fn the_budget_adds_up_across_code_systems() {
        let half: HashSet<String> = (0..MAX_CLOSURE_TARGETS / 2 + 1)
            .map(|i| format!("a{i}"))
            .collect();
        let mut budget = TargetBudget::default();
        budget.charge("first-system-leaf", &half).unwrap();
        let err = budget.charge("second-system-leaf", &half).unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
    }

    #[test]
    fn a_code_in_a_cycle_is_not_its_own_target() {
        let codes = ["a", "b"];
        let ancestors = [set(&["a", "b"]), set(&["a", "b"])];
        assert_eq!(
            closure_elements(&codes, &ancestors),
            [
                json!({"code": "a", "target": [{"code": "b", "equivalence": "subsumes"}]}),
                json!({"code": "b", "target": [{"code": "a", "equivalence": "subsumes"}]}),
            ]
        );
    }
}
