//! Golden tests for the StructureDefinition → FhirSchema converter.
//!
//! Each fixture in `tests/fixtures/structuredefinitions/` is a trimmed but
//! shape-faithful StructureDefinition; the expected FhirSchema is asserted
//! with exact deep equality on the serialized form, so every mapping rule is
//! pinned: shape (base.max → array), min → parent required (choice base name
//! for `foo[x]`), max 0 → parent excluded, choice expansion, discriminator →
//! pattern match, extension slicing → extensions sugar, contentReference →
//! elementReference, targetProfile → refers, binding/constraint carrying
//! (ele-1/ext-1 dropped on non-root elements), and primitive regex
//! extraction.

use helios_fhir_validator::converter::{
    Conversion, ConvertError, ConvertOptions, convert, convert_with,
};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

fn load_sd(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/structuredefinitions")
        .join(name);
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

/// Conversion with `resolve()` and required-binding matchers emitted, as a
/// caller that supplies resolution resources and a terminology source asks for.
fn convert_store_backed(sd: &Value) -> Result<Conversion, ConvertError> {
    convert_with(
        sd,
        &ConvertOptions {
            resolve_matchers: true,
            binding_matchers: true,
        },
    )
}

fn convert_to_value(name: &str) -> Value {
    let sd = load_sd(name);
    let conversion = convert(&sd).unwrap_or_else(|e| panic!("{name}: conversion failed: {e}"));
    serde_json::to_value(&conversion.schema).unwrap()
}

#[test]
fn converts_snapshot_resource() {
    let actual = convert_to_value("mini-patient.json");
    let expected = json!({
        "url": "http://hl7.org/fhir/StructureDefinition/Patient",
        "name": "Patient",
        "base": "http://hl7.org/fhir/StructureDefinition/DomainResource",
        "kind": "resource",
        "derivation": "specialization",
        "type": "Patient",
        "constraints": {
            "dom-2": {
                "expression": "contained.contained.empty()",
                "severity": "error",
                "human": "If the resource is contained in another resource, it SHALL NOT contain nested Resources"
            },
            "dom-6": {
                "expression": "text.`div`.exists()",
                "severity": "warning",
                "human": "A resource should have narrative for robust management"
            }
        },
        "elements": {
            "resourceType": { "type": "code" },
            "gender": {
                "type": "code",
                "binding": {
                    "valueSet": "http://hl7.org/fhir/ValueSet/administrative-gender|4.0.1",
                    "strength": "required"
                }
            },
            "name": { "type": "HumanName", "array": true },
            "deceased": { "choices": ["deceasedBoolean", "deceasedDateTime"] },
            "deceasedBoolean": { "type": "boolean", "choiceOf": "deceased" },
            "deceasedDateTime": { "type": "dateTime", "choiceOf": "deceased" },
            "link": {
                "type": "BackboneElement",
                "array": true,
                "required": ["other", "type"],
                "constraints": {
                    "pat-1": {
                        "expression": "other.exists()",
                        "severity": "error",
                        "human": "Contact must have details"
                    }
                },
                "elements": {
                    "other": {
                        "type": "Reference",
                        "refers": [
                            "http://hl7.org/fhir/StructureDefinition/Patient",
                            "http://hl7.org/fhir/StructureDefinition/RelatedPerson"
                        ]
                    },
                    "type": {
                        "type": "code",
                        "binding": {
                            "valueSet": "http://hl7.org/fhir/ValueSet/link-type|4.0.1",
                            "strength": "required"
                        }
                    }
                }
            }
        }
    });
    assert_eq!(actual, expected);
}

#[test]
fn converts_differential_profile() {
    let actual = convert_to_value("mini-profile.json");
    let expected = json!({
        "url": "http://example.org/StructureDefinition/mini-patient-profile",
        "name": "MiniPatientProfile",
        "base": "http://hl7.org/fhir/StructureDefinition/Patient",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Patient",
        "required": ["birthDate", "identifier"],
        "excluded": ["gender"],
        "extensions": {
            "race": {
                "url": "http://example.org/StructureDefinition/race",
                "min": 1,
                "max": 1
            }
        },
        "elements": {
            "identifier": {
                "array": true,
                "min": 1,
                "slicing": {
                    "slices": {
                        "mrn": {
                            "match": {
                                "type": "pattern",
                                "value": { "system": "http://example.org/mrn" }
                            },
                            "min": 1,
                            "max": 1,
                            "schema": {
                                "required": ["system"],
                                "elements": {
                                    "system": { "fixed": "http://example.org/mrn" }
                                }
                            }
                        }
                    },
                    "rules": "open"
                }
            },
            "maritalStatus": {
                "pattern": { "coding": [{ "system": "http://x" }] }
            }
        }
    });
    assert_eq!(actual, expected);
}

#[test]
fn converts_content_reference() {
    let actual = convert_to_value("mini-questionnaire.json");
    let expected = json!({
        "url": "http://hl7.org/fhir/StructureDefinition/Questionnaire",
        "name": "Questionnaire",
        "base": "http://hl7.org/fhir/StructureDefinition/DomainResource",
        "kind": "resource",
        "derivation": "specialization",
        "type": "Questionnaire",
        "elements": {
            "resourceType": { "type": "code" },
            "item": {
                "type": "BackboneElement",
                "array": true,
                "required": ["linkId"],
                "elements": {
                    "linkId": { "type": "string" },
                    "item": {
                        "array": true,
                        "elementReference": ["Questionnaire", "elements", "item"]
                    }
                }
            }
        }
    });
    assert_eq!(actual, expected);
}

#[test]
fn converts_primitive_with_regex() {
    let actual = convert_to_value("primitive-string.json");
    let expected = json!({
        "url": "http://hl7.org/fhir/StructureDefinition/string",
        "name": "string",
        "kind": "primitive-type",
        "derivation": "specialization",
        "type": "string",
        "regex": "[ \\r\\n\\t\\S]+"
    });
    assert_eq!(actual, expected);
}

#[test]
fn carries_informational_mirrors_and_short_labels() {
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/Informational",
        "name": "Informational",
        "kind": "resource",
        "derivation": "specialization",
        "type": "Informational",
        "snapshot": { "element": [
            { "path": "Informational", "min": 0, "max": "*" },
            {
                "path": "Informational.status",
                "min": 1, "max": "1",
                "type": [{ "code": "code" }],
                "mustSupport": true,
                "isSummary": true,
                "short": "Current lifecycle state"
            },
            {
                "path": "Informational.note",
                "min": 0, "max": "1",
                "type": [{ "code": "string" }],
                "short": "Free-text remark"
            }
        ]}
    });
    let conversion = convert(&sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();

    let status = &value["elements"]["status"];
    assert_eq!(status["mustSupport"], json!(true));
    assert_eq!(status["summary"], json!(true));
    assert_eq!(status["short"], json!("Current lifecycle state"));
    assert_eq!(status["modifier"], Value::Null, "unset flags stay absent");

    let note = &value["elements"]["note"];
    assert_eq!(note["short"], json!("Free-text remark"));
    assert_eq!(note["mustSupport"], Value::Null);
}

#[test]
fn carries_max_length_and_value_bounds() {
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/Bounded",
        "name": "Bounded",
        "kind": "resource",
        "derivation": "specialization",
        "type": "Bounded",
        "snapshot": { "element": [
            { "path": "Bounded", "min": 0, "max": "*" },
            {
                "path": "Bounded.code",
                "min": 0, "max": "1",
                "type": [{ "code": "string" }],
                "maxLength": 8
            },
            {
                "path": "Bounded.onset",
                "min": 0, "max": "1",
                "type": [{ "code": "date" }],
                "minValueDate": "2020-01-01",
                "maxValueDate": "2020-12-31"
            },
            {
                "path": "Bounded.value[x]",
                "min": 0, "max": "1",
                "type": [{ "code": "integer" }, { "code": "Quantity" }]
            },
            {
                "path": "Bounded.value[x]",
                "id": "Bounded.value[x]:valueInteger",
                "sliceName": "valueInteger",
                "min": 0, "max": "1",
                "type": [{ "code": "integer" }],
                "minValueInteger": 1
            }
        ]}
    });
    let conversion = convert(&sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();
    let elements = &value["elements"];

    assert_eq!(elements["code"]["maxLength"], json!(8));
    assert_eq!(elements["onset"]["minValue"], json!("2020-01-01"));
    assert_eq!(elements["onset"]["maxValue"], json!("2020-12-31"));
    assert_eq!(elements["valueInteger"]["minValue"], json!(1));
    assert_eq!(elements["valueInteger"]["maxValue"], Value::Null);
    assert_eq!(elements["valueQuantity"]["minValue"], Value::Null);
}

#[test]
fn ignores_a_malformed_max_length() {
    for malformed in [json!("8"), json!(-1), json!(1.5)] {
        let sd = json!({
            "resourceType": "StructureDefinition",
            "url": "http://example.org/StructureDefinition/Bounded",
            "name": "Bounded",
            "kind": "resource",
            "derivation": "specialization",
            "type": "Bounded",
            "snapshot": { "element": [
                { "path": "Bounded", "min": 0, "max": "*" },
                {
                    "path": "Bounded.code",
                    "min": 0, "max": "1",
                    "type": [{ "code": "string" }],
                    "maxLength": malformed
                }
            ]}
        });
        let conversion = convert(&sd).expect("a malformed maxLength does not fail the conversion");
        let value = serde_json::to_value(&conversion.schema).unwrap();
        assert_eq!(value["elements"]["code"]["maxLength"], Value::Null);
    }
}

/// Issue #3926: a `minValue[x]` / `maxValue[x]` on a multi-type choice lands
/// only on the branch whose type matches the keyword suffix.
#[test]
fn choice_bound_applies_only_to_the_matching_branch() {
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/ChoiceBound",
        "name": "ChoiceBound",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "differential": { "element": [
            { "path": "Observation" },
            {
                "id": "Observation.value[x]",
                "path": "Observation.value[x]",
                "type": [
                    { "code": "dateTime" },
                    { "code": "string" },
                    { "code": "integer" }
                ],
                "minValueDateTime": "2020-01-01",
                "maxValueDateTime": "2020-12-31"
            }
        ]}
    });
    let conversion = convert(&sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();
    let elements = &value["elements"];

    assert_eq!(elements["valueDateTime"]["minValue"], json!("2020-01-01"));
    assert_eq!(elements["valueDateTime"]["maxValue"], json!("2020-12-31"));
    assert_eq!(elements["valueString"]["minValue"], Value::Null);
    assert_eq!(elements["valueString"]["maxValue"], Value::Null);
    assert_eq!(elements["valueInteger"]["minValue"], Value::Null);
    assert_eq!(elements["valueInteger"]["maxValue"], Value::Null);
    assert_eq!(
        conversion.warnings,
        vec![
            "Observation.value[x]: minValueDateTime dropped from valueString (type string)"
                .to_string(),
            "Observation.value[x]: maxValueDateTime dropped from valueString (type string)"
                .to_string(),
            "Observation.value[x]: minValueDateTime dropped from valueInteger (type integer)"
                .to_string(),
            "Observation.value[x]: maxValueDateTime dropped from valueInteger (type integer)"
                .to_string(),
        ]
    );
}

/// A bound on a choice that lists one type still lands on that branch, with
/// no warning: the suffix matches.
#[test]
fn single_type_choice_keeps_a_matching_bound() {
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/OneTypeChoice",
        "name": "OneTypeChoice",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "differential": { "element": [
            { "path": "Observation" },
            {
                "id": "Observation.value[x]",
                "path": "Observation.value[x]",
                "type": [{ "code": "Quantity" }],
                "minValueQuantity": {
                    "value": 1,
                    "system": "http://unitsofmeasure.org",
                    "code": "mg"
                }
            }
        ]}
    });
    let conversion = convert(&sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();
    assert_eq!(
        value["elements"]["valueQuantity"]["minValue"]["code"],
        json!("mg")
    );
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
}

