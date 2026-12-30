//! A snapshot that expands a primitive into `id` / `extension` / `value`
//! (the IG publisher writes this whenever a primitive's extensions are
//! sliced) constrains the primitive's `_name` sidecar, not its value (#3723).

use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::convert;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CompositeResolver, ErrorKind, FhirSchema, SchemaRegistry, ValidationOptions, Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

const PATIENT_PROFILE: &str = "http://example.org/StructureDefinition/birth-date-accuracy";
const DERIVED_PROFILE: &str = "http://example.org/StructureDefinition/birth-date-accuracy-required";
const GIVEN_PROFILE: &str = "http://example.org/StructureDefinition/given-accuracy";
const OBSERVATION_PROFILE: &str = "http://example.org/StructureDefinition/string-value";
const ACCURACY: &str = "http://example.org/StructureDefinition/accuracy";

fn profile(url: &str, resource_type: &str, elements: Vec<Value>) -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "url": url,
        "name": "Probe",
        "status": "active",
        "kind": "resource",
        "abstract": false,
        "type": resource_type,
        "baseDefinition": format!("http://hl7.org/fhir/StructureDefinition/{resource_type}"),
        "derivation": "constraint",
        "snapshot": { "element": elements }
    })
}

/// The expanded primitive `<path>`: its `id`, its `extension` sliced by url,
/// and a `System.*`-typed `value`.
fn expanded_primitive(path: &str, id: &str, system_type: &str) -> Vec<Value> {
    vec![
        json!({ "id": format!("{id}.id"), "path": format!("{path}.id"), "max": "1",
                "base": { "path": "Element.id", "max": "1" },
                "type": [{ "code": "http://hl7.org/fhirpath/System.String" }] }),
        json!({ "id": format!("{id}.extension"), "path": format!("{path}.extension"),
                "base": { "path": "Element.extension", "max": "*" },
                "slicing": { "discriminator": [{ "type": "value", "path": "url" }],
                             "rules": "open" } }),
        json!({ "id": format!("{id}.value"), "path": format!("{path}.value"), "max": "1",
                "representation": ["xmlAttr"],
                "type": [{ "code": format!("http://hl7.org/fhirpath/System.{system_type}") }] }),
    ]
}

/// `Patient.birthDate` expanded, with a required `accuracy` extension slice
/// that is not extension sugar (no profile; the url is fixed in place).
fn birth_date_profile() -> Value {
    let mut elements = vec![
        json!({ "id": "Patient", "path": "Patient" }),
        json!({ "id": "Patient.birthDate", "path": "Patient.birthDate",
                "base": { "path": "Patient.birthDate", "max": "1" },
                "type": [{ "code": "date" }] }),
    ];
    elements.extend(expanded_primitive(
        "Patient.birthDate",
        "Patient.birthDate",
        "Date",
    ));
    elements.extend([
        json!({ "id": "Patient.birthDate.extension:accuracy",
                "path": "Patient.birthDate.extension", "sliceName": "accuracy",
                "min": 1, "max": "1", "type": [{ "code": "Extension" }] }),
        json!({ "id": "Patient.birthDate.extension:accuracy.url",
                "path": "Patient.birthDate.extension.url",
                "base": { "path": "Extension.url", "max": "1" },
                "fixedUri": ACCURACY }),
    ]);
    profile(PATIENT_PROFILE, "Patient", elements)
}

