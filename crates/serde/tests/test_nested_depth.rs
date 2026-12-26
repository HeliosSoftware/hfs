#![cfg(feature = "R4")]

use helios_fhir::r4::Resource;
use serde_json::{Value, json};

const WORKER_STACK: usize = 2 * 1024 * 1024;

fn on_worker_stack<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(WORKER_STACK)
        .spawn(run)
        .unwrap()
        .join()
        .unwrap()
}

fn nested_extensions(depth: usize) -> Value {
    let mut extension = json!({"url": "http://example.org/x", "valueString": "v"});
    for _ in 1..depth {
        extension = json!({"url": "http://example.org/x", "extension": [extension]});
    }
    json!({"resourceType": "Patient", "extension": [extension]})
}

fn nested_items(depth: usize) -> Value {
    let mut item = json!({"linkId": "i", "type": "string"});
    for _ in 1..depth {
        item = json!({"linkId": "i", "type": "group", "item": [item]});
    }
    json!({"resourceType": "Questionnaire", "status": "draft", "item": [item]})
}

fn nested_bundles(depth: usize) -> Value {
    let mut bundle = json!({"resourceType": "Bundle", "type": "collection"});
    for _ in 1..depth {
        bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [{"resource": bundle}]});
    }
    bundle
}

fn round_trips(value: Value) {
    let again = on_worker_stack(move || {
        let text = value.to_string();
        let from_value: Resource = serde_json::from_value(value.clone()).unwrap();
        let from_text: Resource = serde_json::from_str(&text).unwrap();
        assert_eq!(
            serde_json::to_string(&from_text).unwrap(),
            serde_json::to_string(&from_value).unwrap()
        );
        let copy = from_value.clone();
        assert!(copy == from_value);
        (value, serde_json::to_value(&from_value).unwrap())
    });
    assert_eq!(again.0, again.1);
}

#[test]
fn reads_and_writes_extensions_nested_as_deep_as_json_allows() {
    round_trips(nested_extensions(60));
}

#[test]
fn reads_and_writes_questionnaire_items_nested_as_deep_as_json_allows() {
    round_trips(nested_items(60));
}

#[test]
fn reads_and_writes_bundles_nested_as_deep_as_json_allows() {
    round_trips(nested_bundles(40));
}
