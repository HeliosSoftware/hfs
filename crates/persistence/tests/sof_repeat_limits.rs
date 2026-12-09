//! Limits of a `select.repeat` traversal on the SQLite in-DB runner (#3124),
//! and of the iterations one row crosses (#3130).
//!
//! The in-process engine refuses a traversal that collects more than
//! `MAX_REPEAT_NODES` nodes or goes `MAX_REPEAT_DEPTH` levels deep. The
//! recursive CTE the SQLite runner compiles a `repeat` to applies the same
//! limits while it produces rows, and gives the same refusal.
//!
//! Sibling `forEach` clauses compile to a cross product. A view whose rows
//! cross more than `MAX_CROSSED_ITERATIONS` of them is refused when it is
//! compiled, before any statement runs.

#![cfg(all(feature = "sqlite", feature = "R4"))]

use futures::StreamExt;
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::core::ResourceStorage;
use helios_persistence::core::sof_runner::{SofError, ViewFilters};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_sof::{MAX_CROSSED_ITERATIONS, MAX_REPEAT_NODES};
use serde_json::{Value, json};

fn tenant() -> TenantContext {
    TenantContext::new(TenantId::new("test"), TenantPermissions::full_access())
}

fn backend() -> SqliteBackend {
    let backend = SqliteBackend::with_config(":memory:", Default::default())
        .expect("failed to create SQLite backend");
    backend.init_schema().expect("failed to init schema");
    backend
}

async fn store(backend: &SqliteBackend, id: &str, item: Value) {
    backend
        .create(
            &tenant(),
            "QuestionnaireResponse",
            json!({
                "resourceType": "QuestionnaireResponse",
                "id": id,
                "status": "completed",
                "item": item,
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed QuestionnaireResponse");
}

/// One item nested `levels` deep: `item[0].item[0]...`.
fn chain(levels: usize) -> Value {
    let mut item = json!({"linkId": format!("level-{levels}")});
    for level in (1..levels).rev() {
        item = json!({"linkId": format!("level-{level}"), "item": [item]});
    }
    json!([item])
}

/// `count` items side by side, none with children.
fn flat(count: usize) -> Value {
    Value::Array(
        (0..count)
            .map(|index| json!({"linkId": format!("item-{index}")}))
            .collect(),
    )
}

fn view(select: Value) -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "QuestionnaireResponse",
        "status": "active",
        "select": select,
    })
}

fn repeat(paths: &[&str]) -> Value {
    view(json!([{
        "repeat": paths,
        "column": [{"path": "linkId", "name": "link_id", "type": "string"}],
    }]))
}

/// Rows the view returns, or the error that ended it.
async fn row_count(backend: &SqliteBackend, view: Value) -> Result<usize, SofError> {
    let runner = backend.sof_runner().expect("SQLite has an in-DB runner");
    let mut rows = runner
        .run_view(&tenant(), view, ViewFilters::default())
        .await?;
    let mut count = 0;
    while let Some(row) = rows.next().await {
        row?;
        count += 1;
    }
    Ok(count)
}

fn assert_node_limit(result: Result<usize, SofError>) {
    match result {
        Err(SofError::InvalidViewDefinition(message)) => assert_eq!(
            message,
            format!("repeat traversal collected more than {MAX_REPEAT_NODES} nodes")
        ),
        other => panic!("expected the node limit refusal, got {other:?}"),
    }
}

/// One path listed twice visits every node once per path at every level, so
/// the rows double with each level of the data. Sixteen levels are 131,070
/// rows without a limit.
#[tokio::test]
async fn a_repeat_path_listed_twice_is_refused_at_the_node_limit() {
    let backend = backend();
    store(&backend, "deep", chain(16)).await;
    assert_node_limit(row_count(&backend, repeat(&["item", "item"])).await);
}

/// Under the limit the duplicated path keeps the answer of the in-process
/// engine: 2 + 4 + 8 + 16 + 32 visits of a five-level chain.
#[tokio::test]
async fn a_repeat_path_listed_twice_keeps_its_rows_under_the_limit() {
    let backend = backend();
    store(&backend, "shallow", chain(5)).await;
    assert_eq!(
        row_count(&backend, repeat(&["item", "item"]))
            .await
            .unwrap(),
        62
    );
    assert_eq!(row_count(&backend, repeat(&["item"])).await.unwrap(), 5);
}

/// Two different paths that reach the same nodes multiply the visits too.
#[tokio::test]
async fn overlapping_repeat_paths_are_refused_at_the_node_limit() {
    let backend = backend();
    store(&backend, "deep", chain(30)).await;
    assert_node_limit(row_count(&backend, repeat(&["item", "item.item"])).await);
}