/// `Patient.name.given` expanded (`0..*`), with a required `accuracy`
/// extension slice. Used for the per-item sidecar cases in #4038.
fn given_profile() -> Value {
    let mut elements = vec![
        json!({ "id": "Patient", "path": "Patient" }),
        json!({ "id": "Patient.name", "path": "Patient.name",
                "base": { "path": "Patient.name", "max": "*" },
                "type": [{ "code": "HumanName" }] }),
        json!({ "id": "Patient.name.given", "path": "Patient.name.given",
                "base": { "path": "Patient.name.given", "max": "*" },
                "type": [{ "code": "string" }] }),
    ];
    elements.extend(expanded_primitive(
        "Patient.name.given",
        "Patient.name.given",
        "String",
    ));
    elements.extend([
        json!({ "id": "Patient.name.given.extension:accuracy",
                "path": "Patient.name.given.extension", "sliceName": "accuracy",
                "min": 1, "max": "1", "type": [{ "code": "Extension" }] }),
        json!({ "id": "Patient.name.given.extension:accuracy.url",
                "path": "Patient.name.given.extension.url",
                "base": { "path": "Extension.url", "max": "1" },
                "fixedUri": ACCURACY }),
    ]);
    let mut sd = profile(GIVEN_PROFILE, "Patient", elements);
    for element in sd["snapshot"]["element"].as_array_mut().unwrap() {
        if element["id"] == json!("Patient.name.given.extension") {
            element["min"] = json!(1);
        }
    }
    sd
}

fn accuracy_sidecar() -> Value {
    json!({ "extension": [{ "url": ACCURACY, "valueCode": "estimated" }] })
}

fn converted(sd: &Value) -> FhirSchema {
    let conversion = convert(sd).expect("profile converts");
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
    conversion.schema
}

fn validator(schemas: Vec<FhirSchema>) -> Validator {
    let mut overlay = SchemaRegistry::new();
    for schema in schemas {
        assert!(overlay.insert(schema));
    }
    Validator::new(Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ])))
}

fn errors(validator: &Validator, profile: &str, resource: Value) -> Vec<(ErrorKind, String)> {
    let options = ValidationOptions {
        profiles: vec![profile.to_string()],
        use_meta_profiles: false,
        ..Default::default()
    };
    validator
        .validate_sync(&resource, &options)
        .errors
        .into_iter()
        .map(|e| (e.kind, e.path))
        .collect()
}

fn given_validator() -> Validator {
    validator(vec![converted(&given_profile())])
}

fn patient_with_names(names: Vec<Value>) -> Value {
    json!({ "resourceType": "Patient", "name": names })
}

fn required_at(found: &[(ErrorKind, String)]) -> Vec<&str> {
    found
        .iter()
        .filter(|(kind, _)| *kind == ErrorKind::Required)
        .map(|(_, path)| path.as_str())
        .collect()
}

#[test]
fn an_expanded_primitive_keeps_its_children_in_the_element_part() {
    let schema = serde_json::to_value(converted(&birth_date_profile())).unwrap();
    let birth_date = &schema["elements"]["birthDate"];
    assert_eq!(birth_date["type"], json!("date"), "{birth_date}");
    assert!(birth_date.get("elements").is_none(), "{birth_date}");
    let part = &birth_date["elementPart"]["elements"];
    assert!(part.get("value").is_none(), "{part}");
    assert_eq!(part["id"]["type"], json!("string"), "{part}");
    let slice = &part["extension"]["slicing"]["slices"]["accuracy"];
    assert_eq!(slice["min"], json!(1), "{slice}");
    assert_eq!(
        slice["match"],
        json!({ "type": "pattern", "value": { "url": ACCURACY } }),
        "{slice}"
    );
}

#[test]
fn a_plain_value_of_an_expanded_primitive_is_not_an_object() {
    let validator = validator(vec![converted(&birth_date_profile())]);
    let found = errors(
        &validator,
        PATIENT_PROFILE,
        json!({ "resourceType": "Patient", "birthDate": "2000-01-01" }),
    );
    assert!(
        found.iter().all(|(kind, _)| *kind != ErrorKind::Type),
        "{found:?}"
    );
}

#[test]
fn an_expanded_primitives_extension_slices_judge_its_sidecar() {
    let validator = validator(vec![converted(&birth_date_profile())]);
    let with = |url: &str| {
        json!({
            "resourceType": "Patient",
            "birthDate": "2000-01-01",
            "_birthDate": { "extension": [{ "url": url, "valueCode": "estimated" }] }
        })
    };

    let found = errors(&validator, PATIENT_PROFILE, with(ACCURACY));
    assert!(found.is_empty(), "{found:?}");

    let found = errors(
        &validator,
        PATIENT_PROFILE,
        with("http://example.org/other"),
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::SliceCardinality
                && path.ends_with("_birthDate.extension")),
        "{found:?}"
    );
}

