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
//! # Memory budget
//!
//! The item limit of a collection does not bound memory: an item that is an
//! object is a deep copy, so a collection of copies of a resource is far
//! larger than its item count says (#3797). The evaluation therefore also
//! keeps an estimate of the bytes it holds, and ends with an error once that
//! passes the limit (`FHIRPATH_MAX_EVALUATION_BYTES`, default
//! [`DEFAULT_MAX_EVALUATION_BYTES`], `0` disables it).
//!
//! What a call of `evaluate` holds is its result, on top of what its caller
//! held when it began. The results of the calls it made itself (its base, its
//! arguments, the items a `select()` projects) count until it returns, and
//! are then replaced by its own result. A loop that drops what each iteration
//! returns, such as the criteria of `where()`, releases it with
//! [`release_to`]. A function that builds a large result without calling
//! `evaluate`, such as `descendants()`, checks it while building with
//! [`reserve`].
//!
//! The input resources and the variables of the context are not counted.

use helios_fhirpath_support::{
    EvaluationError, EvaluationResult, PrimitiveElement, TypeInfoResult,
};
use std::cell::Cell;
use std::sync::OnceLock;

/// Steps one top-level evaluation may take when
/// `FHIRPATH_MAX_EVALUATION_STEPS` is unset or not a number.
pub const DEFAULT_MAX_EVALUATION_STEPS: u64 = 100_000_000;

/// Environment variable overriding [`DEFAULT_MAX_EVALUATION_STEPS`].
const MAX_STEPS_ENV: &str = "FHIRPATH_MAX_EVALUATION_STEPS";

/// Estimated bytes one top-level evaluation may hold at once when
/// `FHIRPATH_MAX_EVALUATION_BYTES` is unset or not a number.
pub const DEFAULT_MAX_EVALUATION_BYTES: u64 = 512 * 1024 * 1024;

/// Environment variable overriding [`DEFAULT_MAX_EVALUATION_BYTES`].
const MAX_BYTES_ENV: &str = "FHIRPATH_MAX_EVALUATION_BYTES";

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    static USED: Cell<u64> = const { Cell::new(0) };
    static HELD: Cell<u64> = const { Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    static TEST_LIMIT: Cell<Option<Option<u64>>> = const { Cell::new(None) };
    static TEST_BYTE_LIMIT: Cell<Option<Option<u64>>> = const { Cell::new(None) };
}

/// Parses the value of a limit variable. `0` means no limit; an unset or
/// unparsable value means `default`.
fn parse_limit(raw: Option<&str>, default: u64) -> Option<u64> {
    match raw.map(|value| value.trim().parse::<u64>()) {
        None | Some(Err(_)) => Some(default),
        Some(Ok(0)) => None,
        Some(Ok(limit)) => Some(limit),
    }
}

/// Parses a `FHIRPATH_MAX_EVALUATION_STEPS` value.
fn parse_max_steps(raw: Option<&str>) -> Option<u64> {
    parse_limit(raw, DEFAULT_MAX_EVALUATION_STEPS)
}

/// Parses a `FHIRPATH_MAX_EVALUATION_BYTES` value.
fn parse_max_bytes(raw: Option<&str>) -> Option<u64> {
    parse_limit(raw, DEFAULT_MAX_EVALUATION_BYTES)
}

/// The byte limit in force, read from the environment once per process.
fn max_bytes() -> Option<u64> {
    #[cfg(test)]
    {
        if let Some(limit) = TEST_BYTE_LIMIT.with(Cell::get) {
            return limit;
        }
    }
    static LIMIT: OnceLock<Option<u64>> = OnceLock::new();
    *LIMIT.get_or_init(|| parse_max_bytes(std::env::var(MAX_BYTES_ENV).ok().as_deref()))
}

fn byte_limit_error(limit: u64) -> EvaluationError {
    EvaluationError::InvalidOperation(format!(
        "FHIRPath evaluation stopped: it would hold more than {limit} bytes at once, the \
         maximum allowed by {MAX_BYTES_ENV} (default {DEFAULT_MAX_EVALUATION_BYTES}; 0 \
         disables the limit)"
    ))
}