#[tokio::test]
async fn the_node_limit_is_exact() {
    let backend = backend();
    store(&backend, "full", flat(MAX_REPEAT_NODES)).await;
    assert_eq!(
        row_count(&backend, repeat(&["item"])).await.unwrap(),
        MAX_REPEAT_NODES
    );
    store(&backend, "over", flat(MAX_REPEAT_NODES + 1)).await;
    assert_node_limit(row_count(&backend, repeat(&["item"])).await);
}

/// The limit bounds one traversal, not the statement: resources that each
/// stay under it are all returned, however many times the view runs.
#[tokio::test]
async fn the_node_limit_is_per_resource_and_per_statement() {
    let backend = backend();
    let each = MAX_REPEAT_NODES / 2 + 1000;
    store(&backend, "first", flat(each)).await;
    store(&backend, "second", flat(each)).await;
    for _ in 0..3 {
        assert_eq!(
            row_count(&backend, repeat(&["item"])).await.unwrap(),
            2 * each
        );
    }
}

/// A `repeat` nested in another reads the outer traversal twice (to seed the
/// inner one and in the main query); its nodes still count once.
#[tokio::test]
async fn an_outer_traversal_read_twice_is_counted_once() {
    let backend = backend();
    store(&backend, "wide", flat(MAX_REPEAT_NODES / 2 + 1000)).await;
    let nested = view(json!([{
        "repeat": ["item"],
        "select": [{
            "repeat": ["item"],
            "column": [{"path": "linkId", "name": "link_id", "type": "string"}],
        }],
    }]));
    assert_eq!(row_count(&backend, nested).await.unwrap(), 0);
}

/// A path that returns the node it starts from is refused before anything
/// runs, as the in-process engine refuses it at its depth limit.
#[tokio::test]
async fn a_self_returning_repeat_path_is_refused() {
    let backend = backend();
    store(&backend, "any", chain(2)).await;
    for path in ["$this", "QuestionnaireResponse"] {
        match row_count(&backend, repeat(&[path])).await {
            Err(SofError::InvalidViewDefinition(message)) => {
                assert!(message.contains("does not descend"), "{path}: {message}")
            }
            other => panic!("{path}: expected a refusal, got {other:?}"),
        }
    }
}

/// A Patient with `entries` elements in each of `name`, `telecom`, `address`
/// and `identifier`.
async fn store_patient(backend: &SqliteBackend, id: &str, entries: usize) {
    fn list(entries: usize, entry: impl Fn(usize) -> Value) -> Value {
        Value::Array((0..entries).map(entry).collect())
    }
    backend
        .create(
            &tenant(),
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": id,
                "name": list(entries, |index| json!({"family": format!("family-{index}")})),
                "telecom": list(entries, |index| json!({"system": "phone", "value": format!("555-{index}")})),
                "address": list(entries, |index| json!({"city": format!("city-{index}")})),
                "identifier": list(entries, |index| json!({"value": format!("id-{index}")})),
            }),
            FhirVersion::R4,
        )
        .await
        .expect("seed Patient");
}

/// `iterations` sibling `forEach` clauses over the Patient's `name`,
/// `telecom`, `address` and `identifier`, in turn.
fn crossed(iterations: usize) -> Value {
    let paths = [
        ("name", "family"),
        ("telecom", "value"),
        ("address", "city"),
        ("identifier", "value"),
    ];
    let select: Vec<Value> = (0..iterations)
        .map(|index| {
            let (each, column) = paths[index % paths.len()];
            json!({
                "forEach": each,
                "column": [{"path": column, "name": format!("c{index}"), "type": "string"}],
            })
        })
        .collect();
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": select,
    })
}

/// One Patient with 60 entries in each crossed element: a view one sibling
/// `forEach` past the limit would be 60^9 rows. It is refused when it is
/// compiled, with a message that names the limit.
#[tokio::test]
async fn crossed_foreach_clauses_past_the_limit_are_refused_before_running() {
    let backend = backend();
    store_patient(&backend, "wide", 60).await;
    match row_count(&backend, crossed(MAX_CROSSED_ITERATIONS + 1)).await {
        Err(SofError::InvalidViewDefinition(message)) => assert!(
            message.contains(&format!(
                "crosses {} iterations, more than the limit of {MAX_CROSSED_ITERATIONS}",
                MAX_CROSSED_ITERATIONS + 1
            )),
            "{message}"
        ),
        other => panic!("expected the crossed-iterations refusal, got {other:?}"),
    }
}

/// At the limit the view runs and returns the whole cross product.
#[tokio::test]
async fn crossed_foreach_clauses_at_the_limit_return_the_cross_product() {
    let backend = backend();
    store_patient(&backend, "narrow", 2).await;
    assert_eq!(
        row_count(&backend, crossed(MAX_CROSSED_ITERATIONS))
            .await
            .unwrap(),
        1 << MAX_CROSSED_ITERATIONS
    );
}