/// A snapshot gives `extension` the sum of its slices' `min`. With the value
/// present and no sidecar at all, the required extension is still missing.
#[test]
fn a_required_extension_on_a_primitive_needs_its_sidecar() {
    let mut sd = birth_date_profile();
    for element in sd["snapshot"]["element"].as_array_mut().unwrap() {
        if element["id"] == json!("Patient.birthDate.extension") {
            element["min"] = json!(1);
        }
    }
    let schema = converted(&sd);
    let birth_date = &serde_json::to_value(&schema).unwrap()["elements"]["birthDate"];
    assert!(birth_date.get("required").is_none(), "{birth_date}");
    assert_eq!(
        birth_date["elementPart"]["required"],
        json!(["extension"]),
        "{birth_date}"
    );

    let validator = validator(vec![schema]);
    let found = errors(
        &validator,
        PATIENT_PROFILE,
        json!({ "resourceType": "Patient", "birthDate": "2000-01-01" }),
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::Required
                && path.ends_with("_birthDate.extension")),
        "{found:?}"
    );
    assert!(
        found.iter().all(|(kind, _)| *kind != ErrorKind::Type),
        "{found:?}"
    );

    let found = errors(
        &validator,
        PATIENT_PROFILE,
        json!({
            "resourceType": "Patient",
            "birthDate": "2000-01-01",
            "_birthDate": { "extension": [{ "url": ACCURACY, "valueCode": "estimated" }] }
        }),
    );
    assert!(found.is_empty(), "{found:?}");

    let found = errors(
        &validator,
        PATIENT_PROFILE,
        json!({
            "resourceType": "Patient",
            "birthDate": "2000-01-01",
            "_birthDate": null
        }),
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::Required
                && path.ends_with("_birthDate.extension")),
        "{found:?}"
    );
}

/// A repeating primitive's required Element child is judged per item: a
/// `null` sidecar entry, or an index past a shorter sidecar, is missing the
/// requirement. No sidecar at all is still reported once on `_given` (#4038).
#[test]
fn a_required_extension_on_a_repeating_primitive_is_checked_per_item() {
    let schema = converted(&given_profile());
    let given = &serde_json::to_value(&schema).unwrap()["elements"]["name"]["elements"]["given"];
    assert_eq!(
        given["elementPart"]["required"],
        json!(["extension"]),
        "{given}"
    );

    let validator = validator(vec![schema]);
    let patient = |name: Value| json!({ "resourceType": "Patient", "name": [name] });

    let found = errors(
        &validator,
        GIVEN_PROFILE,
        patient(json!({ "given": ["a", "b"] })),
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::Required && path.ends_with("_given.extension")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .all(|(kind, path)| !(*kind == ErrorKind::Required && path.contains("_given.0"))),
        "{found:?}"
    );

    let found = errors(
        &validator,
        GIVEN_PROFILE,
        patient(json!({
            "given": ["a", "b"],
            "_given": [null, accuracy_sidecar()]
        })),
    );
    assert!(
        found.iter().any(
            |(kind, path)| *kind == ErrorKind::Required && path.ends_with("_given.0.extension")
        ),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .all(|(kind, path)| !(*kind == ErrorKind::Required
                && path.ends_with("_given.1.extension"))),
        "{found:?}"
    );

    let found = errors(
        &validator,
        GIVEN_PROFILE,
        patient(json!({
            "given": ["a", "b"],
            "_given": [accuracy_sidecar()]
        })),
    );
    assert!(
        found.iter().any(
            |(kind, path)| *kind == ErrorKind::Required && path.ends_with("_given.1.extension")
        ),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .all(|(kind, path)| !(*kind == ErrorKind::Required
                && path.ends_with("_given.0.extension"))),
        "{found:?}"
    );

    let found = errors(
        &validator,
        GIVEN_PROFILE,
        patient(json!({
            "given": ["a", "b"],
            "_given": [accuracy_sidecar(), accuracy_sidecar()]
        })),
    );
    assert!(
        found.iter().all(|(kind, _)| *kind != ErrorKind::Required),
        "{found:?}"
    );
}

