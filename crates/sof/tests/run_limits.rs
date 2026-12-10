//! A run under `RunLimits` shares one `repeat` node budget across all of its
//! resources and stops when it is cancelled. `MAX_REPEAT_NODES` bounds one
//! traversal only, so without the shared budget the work of a request grew
//! with the number of resources it carried. Each resource also has a budget
//! of row combinations, so sibling iterations over large arrays end the run
//! instead of filling memory.

use std::sync::Arc;

use helios_sof::{
    ContentType, MAX_REPEAT_NODES_PER_RUN, RunLimits, SofBundle, SofError, SofViewDefinition,
    run_view_definition, with_run_limits,
};
use serde_json::{Value, json};

const RESOURCES: usize = 30;
const DEPTH: usize = 10;

fn bundle(resources: &[Value]) -> SofBundle {
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": resources.iter().map(|r| json!({"resource": r})).collect::<Vec<_>>()
    });
    SofBundle::R4(serde_json::from_value(bundle).expect("bundle"))
}

fn repeat_view() -> SofViewDefinition {
    let view = json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Questionnaire",
        "select": [{
            "repeat": ["item"],
            "column": [{"name": "link", "path": "linkId"}]
        }]
    });
    SofViewDefinition::R4(serde_json::from_value(view).expect("view"))
}

fn column_view() -> SofViewDefinition {
    let view = json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Questionnaire",
        "select": [{"column": [{"name": "id", "path": "id"}]}]
    });
    SofViewDefinition::R4(serde_json::from_value(view).expect("view"))
}

/// A Questionnaire whose items nest `depth` levels, one item per level.
fn nested_questionnaire(id: usize, depth: usize) -> Value {
    let mut item = json!({"linkId": format!("q{depth}"), "type": "display"});
    for level in (1..depth).rev() {
        item = json!({"linkId": format!("q{level}"), "type": "group", "item": [item]});
    }
    json!({
        "resourceType": "Questionnaire",
        "id": format!("q-{id}"),
        "status": "active",
        "item": [item]
    })
}

fn questionnaires() -> Vec<Value> {
    (0..RESOURCES)
        .map(|id| nested_questionnaire(id, DEPTH))
        .collect()
}

fn run(view: SofViewDefinition) -> Result<Vec<u8>, SofError> {
    run_view_definition(view, bundle(&questionnaires()), ContentType::Json)
}

fn row_count(out: &[u8]) -> usize {
    let rows: Vec<Value> = serde_json::from_slice(out).expect("json rows");
    rows.len()
}

#[test]
fn without_limits_every_resource_is_traversed() {
    let out = run(repeat_view()).expect("rows");
    assert_eq!(row_count(&out), RESOURCES * DEPTH);
}

#[test]
fn the_default_budget_leaves_an_ordinary_run_alone() {
    let limits = Arc::new(RunLimits::default());
    let out = with_run_limits(Arc::clone(&limits), || run(repeat_view())).expect("rows");
    assert_eq!(row_count(&out), RESOURCES * DEPTH);
    assert_eq!(limits.repeat_nodes(), RESOURCES * DEPTH);
    assert!(limits.repeat_nodes() < MAX_REPEAT_NODES_PER_RUN);
}

#[test]
fn the_budget_counts_the_nodes_of_all_resources_together() {
    let budget = RESOURCES * DEPTH - 1;
    assert!(DEPTH < budget, "one resource alone must fit the budget");
    let limits = Arc::new(RunLimits::with_max_repeat_nodes(budget));
    match with_run_limits(limits, || run(repeat_view())) {
        Err(SofError::InvalidViewDefinition(message)) => assert!(
            message.contains(&format!("more than {budget} nodes in one run")),
            "{message}"
        ),
        other => panic!("expected the run to be refused, got {other:?}"),
    }
}

#[test]
fn a_budget_equal_to_the_work_is_enough() {
    let limits = Arc::new(RunLimits::with_max_repeat_nodes(RESOURCES * DEPTH));
    let out = with_run_limits(limits, || run(repeat_view())).expect("rows");
    assert_eq!(row_count(&out), RESOURCES * DEPTH);
}

#[test]
fn a_cancelled_run_stops_with_cancelled() {
    for view in [repeat_view(), column_view()] {
        let limits = Arc::new(RunLimits::default());
        limits.cancel();
        match with_run_limits(Arc::clone(&limits), || run(view)) {
            Err(SofError::Cancelled) => {}
            other => panic!("expected the run to be cancelled, got {other:?}"),
        }
        assert_eq!(limits.repeat_nodes(), 0);
    }
}

#[test]
fn limits_do_not_outlive_the_call_that_installed_them() {
    let limits = Arc::new(RunLimits::default());
    limits.cancel();
    assert!(with_run_limits(limits, || run(column_view())).is_err());
    let out = run(column_view()).expect("rows");
    assert_eq!(row_count(&out), RESOURCES);
}

