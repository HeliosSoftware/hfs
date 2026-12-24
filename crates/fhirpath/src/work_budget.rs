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
//! A value the evaluation keeps aside from its results, such as what
//! `trace()` records, is counted with [`store`] from then until the top-level
//! call ends.
//!
//! The input resources and the variables of the context are not counted.
//!
//! # Deadline
//!
//! A caller may also bound its evaluations by time:
//! [`with_evaluation_deadline`] sets a deadline for the evaluations a closure
//! runs on the calling thread. The clock is read where steps are charged, once
//! every [`DEADLINE_CHECK_STEPS`] steps, and an evaluation that finds the
//! deadline passed ends with [`EvaluationError::DeadlineExceeded`]. Without a
//! deadline no clock is read.

use helios_fhirpath_support::{
    EvaluationError, EvaluationResult, PrimitiveElement, TypeInfoResult,
};
use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Instant;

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

/// Steps charged between two readings of the clock while a deadline is set.
const DEADLINE_CHECK_STEPS: u64 = 256;

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    static USED: Cell<u64> = const { Cell::new(0) };
    static HELD: Cell<u64> = const { Cell::new(0) };
    /// Estimated bytes of the values counted with [`store`].
    static STORED: Cell<u64> = const { Cell::new(0) };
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

/// Most objects and collections, one inside the other, a value built by an
/// instance selector may have. The same depth a JSON request body may have.
pub const MAX_VALUE_NESTING: usize = 128;

fn nests_deeper_than(value: &EvaluationResult, levels: usize) -> bool {
    match value {
        EvaluationResult::Collection { items, .. } => {
            levels == 0 || items.iter().any(|item| nests_deeper_than(item, levels - 1))
        }
        EvaluationResult::Object { map, .. } => {
            levels == 0
                || map
                    .values()
                    .any(|field| nests_deeper_than(field, levels - 1))
        }
        _ => false,
    }
}