#[test]
fn a_null_sidecar_entry_on_every_item_is_required_at_each_index() {
    let found = errors(
        &given_validator(),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a", "b"],
            "_given": [null, null]
        })]),
    );
    let required = required_at(&found);
    assert!(
        required.iter().any(|p| p.ends_with("_given.0.extension")),
        "{found:?}"
    );
    assert!(
        required.iter().any(|p| p.ends_with("_given.1.extension")),
        "{found:?}"
    );
}

#[test]
fn a_trailing_null_sidecar_entry_is_required() {
    let found = errors(
        &given_validator(),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a", "b"],
            "_given": [accuracy_sidecar(), null]
        })]),
    );
    let required = required_at(&found);
    assert!(
        required.iter().any(|p| p.ends_with("_given.1.extension")),
        "{found:?}"
    );
    assert!(
        required.iter().all(|p| !p.ends_with("_given.0.extension")),
        "{found:?}"
    );
}

/// An extra sidecar position past the value array is still walked: a present
/// object is judged, a trailing `null` is not a value-index miss.
#[test]
fn an_extra_sidecar_item_past_the_value_array_is_still_judged() {
    let validator = given_validator();
    let found = errors(
        &validator,
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a"],
            "_given": [accuracy_sidecar(), { "id": "g2" }]
        })]),
    );
    assert!(
        found.iter().any(
            |(kind, path)| *kind == ErrorKind::Required && path.ends_with("_given.1.extension")
        ),
        "{found:?}"
    );
    assert!(
        required_at(&found)
            .iter()
            .all(|p| !p.ends_with("_given.0.extension")),
        "{found:?}"
    );

    let found = errors(
        &validator,
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a"],
            "_given": [accuracy_sidecar(), null]
        })]),
    );
    assert!(
        required_at(&found).iter().all(|p| !p.contains("_given.1")),
        "{found:?}"
    );
}

/// A sidecar-only array (no `given` values) is not missing a required child
/// at a value index: there is no value item. A null-only sidecar-only array
/// is not an element at all.
#[test]
fn a_sidecar_only_array_does_not_invent_value_indices() {
    let validator = given_validator();
    let found = errors(
        &validator,
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "_given": [accuracy_sidecar()]
        })]),
    );
    assert!(required_at(&found).is_empty(), "{found:?}");

    let found = errors(
        &validator,
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "_given": [null]
        })]),
    );
    assert!(
        required_at(&found).iter().all(|p| !p.contains("_given.0")),
        "{found:?}"
    );
}

/// `"_given": null` on a repeating primitive is the same as an absent sidecar:
/// reported once on `_given.extension`, not per item.
#[test]
fn a_null_array_sidecar_is_treated_as_absent() {
    let found = errors(
        &given_validator(),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a", "b"],
            "_given": null
        })]),
    );
    let required = required_at(&found);
    assert!(
        required.iter().any(|p| p.ends_with("_given.extension")),
        "{found:?}"
    );
    assert!(
        required
            .iter()
            .all(|p| !p.contains("_given.0") && !p.contains("_given.1")),
        "{found:?}"
    );
}

#[test]
fn an_empty_sidecar_array_is_empty_not_a_per_item_required() {
    let found = errors(
        &given_validator(),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a", "b"],
            "_given": []
        })]),
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::EmptyArray && path.ends_with("_given")),
        "{found:?}"
    );
    assert!(
        required_at(&found)
            .iter()
            .all(|p| !p.contains("_given.0") && !p.contains("_given.1")),
        "{found:?}"
    );
}