/// `Age`, `Duration` and the other Quantity-derived types have no bound
/// keyword of their own: `maxValueQuantity` is the only way to bound them.
/// A choice narrowed to one such type keeps the bound, and on a multi-type
/// choice the bound lands on every Quantity-derived branch.
#[test]
fn a_quantity_bound_reaches_the_quantity_derived_types() {
    let bound = json!({ "value": 120, "system": "http://unitsofmeasure.org", "code": "a" });
    let condition = |types: Value| {
        json!({
            "resourceType": "StructureDefinition",
            "url": "http://example.org/StructureDefinition/OnsetAge",
            "name": "OnsetAge",
            "kind": "resource",
            "derivation": "constraint",
            "type": "Condition",
            "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Condition",
            "differential": { "element": [
                { "path": "Condition" },
                {
                    "id": "Condition.onset[x]",
                    "path": "Condition.onset[x]",
                    "type": types,
                    "maxValueQuantity": bound
                }
            ]}
        })
    };

    let conversion = convert(&condition(json!([{ "code": "Age" }]))).expect("conversion");
    let elements = serde_json::to_value(&conversion.schema).unwrap()["elements"].clone();
    assert_eq!(elements["onsetAge"]["maxValue"], bound);
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);

    let conversion = convert(&condition(json!([
        { "code": "Age" }, { "code": "Range" }, { "code": "string" }
    ])))
    .expect("conversion");
    let elements = serde_json::to_value(&conversion.schema).unwrap()["elements"].clone();
    assert_eq!(elements["onsetAge"]["maxValue"], bound);
    assert_eq!(elements["onsetRange"]["maxValue"], Value::Null);
    assert_eq!(elements["onsetString"]["maxValue"], Value::Null);
    assert_eq!(
        conversion.warnings,
        vec![
            "Condition.onset[x]: maxValueQuantity dropped from onsetRange (type Range)".to_string(),
            "Condition.onset[x]: maxValueQuantity dropped from onsetString (type string)"
                .to_string(),
        ]
    );
}

/// A choice that lists one type keeps a bound whatever its suffix, as a
/// plain element does: there is no other branch the bound could misjudge.
#[test]
fn single_type_choice_keeps_a_bound_of_another_suffix() {
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/OneTypeChoice",
        "name": "OneTypeChoice",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "differential": { "element": [
            { "path": "Observation" },
            {
                "id": "Observation.value[x]",
                "path": "Observation.value[x]",
                "type": [{ "code": "positiveInt" }],
                "minValueInteger": 5
            }
        ]}
    });
    let conversion = convert(&sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();
    assert_eq!(value["elements"]["valuePositiveInt"]["minValue"], json!(5));
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
}

/// The three rows from #3926, plus an `integer64` bound that would otherwise
/// reject a digit string: a bound on one choice type must not judge another.
#[test]
fn choice_bound_does_not_reject_a_value_of_another_type() {
    use helios_fhir_validator::{
        FhirSchema, SchemaRegistry, UnknownProfilePolicy, ValidationOptions, Validator,
    };
    use std::sync::Arc;

    const PROFILE: &str = "http://example.org/StructureDefinition/ChoiceBound";
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": PROFILE,
        "name": "ChoiceBound",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "differential": { "element": [
            { "path": "Observation" },
            {
                "id": "Observation.value[x]",
                "path": "Observation.value[x]",
                "type": [
                    { "code": "dateTime" },
                    { "code": "string" },
                    { "code": "integer" }
                ],
                "minValueDateTime": "2020-01-01"
            }
        ]}
    });
    let profile = convert(&sd).expect("conversion").schema;
    let named = |v: Value| -> FhirSchema { serde_json::from_value(v).expect("schema parses") };
    let observation = named(json!({
        "kind": "resource", "type": "Observation",
        "elements": {
            "resourceType": { "type": "code" },
            "value": { "choices": ["valueDateTime", "valueString", "valueInteger"] },
            "valueDateTime": { "type": "dateTime", "choiceOf": "value" },
            "valueString": { "type": "string", "choiceOf": "value" },
            "valueInteger": { "type": "integer", "choiceOf": "value" }
        }
    }));
    let mut registry = SchemaRegistry::new();
    registry.insert_named("Observation", observation.clone());
    registry.insert_named(
        "http://hl7.org/fhir/StructureDefinition/Observation",
        observation,
    );
    registry.insert_named("code", named(json!({ "kind": "primitive-type" })));
    registry.insert_named("dateTime", named(json!({ "kind": "primitive-type" })));
    registry.insert_named("string", named(json!({ "kind": "primitive-type" })));
    registry.insert_named("integer", named(json!({ "kind": "primitive-type" })));
    registry.insert_named(PROFILE, profile);

    let validator = Validator::new(Arc::new(registry));
    let opts = ValidationOptions {
        profiles: vec![PROFILE.to_string()],
        use_meta_profiles: true,
        unknown_profile: UnknownProfilePolicy::Error,
        ..Default::default()
    };
    let kinds = |data: &Value| -> Vec<String> {
        validator
            .validate_sync(data, &opts)
            .errors
            .iter()
            .map(|e| {
                serde_json::to_value(e).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    };

    assert_eq!(
        kinds(&json!({ "resourceType": "Observation", "valueDateTime": "1999" })),
        vec!["min-value"]
    );
    assert!(kinds(&json!({ "resourceType": "Observation", "valueString": "hello" })).is_empty());
    assert!(
        kinds(&json!({ "resourceType": "Observation", "valueString": "1999-01-01" })).is_empty(),
        "a string that looks like a date must not be judged by minValueDateTime"
    );
    assert!(kinds(&json!({ "resourceType": "Observation", "valueInteger": 1 })).is_empty());

    const I64_PROFILE: &str = "http://example.org/StructureDefinition/Integer64Bound";
    let i64_sd = json!({
        "resourceType": "StructureDefinition",
        "url": I64_PROFILE,
        "name": "Integer64Bound",
        "kind": "resource",
        "derivation": "specialization",
        "type": "Count",
        "snapshot": { "element": [
            { "path": "Count", "min": 0, "max": "*" },
            {
                "path": "Count.value[x]",
                "min": 0, "max": "1",
                "type": [{ "code": "integer64" }, { "code": "string" }],
                "minValueInteger64": "10"
            }
        ]}
    });
    let i64_profile = convert(&i64_sd).expect("conversion").schema;
    let count = named(json!({
        "kind": "resource", "type": "Count",
        "elements": {
            "resourceType": { "type": "code" },
            "value": { "choices": ["valueInteger64", "valueString"] },
            "valueInteger64": { "type": "integer64", "choiceOf": "value" },
            "valueString": { "type": "string", "choiceOf": "value" }
        }
    }));
    let mut i64_registry = SchemaRegistry::new();
    i64_registry.insert_named("Count", count);
    i64_registry.insert_named("code", named(json!({ "kind": "primitive-type" })));
    i64_registry.insert_named("integer64", named(json!({ "kind": "primitive-type" })));
    i64_registry.insert_named("string", named(json!({ "kind": "primitive-type" })));
    i64_registry.insert_named(I64_PROFILE, i64_profile);
    let i64_validator = Validator::new(Arc::new(i64_registry));
    let i64_opts = ValidationOptions {
        profiles: vec![I64_PROFILE.to_string()],
        use_meta_profiles: true,
        unknown_profile: UnknownProfilePolicy::Error,
        ..Default::default()
    };
    let i64_kinds = |data: &Value| -> Vec<String> {
        i64_validator
            .validate_sync(data, &i64_opts)
            .errors
            .iter()
            .map(|e| {
                serde_json::to_value(e).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    };
    assert_eq!(
        i64_kinds(&json!({ "resourceType": "Count", "valueInteger64": "9" })),
        vec!["min-value"]
    );
    assert!(
        i64_kinds(&json!({ "resourceType": "Count", "valueString": "9" })).is_empty(),
        "a digit string must not be judged by minValueInteger64"
    );
}

// ── issue #424: Element.id-derived ids are `string`, not `id` ──────────────
//
// The FHIRPath `System.String` code carries a `structuredefinition-fhir-type`
// extension that HL7 populates inconsistently (R4B stamps `id` on every `.id`,
// R5 on `ElementDefinition.id`). Taken literally, the `id` regex
// `[A-Za-z0-9\-\.]{1,64}` rejects element ids with `[x]`, `:`, or > 64 chars —
// i.e. StructureDefinitions the spec itself publishes. The converter now keys
// the value-domain type on the base element: `Element.id` → `string`, while
// `Resource.id` and `Extension.url` keep honoring the extension.

const FHIR_TYPE_EXT: &str = "http://hl7.org/fhir/StructureDefinition/structuredefinition-fhir-type";
const SYSTEM_STRING: &str = "http://hl7.org/fhirpath/System.String";

/// Converts a one-field complex-type SD and returns that field's schema `type`.
/// The field derives from `base_path` and its single `type[]` carries `code`
/// plus a `structuredefinition-fhir-type` extension of `ext_value`.
fn field_type(field: &str, base_path: &str, code: &str, ext_value: &str) -> Value {
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/T",
        "name": "T", "kind": "complex-type", "derivation": "specialization", "type": "T",
        "snapshot": { "element": [
            { "path": "T", "min": 0, "max": "*" },
            {
                "path": format!("T.{field}"),
                "min": 0, "max": "1",
                "base": { "path": base_path, "min": 0, "max": "1" },
                "type": [{
                    "extension": [{ "url": FHIR_TYPE_EXT, "valueUrl": ext_value }],
                    "code": code
                }]
            }
        ]}
    });
    let conversion = convert(&sd).expect("conversion");
    serde_json::to_value(&conversion.schema).unwrap()["elements"][field]["type"].clone()
}

#[test]
fn element_id_is_string_despite_id_type_extension() {
    // The bug: R4B/R5 stamp `valueUrl: "id"` on Element.id. Must resolve to
    // `string` so the restrictive `id` regex is never applied to element ids.
    assert_eq!(
        field_type("id", "Element.id", SYSTEM_STRING, "id"),
        json!("string")
    );
}

#[test]
fn resource_id_keeps_id_type() {
    // Resource ids are the genuine constrained `id` token; the fix must NOT
    // relax them. A `Resource.id`-based field keeps honoring the extension.
    assert_eq!(
        field_type("id", "Resource.id", SYSTEM_STRING, "id"),
        json!("id")
    );
}

#[test]
fn extension_url_keeps_uri_type() {
    // Extension.url is `uri` in every version's fhir.schema.json; the fix must
    // not demote it to `string`.
    assert_eq!(
        field_type("url", "Extension.url", SYSTEM_STRING, "uri"),
        json!("uri")
    );
}

#[test]
fn element_id_override_is_independent_of_the_extension_value() {
    // Whatever the (inconsistent) extension claims, an Element.id-derived field
    // is `string`: `id` (the R4B/R5 bug) and `string` (R4/R6) both land there.
    assert_eq!(
        field_type("id", "Element.id", SYSTEM_STRING, "string"),
        json!("string")
    );
    assert_eq!(
        field_type("id", "Element.id", SYSTEM_STRING, "id"),
        json!("string")
    );
}

#[test]
fn multiple_types_without_choice_take_the_first_and_warn() {
    // A non-`[x]` element with more than one type is malformed but tolerated:
    // the converter warns and uses the first type. This also exercises the
    // `value_type_override` fall-through on the multi-type arm — the field is
    // not `Element.id`-derived, so the override yields None and the first
    // type's effective code (`string`) is used.
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/T",
        "name": "T", "kind": "complex-type", "derivation": "specialization", "type": "T",
        "snapshot": { "element": [
            { "path": "T", "min": 0, "max": "*" },
            {
                "path": "T.weird",
                "min": 0, "max": "1",
                "type": [{ "code": "string" }, { "code": "integer" }]
            }
        ]}
    });
    let conversion = convert(&sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();
    assert_eq!(value["elements"]["weird"]["type"], json!("string"));
    assert!(
        conversion
            .warnings
            .iter()
            .any(|w| w.contains("multiple types without [x]")),
        "expected a multiple-types warning, got: {:?}",
        conversion.warnings
    );
}

#[test]
fn combines_discriminators_in_one_repeating_coding() {
    let sd = json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/category-slicing",
        "name": "CategorySlicing", "kind": "resource", "derivation": "constraint",
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "snapshot": { "element": [
            { "id": "Observation", "path": "Observation" },
            {
                "id": "Observation.category", "path": "Observation.category", "max": "*",
                "slicing": { "rules": "open", "discriminator": [
                    { "type": "value", "path": "coding.code" },
                    { "type": "value", "path": "coding.system" }
                ]}
            },
            {
                "id": "Observation.category:Exam", "path": "Observation.category",
                "sliceName": "Exam", "min": 1, "max": "1"
            },
            {
                "id": "Observation.category:Exam.coding", "path": "Observation.category.coding",
                "max": "1", "base": { "max": "*" }
            },
            {
                "id": "Observation.category:Exam.coding.code",
                "path": "Observation.category.coding.code", "fixedCode": "exam"
            },
            {
                "id": "Observation.category:Exam.coding.system",
                "path": "Observation.category.coding.system", "fixedUri": "http://example.org/codes"
            }
        ]}
    });
    let schema = convert(&sd).expect("conversion").schema;
    let actual = serde_json::to_value(schema).unwrap();
    assert_eq!(
        actual["elements"]["category"]["slicing"]["slices"]["Exam"]["match"]["value"],
        json!({ "coding": [{ "code": "exam", "system": "http://example.org/codes" }] })
    );
}

