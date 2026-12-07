//! `%resource`, `%context` and `%rootResource` in a ViewDefinition path are
//! the row's resource. They used to return the whole resolution pool, so a
//! view over one resource type could read every other resource in its bundle
//! or scan batch, of any type. Only `resolve()` reads the pool.

use helios_sof::{ContentType, SofBundle, SofViewDefinition, run_view_definition};
use serde_json::{Value, json};

fn bundle(resources: &[Value]) -> SofBundle {
    let entries: Vec<Value> = resources
        .iter()
        .map(|resource| json!({ "resource": resource }))
        .collect();
    let bundle: helios_fhir::r4::Bundle = serde_json::from_value(json!({
        "resourceType": "Bundle", "id": "b", "type": "collection", "entry": entries
    }))
    .expect("bundle parses");
    SofBundle::R4(bundle)
}

fn run(view: Value, bundle: SofBundle) -> Vec<Value> {
    let view: helios_fhir::r4::ViewDefinition = serde_json::from_value(view).expect("view parses");
    let out = run_view_definition(SofViewDefinition::R4(view), bundle, ContentType::Json)
        .expect("view runs");
    serde_json::from_slice(&out).expect("rows parse")
}

fn pool() -> SofBundle {
    bundle(&[
        json!({ "resourceType": "Patient", "id": "p1",
            "name": [{ "family": "One", "given": ["A", "B"] }] }),
        json!({ "resourceType": "Patient", "id": "p2",
            "name": [{ "family": "Two", "given": ["C"] }] }),
        json!({ "resourceType": "Observation", "id": "o1", "status": "final",
            "code": { "text": "secret-note" },
            "subject": { "reference": "Patient/p1" } }),
    ])
}

#[test]
fn the_three_variables_are_the_rows_resource() {
    let rows = run(
        json!({
            "resourceType": "ViewDefinition", "status": "active", "resource": "Patient",
            "select": [{ "column": [
                { "name": "id", "path": "id" },
                { "name": "res_ids", "path": "%resource.id.join(',')" },
                { "name": "ctx_ids", "path": "%context.id.join(',')" },
                { "name": "root_ids", "path": "%rootResource.id.join(',')" },
                { "name": "other_code",
                  "path": "%resource.ofType(Observation).code.text.join(',')" }
            ] }]
        }),
        pool(),
    );

    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        let id = row["id"].as_str().expect("id");
        for column in ["res_ids", "ctx_ids", "root_ids"] {
            assert_eq!(row[column], json!(id), "{column} of {id}: {row}");
        }
        assert!(
            row["other_code"].is_null() || row["other_code"] == json!(""),
            "a Patient row must not read the Observation: {row}"
        );
    }
}

#[test]
fn the_variables_are_the_rows_resource_inside_for_each() {
    let rows = run(
        json!({
            "resourceType": "ViewDefinition", "status": "active", "resource": "Patient",
            "select": [{
                "forEach": "name.given",
                "column": [
                    { "name": "given", "path": "$this" },
                    { "name": "owner", "path": "%resource.id.join(',')" }
                ]
            }]
        }),
        pool(),
    );

    let pairs: Vec<(String, String)> = rows
        .iter()
        .map(|row| {
            (
                row["given"].as_str().unwrap_or_default().to_string(),
                row["owner"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        [
            ("A".to_string(), "p1".to_string()),
            ("B".to_string(), "p1".to_string()),
            ("C".to_string(), "p2".to_string()),
        ]
    );
}

#[test]
fn resolve_still_reads_the_pool() {
    let rows = run(
        json!({
            "resourceType": "ViewDefinition", "status": "active", "resource": "Observation",
            "select": [{ "column": [
                { "name": "id", "path": "id" },
                { "name": "family", "path": "subject.resolve().name.family.first()" },
                { "name": "self_id", "path": "%resource.id" }
            ] }]
        }),
        pool(),
    );

    assert_eq!(
        rows,
        [json!({ "id": "o1", "family": "One", "self_id": "o1" })]
    );
}
