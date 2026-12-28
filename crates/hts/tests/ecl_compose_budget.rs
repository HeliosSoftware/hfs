//! Integration tests for the hierarchy-term budget of one `ValueSet.compose`.
//!
//! One ECL expression is limited to 1024 focus concepts by the parser. A
//! compose can carry any number of filters, so `$expand` also bounds the sum
//! across every `include` and `exclude` filter and answers 422 `too-costly`
//! past it.
//!
//! The anatomy CodeSystem used in all tests has this hierarchy:
//! ```text
//! body
//! ├─ limb
//! │   ├─ arm
//! │   └─ leg
//! └─ head
//! ```

mod common;

use axum::http::StatusCode;
use common::{TestApp, bundles};
use serde_json::{Value, json};

const ANATOMY: &str = "http://hts.test/anatomy";

/// `<< limb OR << limb OR …` with `terms` focus concepts.
fn descendant_chain(terms: usize) -> String {
    vec!["<< limb"; terms].join(" OR ")
}

fn constraint(ecl: &str) -> Value {
    json!({"property": "constraint", "op": "=", "value": ecl})
}

/// A `$expand` request body for an inline value set with the given compose,
/// plus any extra parameters.
fn expand_body(compose: Value, extra: &[Value]) -> String {
    let mut parameter = vec![json!({
        "name": "valueSet",
        "resource": {
            "resourceType": "ValueSet",
            "url": "http://hts.test/vs/ecl-budget",
            "status": "active",
            "compose": compose
        }
    })];
    parameter.extend(extra.iter().cloned());
    json!({"resourceType": "Parameters", "parameter": parameter}).to_string()
}

fn codes(body: &Value) -> Vec<String> {
    fn collect(items: Option<&Vec<Value>>, out: &mut Vec<String>) {
        for e in items.into_iter().flatten() {
            if let Some(code) = e["code"].as_str() {
                out.push(code.to_string());
            }
            collect(e["contains"].as_array(), out);
        }
    }
    let mut out = Vec::new();
    collect(body["expansion"]["contains"].as_array(), &mut out);
    out.sort();
    out
}

fn assert_too_costly(status: StatusCode, resp: &Value) {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    let text = resp.to_string();
    assert!(text.contains("too-costly"), "{resp}");
    assert!(text.contains("hierarchy terms"), "{resp}");
}

/// Four filters of 256 terms each are exactly at the limit and still expand.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn constraint_filters_at_the_budget_expand() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::ecl_bundle()).await;

    let chain = descendant_chain(256);
    let filters: Vec<Value> = (0..4).map(|_| constraint(&chain)).collect();
    let compose = json!({"include": [{"system": ANATOMY, "filter": filters}]});

    let (status, resp) = app
        .post_fhir("/ValueSet/$expand", expand_body(compose, &[]))
        .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(codes(&resp), ["arm", "leg", "limb"]);
}

/// Each filter is under the per-expression limit; five of them on one include
/// pass the compose budget.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn constraint_filters_of_one_include_past_the_budget_are_refused() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::ecl_bundle()).await;

    let chain = descendant_chain(256);
    let filters: Vec<Value> = (0..5).map(|_| constraint(&chain)).collect();
    let compose = json!({"include": [{"system": ANATOMY, "filter": filters}]});

    let (status, resp) = app
        .post_fhir("/ValueSet/$expand", expand_body(compose, &[]))
        .await;
    assert_too_costly(status, &resp);

    let req = TestApp::params(&[("url", "valueUri", bundles::ECL_CONSTRAINT_VS_URL)]);
    let (status, resp) = app.post_fhir("/ValueSet/$expand", req).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(codes(&resp), ["arm", "leg", "limb"]);
}

/// The budget is summed across include and exclude clauses.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn constraint_filters_spread_over_includes_and_excludes_are_refused() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::ecl_bundle()).await;

    let chain = descendant_chain(300);
    let clause = json!({"system": ANATOMY, "filter": [constraint(&chain)]});
    let compose = json!({
        "include": [clause.clone(), clause.clone()],
        "exclude": [clause.clone(), clause]
    });

    let (status, resp) = app
        .post_fhir("/ValueSet/$expand", expand_body(compose, &[]))
        .await;
    assert_too_costly(status, &resp);
}

/// `includes` includes of two `concept is-a` filters each: a compose may have
/// at most 1000 entries, fewer than the budget has terms.
fn is_a_compose(includes: usize) -> Value {
    let is_a = json!({"property": "concept", "op": "is-a", "value": "limb"});
    let include = json!({"system": ANATOMY, "filter": [is_a.clone(), is_a]});
    json!({"include": vec![include; includes]})
}

/// Each `concept is-a` filter is one hierarchy term.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn is_a_includes_past_the_budget_are_refused() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::ecl_bundle()).await;

    let compose = is_a_compose(600);

    let (status, resp) = app
        .post_fhir("/ValueSet/$expand", expand_body(compose, &[]))
        .await;
    assert_too_costly(status, &resp);
}

/// A paged request for is-a includes is served by a different function; the
/// budget applies there too.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn is_a_includes_past_the_budget_are_refused_when_paged() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::ecl_bundle()).await;

    let compose = is_a_compose(600);
    let count = json!({"name": "count", "valueInteger": 5});

    let (status, resp) = app
        .post_fhir("/ValueSet/$expand", expand_body(compose, &[count]))
        .await;
    assert_too_costly(status, &resp);
}

/// The text-filter route evaluates the compose through a different function;
/// the budget applies there too.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_budget_applies_to_an_expansion_with_a_text_filter() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::ecl_bundle()).await;

    let chain = descendant_chain(256);
    let filters: Vec<Value> = (0..5).map(|_| constraint(&chain)).collect();
    let compose = json!({"include": [{"system": ANATOMY, "filter": filters}]});
    let text = json!({"name": "filter", "valueString": "arm"});

    let (status, resp) = app
        .post_fhir("/ValueSet/$expand", expand_body(compose, &[text]))
        .await;
    assert_too_costly(status, &resp);
}