/// A Patient profile slicing `identifier` into one slice `S` (`min: 1`) with
/// the given discriminators and the given ElementDefinitions below the slice.
fn identifier_slicing_sd(discriminators: Value, slice_elements: Vec<Value>) -> Value {
    let mut elements = vec![
        json!({ "id": "Patient", "path": "Patient" }),
        json!({
            "id": "Patient.identifier", "path": "Patient.identifier", "max": "*",
            "slicing": { "rules": "open", "discriminator": discriminators }
        }),
        json!({
            "id": "Patient.identifier:S", "path": "Patient.identifier",
            "sliceName": "S", "min": 1, "max": "1"
        }),
    ];
    elements.extend(slice_elements);
    json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/identifier-slicing",
        "name": "IdentifierSlicing", "kind": "resource", "derivation": "constraint",
        "type": "Patient",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
        "snapshot": { "element": elements }
    })
}

/// Asserts that slice `S` converted with `match.value` and kept its `min`.
fn assert_slice_match(sd: &Value, expected: Value) {
    let conversion = convert(sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();
    let slice = &value["elements"]["identifier"]["slicing"]["slices"]["S"];
    assert_eq!(slice["match"]["value"], expected, "{slice}");
    assert_eq!(slice["min"], json!(1), "{slice}");
    assert!(
        conversion.warnings.is_empty(),
        "unexpected conversion warnings: {:?}",
        conversion.warnings
    );
}

/// Asserts that slice `S` was kept with neither a match nor a minimum and that
/// the conversion warned about it.
fn assert_slice_kept_without_match(sd: &Value) {
    let conversion = convert(sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();
    let slice = &value["elements"]["identifier"]["slicing"]["slices"]["S"];
    assert!(slice.is_object(), "slice S is kept: {value}");
    assert!(
        slice.get("match").is_none(),
        "slice S has no match: {slice}"
    );
    assert!(slice.get("min").is_none(), "slice S has no min: {slice}");
    assert_eq!(slice["max"], json!(1));
    assert!(
        conversion
            .warnings
            .iter()
            .any(|w| w.contains("slice 'S'") && w.contains("not translatable to a match")),
        "expected an untranslatable-discriminator warning, got: {:?}",
        conversion.warnings
    );
}

/// A primitive's `value` child repeats the primitive: same JSON constant,
/// in either discriminator order (#3748).
#[test]
fn a_primitive_value_child_that_repeats_the_primitive_merges() {
    let elements = vec![
        json!({
            "id": "Patient.identifier:S.system", "path": "Patient.identifier.system",
            "fixedUri": "http://example.org/mrn"
        }),
        json!({
            "id": "Patient.identifier:S.system.value",
            "path": "Patient.identifier.system.value",
            "fixedString": "http://example.org/mrn"
        }),
    ];
    for discriminators in [
        json!([
            { "type": "value", "path": "system" },
            { "type": "value", "path": "system.value" }
        ]),
        json!([
            { "type": "value", "path": "system.value" },
            { "type": "value", "path": "system" }
        ]),
    ] {
        let sd = identifier_slicing_sd(discriminators, elements.clone());
        assert_slice_match(&sd, json!({ "system": "http://example.org/mrn" }));
    }
}

/// Two constants on the same primitive that disagree stay untranslatable.
#[test]
fn a_primitive_value_child_that_contradicts_the_primitive_has_no_match() {
    let sd = identifier_slicing_sd(
        json!([
            { "type": "value", "path": "system" },
            { "type": "value", "path": "system.value" }
        ]),
        vec![
            json!({
                "id": "Patient.identifier:S.system", "path": "Patient.identifier.system",
                "fixedUri": "http://example.org/a"
            }),
            json!({
                "id": "Patient.identifier:S.system.value",
                "path": "Patient.identifier.system.value",
                "fixedString": "http://example.org/b"
            }),
        ],
    );
    assert_slice_kept_without_match(&sd);
}

/// A discriminator path that descends into an array constant holding no
/// object leaves the slice without a match (#3403).
#[test]
fn a_discriminator_below_an_array_constant_keeps_the_slice_without_a_match() {
    for coding_constant in [json!([]), json!(["x"])] {
        for coding_base_max in ["*", "1"] {
            let sd = identifier_slicing_sd(
                json!([
                    { "type": "pattern", "path": "type.coding" },
                    { "type": "value", "path": "type.coding.code" }
                ]),
                vec![
                    json!({
                        "id": "Patient.identifier:S.type.coding",
                        "path": "Patient.identifier.type.coding",
                        "max": "1", "base": { "max": coding_base_max },
                        "patternCoding": coding_constant.clone()
                    }),
                    json!({
                        "id": "Patient.identifier:S.type.coding.code",
                        "path": "Patient.identifier.type.coding.code",
                        "fixedCode": "MR"
                    }),
                ],
            );
            assert_slice_kept_without_match(&sd);
        }
    }
}

/// Two of three discriminators overlap, the longer path declared first: the
/// shorter one merges with the constant already nested below it (#3748).
#[test]
fn a_discriminator_that_is_a_prefix_of_an_earlier_one_merges() {
    let sd = identifier_slicing_sd(
        json!([
            { "type": "value", "path": "use" },
            { "type": "value", "path": "system.value" },
            { "type": "value", "path": "system" }
        ]),
        vec![
            json!({
                "id": "Patient.identifier:S.use", "path": "Patient.identifier.use",
                "fixedCode": "official"
            }),
            json!({
                "id": "Patient.identifier:S.system", "path": "Patient.identifier.system",
                "fixedUri": "http://example.org/mrn"
            }),
            json!({
                "id": "Patient.identifier:S.system.value",
                "path": "Patient.identifier.system.value",
                "fixedString": "http://example.org/mrn"
            }),
        ],
    );
    assert_slice_match(
        &sd,
        json!({
            "use": "official",
            "system": "http://example.org/mrn"
        }),
    );
}

fn identifier_type_slicing_sd(discriminators: Value, type_pattern: Value, code: &str) -> Value {
    identifier_slicing_sd(
        discriminators,
        vec![
            json!({
                "id": "Patient.identifier:S.type",
                "path": "Patient.identifier.type",
                "patternCodeableConcept": type_pattern
            }),
            json!({
                "id": "Patient.identifier:S.type.coding",
                "path": "Patient.identifier.type.coding",
                "max": "1", "base": { "max": "*" }
            }),
            json!({
                "id": "Patient.identifier:S.type.coding.code",
                "path": "Patient.identifier.type.coding.code",
                "fixedCode": code
            }),
        ],
    )
}

const V2_0203: &str = "http://terminology.hl7.org/CodeSystem/v2-0203";

/// `pattern@type` then `value@type.coding.code`, and the reverse: one match
/// whose coding carries both the pattern's system and the fixed code (#3748).
#[test]
fn overlapping_type_and_coding_code_discriminators_merge_in_either_order() {
    let pattern = json!({ "coding": [{ "system": V2_0203 }] });
    let expected = json!({
        "type": { "coding": [{ "system": V2_0203, "code": "MR" }] }
    });
    for discriminators in [
        json!([
            { "type": "pattern", "path": "type" },
            { "type": "value", "path": "type.coding.code" }
        ]),
        json!([
            { "type": "value", "path": "type.coding.code" },
            { "type": "pattern", "path": "type" }
        ]),
    ] {
        let sd = identifier_type_slicing_sd(discriminators, pattern.clone(), "MR");
        assert_slice_match(&sd, expected.clone());
    }
}

/// A pattern that already names a code and a discriminator that names another
/// cannot be satisfied by any instance.
#[test]
fn overlapping_type_and_coding_code_discriminators_that_contradict_have_no_match() {
    let pattern = json!({ "coding": [{ "system": V2_0203, "code": "SS" }] });
    for discriminators in [
        json!([
            { "type": "pattern", "path": "type" },
            { "type": "value", "path": "type.coding.code" }
        ]),
        json!([
            { "type": "value", "path": "type.coding.code" },
            { "type": "pattern", "path": "type" }
        ]),
    ] {
        let sd = identifier_type_slicing_sd(discriminators, pattern.clone(), "MR");
        assert_slice_kept_without_match(&sd);
    }
}

/// Converted overlapping discriminators are what the engine uses for min/max,
/// in either declaration order.
#[test]
fn overlapping_discriminators_are_enforced_by_the_engine_in_either_order() {
    use helios_fhir::FhirVersion;
    use helios_fhir_validator::packs::core_registry;
    use helios_fhir_validator::{
        CompositeResolver, ErrorKind, SchemaRegistry, ValidationOptions, Validator,
    };
    use std::sync::Arc;

    const URL: &str = "http://example.org/StructureDefinition/identifier-slicing";
    let pattern = json!({ "coding": [{ "system": V2_0203 }] });
    let matching = json!({
        "resourceType": "Patient",
        "identifier": [{
            "system": "http://example.org/mrn",
            "value": "1",
            "type": { "coding": [{ "system": V2_0203, "code": "MR" }] }
        }]
    });
    let wrong_code = json!({
        "resourceType": "Patient",
        "identifier": [{
            "type": { "coding": [{ "system": V2_0203, "code": "SS" }] }
        }]
    });
    let two_matching = json!({
        "resourceType": "Patient",
        "identifier": [
            { "type": { "coding": [{ "system": V2_0203, "code": "MR" }] } },
            { "type": { "coding": [{ "system": V2_0203, "code": "MR" }] } }
        ]
    });

    for discriminators in [
        json!([
            { "type": "pattern", "path": "type" },
            { "type": "value", "path": "type.coding.code" }
        ]),
        json!([
            { "type": "value", "path": "type.coding.code" },
            { "type": "pattern", "path": "type" }
        ]),
    ] {
        let sd = identifier_type_slicing_sd(discriminators, pattern.clone(), "MR");
        let conversion = convert(&sd).expect("conversion");
        let mut overlay = SchemaRegistry::new();
        assert!(overlay.insert(conversion.schema));
        let validator = Validator::new(Arc::new(CompositeResolver::new(vec![
            Arc::new(overlay),
            core_registry(FhirVersion::R4),
        ])));
        let opts = ValidationOptions {
            profiles: vec![URL.to_string()],
            ..Default::default()
        };
        let kinds = |resource: &Value| {
            validator
                .validate_sync(resource, &opts)
                .errors
                .into_iter()
                .map(|e| e.kind)
                .collect::<Vec<_>>()
        };
        assert!(
            !kinds(&matching).contains(&ErrorKind::SliceCardinality),
            "one matching identifier: {:?}",
            validator.validate_sync(&matching, &opts).errors
        );
        assert!(
            kinds(&wrong_code).contains(&ErrorKind::SliceCardinality),
            "wrong code must fail slice min: {:?}",
            validator.validate_sync(&wrong_code, &opts).errors
        );
        let unmatched = json!({
            "resourceType": "Patient",
            "identifier": [{ "system": "http://example.org/mrn", "value": "1" }]
        });
        assert!(
            kinds(&unmatched).contains(&ErrorKind::SliceCardinality),
            "an identifier that matches no slice must fail min: {:?}",
            validator.validate_sync(&unmatched, &opts).errors
        );
        assert!(
            kinds(&two_matching).contains(&ErrorKind::SliceCardinality),
            "two matching identifiers must fail slice max: {:?}",
            validator.validate_sync(&two_matching, &opts).errors
        );
    }
}

/// The same discriminator path listed twice carries the same constant and
/// still yields a match.
#[test]
fn a_repeated_discriminator_path_still_matches() {
    let sd = identifier_slicing_sd(
        json!([
            { "type": "value", "path": "system" },
            { "type": "pattern", "path": "system" }
        ]),
        vec![json!({
            "id": "Patient.identifier:S.system", "path": "Patient.identifier.system",
            "fixedUri": "http://example.org/mrn"
        })],
    );
    let conversion = convert(&sd).expect("conversion");
    let value = serde_json::to_value(&conversion.schema).unwrap();
    let slice = &value["elements"]["identifier"]["slicing"]["slices"]["S"];
    assert_eq!(
        slice["match"]["value"],
        json!({ "system": "http://example.org/mrn" })
    );
    assert_eq!(slice["min"], json!(1));
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
}

/// `ordered: true` slicing carries each slice's declaration ordinal as
/// `order` — without it the engine's ordered check has nothing to compare and
/// silently passes (`engine/slicing.rs`).
#[test]
fn converts_ordered_slicing_with_slice_ordinals() {
    let actual = convert_to_value("mini-ordered-slicing.json");
    let expected = json!({
        "url": "http://example.org/StructureDefinition/mini-ordered-slicing",
        "name": "MiniOrderedSlicing",
        "base": "http://hl7.org/fhir/StructureDefinition/Patient",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Patient",
        "required": ["telecom"],
        "elements": {
            "telecom": {
                "array": true,
                "min": 1,
                "slicing": {
                    "slices": {
                        "phone": {
                            "match": {
                                "type": "pattern",
                                "value": { "system": "phone" }
                            },
                            "min": 1,
                            "max": 1,
                            "order": 0,
                            "schema": {
                                "required": ["system"],
                                "elements": {
                                    "system": { "fixed": "phone" }
                                }
                            }
                        },
                        "email": {
                            "match": {
                                "type": "pattern",
                                "value": { "system": "email" }
                            },
                            "min": 0,
                            "max": 2,
                            "order": 1,
                            "schema": {
                                "required": ["system"],
                                "elements": {
                                    "system": { "fixed": "email" }
                                }
                            }
                        }
                    },
                    "rules": "closed",
                    "ordered": true
                }
            }
        }
    });
    assert_eq!(actual, expected);
}

/// End-to-end: the ordinals the converter emits are what makes the engine's
/// ordered-slicing check fire. Without `order` the check reads `None` for
/// every slice and passes silently, so this is the test that would have caught
/// the gap.
#[test]
fn converted_ordered_slicing_is_enforced_by_the_engine() {
    use helios_fhir_validator::{
        FhirSchema, SchemaRegistry, UnknownProfilePolicy, ValidationOptions, Validator,
    };
    use std::sync::Arc;

    const PROFILE_URL: &str = "http://example.org/StructureDefinition/mini-ordered-slicing";
    const PATIENT_URL: &str = "http://hl7.org/fhir/StructureDefinition/Patient";

    let profile = convert(&load_sd("mini-ordered-slicing.json"))
        .expect("fixture converts")
        .schema;

    // Just enough of the base layer for the profile to resolve and walk.
    let named = |v: Value| -> FhirSchema { serde_json::from_value(v).expect("schema parses") };
    let patient = named(json!({
        "kind": "resource", "type": "Patient",
        "elements": {
            "resourceType": { "type": "code" },
            "telecom": { "type": "ContactPoint", "array": true }
        }
    }));
    let mut registry = SchemaRegistry::new();
    registry.insert_named("Patient", patient.clone());
    registry.insert_named(PATIENT_URL, patient);
    registry.insert_named(
        "ContactPoint",
        named(json!({ "kind": "complex-type", "elements": { "system": { "type": "code" } } })),
    );
    registry.insert_named("code", named(json!({ "kind": "primitive-type" })));
    registry.insert_named(PROFILE_URL, profile);

    let validator = Validator::new(Arc::new(registry));
    let opts = ValidationOptions {
        profiles: vec![PROFILE_URL.to_string()],
        use_meta_profiles: true,
        unknown_profile: UnknownProfilePolicy::Error,
        ..Default::default()
    };
    let kinds = |data: &Value| -> Vec<String> {
        validator
            .validate_sync(data, &opts)
            .errors
            .iter()
            .map(|e| {
                serde_json::to_value(e).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    };

    // phone (order 0) before email (order 1): clean.
    assert_eq!(
        kinds(&json!({
            "resourceType": "Patient",
            "telecom": [{ "system": "phone" }, { "system": "email" }]
        })),
        Vec::<String>::new(),
    );

    // email before phone violates the declared order.
    assert_eq!(
        kinds(&json!({
            "resourceType": "Patient",
            "telecom": [{ "system": "email" }, { "system": "phone" }]
        })),
        vec!["slice-order".to_string()],
    );
}

/// An element id with more segments than any element path is refused: the
/// tree built from it, and every recursive walk over that tree, is as deep as
/// the id, so a single long dotted id used to overflow the stack.
#[test]
fn an_element_id_past_the_segment_limit_is_refused() {
    let profile = |segments: usize| {
        let id = format!("Patient{}", ".a".repeat(segments));
        json!({
            "resourceType": "StructureDefinition",
            "url": "https://example.invalid/StructureDefinition/deep",
            "name": "Deep",
            "kind": "resource",
            "type": "Patient",
            "derivation": "constraint",
            "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
            "differential": { "element": [
                { "id": "Patient", "path": "Patient" },
                { "id": id, "path": id, "min": 0, "max": "1" }
            ]}
        })
    };
    assert!(convert(&profile(64)).is_ok());
    assert!(convert(&profile(65)).is_err());
    let error = convert(&profile(100_000)).expect_err("refused").to_string();
    assert!(error.contains("more than 64 segments"), "{error}");
    assert!(
        error.len() < 400,
        "the id is not echoed whole: {} bytes",
        error.len()
    );
}

/// The longest id the converter accepts converts on half a tokio worker's
/// stack, whatever its segments are. A slice segment nests two levels where
/// a plain one nests one, so an id of 64 slice segments is the deepest tree
/// the segment limit allows; it used to need more stack than a worker has.
#[test]
fn the_deepest_accepted_element_id_converts_on_half_a_worker_stack() {
    let convert_id = |segment: &'static str| {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || {
                let id = format!("Patient{}", segment.repeat(64));
                let converted = convert(&json!({
                    "resourceType": "StructureDefinition",
                    "url": "https://example.invalid/StructureDefinition/deep",
                    "name": "Deep",
                    "kind": "resource",
                    "type": "Patient",
                    "derivation": "constraint",
                    "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
                    "differential": { "element": [
                        { "id": "Patient", "path": "Patient" },
                        {
                            "id": id, "path": "Patient.a", "min": 1, "max": "1",
                            "type": [{
                                "code": "Extension",
                                "profile": ["https://example.invalid/StructureDefinition/x"]
                            }]
                        }
                    ]}
                }));
                assert!(converted.is_ok(), "{segment}: {:?}", converted.err());
            })
            .expect("thread spawns")
            .join()
            .expect("converts without overflowing the stack");
    };
    convert_id(".a");
    convert_id(".a:s");
    convert_id(".extension:s");
}

#[test]
fn converts_canonical_content_reference_and_additional_resource() {
    // The SQL on FHIR ViewDefinition, trimmed: an additional resource whose
    // recursive elements reference `ViewDefinition.select` through its
    // canonical URL rather than a bare `#` path.
    let url = "http://hl7.org/fhir/StructureDefinition/ViewDefinition";
    let sd = json!({
        "resourceType": "StructureDefinition",
        "extension": [{
            "url": "http://hl7.org/fhir/tools/StructureDefinition/additional-resource",
            "valueBoolean": true
        }],
        "url": url,
        "name": "ViewDefinition",
        "kind": "resource",
        "type": "ViewDefinition",
        "derivation": "specialization",
        "snapshot": { "element": [
            { "id": "ViewDefinition", "path": "ViewDefinition", "min": 0, "max": "*" },
            { "id": "ViewDefinition.select", "path": "ViewDefinition.select",
              "min": 1, "max": "*", "type": [{ "code": "BackboneElement" }] },
            { "id": "ViewDefinition.select.select", "path": "ViewDefinition.select.select",
              "min": 0, "max": "*",
              "contentReference": format!("{url}#ViewDefinition.select") }
        ]}
    });
    let conversion = convert(&sd).expect("converts");
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
    let schema = serde_json::to_value(&conversion.schema).unwrap();
    assert_eq!(
        schema["elements"]["resourceDefinition"]["type"],
        json!("canonical"),
        "{schema:#}"
    );
    assert_eq!(
        schema["elements"]["select"]["elements"]["select"]["elementReference"],
        json!([url, "elements", "select"]),
        "{schema:#}"
    );
    // Core resources carry no `resourceDefinition`.
    let mut core = sd.clone();
    core.as_object_mut().unwrap().remove("extension");
    let core = serde_json::to_value(convert(&core).unwrap().schema).unwrap();
    assert!(
        core["elements"].get("resourceDefinition").is_none(),
        "{core:#}"
    );
}

/// `code[x]:codeCodeableConcept.extension:codeOptions` constrains a child of a
/// choice *branch*. The subtree has to land on the branch element, not on a
/// slice of a literal `code[x]` node that no instance data can match.
#[test]
fn converts_child_of_choice_branch() {
    let sd = load_sd("profile-choice-branch-child.json");
    let conversion = convert(&sd).unwrap();
    assert!(
        conversion.warnings.is_empty(),
        "expected no warnings, got {:?}",
        conversion.warnings
    );
    let actual = serde_json::to_value(&conversion.schema).unwrap();
    let expected = json!({
        "url": "http://example.org/fhir/StructureDefinition/example-devicerequest",
        "name": "ExampleDeviceRequest",
        "base": "http://hl7.org/fhir/StructureDefinition/DeviceRequest",
        "kind": "resource",
        "derivation": "constraint",
        "type": "DeviceRequest",
        "required": ["code"],
        "elements": {
            "codeReference": {
                "type": "Reference",
                "choiceOf": "code",
                "refers": ["http://hl7.org/fhir/StructureDefinition/Device"]
            },
            "codeCodeableConcept": {
                "type": "CodeableConcept",
                "choiceOf": "code",
                // The snapshot's slicing-declarer ED for `extension` survives
                // as a plain element; only its slices lift into `extensions`.
                "elements": {
                    "extension": { "type": "Extension", "array": true }
                },
                "extensions": {
                    "codeOptions": {
                        "url": "http://example.org/fhir/StructureDefinition/code-options",
                        "min": 0,
                        "max": 1
                    }
                }
            },
            "code": {
                "choices": ["codeReference", "codeCodeableConcept"]
            }
        }
    });
    assert_eq!(actual, expected);
}

#[test]
fn converts_type_and_profile_slice_discriminators() {
    let actual = convert_to_value("slice-discriminators.json");
    let expected = json!({
        "url": "http://example.org/StructureDefinition/slice-discriminators",
        "name": "SliceDiscriminators",
        "base": "http://hl7.org/fhir/StructureDefinition/Bundle",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Bundle",
        "elements": {
            "entry": {
                "slicing": {
                    "slices": {
                        "patient": {
                            "match": { "type": "type", "value": { "resource": "Patient" } },
                            "min": 1,
                            "max": 1,
                            "schema": {
                                "elements": {
                                    "resource": { "type": "Patient" }
                                },
                                "required": ["resource"]
                            }
                        },
                        "observation": {
                            "match": { "type": "type", "value": { "resource": "Observation" } },
                            "min": 0,
                            "max": 1,
                            "schema": {
                                "elements": {
                                    "resource": { "type": "Observation" }
                                }
                            }
                        }
                    },
                    "rules": "closed",
                    "ordered": false
                }
            },
            "identifier": {
                "slicing": {
                    "slices": {
                        "org": {
                            "match": {
                                "type": "profile",
                                "value": {
                                    "assigner": "http://example.org/StructureDefinition/org-ref"
                                }
                            },
                            "min": 0,
                            "max": 1,
                            "schema": {
                                "elements": {
                                    "assigner": {
                                        "type": "Reference",
                                        "refers": [
                                            "http://example.org/StructureDefinition/org-ref"
                                        ]
                                    }
                                }
                            }
                        }
                    },
                    "rules": "open"
                }
            }
        }
    });
    assert_eq!(actual, expected);
}

#[test]
fn converts_exists_and_extension_path_discriminators() {
    let actual = convert_to_value("exists-extension-discriminators.json");
    let expected = json!({
        "url": "http://example.org/StructureDefinition/exists-extension-discriminators",
        "name": "ExistsExtensionDiscriminators",
        "base": "http://hl7.org/fhir/StructureDefinition/Observation",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "elements": {
            "component": {
                "slicing": {
                    "slices": {
                        "withValue": {
                            "match": {
                                "type": "exists",
                                "value": [{ "path": ["value"], "exists": true }]
                            },
                            "min": 1,
                            "schema": {
                                "required": ["value"],
                                "elements": {
                                    "value": { "choices": ["valueQuantity"] },
                                    "valueQuantity": { "type": "Quantity", "choiceOf": "value" }
                                }
                            }
                        },
                        "noValue": {
                            "match": {
                                "type": "exists",
                                "value": [{ "path": ["value"], "exists": false }]
                            },
                            "min": 0,
                            "schema": { "excluded": ["value"] }
                        }
                    },
                    "rules": "open"
                }
            },
            "identifier": {
                "slicing": {
                    "slices": {
                        "kindA": {
                            "match": {
                                "type": "extension",
                                "value": {
                                    "url": "http://example.org/ext-kind",
                                    "pattern": { "valueString": "A" }
                                }
                            },
                            "min": 0,
                            "max": 1,
                            "schema": {
                                "elements": {
                                    "extension": {
                                        "slicing": {
                                            "slices": {
                                                "kind": {
                                                    "match": {
                                                        "type": "pattern",
                                                        "value": { "url": "http://example.org/ext-kind" }
                                                    },
                                                    "min": 1,
                                                    "max": 1,
                                                    "schema": {
                                                        "elements": {
                                                            "url": { "fixed": "http://example.org/ext-kind" },
                                                            "value": { "choices": ["valueString"] },
                                                            "valueString": {
                                                                "type": "string",
                                                                "choiceOf": "value",
                                                                "fixed": "A"
                                                            }
                                                        }
                                                    }
                                                }
                                            },
                                            "rules": "open"
                                        }
                                    }
                                }
                            }
                        }
                    },
                    "rules": "open"
                }
            }
        }
    });
    assert_eq!(actual, expected);
}

#[test]
fn converts_binding_slice_discriminator() {
    let sd = load_sd("binding-slice.json");
    let actual = serde_json::to_value(&convert_store_backed(&sd).unwrap().schema).unwrap();
    let expected = json!({
        "url": "http://example.org/StructureDefinition/binding-slice",
        "name": "BindingSlice",
        "base": "http://hl7.org/fhir/StructureDefinition/Observation",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "elements": {
            "category": {
                "array": true,
                "slicing": {
                    "slices": {
                        "laboratory": {
                            "match": { "type": "binding", "value": "laboratory" },
                            "min": 1,
                            "max": 1,
                            "schema": {
                                "binding": {
                                    "valueSet": "laboratory",
                                    "strength": "required"
                                }
                            }
                        }
                    },
                    "rules": "open"
                }
            }
        }
    });
    assert_eq!(actual, expected);
}

#[test]
fn converts_mixed_kind_slice_discriminators() {
    let actual = convert_to_value("mixed-kind-discriminators.json");
    let slicing = &actual["elements"]["entry"]["slicing"]["slices"]["patient"]["match"];
    assert_eq!(slicing["type"], "all", "{slicing}");
    let parts = slicing["value"].as_array().expect("all-value is an array");
    assert_eq!(parts.len(), 2, "{slicing}");
    let kinds: Vec<&str> = parts.iter().map(|p| p["type"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"type"), "{slicing}");
    assert!(kinds.contains(&"pattern"), "{slicing}");
}

// ---------------------------------------------------------------------------
// A slice only keeps `min` when the engine can put an item in it. Reslice and
// constraining slices used to keep `min` unconditionally, so one the engine
// could never match failed every instance with an unfixable `slice-cardinality`.
// ---------------------------------------------------------------------------

const OBS_PROFILE_URL: &str = "http://example.org/StructureDefinition/probe";

/// A differential Observation profile over `elements`.
fn observation_profile(elements: Vec<Value>) -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "id": "probe",
        "url": OBS_PROFILE_URL,
        "name": "Probe",
        "status": "active",
        "kind": "resource",
        "abstract": false,
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "derivation": "constraint",
        "differential": { "element": elements }
    })
}

