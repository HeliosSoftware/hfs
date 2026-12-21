//! Issue #4007: a differential `foo[x]` element that does not restate `type`
//! inherits the base's types. It must not narrow the choice, and its
//! value-level keywords must still be enforced on the branch that is present.

use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::convert;
use helios_fhir_validator::editor::element_children;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CompositeResolver, SchemaRegistry, SchemaResolver, UnknownProfilePolicy, ValidationOptions,
    Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

const PROFILE: &str = "http://example.org/StructureDefinition/TypelessChoice";

/// An Observation profile whose differential is one `value[x]` element with
/// no `type`, carrying `keywords`.
fn profile(keywords: Value) -> Value {
    let mut value = json!({ "id": "Observation.value[x]", "path": "Observation.value[x]" });
    for (key, keyword) in keywords.as_object().expect("keywords object") {
        value[key] = keyword.clone();
    }
    json!({
        "resourceType": "StructureDefinition",
        "url": PROFILE,
        "name": "TypelessChoice",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "differential": { "element": [{ "path": "Observation" }, value] }
    })
}

fn resolver(sd: &Value) -> Arc<dyn SchemaResolver> {
    let conversion = convert(sd).expect("conversion");
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
    let mut overlay = SchemaRegistry::new();
    assert!(overlay.insert(conversion.schema));
    Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ]))
}

/// The error kinds reported for an Observation carrying `value`.
fn kinds(sd: &Value, value: Value) -> Vec<String> {
    let mut observation = json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "x" }
    });
    for (key, v) in value.as_object().expect("value object") {
        observation[key] = v.clone();
    }
    let opts = ValidationOptions {
        profiles: vec![PROFILE.to_string()],
        use_meta_profiles: true,
        unknown_profile: UnknownProfilePolicy::Error,
        ..Default::default()
    };
    Validator::new(resolver(sd))
        .validate_sync(&observation, &opts)
        .errors
        .iter()
        .map(|e| {
            serde_json::to_value(e).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[test]
fn the_keywords_land_on_the_declarer_without_a_choices_list() {
    let sd = profile(json!({
        "minValueDateTime": "2020-01-01",
        "maxLength": 3,
        "binding": { "strength": "required", "valueSet": "http://example.org/ValueSet/v" },
        "constraint": [{ "key": "t-1", "severity": "error", "human": "h", "expression": "true" }]
    }));
    let conversion = convert(&sd).expect("conversion");
    let schema = serde_json::to_value(&conversion.schema).unwrap();
    let declarer = &schema["elements"]["value"];

    assert_eq!(declarer["minValue"], json!("2020-01-01"));
    assert_eq!(declarer["maxLength"], json!(3));
    assert_eq!(
        declarer["binding"]["valueSet"],
        json!("http://example.org/ValueSet/v")
    );
    assert_eq!(declarer["constraints"]["t-1"]["expression"], json!("true"));
    assert_eq!(declarer["choices"], Value::Null, "{declarer}");
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
}

#[test]
fn an_element_with_nothing_to_enforce_leaves_no_declarer() {
    let sd = profile(json!({ "mustSupport": true }));
    let schema = serde_json::to_value(convert(&sd).expect("conversion").schema).unwrap();
    assert_eq!(schema["elements"]["value"], Value::Null, "{schema}");
}

#[test]
fn every_inherited_branch_stays_allowed() {
    for sd in [
        profile(json!({ "mustSupport": true })),
        profile(json!({ "maxLength": 100 })),
    ] {
        for value in [
            json!({ "valueString": "hello" }),
            json!({ "valueDateTime": "2021-05-05" }),
            json!({ "valueInteger": 1 }),
            json!({ "valueQuantity": { "value": 1 } }),
        ] {
            assert!(kinds(&sd, value.clone()).is_empty(), "{value}");
        }
    }
}

#[test]
fn the_keywords_are_enforced_on_the_branch_that_is_present() {
    let sd = profile(json!({ "minValueDateTime": "2020-01-01", "maxLength": 10 }));
    assert_eq!(
        kinds(&sd, json!({ "valueDateTime": "1999" })),
        vec!["min-value"]
    );
    assert!(kinds(&sd, json!({ "valueDateTime": "2021" })).is_empty());
    assert_eq!(
        kinds(&sd, json!({ "valueString": "longer than ten" })),
        vec!["max-length"]
    );
}

#[test]
fn a_required_choice_is_satisfied_by_an_inherited_branch() {
    let sd = profile(json!({ "min": 1, "maxLength": 100 }));
    assert_eq!(kinds(&sd, json!({})), vec!["required"]);
    assert!(kinds(&sd, json!({ "valueString": "x" })).is_empty());
}

#[test]
fn the_bare_group_key_is_still_unknown() {
    let sd = profile(json!({ "maxLength": 100 }));
    assert_eq!(kinds(&sd, json!({ "value": "x" })), vec!["unknown-element"]);
}

#[test]
fn the_editor_keeps_the_inherited_branch_list() {
    let sd = profile(json!({ "maxLength": 100 }));
    let resolver = resolver(&sd);
    let types_of = |root: &str| {
        element_children(resolver.as_ref(), root, &[])
            .expect("children")
            .into_iter()
            .find(|child| child.name == "value")
            .expect("value group")
            .types
    };
    let inherited = types_of("Observation");
    assert!(inherited.len() > 1, "{inherited:?}");
    assert_eq!(types_of(PROFILE), inherited);
}