/// Two sibling `forEach` selects over the same collection expand to its square
/// inside one select of one resource. The run has to notice a cancellation in
/// the middle of that expansion, not only between selects and resources.
#[test]
fn a_run_cancelled_inside_one_select_expansion_stops() {
    const ITEMS: usize = 4_000;
    let view = json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Questionnaire",
        "select": [
            {"forEach": "item", "column": [{"name": "a", "path": "linkId"}]},
            {"forEach": "item", "column": [{"name": "b", "path": "linkId"}]}
        ]
    });
    let view = SofViewDefinition::R4(serde_json::from_value(view).expect("view"));
    let questionnaire = json!({
        "resourceType": "Questionnaire",
        "id": "wide",
        "status": "active",
        "item": (0..ITEMS)
            .map(|i| json!({"linkId": format!("i{i}"), "type": "display"}))
            .collect::<Vec<_>>()
    });
    let bundle = bundle(&[questionnaire]);

    let limits = Arc::new(RunLimits::default().with_max_row_combinations(usize::MAX));
    let canceller = {
        let limits = Arc::clone(&limits);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            limits.cancel();
        })
    };
    let started = std::time::Instant::now();
    let result = with_run_limits(limits, || {
        run_view_definition(view, bundle, ContentType::Json)
    });
    let elapsed = started.elapsed();
    canceller.join().expect("canceller");

    // Uncancelled, the 16,000,000 rows take far longer than this to build.
    match result {
        Err(SofError::Cancelled) => {}
        Ok(_) => panic!("the run finished in {elapsed:?} instead of being cancelled"),
        Err(other) => panic!("expected the run to be cancelled, got {other:?}"),
    }
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "the run took {elapsed:?} to notice the cancellation"
    );
}

/// A Questionnaire with `items` top-level items.
fn wide_questionnaire(id: usize, items: usize) -> Value {
    json!({
        "resourceType": "Questionnaire",
        "id": format!("wide-{id}"),
        "status": "active",
        "item": (0..items)
            .map(|i| json!({"linkId": format!("i{i}"), "type": "display"}))
            .collect::<Vec<_>>()
    })
}

/// `siblings` sibling `forEach` selects over the items of a Questionnaire:
/// each resource expands to `items ^ siblings` rows.
fn sibling_view(siblings: usize) -> SofViewDefinition {
    let selects: Vec<Value> = (0..siblings)
        .map(
            |i| json!({"forEach": "item", "column": [{"name": format!("c{i}"), "path": "linkId"}]}),
        )
        .collect();
    let view = json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Questionnaire",
        "select": selects
    });
    SofViewDefinition::R4(serde_json::from_value(view).expect("view"))
}

fn refused_row_budget(result: Result<Vec<u8>, SofError>, budget: usize) {
    match result {
        Err(SofError::InvalidViewDefinition(message)) => assert!(
            message.contains(&format!("more than {budget} row combinations")),
            "{message}"
        ),
        Ok(_) => panic!("expected the run to be refused, it finished"),
        Err(other) => panic!("expected the run to be refused, got {other:?}"),
    }
}

/// Five sibling `forEach` clauses pass the crossed-iteration limit, and over
/// 30 items they expand one resource to 24,300,000 rows. The row budget ends
/// the run long before that (#3776).
#[test]
fn sibling_iterations_over_large_arrays_are_refused_by_the_row_budget() {
    let budget = 10_000;
    let limits = Arc::new(RunLimits::default().with_max_row_combinations(budget));
    let started = std::time::Instant::now();
    let result = with_run_limits(limits, || {
        run_view_definition(
            sibling_view(5),
            bundle(&[wide_questionnaire(0, 30)]),
            ContentType::Json,
        )
    });
    refused_row_budget(result, budget);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "the run took {:?} to reach its row budget",
        started.elapsed()
    );
}

/// The row budget is counted per resource: two siblings over 5 items build
/// 5 + 25 combinations for each resource, and many such resources fit a
/// budget of 30 that one more combination in any of them would not.
#[test]
fn the_row_budget_is_counted_per_resource() {
    let resources: Vec<Value> = (0..RESOURCES).map(|id| wide_questionnaire(id, 5)).collect();

    let limits = Arc::new(RunLimits::default().with_max_row_combinations(30));
    let out = with_run_limits(limits, || {
        run_view_definition(sibling_view(2), bundle(&resources), ContentType::Json)
    })
    .expect("rows");
    assert_eq!(row_count(&out), RESOURCES * 25);

    let limits = Arc::new(RunLimits::default().with_max_row_combinations(29));
    let result = with_run_limits(limits, || {
        run_view_definition(sibling_view(2), bundle(&resources), ContentType::Json)
    });
    refused_row_budget(result, 29);
}

/// A nested `forEach` that restarts from the resource multiplies its parent's
/// rows like a sibling, and is charged the same way (#3776, #3777).
#[test]
fn nested_iterations_that_ignore_their_parent_are_charged() {
    let view = json!({
        "resourceType": "ViewDefinition",
        "status": "active",
        "resource": "Questionnaire",
        "select": [{
            "forEach": "item",
            "column": [{"name": "a", "path": "linkId"}],
            "select": [{
                "forEach": "%resource.item",
                "column": [{"name": "b", "path": "linkId"}]
            }]
        }]
    });
    let run = |budget: usize| {
        let view = SofViewDefinition::R4(serde_json::from_value(view.clone()).expect("view"));
        let limits = Arc::new(RunLimits::default().with_max_row_combinations(budget));
        with_run_limits(limits, || {
            run_view_definition(
                view,
                bundle(&[wide_questionnaire(0, 20)]),
                ContentType::Json,
            )
        })
    };
    refused_row_budget(run(100), 100);
    let out = run(10_000).expect("rows");
    assert_eq!(row_count(&out), 400);
}

/// Without limits installed the row budget does not apply.
#[test]
fn without_limits_the_row_budget_does_not_apply() {
    let out = run_view_definition(
        sibling_view(2),
        bundle(&[wide_questionnaire(0, 40)]),
        ContentType::Json,
    )
    .expect("rows");
    assert_eq!(row_count(&out), 1_600);
}