/// The `component` slices and the conversion warnings.
fn component_slices(sd: &Value) -> (Value, Vec<String>) {
    let conversion = convert_store_backed(sd).expect("profile converts");
    let schema = serde_json::to_value(&conversion.schema).unwrap();
    (
        schema["elements"]["component"]["slicing"]["slices"].clone(),
        conversion.warnings,
    )
}

/// Error kinds from validating `resource` against the converted profile.
fn observation_error_kinds(sd: &Value, resource: &Value) -> Vec<String> {
    observation_error_kinds_resolving(sd, resource, Vec::new())
}

/// As [`observation_error_kinds`], with prefetched `resolve()` targets.
fn observation_error_kinds_resolving(
    sd: &Value,
    resource: &Value,
    resolution_resources: Vec<Value>,
) -> Vec<String> {
    observation_error_kinds_with(sd, resource, resolution_resources, None, &[])
}

/// As [`observation_error_kinds_resolving`], also choosing the core pack that
/// expands a binding matcher's ValueSet canonical.
fn observation_error_kinds_with(
    sd: &Value,
    resource: &Value,
    resolution_resources: Vec<Value>,
    slice_binding_version: Option<helios_fhir::FhirVersion>,
    extra_schemas: &[(&str, Value)],
) -> Vec<String> {
    use helios_fhir_validator::{
        FhirSchema, SchemaRegistry, UnknownProfilePolicy, ValidationOptions, Validator,
    };
    use std::sync::Arc;

    let profile = convert_store_backed(sd).expect("profile converts").schema;
    let named = |v: Value| -> FhirSchema { serde_json::from_value(v).expect("schema parses") };
    let observation = named(json!({
        "kind": "resource", "type": "Observation",
        "elements": {
            "resourceType": { "type": "code" },
            "hasMember": { "array": true, "type": "Reference" },
            "category": { "array": true, "type": "CodeableConcept" },
            "component": {
                "array": true,
                "elements": {
                    "code": { "type": "CodeableConcept" },
                    "valueString": { "type": "string" },
                    "extension": {
                        "array": true,
                        "elements": {
                            "url": { "type": "code" },
                            "valueString": { "type": "string" },
                            "valueBoolean": { "type": "boolean" },
                            "valueCodeableConcept": { "type": "CodeableConcept" }
                        }
                    }
                }
            }
        }
    }));
    let mut registry = SchemaRegistry::new();
    registry.insert_named("Observation", observation.clone());
    registry.insert_named(
        "http://hl7.org/fhir/StructureDefinition/Observation",
        observation,
    );
    registry.insert_named(
        "Reference",
        named(json!({
            "kind": "complex-type",
            "elements": { "reference": { "type": "string" } }
        })),
    );
    registry.insert_named(
        "CodeableConcept",
        named(json!({
            "kind": "complex-type",
            "elements": {
                "coding": {
                    "array": true,
                    "elements": { "system": { "type": "code" }, "code": { "type": "code" } }
                },
                "text": { "type": "string" }
            }
        })),
    );
    registry.insert_named("code", named(json!({ "kind": "primitive-type" })));
    registry.insert_named("string", named(json!({ "kind": "primitive-type" })));
    registry.insert_named("boolean", named(json!({ "kind": "primitive-type" })));
    // The extension profile `component_sliced_through_extension` names, on
    // top of the base `Extension` type it constrains.
    let extension = named(json!({
        "kind": "complex-type", "type": "Extension",
        "elements": {
            "url": { "type": "code" },
            "valueString": { "type": "string" },
            "valueBoolean": { "type": "boolean" },
            "valueCodeableConcept": { "type": "CodeableConcept" }
        }
    }));
    registry.insert_named("Extension", extension.clone());
    registry.insert_named("http://x/e", extension);
    for (name, schema) in extra_schemas {
        registry.insert_named(*name, named(schema.clone()));
    }
    registry.insert_named(OBS_PROFILE_URL, profile);

    let opts = ValidationOptions {
        profiles: vec![OBS_PROFILE_URL.to_string()],
        use_meta_profiles: true,
        unknown_profile: UnknownProfilePolicy::Error,
        resolution_resources,
        slice_binding_version,
        ..Default::default()
    };
    Validator::new(Arc::new(registry))
        .validate_sync(resource, &opts)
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

fn component(system: &str, code: &str) -> Value {
    json!({ "code": { "coding": [{ "system": system, "code": code }] } })
}

#[test]
fn a_reslice_of_an_untranslatable_parent_keeps_no_min() {
    // `where()` is outside the restricted grammar, so the parent has no
    // matcher; the child can match only through the parent.
    let sd = observation_profile(vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({
            "id": "Observation.component", "path": "Observation.component",
            "slicing": {
                "discriminator": [{ "type": "value", "path": "code.where(a=1)" }],
                "rules": "open"
            }
        }),
        json!({ "id": "Observation.component:p", "path": "Observation.component",
                "sliceName": "p", "min": 1 }),
        json!({ "id": "Observation.component:p/c", "path": "Observation.component",
                "sliceName": "p/c", "min": 1 }),
    ]);
    let (slices, warnings) = component_slices(&sd);
    assert!(slices["p"].get("min").is_none(), "{slices}");
    assert!(slices["p/c"].get("min").is_none(), "{slices}");
    assert_eq!(slices["p/c"]["reslice"], "p");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("'p/c'") && w.contains("reslice of 'p'")),
        "the dead reslice is reported: {warnings:?}"
    );

    // Valid components, and no component at all: neither may fail a minimum
    // the profile can never satisfy.
    let with = json!({
        "resourceType": "Observation",
        "component": [component("http://loinc.org", "1")]
    });
    assert_eq!(observation_error_kinds(&sd, &with), Vec::<String>::new());
    let without = json!({ "resourceType": "Observation" });
    assert_eq!(observation_error_kinds(&sd, &without), Vec::<String>::new());
}

