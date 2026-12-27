use helios_fhirpath::{EvaluationContext, evaluate_expression};
use helios_fhirpath_support::EvaluationResult;

#[test]
fn test_trace_function() {
    let context = EvaluationContext::new_empty_with_default_version();

    // Basic test cases
    let trace_cases = vec![
        // Basic trace with literal
        ("1.trace('test')", EvaluationResult::integer(1)),
        // Trace with a chain
        (
            "1.trace('first').trace('second')",
            EvaluationResult::integer(1),
        ),
        // Trace with a collection
        (
            "(1 | 2 | 3).trace('collection')",
            EvaluationResult::Collection {
                items: vec![
                    EvaluationResult::integer(1),
                    EvaluationResult::integer(2),
                    EvaluationResult::integer(3),
                ],
                has_undefined_order: true,
                type_info: None,
            },
        ), // Union operator implies undefined order
        // Trace with a projection (second parameter)
        (
            "(1 | 2 | 3).trace('projection', $this + 1)",
            EvaluationResult::Collection {
                items: vec![
                    EvaluationResult::integer(1),
                    EvaluationResult::integer(2),
                    EvaluationResult::integer(3),
                ],
                has_undefined_order: true,
                type_info: None,
            },
        ), // Input collection from union has undefined order
    ];

    // Run test cases
    for (expr, expected) in trace_cases {
        println!("Testing: {}", expr);

        let result = evaluate_expression(expr, &context).unwrap();

        assert_eq!(result, expected, "Expression: {}", expr);
    }

    // Test error cases
    let error_cases = vec![
        // Missing the required name parameter
        "1.trace()",
        // Name parameter is not a string
        "1.trace(123)",
    ];

    for expr in error_cases {
        println!("Testing error case: {}", expr);

        let result = evaluate_expression(expr, &context);

        assert!(result.is_err(), "Expected error for expression: {}", expr);
    }
}

/// Evaluates `expr` in a fresh context and returns what `trace()` recorded, in
/// order.
fn traces(expr: &str) -> Vec<(String, EvaluationResult)> {
    let context = EvaluationContext::new_empty_with_default_version();
    evaluate_expression(expr, &context).unwrap_or_else(|e| panic!("{expr}: {e}"));
    context.get_trace_outputs()
}

/// `(name, integer)` pairs in the form [`traces`] returns.
fn integers(expected: &[(&str, i64)]) -> Vec<(String, EvaluationResult)> {
    expected
        .iter()
        .map(|(name, value)| (name.to_string(), EvaluationResult::integer(*value)))
        .collect()
}

#[test]
fn trace_inside_where_reaches_the_caller() {
    // Every item is traced, including the ones the criteria drops.
    assert_eq!(
        traces("(1 | 2 | 3).where($this.trace('w') > 1)"),
        integers(&[("w", 1), ("w", 2), ("w", 3)])
    );
}

#[test]
fn trace_inside_select_reaches_the_caller() {
    assert_eq!(
        traces("(1 | 2 | 3).select($this.trace('s') + 1)"),
        integers(&[("s", 1), ("s", 2), ("s", 3)])
    );
}

#[test]
fn trace_inside_aggregate_reaches_the_caller() {
    assert_eq!(
        traces("(1 | 2 | 3).aggregate($this.trace('item') + $total.trace('total'), 0)"),
        integers(&[
            ("item", 1),
            ("total", 0),
            ("item", 2),
            ("total", 1),
            ("item", 3),
            ("total", 3),
        ])
    );
}

#[test]
fn trace_inside_sort_reaches_the_caller() {
    assert_eq!(
        traces("(3 | 1 | 2).sort($this.trace('key'))"),
        integers(&[("key", 3), ("key", 1), ("key", 2)])
    );
}

#[test]
fn traces_keep_evaluation_order_across_nested_lambdas() {
    assert_eq!(
        traces(
            "(1 | 2).trace('in', count()).select($this.trace('outer').where($this.trace('inner') > 0)).first().trace('out')"
        ),
        [
            // The projection of trace() runs once per item.
            vec![(
                "in".to_string(),
                EvaluationResult::Collection {
                    items: vec![EvaluationResult::integer(1), EvaluationResult::integer(1)],
                    has_undefined_order: true,
                    type_info: None,
                }
            )],
            integers(&[
                ("outer", 1),
                ("inner", 1),
                ("outer", 2),
                ("inner", 2),
                ("out", 1),
            ]),
        ]
        .concat()
    );
}

/// An expression that contains `defineVariable()` is evaluated on a copy of the
/// context, and so is each lambda iteration in it.
#[test]
fn trace_reaches_the_caller_when_a_variable_is_defined() {
    assert_eq!(
        traces("1.defineVariable('v', 2).trace('t')"),
        integers(&[("t", 1)])
    );
    assert_eq!(
        traces("(1 | 2).where(defineVariable('v', $this.trace('w')).select(%v > 1))"),
        integers(&[("w", 1), ("w", 2)])
    );
    assert_eq!(
        traces("(1 | 2).select(defineVariable('v', 5).select($this.trace('s') + %v))"),
        integers(&[("s", 1), ("s", 2)])
    );
}

/// A copy the caller makes keeps its own list.
#[test]
fn a_cloned_context_does_not_share_traces() {
    let context = EvaluationContext::new_empty_with_default_version();
    let copy = context.clone();
    evaluate_expression("(1 | 2).select($this.trace('t'))", &copy).unwrap();

    assert_eq!(copy.get_trace_outputs(), integers(&[("t", 1), ("t", 2)]));
    assert!(context.get_trace_outputs().is_empty());
}
