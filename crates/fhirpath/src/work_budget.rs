//! # Work budget of one FHIRPath evaluation
//!
//! Every call of [`evaluate`](crate::evaluator::evaluate) costs one step, and
//! every collection it returns costs one more step per item. The steps of all
//! the nested calls of one top-level call are added up, and the evaluation
//! ends with an error once the total passes the limit
//! (`FHIRPATH_MAX_EVALUATION_STEPS`, default
//! [`DEFAULT_MAX_EVALUATION_STEPS`], `0` disables it).
//!
//! `evaluate_with_context`, which `select()` and `where()` use for their
//! argument, is charged the same way. A term it resolves itself, such as a
//! variable holding a collection, would otherwise cost one step however many
//! items it yields.
//!
//! Without it the work of one expression is the product of its nested
//! iterations: three `repeat()` calls of 10,000 items each, nested through
//! `select()`, are 10^12 inner steps.
//!
//! An evaluation runs on the thread that started it, so the count is kept per
//! thread and starts again from zero whenever a top-level call begins.

use helios_fhirpath_support::{EvaluationError, EvaluationResult};
use std::cell::Cell;
use std::sync::OnceLock;

/// Steps one top-level evaluation may take when
/// `FHIRPATH_MAX_EVALUATION_STEPS` is unset or not a number.
pub const DEFAULT_MAX_EVALUATION_STEPS: u64 = 100_000_000;

/// Environment variable overriding [`DEFAULT_MAX_EVALUATION_STEPS`].
const MAX_STEPS_ENV: &str = "FHIRPATH_MAX_EVALUATION_STEPS";

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    static USED: Cell<u64> = const { Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    static TEST_LIMIT: Cell<Option<Option<u64>>> = const { Cell::new(None) };
}

/// Parses a `FHIRPATH_MAX_EVALUATION_STEPS` value. `0` means no limit; an
/// unset or unparsable value means the default.
fn parse_max_steps(raw: Option<&str>) -> Option<u64> {
    match raw.map(|value| value.trim().parse::<u64>()) {
        None | Some(Err(_)) => Some(DEFAULT_MAX_EVALUATION_STEPS),
        Some(Ok(0)) => None,
        Some(Ok(limit)) => Some(limit),
    }
}

/// The limit in force, read from the environment once per process.
fn max_steps() -> Option<u64> {
    #[cfg(test)]
    {
        if let Some(limit) = TEST_LIMIT.with(Cell::get) {
            return limit;
        }
    }
    static LIMIT: OnceLock<Option<u64>> = OnceLock::new();
    *LIMIT.get_or_init(|| parse_max_steps(std::env::var(MAX_STEPS_ENV).ok().as_deref()))
}

fn limit_error(limit: u64) -> EvaluationError {
    EvaluationError::InvalidOperation(format!(
        "FHIRPath evaluation stopped after {limit} steps, the maximum allowed by \
         {MAX_STEPS_ENV} (default {DEFAULT_MAX_EVALUATION_STEPS}; 0 disables the limit)"
    ))
}

/// Marks one call of `evaluate` as running on this thread until dropped.
pub(crate) struct Step(());