#[test]
fn a_reslice_whose_parent_is_missing_keeps_no_min() {
    let sd = observation_profile(vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({
            "id": "Observation.component", "path": "Observation.component",
            "slicing": { "discriminator": [{ "type": "value", "path": "code" }], "rules": "open" }
        }),
        json!({ "id": "Observation.component:orphan/c", "path": "Observation.component",
                "sliceName": "orphan/c", "min": 1 }),
    ]);
    let (slices, warnings) = component_slices(&sd);
    assert!(slices["orphan/c"].get("min").is_none(), "{slices}");
    assert!(
        warnings.iter().any(|w| w.contains("'orphan/c'")),
        "{warnings:?}"
    );
    assert_eq!(
        observation_error_kinds(&sd, &json!({ "resourceType": "Observation" })),
        Vec::<String>::new()
    );
}

#[test]
fn a_constraining_slice_without_its_own_matcher_keeps_no_min() {
    // No `code` pattern in this differential, so there is nothing to match on
    // and a constraining slice does not inherit a matcher.
    let sd = observation_profile(vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({
            "id": "Observation.component", "path": "Observation.component",
            "slicing": { "discriminator": [{ "type": "value", "path": "code" }], "rules": "open" }
        }),
        json!({ "id": "Observation.component:p", "path": "Observation.component",
                "sliceName": "p", "min": 1, "sliceIsConstraining": true }),
    ]);
    let (slices, warnings) = component_slices(&sd);
    assert!(slices["p"].get("min").is_none(), "{slices}");
    assert_eq!(slices["p"]["sliceIsConstraining"], true);
    assert!(warnings.iter().any(|w| w.contains("'p'")), "{warnings:?}");

    let with = json!({
        "resourceType": "Observation",
        "component": [component("http://loinc.org", "1")]
    });
    assert_eq!(observation_error_kinds(&sd, &with), Vec::<String>::new());
}

#[test]
fn a_reslice_of_a_matchable_parent_still_enforces_min() {
    // Control: the parent matches on a `code` pattern, so the reslice can match
    // and its `min` must still apply.
    let sd = observation_profile(vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({
            "id": "Observation.component", "path": "Observation.component",
            "slicing": { "discriminator": [{ "type": "pattern", "path": "code" }], "rules": "open" }
        }),
        json!({ "id": "Observation.component:p", "path": "Observation.component",
                "sliceName": "p", "min": 0 }),
        json!({
            "id": "Observation.component:p.code", "path": "Observation.component.code",
            "min": 1,
            "patternCodeableConcept": { "coding": [{ "system": "http://loinc.org", "code": "1" }] }
        }),
        json!({ "id": "Observation.component:p/c", "path": "Observation.component",
                "sliceName": "p/c", "min": 1 }),
    ]);
    let (slices, warnings) = component_slices(&sd);
    assert_eq!(slices["p/c"]["min"], 1, "{slices}");
    assert!(slices["p"].get("match").is_some(), "{slices}");
    assert!(warnings.is_empty(), "{warnings:?}");

    let matching = json!({
        "resourceType": "Observation",
        "component": [component("http://loinc.org", "1")]
    });
    assert_eq!(
        observation_error_kinds(&sd, &matching),
        Vec::<String>::new()
    );
    let other = json!({
        "resourceType": "Observation",
        "component": [component("http://loinc.org", "2")]
    });
    assert_eq!(
        observation_error_kinds(&sd, &other),
        vec!["slice-cardinality".to_string()]
    );
}

/// A component slice `a` (min 1) discriminated by `kind` at
/// `extension('http://x/e').value`; `value_ed` constrains the extension's
/// `value[x]` with whatever that kind reads (a type, a targetProfile, a binding).
fn component_sliced_through_extension(kind: &str, value_ed: Value) -> Value {
    component_sliced_on("http://x/e", kind, value_ed)
}

/// As [`component_sliced_through_extension`], with the extension canonical
/// `url` written into both the discriminator and the extension profile.
fn component_sliced_on(url: &str, kind: &str, value_ed: Value) -> Value {
    observation_profile(vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({
            "id": "Observation.component", "path": "Observation.component",
            "slicing": {
                "discriminator": [{
                    "type": kind,
                    "path": format!("extension('{url}').value")
                }],
                "rules": "open"
            }
        }),
        json!({ "id": "Observation.component:a", "path": "Observation.component",
                "sliceName": "a", "min": 1 }),
        json!({
            "id": "Observation.component:a.extension", "path": "Observation.component.extension",
            "slicing": { "discriminator": [{ "type": "value", "path": "url" }], "rules": "open" }
        }),
        json!({ "id": "Observation.component:a.extension:e",
                "path": "Observation.component.extension", "sliceName": "e", "min": 1,
                "type": [{ "code": "Extension", "profile": [url] }] }),
        value_ed,
    ])
}

