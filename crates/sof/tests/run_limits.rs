//! A run under `RunLimits` shares one `repeat` node budget across all of its
//! resources and stops when it is cancelled. `MAX_REPEAT_NODES` bounds one
//! traversal only, so without the shared budget the work of a request grew
//! with the number of resources it carried.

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

    let limits = Arc::new(RunLimits::default());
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
