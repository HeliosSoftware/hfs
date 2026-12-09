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

use helios_fhir_validator::converter::convert;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

fn load_sd(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/structuredefinitions")
        .join(name);
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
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

/// A discriminator path that descends into another discriminator's scalar
/// constant leaves the slice without a match (#3403).
#[test]
fn a_discriminator_below_a_scalar_constant_keeps_the_slice_without_a_match() {
    let sd = identifier_slicing_sd(
        json!([
            { "type": "value", "path": "system" },
            { "type": "value", "path": "system.value" }
        ]),
        vec![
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
/// shorter one would replace the constant already nested below it (#3403).
#[test]
fn a_discriminator_that_is_a_prefix_of_an_earlier_one_keeps_the_slice_without_a_match() {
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
    assert_slice_kept_without_match(&sd);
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