#[test]
fn typed_discriminators_through_an_extension_compile_to_an_extension_step() {
    // The step stays in the matcher as the key `extension('url')`; dropping it
    // would turn `extension('u').value` into `value` on the component itself.
    let cases = [
        (
            "type",
            json!({ "id": "Observation.component:a.extension:e.value[x]",
                    "path": "Observation.component.extension.value[x]",
                    "type": [{ "code": "string" }] }),
            json!({ "extension('http://x/e')": { "valueString": "string" } }),
        ),
        (
            "profile",
            json!({ "id": "Observation.component:a.extension:e.value[x]",
                    "path": "Observation.component.extension.value[x]",
                    "type": [{ "code": "Reference",
                               "targetProfile": ["http://x/StructureDefinition/target"] }] }),
            json!({ "extension('http://x/e')": {
                "valueReference": "http://x/StructureDefinition/target" } }),
        ),
    ];
    for (kind, value_ed, expected) in cases {
        let sd = component_sliced_through_extension(kind, value_ed);
        let (slices, warnings) = component_slices(&sd);
        assert_eq!(
            slices["a"]["match"]["type"],
            json!(kind),
            "{kind}: {slices}"
        );
        assert_eq!(slices["a"]["match"]["value"], expected, "{kind}: {slices}");
        assert_eq!(slices["a"]["min"], 1, "{kind}: {slices}");
        assert!(warnings.is_empty(), "{kind}: {warnings:?}");
    }
}

/// `value` and the deprecated `pattern` both read a required binding as the
/// discriminator when the slice has no fixed or pattern constant. R5 and R6
/// state that rule; the converter applies it on every version, including when
/// the path steps through `extension('url')`.
fn required_binding_through_extension(kind: &str) -> Value {
    component_sliced_on(
        CATEGORY_EXT,
        kind,
        json!({ "id": "Observation.component:a.extension:e.value[x]",
                "path": "Observation.component.extension.value[x]",
                "type": [{ "code": "CodeableConcept" }],
                "binding": { "strength": "required", "valueSet": ADMINISTRATIVE_GENDER_VS } }),
    )
}

/// Present, with the same codes, in the R4, R4B, R5, and R6 terminology packs.
const ADMINISTRATIVE_GENDER_VS: &str = "http://hl7.org/fhir/ValueSet/administrative-gender";
const ADMINISTRATIVE_GENDER_SYSTEM: &str = "http://hl7.org/fhir/administrative-gender";
const CATEGORY_EXT: &str = "https://example.org/fhir/StructureDefinition/category";

#[test]
fn a_required_binding_through_an_extension_compiles_to_a_binding_step() {
    for kind in ["value", "pattern"] {
        let sd = required_binding_through_extension(kind);
        let (slices, warnings) = component_slices(&sd);
        assert_eq!(
            slices["a"]["match"]["type"],
            json!("binding"),
            "{kind}: {slices}"
        );
        assert_eq!(
            slices["a"]["match"]["value"][&format!("extension('{CATEGORY_EXT}')")],
            json!({ "valueCodeableConcept": ADMINISTRATIVE_GENDER_VS }),
            "{kind}: {slices}"
        );
        assert_eq!(slices["a"]["min"], 1, "{kind}: {slices}");
        assert!(warnings.is_empty(), "{kind}: {warnings:?}");
    }
}

#[test]
fn an_extensible_binding_through_an_extension_stays_dormant() {
    let sd = component_sliced_on(
        CATEGORY_EXT,
        "value",
        json!({ "id": "Observation.component:a.extension:e.value[x]",
                "path": "Observation.component.extension.value[x]",
                "type": [{ "code": "CodeableConcept" }],
                "binding": { "strength": "extensible", "valueSet": ADMINISTRATIVE_GENDER_VS } }),
    );
    let (slices, warnings) = component_slices(&sd);
    assert!(slices["a"].get("match").is_none(), "{slices}");
    assert!(slices["a"].get("min").is_none(), "{slices}");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("'a'") && w.contains("value@extension(")),
        "{warnings:?}"
    );
}

#[test]
fn a_constant_on_an_extension_value_wins_over_its_binding() {
    let sd = component_sliced_on(
        CATEGORY_EXT,
        "pattern",
        json!({ "id": "Observation.component:a.extension:e.value[x]",
                "path": "Observation.component.extension.value[x]",
                "type": [{ "code": "CodeableConcept" }],
                "binding": { "strength": "required", "valueSet": ADMINISTRATIVE_GENDER_VS },
                "patternCodeableConcept": {
                    "coding": [{ "system": ADMINISTRATIVE_GENDER_SYSTEM, "code": "female" }]
                } }),
    );
    let (slices, warnings) = component_slices(&sd);
    assert_eq!(slices["a"]["match"]["type"], json!("extension"), "{slices}");
    assert_eq!(
        slices["a"]["match"]["value"]["url"],
        json!(CATEGORY_EXT),
        "{slices}"
    );
    assert_eq!(slices["a"]["min"], 1, "{slices}");
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn a_required_binding_through_an_extension_counts_codes_in_the_value_set() {
    use helios_fhir::FhirVersion;

    let versions = [
        #[cfg(feature = "R4")]
        FhirVersion::R4,
        #[cfg(feature = "R4B")]
        FhirVersion::R4B,
        #[cfg(feature = "R5")]
        FhirVersion::R5,
        #[cfg(feature = "R6")]
        FhirVersion::R6,
    ];
    let sd = required_binding_through_extension("value");
    let extension_schema = json!({
        "kind": "complex-type", "type": "Extension",
        "elements": {
            "url": { "type": "code" },
            "valueCodeableConcept": { "type": "CodeableConcept" }
        }
    });
    let extra = [(CATEGORY_EXT, extension_schema)];
    let observation = |url: &str, code: &str| {
        json!({
            "resourceType": "Observation",
            "component": [{
                "code": { "coding": [{ "system": "http://loinc.org", "code": "1" }] },
                "extension": [{
                    "url": url,
                    "valueCodeableConcept": { "coding": [{
                        "system": ADMINISTRATIVE_GENDER_SYSTEM,
                        "code": code
                    }] }
                }]
            }]
        })
    };
    let http_ext = CATEGORY_EXT.replacen("https://", "http://", 1);
    for version in versions {
        let kinds = |resource: &Value| {
            observation_error_kinds_with(&sd, resource, Vec::new(), Some(version), &extra)
        };
        assert_eq!(
            kinds(&observation(CATEGORY_EXT, "female")),
            Vec::<String>::new(),
            "{version:?}"
        );
        assert_eq!(
            kinds(&observation(CATEGORY_EXT, "not-in-the-value-set")),
            vec!["slice-cardinality".to_string()],
            "{version:?}"
        );
        // The extension address is exact, scheme included. A code that is in
        // the value set under the http form of the address is a different extension.
        assert_eq!(
            kinds(&observation(&http_ext, "female")),
            vec!["slice-cardinality".to_string()],
            "{version:?}"
        );
    }
}

#[test]
fn a_typed_discriminator_through_an_extension_judges_the_extension_value() {
    let sd = component_sliced_through_extension(
        "type",
        json!({ "id": "Observation.component:a.extension:e.value[x]",
                "path": "Observation.component.extension.value[x]",
                "type": [{ "code": "string" }] }),
    );
    let component = |extra: Value| {
        let mut c = json!({
            "code": { "coding": [{ "system": "http://loinc.org", "code": "1" }] }
        });
        c.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({ "resourceType": "Observation", "component": [c] })
    };
    // The extension with that url carries a string.
    assert_eq!(
        observation_error_kinds(
            &sd,
            &component(json!({ "extension": [{ "url": "http://x/e", "valueString": "hi" }] }))
        ),
        Vec::<String>::new()
    );
    // A component whose own value is a string is not that component: matching
    // the component's own `valueString` was the old, wrong reading.
    assert_eq!(
        observation_error_kinds(&sd, &component(json!({ "valueString": "hi" }))),
        vec!["slice-cardinality".to_string()]
    );
    // An extension with another url does not count, nor does another type.
    assert_eq!(
        observation_error_kinds(
            &sd,
            &component(json!({ "extension": [{ "url": "http://x/other", "valueString": "hi" }] }))
        ),
        vec!["slice-cardinality".to_string()]
    );
    assert_eq!(
        observation_error_kinds(
            &sd,
            &component(json!({ "extension": [{ "url": "http://x/e", "valueBoolean": true }] }))
        ),
        vec!["slice-cardinality".to_string()]
    );
}

/// Two profiles whose discriminators walk `extension('https://…')`.
///
/// `flag` is a `type` discriminator: the extension value must be a string.
/// `coded` is a `profile` discriminator: the extension value must conform to
/// `lab-concept`, a CodeableConcept that requires `coding`. The canonical is
/// stored and compared as written, so `https://` matches and `http://` does not.
#[test]
fn https_extension_profiles_accept_a_match_and_reject_a_miss() {
    const FLAG: &str = "https://example.org/fhir/StructureDefinition/flag";
    const CODED: &str = "https://example.org/fhir/StructureDefinition/coded";
    const LAB: &str = "https://example.org/fhir/StructureDefinition/lab-concept";

    let flag = component_sliced_on(
        FLAG,
        "type",
        json!({ "id": "Observation.component:a.extension:e.value[x]",
                "path": "Observation.component.extension.value[x]",
                "type": [{ "code": "string" }] }),
    );
    let coded = component_sliced_on(
        CODED,
        "profile",
        json!({ "id": "Observation.component:a.extension:e.value[x]",
                "path": "Observation.component.extension.value[x]",
                "type": [{ "code": "CodeableConcept", "profile": [LAB] }] }),
    );

    let (flag_slices, flag_warnings) = component_slices(&flag);
    assert_eq!(
        flag_slices["a"]["match"]["value"][&format!("extension('{FLAG}')")],
        json!({ "valueString": "string" }),
        "{flag_slices}"
    );
    assert!(flag_warnings.is_empty(), "{flag_warnings:?}");
    let (coded_slices, coded_warnings) = component_slices(&coded);
    assert_eq!(
        coded_slices["a"]["match"]["value"][&format!("extension('{CODED}')")],
        json!({ "valueCodeableConcept": LAB }),
        "{coded_slices}"
    );
    assert!(coded_warnings.is_empty(), "{coded_warnings:?}");

    let extension = json!({
        "kind": "complex-type", "type": "Extension",
        "elements": {
            "url": { "type": "code" },
            "valueString": { "type": "string" },
            "valueBoolean": { "type": "boolean" },
            "valueCodeableConcept": { "type": "CodeableConcept" }
        }
    });
    // A CodeableConcept that is in the slice only when it carries a coding.
    let lab = json!({
        "kind": "complex-type", "type": "CodeableConcept", "derivation": "constraint",
        "required": ["coding"],
        "elements": {
            "coding": {
                "array": true, "min": 1,
                "elements": { "system": { "type": "code" }, "code": { "type": "code" } }
            }
        }
    });
    let extra = [(FLAG, extension.clone()), (CODED, extension), (LAB, lab)];

    let observation = |url: &str, value: Value| {
        let mut extension = json!({ "url": url });
        extension
            .as_object_mut()
            .unwrap()
            .extend(value.as_object().unwrap().clone());
        json!({
            "resourceType": "Observation",
            "component": [{
                "code": { "coding": [{ "system": "http://loinc.org", "code": "1" }] },
                "extension": [extension]
            }]
        })
    };
    let kinds = |sd: &Value, resource: &Value| {
        observation_error_kinds_with(sd, resource, Vec::new(), None, &extra)
    };

    // flag: a string on the https url is in the slice.
    assert_eq!(
        kinds(&flag, &observation(FLAG, json!({ "valueString": "yes" }))),
        Vec::<String>::new()
    );
    // The same string under http, or a boolean under https, is not.
    let http_flag = FLAG.replacen("https://", "http://", 1);
    assert_eq!(
        kinds(
            &flag,
            &observation(&http_flag, json!({ "valueString": "yes" }))
        ),
        vec!["slice-cardinality".to_string()]
    );
    assert_eq!(
        kinds(&flag, &observation(FLAG, json!({ "valueBoolean": true }))),
        vec!["slice-cardinality".to_string()]
    );
    // The scheme is case-sensitive: HTTPS is a different canonical.
    let upper = FLAG.replacen("https://", "HTTPS://", 1);
    assert_eq!(
        kinds(&flag, &observation(&upper, json!({ "valueString": "yes" }))),
        vec!["slice-cardinality".to_string()]
    );

    let coding = json!({
        "valueCodeableConcept": { "coding": [{ "system": "https://example.org/lab", "code": "a" }] }
    });
    let text_only = json!({ "valueCodeableConcept": { "text": "not coded" } });
    // coded: a CodeableConcept that meets lab-concept is in the slice.
    assert_eq!(
        kinds(&coded, &observation(CODED, coding)),
        Vec::<String>::new()
    );
    // A CodeableConcept that does not meet it, or the http form of the url, is not.
    assert_eq!(
        kinds(&coded, &observation(CODED, text_only)),
        vec!["slice-cardinality".to_string()]
    );
    let http_coded = CODED.replacen("https://", "http://", 1);
    assert_eq!(
        kinds(
            &coded,
            &observation(
                &http_coded,
                json!({
                    "valueCodeableConcept": {
                        "coding": [{ "system": "https://example.org/lab", "code": "a" }]
                    }
                })
            )
        ),
        vec!["slice-cardinality".to_string()]
    );
}

// ---------------------------------------------------------------------------
// Slice-root `type` / `profile` discriminators (`$this`, `resolve()`).
//
// A slice ED's own type never reached the slice, so the usual
// `Composition.section.entry:x` / `Observation.hasMember:x` shape (a Reference
// slice discriminated by `resolve()`) could not be translated. `type@resolve()`
// must compare against the resolved resource's type, not `Reference`.
// ---------------------------------------------------------------------------

/// `hasMember` sliced by `kind` at `path`, with one slice `x` (min 1) whose ED
/// carries `ed_type`.
fn has_member_sliced(kind: &str, path: &str, ed_type: Value) -> Value {
    observation_profile(vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({
            "id": "Observation.hasMember", "path": "Observation.hasMember",
            "slicing": { "discriminator": [{ "type": kind, "path": path }], "rules": "open" }
        }),
        json!({ "id": "Observation.hasMember:x", "path": "Observation.hasMember",
                "sliceName": "x", "min": 1, "type": [ed_type] }),
    ])
}