#[test]
fn an_id_only_sidecar_item_is_still_missing_the_required_extension() {
    let found = errors(
        &given_validator(),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a", "b"],
            "_given": [{ "id": "g0" }, accuracy_sidecar()]
        })]),
    );
    assert!(
        found.iter().any(
            |(kind, path)| *kind == ErrorKind::Required && path.ends_with("_given.0.extension")
        ),
        "{found:?}"
    );
    assert!(
        required_at(&found)
            .iter()
            .all(|p| !p.ends_with("_given.1.extension")),
        "{found:?}"
    );
}

#[test]
fn each_name_is_judged_on_its_own_given_sidecar() {
    let found = errors(
        &given_validator(),
        GIVEN_PROFILE,
        patient_with_names(vec![
            json!({
                "given": ["a", "b"],
                "_given": [null, accuracy_sidecar()]
            }),
            json!({
                "given": ["c"],
                "_given": [accuracy_sidecar()]
            }),
        ]),
    );
    let required = required_at(&found);
    assert!(
        required
            .iter()
            .any(|p| p.ends_with("name.0._given.0.extension")),
        "{found:?}"
    );
    assert!(
        required.iter().all(|p| !p.contains("name.1._given")),
        "{found:?}"
    );
}

#[test]
fn a_required_id_on_a_null_sidecar_is_reported() {
    let mut sd = birth_date_profile();
    for element in sd["snapshot"]["element"].as_array_mut().unwrap() {
        if element["id"] == json!("Patient.birthDate.id") {
            element["min"] = json!(1);
        }
        if element["id"] == json!("Patient.birthDate.extension") {
            element["min"] = json!(1);
        }
    }
    let schema = converted(&sd);
    let part = &serde_json::to_value(&schema).unwrap()["elements"]["birthDate"]["elementPart"];
    assert_eq!(part["required"], json!(["id", "extension"]), "{part}");
    let found = errors(
        &validator(vec![schema]),
        PATIENT_PROFILE,
        json!({
            "resourceType": "Patient",
            "birthDate": "2000-01-01",
            "_birthDate": null
        }),
    );
    let required = required_at(&found);
    assert!(
        required.iter().any(|p| p.ends_with("_birthDate.id")),
        "{found:?}"
    );
    assert!(
        required.iter().any(|p| p.ends_with("_birthDate.extension")),
        "{found:?}"
    );
}

#[test]
fn two_required_element_part_children_are_checked_per_item() {
    let mut sd = given_profile();
    for element in sd["snapshot"]["element"].as_array_mut().unwrap() {
        if element["id"] == json!("Patient.name.given.id") {
            element["min"] = json!(1);
        }
    }
    let schema = converted(&sd);
    let part = &serde_json::to_value(&schema).unwrap()["elements"]["name"]["elements"]["given"]["elementPart"];
    assert_eq!(part["required"], json!(["id", "extension"]), "{part}");
    let found = errors(
        &validator(vec![schema]),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a", "b"],
            "_given": [null, accuracy_sidecar()]
        })]),
    );
    let required = required_at(&found);
    assert!(
        required.iter().any(|p| p.ends_with("_given.0.id")),
        "{found:?}"
    );
    assert!(
        required.iter().any(|p| p.ends_with("_given.0.extension")),
        "{found:?}"
    );
    assert!(
        required.iter().any(|p| p.ends_with("_given.1.id")),
        "{found:?}"
    );
    assert!(
        required.iter().all(|p| !p.ends_with("_given.1.extension")),
        "{found:?}"
    );
}

#[test]
fn an_extra_valid_sidecar_item_past_the_value_array_is_not_required() {
    let found = errors(
        &given_validator(),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a"],
            "_given": [accuracy_sidecar(), accuracy_sidecar()]
        })]),
    );
    assert!(required_at(&found).is_empty(), "{found:?}");
}

