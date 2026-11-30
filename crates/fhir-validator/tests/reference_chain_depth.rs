//! A long chain of `elementReference`, `base` or `type` hops that never
//! loops is followed to a fixed depth and then reported, on a bounded stack.
//! A tenant profile can declare a chain of any length; the closure used to
//! recurse once per hop and overflow the stack of the thread validating it.

use std::sync::Arc;

use helios_fhir_validator::{
    FhirSchema, SchemaRegistry, UnknownProfilePolicy, ValidationOptions, Validator,
    element_children,
};
use serde_json::{Map, Value, json};

const PROFILE_URL: &str = "https://example.invalid/StructureDefinition/chain";
const HOPS: usize = 5000;

fn schema(value: Value) -> FhirSchema {
    serde_json::from_value(value).expect("schema parses")
}

fn core(registry: &mut SchemaRegistry) {
    registry.insert_named(
        "Patient",
        schema(json!({
            "kind": "resource", "type": "Patient",
            "elements": { "resourceType": { "type": "code" } }
        })),
    );
    registry.insert_named("code", schema(json!({ "kind": "primitive-type" })));
    registry.insert_named("string", schema(json!({ "kind": "primitive-type" })));
}

/// A profile on Patient whose elements `e0` .. `e{hops-1}` each reference the
/// next, ending in a string element.
fn element_reference_chain(hops: usize) -> SchemaRegistry {
    let mut elements = Map::new();
    for i in 0..hops {
        elements.insert(
            format!("e{i}"),
            json!({ "elementReference": [PROFILE_URL, "elements", format!("e{}", i + 1)] }),
        );
    }
    elements.insert(format!("e{hops}"), json!({ "type": "string" }));

    let mut registry = SchemaRegistry::new();
    core(&mut registry);
    registry.insert_named(
        PROFILE_URL,
        schema(json!({
            "kind": "resource", "type": "Patient", "base": "Patient",
            "elements": elements
        })),
    );
    registry
}

/// Profiles `p0` .. `p{hops-1}`, each based on the next, ending on Patient.
/// `p0` is registered under [`PROFILE_URL`].
fn base_chain(hops: usize) -> SchemaRegistry {
    let name = |i: usize| match i {
        0 => PROFILE_URL.to_string(),
        i if i == hops => "Patient".to_string(),
        i => format!("{PROFILE_URL}-{i}"),
    };
    let mut registry = SchemaRegistry::new();
    core(&mut registry);
    for i in 0..hops {
        registry.insert_named(
            &name(i),
            schema(json!({ "kind": "resource", "type": "Patient", "base": name(i + 1) })),
        );
    }
    registry
}

fn messages(registry: SchemaRegistry, data: &Value) -> Vec<String> {
    let validator = Validator::new(Arc::new(registry));
    let opts = ValidationOptions {
        profiles: vec![PROFILE_URL.to_string()],
        unknown_profile: UnknownProfilePolicy::Error,
        ..Default::default()
    };
    validator
        .validate_sync(data, &opts)
        .errors
        .into_iter()
        .map(|e| e.message)
        .collect()
}

fn reports_the_chain(messages: &[String]) -> bool {
    messages.iter().any(|m| m.contains("chained base, type or"))
}

#[test]
fn a_long_element_reference_chain_is_reported_not_recursed() {
    let found = messages(
        element_reference_chain(HOPS),
        &json!({ "resourceType": "Patient", "e0": "x" }),
    );
    assert!(reports_the_chain(&found), "{found:?}");
}

#[test]
fn a_long_base_chain_is_reported_not_recursed() {
    let found = messages(base_chain(HOPS), &json!({ "resourceType": "Patient" }));
    assert!(reports_the_chain(&found), "{found:?}");
}

#[test]
fn a_short_chain_is_followed_to_its_end() {
    let found = messages(
        element_reference_chain(8),
        &json!({ "resourceType": "Patient", "e0": "x" }),
    );
    assert!(!reports_the_chain(&found), "{found:?}");

    let found = messages(base_chain(8), &json!({ "resourceType": "Patient" }));
    assert!(!reports_the_chain(&found), "{found:?}");
}

#[test]
fn the_editor_lists_children_of_a_long_chain_on_a_bounded_stack() {
    let registry = element_reference_chain(HOPS);
    assert!(element_children(&registry, PROFILE_URL, &["e0"]).is_some());

    let registry = base_chain(HOPS);
    assert!(element_children(&registry, PROFILE_URL, &[]).is_some());
}