fn has_member_slices(sd: &Value) -> (Value, Vec<String>) {
    let conversion = convert_store_backed(sd).expect("profile converts");
    let schema = serde_json::to_value(&conversion.schema).unwrap();
    (
        schema["elements"]["hasMember"]["slicing"]["slices"].clone(),
        conversion.warnings,
    )
}

fn reference_to(targets: &[&str]) -> Value {
    json!({ "code": "Reference", "targetProfile": targets })
}

const CORE: &str = "http://hl7.org/fhir/StructureDefinition";

#[test]
fn a_resolved_type_discriminator_matches_the_target_resource_type() {
    let sd = has_member_sliced(
        "type",
        "resolve()",
        reference_to(&[&format!("{CORE}/Patient")]),
    );
    let (slices, warnings) = has_member_slices(&sd);
    assert_eq!(
        slices["x"]["match"],
        json!({ "type": "type", "value": "Patient", "resolve-ref": true }),
        "{slices}"
    );
    assert_eq!(slices["x"]["min"], 1);
    assert!(warnings.is_empty(), "{warnings:?}");
    // The declared type feeds the matcher only; the emitted slice is unchanged.
    assert!(slices["x"].get("schema").is_none(), "{slices}");
}

#[test]
fn a_resolved_profile_discriminator_matches_the_target_profile() {
    let target = "http://example.org/StructureDefinition/vital";
    let sd = has_member_sliced("profile", "resolve()", reference_to(&[target]));
    let (slices, warnings) = has_member_slices(&sd);
    assert_eq!(
        slices["x"]["match"],
        json!({ "type": "profile", "value": target, "resolve-ref": true }),
        "{slices}"
    );
    assert_eq!(slices["x"]["min"], 1);
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn a_resolved_type_discriminator_is_not_translated_unless_every_target_is_core() {
    // A profile URL does not name the resource type it constrains, an abstract
    // type is never an instance's `resourceType`, and no target says nothing.
    for targets in [
        vec!["http://example.org/StructureDefinition/us-core-patient".to_string()],
        vec![
            format!("{CORE}/Patient"),
            "http://example.org/StructureDefinition/us-core-patient".to_string(),
        ],
        vec![format!("{CORE}/vitalsigns")],
        vec![format!("{CORE}/DomainResource")],
        Vec::new(),
    ] {
        let refs: Vec<&str> = targets.iter().map(String::as_str).collect();
        let sd = has_member_sliced("type", "resolve()", reference_to(&refs));
        let (slices, warnings) = has_member_slices(&sd);
        assert!(slices["x"].get("match").is_none(), "{targets:?}: {slices}");
        assert!(slices["x"].get("min").is_none(), "{targets:?}: {slices}");
        assert!(
            warnings.iter().any(|w| w.contains("type@resolve()")),
            "{targets:?}: {warnings:?}"
        );
    }
}

#[test]
fn a_this_type_discriminator_reads_the_slice_root_type() {
    let sd = has_member_sliced("type", "$this", reference_to(&[&format!("{CORE}/Patient")]));
    let (slices, _) = has_member_slices(&sd);
    assert_eq!(
        slices["x"]["match"],
        json!({ "type": "type", "value": "Reference" }),
        "{slices}"
    );
    assert_eq!(slices["x"]["min"], 1);
}

#[test]
fn a_type_the_engine_cannot_infer_from_json_stays_dormant() {
    // The engine recognises a Coding, a Reference, a resource, a primitive and
    // so on from the value's shape, but not an Identifier or a BackboneElement.
    // A `type` match on one could never hold, and the slice would still enforce
    // `min` against every instance.
    for type_code in ["Identifier", "Period", "BackboneElement", "HumanName"] {
        let sd = has_member_sliced("type", "$this", json!({ "code": type_code }));
        let (slices, warnings) = has_member_slices(&sd);
        assert!(slices["x"].get("match").is_none(), "{type_code}: {slices}");
        assert!(slices["x"].get("min").is_none(), "{type_code}: {slices}");
        assert!(
            warnings.iter().any(|w| w.contains("type@$this")),
            "{type_code}: {warnings:?}"
        );
    }

    // Below the slice root the guard does not apply to a choice branch: the
    // key names the type (`valuePeriod`), and the engine reads it from there
    // (#3724).
    let sd = observation_profile(vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({
            "id": "Observation.component", "path": "Observation.component",
            "slicing": { "discriminator": [{ "type": "type", "path": "value" }], "rules": "open" }
        }),
        json!({ "id": "Observation.component:a", "path": "Observation.component",
                "sliceName": "a", "min": 1 }),
        json!({ "id": "Observation.component:a.value[x]",
                "path": "Observation.component.value[x]", "type": [{ "code": "Period" }] }),
    ]);
    let (slices, warnings) = component_slices(&sd);
    assert_eq!(
        slices["a"]["match"],
        json!({ "type": "type", "value": { "valuePeriod": "Period" } }),
        "{slices}"
    );
    assert_eq!(slices["a"]["min"], 1, "{slices}");
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn a_resolved_type_slice_follows_the_resolved_resource() {
    let sd = has_member_sliced(
        "type",
        "resolve()",
        reference_to(&[&format!("{CORE}/Patient")]),
    );
    let observation = |reference: &str| {
        json!({
            "resourceType": "Observation",
            "hasMember": [{ "reference": reference }]
        })
    };
    let patient = json!({ "resourceType": "Patient", "id": "p1" });
    let other = json!({ "resourceType": "Observation", "id": "o1" });

    // The Reference resolves to a Patient: the slice is filled.
    assert_eq!(
        observation_error_kinds_resolving(&sd, &observation("Patient/p1"), vec![patient]),
        Vec::<String>::new()
    );
    // It resolves to something else, or does not resolve: it is not.
    assert_eq!(
        observation_error_kinds_resolving(&sd, &observation("Observation/o1"), vec![other]),
        vec!["slice-cardinality".to_string()]
    );
    assert_eq!(
        observation_error_kinds(&sd, &observation("Patient/p1")),
        vec!["slice-cardinality".to_string()]
    );
}

#[test]
fn a_resolved_profile_slice_follows_the_resolved_resource() {
    let target = "http://example.org/StructureDefinition/vital";
    let sd = has_member_sliced("profile", "resolve()", reference_to(&[target]));
    let resource = json!({
        "resourceType": "Observation",
        "hasMember": [{ "reference": "Patient/p1" }]
    });
    let claims = json!({
        "resourceType": "Patient", "id": "p1", "meta": { "profile": [target] }
    });
    let plain = json!({ "resourceType": "Patient", "id": "p1" });

    assert_eq!(
        observation_error_kinds_resolving(&sd, &resource, vec![claims]),
        Vec::<String>::new()
    );
    // The profile is not loaded, so a target that does not claim it may still
    // fit it: the slice is undecided and its `min` is not enforced.
    assert_eq!(
        observation_error_kinds_resolving(&sd, &resource, vec![plain]),
        Vec::<String>::new()
    );
    // A Reference that does not resolve is in no slice.
    assert_eq!(
        observation_error_kinds(&sd, &resource),
        vec!["slice-cardinality".to_string()]
    );
}

#[test]
fn several_core_targets_compile_to_any_of() {
    let sd = has_member_sliced(
        "type",
        "resolve()",
        reference_to(&[&format!("{CORE}/Patient"), &format!("{CORE}/Group")]),
    );
    let (slices, warnings) = has_member_slices(&sd);
    assert_eq!(
        slices["x"]["match"],
        json!({ "type": "type", "value": ["Patient", "Group"], "resolve-ref": true }),
        "{slices}"
    );
    assert_eq!(slices["x"]["min"], 1);
    assert!(warnings.is_empty(), "{warnings:?}");

    // Either target fills the slice; anything else does not.
    let resource = json!({
        "resourceType": "Observation",
        "hasMember": [{ "reference": "Group/g1" }]
    });
    let group = json!({ "resourceType": "Group", "id": "g1" });
    let other = json!({ "resourceType": "Device", "id": "g1" });
    assert_eq!(
        observation_error_kinds_resolving(&sd, &resource, vec![group]),
        Vec::<String>::new()
    );
    let device = json!({
        "resourceType": "Observation",
        "hasMember": [{ "reference": "Device/g1" }]
    });
    assert_eq!(
        observation_error_kinds_resolving(&sd, &device, vec![other]),
        vec!["slice-cardinality".to_string()]
    );
}

#[test]
fn several_profiles_compile_to_any_of_and_are_not_cut_to_the_first() {
    let a = "http://example.org/StructureDefinition/a";
    let b = "http://example.org/StructureDefinition/b";

    // `profile@resolve()` on `Reference(A | B)`.
    let sd = has_member_sliced("profile", "resolve()", reference_to(&[a, b]));
    let (slices, _) = has_member_slices(&sd);
    assert_eq!(
        slices["x"]["match"],
        json!({ "type": "profile", "value": [a, b], "resolve-ref": true }),
        "{slices}"
    );
    // A target claiming only the second profile used to be missed.
    let resource = json!({
        "resourceType": "Observation",
        "hasMember": [{ "reference": "Patient/p1" }]
    });
    let claims_b = json!({ "resourceType": "Patient", "id": "p1", "meta": { "profile": [b] } });
    assert_eq!(
        observation_error_kinds_resolving(&sd, &resource, vec![claims_b]),
        Vec::<String>::new()
    );

    // `profile@$this` on a type that lists two profiles.
    let sd = has_member_sliced(
        "profile",
        "$this",
        json!({ "code": "Reference", "profile": [a, b] }),
    );
    let (slices, _) = has_member_slices(&sd);
    assert_eq!(
        slices["x"]["match"],
        json!({ "type": "profile", "value": [a, b] }),
        "{slices}"
    );
}

// ---------------------------------------------------------------------------
// Required-binding `value`/`pattern` discriminators.
//
// R5/R6 define `value`/`pattern` as "fixed value, pattern, or required ValueSet
// binding". FHIR has no `binding` discriminator type, so the binding matcher is
// reached through `value`/`pattern` when the slice has no constant.
// ---------------------------------------------------------------------------

const OBSERVATION_CATEGORY_VS: &str = "http://hl7.org/fhir/ValueSet/observation-category";

/// `category` sliced by `kind` at `$this`, one slice `lab` (min 1) whose ED
/// carries `slice_ed_extra` (a binding, a constant, ...).
fn category_sliced(kind: &str, slice_ed_extra: Value) -> Value {
    let mut slice_ed = json!({
        "id": "Observation.category:lab", "path": "Observation.category",
        "sliceName": "lab", "min": 1, "type": [{ "code": "CodeableConcept" }]
    });
    for (k, v) in slice_ed_extra.as_object().unwrap() {
        slice_ed[k] = v.clone();
    }
    observation_profile(vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({
            "id": "Observation.category", "path": "Observation.category",
            "slicing": { "discriminator": [{ "type": kind, "path": "$this" }], "rules": "open" }
        }),
        slice_ed,
    ])
}

fn category_slices(sd: &Value) -> (Value, Vec<String>) {
    let conversion = convert_store_backed(sd).expect("profile converts");
    let schema = serde_json::to_value(&conversion.schema).unwrap();
    (
        schema["elements"]["category"]["slicing"]["slices"].clone(),
        conversion.warnings,
    )
}

fn required_category_binding() -> Value {
    json!({ "binding": { "strength": "required", "valueSet": OBSERVATION_CATEGORY_VS } })
}

#[test]
fn a_required_binding_discriminates_a_value_or_pattern_slice() {
    for kind in ["value", "pattern"] {
        let (slices, warnings) =
            category_slices(&category_sliced(kind, required_category_binding()));
        assert_eq!(
            slices["lab"]["match"],
            json!({ "type": "binding", "value": OBSERVATION_CATEGORY_VS }),
            "{kind}: {slices}"
        );
        assert_eq!(slices["lab"]["min"], json!(1), "{kind}");
        assert!(warnings.is_empty(), "{kind}: {warnings:?}");
    }
}