/// A repeating primitive whose sidecar is an object (not an array) is
/// `NotArray`; the object is still judged as one Element, not per value item.
#[test]
fn an_object_sidecar_on_a_repeating_primitive_is_not_array() {
    let found = errors(
        &given_validator(),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a", "b"],
            "_given": { "id": "g" }
        })]),
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::NotArray && path.ends_with("_given")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::Required && path.ends_with("_given.extension")),
        "{found:?}"
    );
    assert!(
        required_at(&found)
            .iter()
            .all(|p| !p.contains("_given.0") && !p.contains("_given.1")),
        "{found:?}"
    );
}

#[test]
fn a_null_sidecar_on_an_expanded_choice_branch_is_required() {
    let mut elements = vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({ "id": "Observation.value[x]", "path": "Observation.value[x]",
                "base": { "path": "Observation.value[x]", "max": "1" },
                "type": [{ "code": "string" }] }),
        json!({ "id": "Observation.value[x]:valueString", "path": "Observation.value[x]",
                "sliceName": "valueString", "type": [{ "code": "string" }] }),
    ];
    elements.extend(expanded_primitive(
        "Observation.value[x]",
        "Observation.value[x]:valueString",
        "String",
    ));
    let mut sd = profile(OBSERVATION_PROFILE, "Observation", elements);
    for element in sd["snapshot"]["element"].as_array_mut().unwrap() {
        if element["id"] == json!("Observation.value[x]:valueString.extension") {
            element["min"] = json!(1);
        }
    }
    let schema = converted(&sd);
    let part = &serde_json::to_value(&schema).unwrap()["elements"]["valueString"]["elementPart"];
    assert_eq!(part["required"], json!(["extension"]), "{part}");
    let found = errors(
        &validator(vec![schema]),
        OBSERVATION_PROFILE,
        json!({
            "resourceType": "Observation",
            "status": "final",
            "code": { "text": "x" },
            "valueString": "q",
            "_valueString": null
        }),
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::Required
                && path.ends_with("_valueString.extension")),
        "{found:?}"
    );
}

/// Two layers that both expand the primitive each contribute their Element
/// part to the sidecar: the base profile prohibits `birthDate.id`, the derived
/// profile requires `birthDate.extension`, and both are judged.
#[test]
fn every_layers_element_part_judges_the_sidecar() {
    let mut base = birth_date_profile();
    for element in base["snapshot"]["element"].as_array_mut().unwrap() {
        if element["id"] == json!("Patient.birthDate.id") {
            element["max"] = json!("0");
        }
    }
    let mut derived = birth_date_profile();
    derived["url"] = json!(DERIVED_PROFILE);
    derived["baseDefinition"] = json!(PATIENT_PROFILE);
    for element in derived["snapshot"]["element"].as_array_mut().unwrap() {
        if element["id"] == json!("Patient.birthDate.extension") {
            element["min"] = json!(1);
        }
    }
    let validator = validator(vec![converted(&base), converted(&derived)]);
    let found = errors(
        &validator,
        DERIVED_PROFILE,
        json!({
            "resourceType": "Patient",
            "birthDate": "2000-01-01",
            "_birthDate": { "id": "x" }
        }),
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::Excluded && path.ends_with("_birthDate.id")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::Required
                && path.ends_with("_birthDate.extension")),
        "{found:?}"
    );
}