impl Drop for Step {
    fn drop(&mut self) {
        DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Charges one step for a call of `evaluate`. The count starts from zero when
/// no other call is running on this thread, that is at each top-level call.
pub(crate) fn enter() -> Result<Step, EvaluationError> {
    let depth = DEPTH.with(Cell::get);
    if depth == 0 {
        USED.with(|used| used.set(0));
    }
    charge(1)?;
    DEPTH.with(|running| running.set(depth + 1));
    Ok(Step(()))
}

/// Charges `steps` to the evaluation running on this thread.
pub(crate) fn charge(steps: u64) -> Result<(), EvaluationError> {
    let Some(limit) = max_steps() else {
        return Ok(());
    };
    let total = USED.with(|used| {
        let total = used.get().saturating_add(steps);
        used.set(total);
        total
    });
    if total > limit {
        Err(limit_error(limit))
    } else {
        Ok(())
    }
}

/// Charges one step per item of a collection result; other results are free.
pub(crate) fn charge_result(result: &EvaluationResult) -> Result<(), EvaluationError> {
    match result {
        EvaluationResult::Collection { items, .. } => {
            charge(u64::try_from(items.len()).unwrap_or(u64::MAX))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluate_expression;
    use crate::evaluator::EvaluationContext;

    /// A 99-item collection built without input data.
    const HUNDRED: &str = "1.repeat(iif($this < 100, $this + 1, {}))";

    /// Runs `body` with `limit` as this thread's step limit.
    fn with_limit<T>(limit: Option<u64>, body: impl FnOnce() -> T) -> T {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                TEST_LIMIT.with(|cell| cell.set(None));
            }
        }
        TEST_LIMIT.with(|cell| cell.set(Some(limit)));
        let _restore = Restore;
        body()
    }

    fn run(expression: &str) -> Result<String, String> {
        let context = EvaluationContext::new_empty_with_default_version();
        evaluate_expression(expression, &context).map(|result| format!("{result:?}"))
    }

    #[test]
    fn max_steps_parsing() {
        assert_eq!(parse_max_steps(None), Some(DEFAULT_MAX_EVALUATION_STEPS));
        assert_eq!(parse_max_steps(Some("25")), Some(25));
        assert_eq!(parse_max_steps(Some(" 7 ")), Some(7));
        assert_eq!(parse_max_steps(Some("0")), None);
        assert_eq!(
            parse_max_steps(Some("lots")),
            Some(DEFAULT_MAX_EVALUATION_STEPS)
        );
        assert_eq!(
            parse_max_steps(Some("-1")),
            Some(DEFAULT_MAX_EVALUATION_STEPS)
        );
    }

    #[test]
    fn nested_repeats_under_the_item_cap_are_stopped() {
        let nested =
            format!("{HUNDRED}.select({HUNDRED}.select({HUNDRED}.count()).count()).count()");
        let error = with_limit(Some(50_000), || run(&nested)).expect_err("refused");
        assert!(error.contains("FHIRPATH_MAX_EVALUATION_STEPS"), "{error}");
        assert!(error.contains("50000 steps"), "{error}");
    }

    #[test]
    fn an_expression_within_the_limit_is_unchanged() {
        let result = with_limit(Some(50_000), || run(&format!("{HUNDRED}.count()")));
        let result = result.expect("evaluates");
        assert!(result.contains("99"), "{result}");
    }

    #[test]
    fn each_top_level_evaluation_starts_from_zero() {
        let context = EvaluationContext::new_empty_with_default_version();
        let expression = format!("{HUNDRED}.count()");
        with_limit(Some(50_000), || {
            for _ in 0..200 {
                evaluate_expression(&expression, &context).expect("evaluates");
            }
        });
    }

    #[test]
    fn a_failed_evaluation_does_not_charge_the_next_one() {
        let nested =
            format!("{HUNDRED}.select({HUNDRED}.select({HUNDRED}.count()).count()).count()");
        with_limit(Some(50_000), || {
            run(&nested).expect_err("refused");
            assert_eq!(DEPTH.with(Cell::get), 0);
            run(&format!("{HUNDRED}.count()")).expect("evaluates");
        });
    }

    #[test]
    fn items_of_a_returned_collection_are_charged() {
        let five = EvaluationResult::Collection {
            items: vec![EvaluationResult::Empty; 5],
            has_undefined_order: false,
            type_info: None,
        };
        with_limit(Some(10), || {
            let _step = enter().expect("first step");
            charge_result(&five).expect("six steps");
            charge_result(&EvaluationResult::Empty).expect("still six steps");
            charge_result(&five).expect_err("eleven steps");
        });
        assert_eq!(DEPTH.with(Cell::get), 0);
    }

    /// `select()` and `where()` evaluate their argument without going through
    /// `evaluate` for a plain term, so a variable's collection must be charged
    /// there too: about 99 * 99 * 100 steps here, against about 99 * 99 * 3
    /// when only the reference is charged.
    #[test]
    fn a_collection_read_from_a_variable_is_charged_per_item() {
        let define = format!("defineVariable('r', {HUNDRED})");
        let selected = format!("{define}.select(%r.select(%r.select(%r.count()))).count()");
        let filtered =
            format!("{define}.select(%r.where(%r.where(%r.count() > 0).exists())).count()");
        for nested in [selected, filtered] {
            let error = with_limit(Some(200_000), || run(&nested)).expect_err("refused");
            assert!(error.contains("FHIRPATH_MAX_EVALUATION_STEPS"), "{error}");
        }
        let single = with_limit(Some(200_000), || {
            run(&format!("{define}.select(%r.count())"))
        });
        let single = single.expect("evaluates");
        assert!(single.contains("99"), "{single}");
    }

    #[test]
    fn zero_disables_the_limit() {
        let nested = format!("{HUNDRED}.select({HUNDRED}.count()).count()");
        with_limit(Some(1_000), || run(&nested)).expect_err("refused");
        with_limit(None, || run(&nested)).expect("evaluates");
    }
}
