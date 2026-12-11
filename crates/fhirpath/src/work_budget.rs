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
//!
//! # Deadline
//!
//! A caller may also bound its evaluations by time:
//! [`with_evaluation_deadline`] sets a deadline for the evaluations a closure
//! runs on the calling thread. The clock is read where steps are charged, once
//! every [`DEADLINE_CHECK_STEPS`] steps, and an evaluation that finds the
//! deadline passed ends with [`EvaluationError::DeadlineExceeded`]. Without a
//! deadline no clock is read.

use helios_fhirpath_support::{EvaluationError, EvaluationResult};
use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Instant;

/// Steps one top-level evaluation may take when
/// `FHIRPATH_MAX_EVALUATION_STEPS` is unset or not a number.
pub const DEFAULT_MAX_EVALUATION_STEPS: u64 = 100_000_000;

/// Environment variable overriding [`DEFAULT_MAX_EVALUATION_STEPS`].
const MAX_STEPS_ENV: &str = "FHIRPATH_MAX_EVALUATION_STEPS";

/// Steps charged between two readings of the clock while a deadline is set.
const DEADLINE_CHECK_STEPS: u64 = 256;

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    static USED: Cell<u64> = const { Cell::new(0) };
    /// See [`with_evaluation_deadline`].
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    /// The step count at which the clock is read next.
    static CLOCK_DUE: Cell<u64> = const { Cell::new(0) };
    /// Whether the running evaluation found the deadline passed. Kept so the
    /// evaluation still ends with the error when an inner expression's error
    /// was turned into a result on the way up.
    static EXPIRED: Cell<bool> = const { Cell::new(false) };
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

fn deadline_error() -> EvaluationError {
    EvaluationError::DeadlineExceeded(
        "FHIRPath evaluation stopped: the deadline set for it has passed".to_string(),
    )
}

/// Runs `body` with `deadline` as the deadline of the FHIRPath evaluations
/// it runs on this thread: one that is still running when the deadline has
/// passed ends with [`EvaluationError::DeadlineExceeded`], and one started
/// after it ends at its first step. `None` sets no deadline.
///
/// The deadline holds for the calling thread and until `body` returns. Inside
/// another call of this function the earlier of the two deadlines applies.
/// How late an evaluation ends depends on how long its steps are: the clock
/// is read as steps are charged, not while one step runs.
pub fn with_evaluation_deadline<T>(deadline: Option<Instant>, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DEADLINE.with(|cell| cell.set(self.0));
            CLOCK_DUE.with(|due| due.set(0));
            EXPIRED.with(|expired| expired.set(false));
        }
    }
    let outer = DEADLINE.with(Cell::get);
    let inner = match (outer, deadline) {
        (Some(outer), Some(deadline)) => Some(outer.min(deadline)),
        (outer, deadline) => outer.or(deadline),
    };
    DEADLINE.with(|cell| cell.set(inner));
    CLOCK_DUE.with(|due| due.set(0));
    let _restore = Restore(outer);
    body()
}

/// Reads the clock when `total` steps make a reading due, and fails once the
/// deadline has passed.
fn check_deadline(total: u64, deadline: Instant) -> Result<(), EvaluationError> {
    if EXPIRED.with(Cell::get) {
        return Err(deadline_error());
    }
    if total < CLOCK_DUE.with(Cell::get) {
        return Ok(());
    }
    if Instant::now() >= deadline {
        EXPIRED.with(|expired| expired.set(true));
        return Err(deadline_error());
    }
    CLOCK_DUE.with(|due| due.set(total.saturating_add(DEADLINE_CHECK_STEPS)));
    Ok(())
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
        CLOCK_DUE.with(|due| due.set(0));
        EXPIRED.with(|expired| expired.set(false));
    }
    charge(1)?;
    DEPTH.with(|running| running.set(depth + 1));
    Ok(Step(()))
}