#[test]
fn extension_sugar_on_an_expanded_primitive_judges_its_sidecar() {
    let mut elements = vec![
        json!({ "id": "Patient", "path": "Patient" }),
        json!({ "id": "Patient.birthDate", "path": "Patient.birthDate",
                "base": { "path": "Patient.birthDate", "max": "1" },
                "type": [{ "code": "date" }] }),
    ];
    elements.extend(expanded_primitive(
        "Patient.birthDate",
        "Patient.birthDate",
        "Date",
    ));
    elements.push(json!({
        "id": "Patient.birthDate.extension:accuracy",
        "path": "Patient.birthDate.extension", "sliceName": "accuracy",
        "max": "1", "type": [{ "code": "Extension", "profile": [ACCURACY] }]
    }));
    let profile_schema = converted(&profile(PATIENT_PROFILE, "Patient", elements));
    let schema = serde_json::to_value(&profile_schema).unwrap();
    let birth_date = &schema["elements"]["birthDate"];
    assert!(birth_date.get("extensions").is_none(), "{birth_date}");
    assert_eq!(
        birth_date["elementPart"]["extensions"]["accuracy"]["url"],
        json!(ACCURACY),
        "{birth_date}"
    );

    let accuracy: FhirSchema = serde_json::from_value(json!({
        "url": ACCURACY,
        "kind": "complex-type",
        "type": "Extension",
        "required": ["url", "valueCode"],
        "elements": { "valueCode": { "type": "code", "fixed": "estimated" } }
    }))
    .unwrap();
    let validator = validator(vec![profile_schema, accuracy]);
    let with = |code: &str| {
        json!({
            "resourceType": "Patient",
            "birthDate": "2000-01-01",
            "_birthDate": { "extension": [{ "url": ACCURACY, "valueCode": code }] }
        })
    };
    let found = errors(&validator, PATIENT_PROFILE, with("estimated"));
    assert!(found.is_empty(), "{found:?}");
    let found = errors(&validator, PATIENT_PROFILE, with("exact"));
    assert!(
        found
            .iter()
            .any(|(kind, path)| *kind == ErrorKind::FixedValue && path.contains("_birthDate")),
        "{found:?}"
    );
}

/// A choice branch expands the same way (`value[x]:valueString.value`, which
/// the SDC render profile writes for `answerOption.valueCoding.display`).
#[test]
fn an_expanded_choice_branch_primitive_is_not_an_object() {
    let mut elements = vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({ "id": "Observation.value[x]", "path": "Observation.value[x]",
                "base": { "path": "Observation.value[x]", "max": "1" },
                "type": [{ "code": "string" }] }),
        json!({ "id": "Observation.value[x]:valueString", "path": "Observation.value[x]",
                "sliceName": "valueString", "type": [{ "code": "string" }] }),
    ];
    elements.extend(expanded_primitive(
        "Observation.value[x]",
        "Observation.value[x]:valueString",
        "String",
    ));
    let profile_schema = converted(&profile(OBSERVATION_PROFILE, "Observation", elements));
    let schema = serde_json::to_value(&profile_schema).unwrap();
    let branch = &schema["elements"]["valueString"];
    assert!(branch.get("elements").is_none(), "{branch}");
    assert!(
        branch["elementPart"]["elements"].get("extension").is_some(),
        "{branch}"
    );

    let validator = validator(vec![profile_schema]);
    let found = errors(
        &validator,
        OBSERVATION_PROFILE,
        json!({
            "resourceType": "Observation",
            "status": "final",
            "code": { "text": "x" },
            "valueString": "q"
        }),
    );
    assert!(
        found.iter().all(|(kind, _)| *kind != ErrorKind::Type),
        "{found:?}"
    );
}

/// A complex element with a `value` child (`Quantity.value`) is not a
/// primitive: its `value` is a `decimal`, not a `System.*` type.
#[test]
fn a_complex_elements_value_child_stays_an_element() {
    let elements = vec![
        json!({ "id": "Observation", "path": "Observation" }),
        json!({ "id": "Observation.value[x]", "path": "Observation.value[x]",
                "base": { "path": "Observation.value[x]", "max": "1" },
                "type": [{ "code": "Quantity" }] }),
        json!({ "id": "Observation.value[x]:valueQuantity.value",
                "path": "Observation.value[x].value", "min": 1,
                "base": { "path": "Quantity.value", "max": "1" },
                "type": [{ "code": "decimal" }] }),
    ];
    let schema = serde_json::to_value(converted(&profile(
        OBSERVATION_PROFILE,
        "Observation",
        elements,
    )))
    .unwrap();
    let branch = &schema["elements"]["valueQuantity"];
    assert_eq!(
        branch["elements"]["value"]["type"],
        json!("decimal"),
        "{branch}"
    );
    assert_eq!(branch["required"], json!(["value"]), "{branch}");
    assert!(branch.get("elementPart").is_none(), "{branch}");
}