fn as_bytes(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// Bytes of one value, without what it owns on the heap.
fn inline_bytes() -> u64 {
    as_bytes(std::mem::size_of::<EvaluationResult>())
}

fn type_info_bytes(type_info: &Option<TypeInfoResult>) -> u64 {
    type_info.as_ref().map_or(0, |type_info| {
        as_bytes(type_info.namespace.capacity()).saturating_add(as_bytes(type_info.name.capacity()))
    })
}

fn element_bytes(element: &Option<Box<PrimitiveElement>>) -> u64 {
    element.as_ref().map_or(0, |element| {
        as_bytes(std::mem::size_of::<PrimitiveElement>())
            .saturating_add(as_bytes(element.id.as_ref().map_or(0, String::capacity)))
            .saturating_add(items_bytes(&element.extension))
    })
}

/// Estimated bytes of the values of a vector, with what they own.
fn items_bytes(items: &[EvaluationResult]) -> u64 {
    items.iter().fold(
        as_bytes(items.len()).saturating_mul(inline_bytes()),
        |sum, item| sum.saturating_add(heap_bytes(item)),
    )
}

/// Estimated bytes `value` owns on the heap.
fn heap_bytes(value: &EvaluationResult) -> u64 {
    match value {
        EvaluationResult::Empty => 0,
        EvaluationResult::Boolean(_, type_info, element)
        | EvaluationResult::Decimal(_, type_info, element)
        | EvaluationResult::OutOfRangeDecimal(_, type_info, element)
        | EvaluationResult::Integer(_, type_info, element)
        | EvaluationResult::Integer64(_, type_info, element) => {
            type_info_bytes(type_info).saturating_add(element_bytes(element))
        }
        EvaluationResult::String(text, type_info, element)
        | EvaluationResult::Date(text, type_info, element)
        | EvaluationResult::DateTime(text, type_info, element)
        | EvaluationResult::Time(text, type_info, element)
        | EvaluationResult::Quantity(_, text, type_info, element) => as_bytes(text.capacity())
            .saturating_add(type_info_bytes(type_info))
            .saturating_add(element_bytes(element)),
        EvaluationResult::Collection {
            items,
            has_undefined_order: _,
            type_info,
        } => items_bytes(items).saturating_add(type_info_bytes(type_info)),
        EvaluationResult::Object { map, type_info } => {
            let slot = as_bytes(std::mem::size_of::<String>())
                .saturating_add(inline_bytes())
                .saturating_add(1);
            map.iter()
                .fold(
                    as_bytes(map.capacity()).saturating_mul(slot),
                    |sum, (key, field)| {
                        sum.saturating_add(as_bytes(key.capacity()))
                            .saturating_add(heap_bytes(field))
                    },
                )
                .saturating_add(type_info_bytes(type_info))
        }
    }
}

/// Estimated bytes `value` takes in memory. It follows the layout of
/// [`EvaluationResult`] and ignores the allocator's own overhead, so the
/// process uses somewhat more than this.
pub(crate) fn estimated_bytes(value: &EvaluationResult) -> u64 {
    inline_bytes().saturating_add(heap_bytes(value))
}

/// The estimated bytes the evaluation running on this thread holds.
pub(crate) fn held_bytes() -> u64 {
    HELD.with(Cell::get)
}

/// Sets what the evaluation holds back to `held`, a value read from
/// [`held_bytes`] earlier, once what was produced since has been dropped.
pub(crate) fn release_to(held: u64) {
    HELD.with(|bytes| bytes.set(held));
}

/// Records `result` as all that is held on top of `held`, and refuses it
/// when that passes the limit.
pub(crate) fn hold_result(held: u64, result: &EvaluationResult) -> Result<(), EvaluationError> {
    let Some(limit) = max_bytes() else {
        return Ok(());
    };
    let total = held.saturating_add(estimated_bytes(result));
    HELD.with(|bytes| bytes.set(total));
    if total > limit {
        Err(byte_limit_error(limit))
    } else {
        Ok(())
    }
}

/// Adds `items` to `building`, the estimated bytes of a result a function is
/// still building, and refuses them when the evaluation would then hold more
/// than the limit. Called before the items are added, so that the result is
/// refused before it is complete.
pub(crate) fn reserve(
    building: &mut u64,
    items: &[EvaluationResult],
) -> Result<(), EvaluationError> {
    let Some(limit) = max_bytes() else {
        return Ok(());
    };
    *building = items.iter().fold(*building, |sum, item| {
        sum.saturating_add(estimated_bytes(item))
    });
    if held_bytes().saturating_add(*building) > limit {
        Err(byte_limit_error(limit))
    } else {
        Ok(())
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

/// Charges one step for a call of `evaluate`. The counts start from zero when
/// no other call is running on this thread, that is at each top-level call.
pub(crate) fn enter() -> Result<Step, EvaluationError> {
    let depth = DEPTH.with(Cell::get);
    if depth == 0 {
        USED.with(|used| used.set(0));
        HELD.with(|held| held.set(0));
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

    /// Runs `body` with `limit` as this thread's byte limit.
    fn with_byte_limit<T>(limit: Option<u64>, body: impl FnOnce() -> T) -> T {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                TEST_BYTE_LIMIT.with(|cell| cell.set(None));
            }
        }
        TEST_BYTE_LIMIT.with(|cell| cell.set(Some(limit)));
        let _restore = Restore;
        body()
    }

    /// An object of about 10 kB, as a resource read from the data would be.
    fn node() -> EvaluationResult {
        let fields = (0..10)
            .map(|n| {
                (
                    format!("field{n}"),
                    EvaluationResult::string("x".repeat(1_000)),
                )
            })
            .collect();
        EvaluationResult::object(fields)
    }

    /// A context whose `%node` variable is [`node`].
    fn node_context() -> EvaluationContext {
        let mut context = EvaluationContext::new_empty_with_default_version();
        context.set_variable_result("%node", node());
        context
    }

    fn run_with_node(expression: &str) -> Result<String, String> {
        evaluate_expression(expression, &node_context()).map(|result| format!("{result:?}"))
    }

    /// Estimated bytes of the 99 copies `{HUNDRED}.select(%node)` builds.
    fn copies_bytes() -> u64 {
        99 * estimated_bytes(&node())
    }

    fn assert_byte_refusal(error: &str) {
        assert!(error.contains("FHIRPATH_MAX_EVALUATION_BYTES"), "{error}");
    }

    #[test]
    fn max_bytes_parsing() {
        assert_eq!(parse_max_bytes(None), Some(DEFAULT_MAX_EVALUATION_BYTES));
        assert_eq!(parse_max_bytes(Some("4096")), Some(4096));
        assert_eq!(parse_max_bytes(Some("0")), None);
        assert_eq!(
            parse_max_bytes(Some("lots")),
            Some(DEFAULT_MAX_EVALUATION_BYTES)
        );
    }

    #[test]
    fn the_estimate_counts_what_an_object_owns() {
        let copy = node().clone();
        let size = estimated_bytes(&copy);
        assert!((10_000..20_000).contains(&size), "{size}");
        let copies = EvaluationResult::collection(vec![copy; 50]);
        assert!(estimated_bytes(&copies) >= 50 * size);
        assert_eq!(
            estimated_bytes(&EvaluationResult::Empty),
            estimated_bytes(&EvaluationResult::collection(Vec::new()))
        );
    }

    /// 99 copies of a 10 kB object are about 1 MB in 99 items (#3797).
    #[test]
    fn copies_of_an_object_under_the_item_cap_are_stopped() {
        let copies = format!("{HUNDRED}.select(%node).count()");
        let limit = copies_bytes() / 2;
        let error = with_byte_limit(Some(limit), || run_with_node(&copies)).expect_err("refused");
        assert_byte_refusal(&error);
        assert!(error.contains(&format!("{limit} bytes")), "{error}");

        let nested = format!("{HUNDRED}.select({HUNDRED}.select(%node)).count()");
        let error = with_byte_limit(Some(copies_bytes() * 3), || run_with_node(&nested))
            .expect_err("refused");
        assert_byte_refusal(&error);
    }

    #[test]
    fn an_expression_within_the_byte_limit_is_unchanged() {
        let copies = format!("{HUNDRED}.select(%node).count()");
        let unlimited = with_byte_limit(None, || run_with_node(&copies)).expect("evaluates");
        assert!(unlimited.contains("99"), "{unlimited}");
        let limited = with_byte_limit(Some(copies_bytes() * 3 / 2), || run_with_node(&copies))
            .expect("evaluates");
        assert_eq!(limited, unlimited);
    }

    /// The base, an argument and the result of one call are held together:
    /// each of the two collections is under the limit, their sum is not.
    #[test]
    fn collections_alive_at_once_share_the_budget() {
        let copies = format!("{HUNDRED}.select(%node)");
        let limit = copies_bytes() * 3 / 2;
        let one = with_byte_limit(Some(limit), || run_with_node(&format!("{copies}.count()")));
        assert!(one.expect("evaluates").contains("99"));
        let error = with_byte_limit(Some(limit), || {
            run_with_node(&format!("{copies}.combine({copies}).count()"))
        })
        .expect_err("refused");
        assert_byte_refusal(&error);
    }

    /// What an iteration built to compute its result is released when it
    /// returns: 99 times a 1 MB collection, one at a time, fits where two of
    /// them would not.
    #[test]
    fn work_inside_an_iteration_is_released() {
        let copies = format!("{HUNDRED}.select(%node)");
        let expressions = [
            format!("{HUNDRED}.where({copies}.count() = 99).count()"),
            format!("{HUNDRED}.where({copies}.exists()).count()"),
            format!("{HUNDRED}.select({copies}.count()).count()"),
            format!("{HUNDRED}.all({copies}.exists())"),
            format!("{HUNDRED}.exists({copies}.empty())"),
            format!("{HUNDRED}.aggregate({copies}.count() + $total, 0)"),
        ];
        for expression in expressions {
            with_byte_limit(Some(copies_bytes() * 3 / 2), || run_with_node(&expression))
                .unwrap_or_else(|error| panic!("{expression}: {error}"));
        }
    }

    /// `$total` replaces the previous one at each iteration, so only the
    /// latest counts.
    #[test]
    fn only_the_latest_aggregate_total_is_held() {
        let copies = format!("{HUNDRED}.select(%node)");
        let replaced = format!("{HUNDRED}.aggregate({copies}, {{}}).count()");
        let result = with_byte_limit(Some(copies_bytes() * 5 / 2), || run_with_node(&replaced));
        assert!(result.expect("evaluates").contains("99"));

        let grown = format!("{HUNDRED}.aggregate($total.combine(%node), %node).count()");
        let error = with_byte_limit(Some(copies_bytes() / 2), || run_with_node(&grown))
            .expect_err("refused");
        assert_byte_refusal(&error);
    }

    /// `descendants()` copies each level of the tree again, and is refused
    /// while it builds its result.
    #[test]
    fn descendants_are_refused_while_they_are_built() {
        let mut nested = node();
        for _ in 0..20 {
            nested =
                EvaluationResult::object([("child".to_string(), nested)].into_iter().collect());
        }
        let mut context = EvaluationContext::new_empty_with_default_version();
        context.set_variable_result("%nested", nested.clone());
        let size = estimated_bytes(&nested);

        let error = with_byte_limit(Some(size * 4), || {
            evaluate_expression("%nested.descendants().count()", &context)
        })
        .expect_err("refused");
        assert_byte_refusal(&error);

        let mut building = 0;
        release_to(0);
        with_byte_limit(Some(size * 2), || {
            reserve(&mut building, std::slice::from_ref(&nested)).expect("one copy");
            reserve(&mut building, std::slice::from_ref(&nested)).expect("two copies");
            reserve(&mut building, std::slice::from_ref(&nested)).expect_err("three copies");
        });
        with_byte_limit(None, || {
            evaluate_expression("%nested.descendants().count()", &context).expect("evaluates");
        });
    }

    #[test]
    fn each_top_level_evaluation_starts_with_nothing_held() {
        let copies = format!("{HUNDRED}.select(%node).count()");
        with_byte_limit(Some(copies_bytes() * 3 / 2), || {
            for _ in 0..20 {
                run_with_node(&copies).expect("evaluates");
            }
            run_with_node(&format!(
                "{HUNDRED}.select(%node).combine({HUNDRED}.select(%node))"
            ))
            .expect_err("refused");
            run_with_node(&copies).expect("evaluates");
        });
    }

    #[test]
    fn zero_disables_the_byte_limit() {
        let copies = format!("{HUNDRED}.select(%node).count()");
        with_byte_limit(Some(1_000), || run_with_node(&copies)).expect_err("refused");
        with_byte_limit(None, || run_with_node(&copies)).expect("evaluates");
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