#[test]
fn a_binding_weaker_than_required_does_not_discriminate() {
    let sd = category_sliced(
        "value",
        json!({ "binding": { "strength": "extensible", "valueSet": OBSERVATION_CATEGORY_VS } }),
    );
    let (slices, warnings) = category_slices(&sd);
    assert!(slices["lab"].get("match").is_none(), "{slices}");
    assert!(slices["lab"].get("min").is_none(), "{slices}");
    assert!(warnings.iter().any(|w| w.contains("'lab'")), "{warnings:?}");
}

#[test]
fn a_discriminator_type_the_converter_does_not_know_stays_dormant() {
    // `position` (R5/R6) is real FHIR but not translated; the other is not a
    // FHIR type at all. Both take the same path: no matcher, no `min`, a warning.
    for kind in ["position", "no-such-discriminator-type"] {
        let (slices, warnings) =
            category_slices(&category_sliced(kind, required_category_binding()));
        assert!(slices["lab"].get("match").is_none(), "{kind}: {slices}");
        assert!(slices["lab"].get("min").is_none(), "{kind}: {slices}");
        assert!(
            warnings.iter().any(|w| w.contains("'lab'")),
            "{kind}: {warnings:?}"
        );
    }
}

#[test]
fn a_constant_wins_over_a_binding_on_the_same_slice() {
    let mut extra = required_category_binding();
    extra["patternCodeableConcept"] = json!({
        "coding": [{ "system": "http://terminology.hl7.org/CodeSystem/observation-category",
                     "code": "laboratory" }]
    });
    let (slices, _) = category_slices(&category_sliced("pattern", extra));
    assert_eq!(slices["lab"]["match"]["type"], json!("pattern"), "{slices}");
}

#[cfg(feature = "R4")]
#[test]
fn a_required_binding_slice_counts_the_items_in_the_value_set() {
    use helios_fhir::FhirVersion;
    let sd = category_sliced("value", required_category_binding());
    let category = |code: &str| {
        json!({
            "resourceType": "Observation",
            "category": [{ "coding": [{
                "system": "http://terminology.hl7.org/CodeSystem/observation-category",
                "code": code
            }] }]
        })
    };
    let kinds = |resource: &Value, version| {
        observation_error_kinds_with(&sd, resource, Vec::new(), version, &[])
    };
    // The value set is expanded from the embedded core pack.
    assert_eq!(
        kinds(&category("laboratory"), Some(FhirVersion::R4)),
        Vec::<String>::new()
    );
    assert_eq!(
        kinds(&category("not-in-the-value-set"), Some(FhirVersion::R4)),
        vec!["slice-cardinality".to_string()]
    );
    // With no pack to expand it, the canonical alone puts nothing in the slice.
    assert_eq!(
        kinds(&category("laboratory"), None),
        vec!["slice-cardinality".to_string()]
    );
}

// ---------------------------------------------------------------------------
// Store-backed matchers are off by default.
//
// `resolve()` needs the referenced resource and a required binding needs a
// ValueSet expansion. Neither is in the resource, so unless the caller opts in
// (and supplies `resolution_resources` / a terminology source) the slice stays
// dormant: no matcher, no `min`, a warning.
// ---------------------------------------------------------------------------

fn dormant_slices(sd: &Value, element: &str) -> (Value, Vec<String>) {
    let conversion = convert(sd).expect("profile converts");
    let schema = serde_json::to_value(&conversion.schema).unwrap();
    (
        schema["elements"][element]["slicing"]["slices"].clone(),
        conversion.warnings,
    )
}

#[test]
fn a_resolve_discriminator_is_dormant_unless_store_backed_matchers_are_on() {
    for (kind, path) in [("type", "resolve()"), ("profile", "resolve()")] {
        let sd = has_member_sliced(
            kind,
            path,
            json!({ "code": "Reference",
                    "targetProfile": ["http://hl7.org/fhir/StructureDefinition/Patient"] }),
        );
        let (slices, warnings) = dormant_slices(&sd, "hasMember");
        assert!(slices["x"].get("match").is_none(), "{kind}: {slices}");
        assert!(slices["x"].get("min").is_none(), "{kind}: {slices}");
        assert!(
            warnings.iter().any(|w| w.contains("'x'")),
            "{kind}: {warnings:?}"
        );
        // Opting in restores the matcher.
        let (slices, _) = has_member_slices(&sd);
        assert_eq!(slices["x"]["match"]["resolve-ref"], json!(true), "{kind}");
        assert_eq!(slices["x"]["min"], json!(1), "{kind}");
    }
}

#[test]
fn a_required_binding_discriminator_is_dormant_unless_store_backed_matchers_are_on() {
    let sd = category_sliced("value", required_category_binding());
    let (slices, warnings) = dormant_slices(&sd, "category");
    assert!(slices["lab"].get("match").is_none(), "{slices}");
    assert!(slices["lab"].get("min").is_none(), "{slices}");
    assert!(warnings.iter().any(|w| w.contains("'lab'")), "{warnings:?}");
    // Opting in restores the binding matcher.
    let (slices, _) = category_slices(&sd);
    assert_eq!(slices["lab"]["match"]["type"], json!("binding"));
    assert_eq!(slices["lab"]["min"], json!(1));
}

#[test]
fn a_resolve_discriminator_mixed_with_others_keeps_the_whole_slice_dormant() {
    // One unevaluable discriminator makes the AND unevaluable; the slice must
    // not match on the others alone.
    let mut sd = has_member_sliced("type", "resolve()", json!({ "code": "Reference" }));
    sd["differential"]["element"][1]["slicing"]["discriminator"] = json!([
        { "type": "type", "path": "resolve()" },
        { "type": "exists", "path": "reference" }
    ]);
    let (slices, _) = dormant_slices(&sd, "hasMember");
    assert!(slices["x"].get("match").is_none(), "{slices}");
    assert!(slices["x"].get("min").is_none(), "{slices}");
}

#[test]
fn the_binding_and_resolve_flags_are_independent() {
    let only = |resolve_matchers, binding_matchers| ConvertOptions {
        resolve_matchers,
        binding_matchers,
    };
    let slices_of = |sd: &Value, options: ConvertOptions, element: &str| {
        let schema = convert_with(sd, &options).expect("converts").schema;
        serde_json::to_value(schema).unwrap()["elements"][element]["slicing"]["slices"].clone()
    };

    // Binding on, resolve off: a required-binding slice matches, a resolve()
    // slice stays dormant.
    let binding = category_sliced("value", required_category_binding());
    let slices = slices_of(&binding, only(false, true), "category");
    assert_eq!(slices["lab"]["match"]["type"], json!("binding"), "{slices}");
    let resolve = has_member_sliced(
        "type",
        "resolve()",
        json!({ "code": "Reference",
        "targetProfile": ["http://hl7.org/fhir/StructureDefinition/Patient"] }),
    );
    let slices = slices_of(&resolve, only(false, true), "hasMember");
    assert!(slices["x"].get("match").is_none(), "{slices}");
    assert!(slices["x"].get("min").is_none(), "{slices}");

    // Resolve on, binding off: the other way round.
    let slices = slices_of(&resolve, only(true, false), "hasMember");
    assert_eq!(slices["x"]["match"]["resolve-ref"], json!(true), "{slices}");
    let slices = slices_of(&binding, only(true, false), "category");
    assert!(slices["lab"].get("match").is_none(), "{slices}");
    assert!(slices["lab"].get("min").is_none(), "{slices}");
}

// ── issue #4008: fixed[x] / pattern[x] on a multi-type choice ──────────────

/// An Observation profile whose differential is one `value[x]` element.
fn choice_profile(types: &[&str], keywords: Value) -> Value {
    let mut value = json!({
        "id": "Observation.value[x]",
        "path": "Observation.value[x]",
        "type": types.iter().map(|code| json!({ "code": code })).collect::<Vec<_>>()
    });
    for (key, keyword) in keywords.as_object().expect("keywords object") {
        value[key] = keyword.clone();
    }
    json!({
        "resourceType": "StructureDefinition",
        "url": "http://example.org/StructureDefinition/ChoicePattern",
        "name": "ChoicePattern",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "differential": { "element": [{ "path": "Observation" }, value] }
    })
}

/// A pattern fixes the type too: the branches of other types leave the
/// choice instead of carrying a pattern no value of theirs can match.
#[test]
fn a_pattern_on_a_multi_type_choice_keeps_only_its_own_type() {
    for keyword in ["patternString", "fixedString"] {
        let sd = choice_profile(&["dateTime", "string", "integer"], json!({ keyword: "x" }));
        let conversion = convert(&sd).expect("conversion");
        let elements = serde_json::to_value(&conversion.schema).unwrap()["elements"].clone();
        let field = keyword.strip_suffix("String").unwrap();

        assert_eq!(elements["value"]["choices"], json!(["valueString"]));
        assert_eq!(elements["valueString"][field], json!("x"));
        assert_eq!(elements["valueDateTime"], Value::Null, "{elements}");
        assert_eq!(elements["valueInteger"], Value::Null, "{elements}");
        assert_eq!(
            conversion.warnings,
            vec![
                format!(
                    "Observation.value[x]: {keyword} leaves valueDateTime (type dateTime) out of the choice"
                ),
                format!(
                    "Observation.value[x]: {keyword} leaves valueInteger (type integer) out of the choice"
                ),
            ]
        );
    }
}

/// `Age`, `Duration` and the other Quantity-derived types have no keyword of
/// their own: a `patternQuantity` is theirs.
#[test]
fn a_quantity_pattern_keeps_the_quantity_derived_types() {
    let pattern = json!({ "system": "http://unitsofmeasure.org", "code": "a" });
    let sd = choice_profile(
        &["Age", "Quantity", "string"],
        json!({ "patternQuantity": pattern }),
    );
    let conversion = convert(&sd).expect("conversion");
    let elements = serde_json::to_value(&conversion.schema).unwrap()["elements"].clone();

    assert_eq!(
        elements["value"]["choices"],
        json!(["valueAge", "valueQuantity"])
    );
    assert_eq!(elements["valueAge"]["pattern"], pattern);
    assert_eq!(elements["valueQuantity"]["pattern"], pattern);
    assert_eq!(elements["valueString"], Value::Null, "{elements}");
}

/// A keyword that matches none of the listed types, or a choice that lists
/// one type, is converted as before: every branch carries the keyword.
#[test]
fn a_pattern_that_matches_no_listed_type_stays_on_every_branch() {
    let sd = choice_profile(&["dateTime", "integer"], json!({ "patternString": "x" }));
    let conversion = convert(&sd).expect("conversion");
    let elements = serde_json::to_value(&conversion.schema).unwrap()["elements"].clone();
    assert_eq!(
        elements["value"]["choices"],
        json!(["valueDateTime", "valueInteger"])
    );
    assert_eq!(elements["valueDateTime"]["pattern"], json!("x"));
    assert_eq!(elements["valueInteger"]["pattern"], json!("x"));
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);

    let sd = choice_profile(&["positiveInt"], json!({ "fixedInteger": 5 }));
    let conversion = convert(&sd).expect("conversion");
    let elements = serde_json::to_value(&conversion.schema).unwrap()["elements"].clone();
    assert_eq!(elements["valuePositiveInt"]["fixed"], json!(5));
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
}

/// The other branches are reported as an excluded choice, not as a pattern
/// mismatch, and the matching branch is still judged by the pattern.
#[test]
fn a_value_of_another_type_is_an_excluded_choice() {
    use helios_fhir::FhirVersion;
    use helios_fhir_validator::packs::core_registry;
    use helios_fhir_validator::{
        CompositeResolver, SchemaRegistry, UnknownProfilePolicy, ValidationOptions, Validator,
    };
    use std::sync::Arc;

    let sd = choice_profile(&["dateTime", "string"], json!({ "patternString": "x" }));
    let mut overlay = SchemaRegistry::new();
    assert!(overlay.insert(convert(&sd).expect("conversion").schema));
    let validator = Validator::new(Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ])));
    let opts = ValidationOptions {
        profiles: vec!["http://example.org/StructureDefinition/ChoicePattern".to_string()],
        use_meta_profiles: true,
        unknown_profile: UnknownProfilePolicy::Error,
        ..Default::default()
    };
    let kinds = |key: &str, value: &str| -> Vec<String> {
        let observation = json!({
            "resourceType": "Observation",
            "status": "final",
            "code": { "text": "c" },
            key: value
        });
        validator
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
    };

    assert!(kinds("valueString", "x").is_empty());
    assert_eq!(kinds("valueString", "y"), vec!["pattern-value"]);
    assert_eq!(
        kinds("valueDateTime", "2020-01-01"),
        vec!["choice-excluded"]
    );
}