/// Charges `steps` to the evaluation running on this thread.
pub(crate) fn charge(steps: u64) -> Result<(), EvaluationError> {
    let limit = max_steps();
    let deadline = DEADLINE.with(Cell::get);
    if limit.is_none() && deadline.is_none() {
        return Ok(());
    }
    let total = USED.with(|used| {
        let total = used.get().saturating_add(steps);
        used.set(total);
        total
    });
    if let Some(limit) = limit
        && total > limit
    {
        return Err(limit_error(limit));
    }
    match deadline {
        Some(deadline) => check_deadline(total, deadline),
        None => Ok(()),
    }
}

/// Charges one step per item of a collection result; other results are free.
/// No result leaves an evaluation that found its deadline passed.
pub(crate) fn charge_result(result: &EvaluationResult) -> Result<(), EvaluationError> {
    match result {
        EvaluationResult::Collection { items, .. } => {
            charge(u64::try_from(items.len()).unwrap_or(u64::MAX))
        }
        _ if EXPIRED.with(Cell::get) => Err(deadline_error()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluate_expression;
    use crate::evaluator::EvaluationContext;
    use std::time::Duration;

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

    /// About 99 * 99 * 99 inner iterations: seconds of work.
    fn long_running() -> String {
        format!("{HUNDRED}.select({HUNDRED}.select({HUNDRED}.count()).count()).count()")
    }

    #[test]
    fn an_evaluation_past_its_deadline_ends_with_the_deadline_error() {
        let context = EvaluationContext::new_empty_with_default_version();
        let ast = crate::parse_expression(&long_running()).expect("parses");
        for ahead in [Duration::ZERO, Duration::from_millis(5)] {
            let started = Instant::now();
            let result = with_limit(None, || {
                with_evaluation_deadline(Some(started + ahead), || {
                    crate::evaluator::evaluate(&ast, &context, None)
                })
            });
            let took = started.elapsed();
            assert!(
                matches!(&result, Err(error) if error.is_deadline_exceeded()),
                "{ahead:?}: {result:?}"
            );
            assert!(
                took < Duration::from_secs(30),
                "{ahead:?}: ended after {took:?}"
            );
        }
        assert_eq!(DEPTH.with(Cell::get), 0);
    }

    #[test]
    fn the_deadline_ends_with_its_scope() {
        let expression = format!("{HUNDRED}.count()");
        with_evaluation_deadline(Some(Instant::now()), || {
            let error = run(&expression).expect_err("past the deadline");
            assert!(error.contains("deadline"), "{error}");
            // A later deadline set inside does not extend the one in force.
            let far = Instant::now() + Duration::from_secs(3600);
            with_evaluation_deadline(Some(far), || run(&expression)).expect_err("still past");
        });
        assert_eq!(DEADLINE.with(Cell::get), None);
        let result = run(&expression).expect("evaluates");
        assert!(result.contains("99"), "{result}");
    }

    #[test]
    fn a_deadline_not_reached_changes_nothing() {
        let expression = format!("{HUNDRED}.select({HUNDRED}.count()).count()");
        let far = Instant::now() + Duration::from_secs(3600);
        for limit in [None, Some(50_000)] {
            let plain = with_limit(limit, || run(&expression));
            let bounded = with_limit(limit, || {
                with_evaluation_deadline(Some(far), || run(&expression))
            });
            assert_eq!(bounded, plain);
        }
        let unset = with_evaluation_deadline(None, || run(&expression));
        assert!(unset.expect("evaluates").contains("99"));
    }

    #[test]
    fn the_step_limit_still_applies_under_a_deadline() {
        let far = Instant::now() + Duration::from_secs(3600);
        let error = with_limit(Some(50_000), || {
            with_evaluation_deadline(Some(far), || run(&long_running()))
        })
        .expect_err("refused");
        assert!(error.contains("FHIRPATH_MAX_EVALUATION_STEPS"), "{error}");
    }

    #[test]
    fn zero_disables_the_limit() {
        let nested = format!("{HUNDRED}.select({HUNDRED}.count()).count()");
        with_limit(Some(1_000), || run(&nested)).expect_err("refused");
        with_limit(None, || run(&nested)).expect("evaluates");
    }
}