/// Refuses `value` when it is nested deeper than [`MAX_VALUE_NESTING`].
pub(crate) fn check_nesting(value: &EvaluationResult) -> Result<(), EvaluationError> {
    if nests_deeper_than(value, MAX_VALUE_NESTING) {
        Err(EvaluationError::InvalidOperation(format!(
            "FHIRPath evaluation stopped: it would build a value nested more than \
             {MAX_VALUE_NESTING} levels deep"
        )))
    } else {
        Ok(())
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
    if total.saturating_add(stored_bytes()) > limit {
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
    if held_bytes()
        .saturating_add(stored_bytes())
        .saturating_add(*building)
        > limit
    {
        Err(byte_limit_error(limit))
    } else {
        Ok(())
    }
}

fn stored_bytes() -> u64 {
    STORED.with(Cell::get)
}

/// Counts `value` as kept aside from the results until the top-level call
/// ends, and refuses it when the evaluation would then hold more than the
/// limit. Called before the value is kept.
pub(crate) fn store(value: &EvaluationResult) -> Result<(), EvaluationError> {
    let Some(limit) = max_bytes() else {
        return Ok(());
    };
    let stored = stored_bytes().saturating_add(estimated_bytes(value));
    STORED.with(|bytes| bytes.set(stored));
    if held_bytes().saturating_add(stored) > limit {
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

/// Charges one step for a call of `evaluate`. The counts start from zero when
/// no other call is running on this thread, that is at each top-level call.
pub(crate) fn enter() -> Result<Step, EvaluationError> {
    let depth = DEPTH.with(Cell::get);
    if depth == 0 {
        USED.with(|used| used.set(0));
        HELD.with(|held| held.set(0));
        STORED.with(|stored| stored.set(0));
        CLOCK_DUE.with(|due| due.set(0));
        EXPIRED.with(|expired| expired.set(false));
    }
    charge(1)?;
    DEPTH.with(|running| running.set(depth + 1));
    Ok(Step(()))
}

/// Makes every evaluation run on this thread share one budget until dropped.
pub(crate) struct SharedBudget(#[allow(dead_code)] Step);

/// Starts one budget for all the evaluations the caller runs on this thread
/// while it keeps the returned value, as if they were the nested calls of one
/// evaluation: their steps add up, and so do the bytes of the results they
/// return. For a caller that evaluates an expression once per item of a
/// collection and keeps every result.
pub(crate) fn share_budget() -> Result<SharedBudget, EvaluationError> {
    enter().map(SharedBudget)
}

/// Whether the evaluations on this thread have passed the step limit, the
/// byte limit or their deadline, so that every further one would be refused.
pub(crate) fn budget_spent() -> bool {
    EXPIRED.with(Cell::get)
        || max_steps().is_some_and(|limit| USED.with(Cell::get) > limit)
        || max_bytes().is_some_and(|limit| held_bytes().saturating_add(stored_bytes()) > limit)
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

    /// `trace()` keeps a copy of what it traces. The copies count although the
    /// expression's own results stay small (#3992).
    #[test]
    fn traced_values_count_against_the_byte_limit() {
        let traced = format!("{HUNDRED}.where(%node.trace('t').exists()).count()");
        let untraced = format!("{HUNDRED}.where(%node.exists()).count()");
        with_byte_limit(Some(copies_bytes() / 2), || {
            assert_byte_refusal(&run_with_node(&traced).unwrap_err());
            assert!(run_with_node(&untraced).is_ok());
        });
        with_byte_limit(Some(copies_bytes() * 2), || {
            assert!(run_with_node(&traced).is_ok());
        });
    }

    /// What one evaluation traced is not counted against the next one.
    #[test]
    fn traced_values_are_counted_per_evaluation() {
        let traced = format!("{HUNDRED}.where(%node.trace('t').exists()).count()");
        with_byte_limit(Some(copies_bytes() * 3 / 2), || {
            for _ in 0..3 {
                assert!(run_with_node(&traced).is_ok());
            }
        });
    }

    /// A document whose one section refers `references` times to one
    /// Condition carrying about 10 kB of note.
    #[cfg(feature = "R4")]
    fn document_context(references: usize) -> EvaluationContext {
        let entries = vec![serde_json::json!({ "reference": "Condition/c1" }); references];
        let bundle: helios_fhir::r4::Resource = serde_json::from_value(serde_json::json!({
            "resourceType": "Bundle",
            "type": "document",
            "entry": [
                {
                    "fullUrl": "http://example.org/fhir/Composition/comp",
                    "resource": {
                        "resourceType": "Composition",
                        "id": "comp",
                        "status": "final",
                        "type": { "text": "summary" },
                        "date": "2026-11-01",
                        "author": [{ "display": "x" }],
                        "title": "t",
                        "section": [{
                            "code": { "coding": [{ "system": "http://loinc.org", "code": "11450-4" }] },
                            "entry": entries
                        }]
                    }
                },
                {
                    "fullUrl": "http://example.org/fhir/Condition/c1",
                    "resource": {
                        "resourceType": "Condition",
                        "id": "c1",
                        "code": { "coding": [{ "system": "http://snomed.info/sct", "code": "1" }] },
                        "subject": { "display": "p" },
                        "note": [{ "text": "x".repeat(10_000) }]
                    }
                }
            ]
        }))
        .unwrap();
        EvaluationContext::new(vec![helios_fhir::FhirResource::R4(Box::new(bundle))])
    }

    /// `entry()` copies a resource once per reference that matches. The copies
    /// are refused while they are gathered, and references that do not match
    /// cost nothing (#3989).
    #[cfg(feature = "R4")]
    #[test]
    fn entry_copies_count_against_the_byte_limit() {
        const SECTION: &str = "Bundle.section('http://loinc.org', '11450-4')";
        let matching = format!("{SECTION}.entry('http://snomed.info/sct', '1').count()");
        let other = format!("{SECTION}.entry('http://snomed.info/sct', '2').count()");
        let run = |expression: &str, references: usize| {
            evaluate_expression(expression, &document_context(references))
                .map(|result| format!("{result:?}"))
        };
        let few = run(&matching, 2).unwrap();
        assert!(few.contains("Integer(2"), "{few}");
        with_byte_limit(Some(1_000_000), || {
            assert!(run(&matching, 20).is_ok());
            assert_byte_refusal(&run(&matching, 500).unwrap_err());
            assert!(run(&other, 500).is_ok());
        });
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

    /// The server's request for `expression` evaluated once per item of
    /// `context`, on a Patient with 50 given names.
    #[cfg(feature = "R4")]
    fn context_request(context: &str, expression: &str) -> (u16, String) {
        let given: Vec<String> = (0..50).map(|n| format!("g{n}")).collect();
        let params: crate::models::FhirPathParameters = serde_json::from_value(serde_json::json!({
            "resourceType": "Parameters",
            "parameter": [
                { "name": "expression", "valueString": expression },
                { "name": "context", "valueString": context },
                { "name": "resource", "resource": {
                    "resourceType": "Patient", "name": [{ "given": given }]
                } }
            ]
        }))
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let response = crate::handlers::evaluate_fhirpath(None, axum::Json(params))
                .await
                .map_err(|error| format!("{error:?}"))
                .unwrap();
            let status = response.status().as_u16();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        })
    }

    /// The server evaluates the expression once per context item. The items
    /// share one step budget (#3981): what fits for a few of them is refused
    /// for all fifty, with the limit's error instead of an empty answer.
    #[cfg(feature = "R4")]
    #[test]
    fn context_items_share_one_step_budget() {
        let expression = format!("{HUNDRED}.count()");
        with_limit(Some(20_000), || {
            let (status, body) = context_request("name.given.take(3)", &expression);
            assert_eq!(status, 200, "{body}");
            assert_eq!(body.matches("name.given.take(3)[").count(), 3, "{body}");

            let (status, body) = context_request("name.given", &expression);
            assert_eq!(status, 422, "{body}");
            assert!(body.contains("FHIRPATH_MAX_EVALUATION_STEPS"), "{body}");
        });
    }

    /// The results kept for the context items share one byte budget.
    #[cfg(feature = "R4")]
    #[test]
    fn context_results_share_one_byte_budget() {
        let expression = format!("{HUNDRED}.select('{}')", "x".repeat(50));
        with_byte_limit(Some(200_000), || {
            let (status, body) = context_request("name.given.take(2)", &expression);
            assert_eq!(status, 200, "{body}");
            let (status, body) = context_request("name.given", &expression);
            assert_eq!(status, 422, "{body}");
            assert_byte_refusal(&body);
        });
    }

    /// What `trace()` keeps for the context items counts against the same
    /// byte budget as their results (#3992): a request that traces more than
    /// the limit over all its items is refused, not answered in part.
    #[cfg(feature = "R4")]
    #[test]
    fn context_traced_values_share_one_byte_budget() {
        let expression = format!("{HUNDRED}.select('{}').trace('t').count()", "x".repeat(50));
        with_byte_limit(Some(200_000), || {
            let (status, body) = context_request("name.given.take(2)", &expression);
            assert_eq!(status, 200, "{body}");
            assert_eq!(body.matches("name.given.take(2)[").count(), 2, "{body}");
            let (status, body) = context_request("name.given", &expression);
            assert_eq!(status, 422, "{body}");
            assert_byte_refusal(&body);
        });
    }

    /// `intersect()`, `exclude()` and `union()` compare every item of one
    /// collection with the items of the other. Each comparison is a step
    /// (#3982): two disjoint 99-item collections are about 9,800 of them.
    #[test]
    fn set_operation_comparisons_are_charged() {
        let other = format!("{HUNDRED}.select($this + 1000)");
        with_limit(Some(6_000), || {
            let combined = run(&format!("{HUNDRED}.combine({other}).count()")).expect("evaluates");
            assert!(combined.contains("198"), "{combined}");
            for operation in ["intersect", "exclude", "union"] {
                let error =
                    run(&format!("{HUNDRED}.{operation}({other}).count()")).expect_err("refused");
                assert!(
                    error.contains("FHIRPATH_MAX_EVALUATION_STEPS"),
                    "{operation}: {error}"
                );
            }
        });
        with_limit(Some(60_000), || {
            let excluded = run(&format!("{HUNDRED}.exclude({other}).count()")).expect("evaluates");
            assert!(excluded.contains("99"), "{excluded}");
            let intersected =
                run(&format!("{HUNDRED}.intersect({HUNDRED}).count()")).expect("evaluates");
            assert!(intersected.contains("99"), "{intersected}");
        });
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
